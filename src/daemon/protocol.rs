//! The text protocol of the socket. It follows MPD's, so that simple MPD clients
//! work as well.
use super::{
    Subsystem,
    catalog::{Contents, Folder, PlaylistEdit},
    engine::{Change, Engine, Phase},
    filter, gx,
    queue::Entry,
    ytdlp,
};
use crate::{
    fields::{Fields, on_one_line},
    model::{Plays, TrackInfo},
    playback::Direction,
    spotify::is_signed_out,
};
use anyhow::{Context, Result, bail, ensure};
use std::{collections::HashMap, ops::Range, sync::Arc};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

/// Read one line. Returns nothing at the end of the stream, where an unfinished
/// line must not run: `delete 1` may have been the start of `delete 12`. What was
/// read stays in `line` if something else cancels this.
async fn next_line(
    read: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> Result<Option<String>> {
    read.read_until(b'\n', line).await?;
    if line.pop() != Some(b'\n') {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(line).trim().to_owned();
    line.clear();
    Ok(Some(text))
}

pub async fn serve(stream: UnixStream, engine: Arc<Engine>) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let mut line = Vec::new();
    let mut events = engine.events.subscribe();
    let mut seen = events.borrow_and_update().clone();
    write.write_all(b"OK MPD 0.24.0\n").await?;
    while let Some(text) = next_line(&mut read, &mut line).await? {
        let reply = match text.as_str() {
            // `idle` can end before the `noidle` arrives that should have ended it.
            "" | "noidle" => continue,
            "close" => break,
            "rspc_shutdown" => {
                write.write_all(b"OK\n").await?;
                engine.shutdown.send_replace(true);
                break;
            }
            "command_list_begin" | "command_list_ok_begin" => {
                let mut commands = Vec::new();
                loop {
                    match next_line(&mut read, &mut line).await? {
                        Some(end) if end == "command_list_end" => break,
                        Some(command) => commands.push(command),
                        None => return Ok(()),
                    }
                }
                run(&engine, &commands, text == "command_list_ok_begin").await
            }
            _ if text.split_whitespace().next() == Some("idle") => {
                let names: Vec<_> = text.split_whitespace().skip(1).collect();
                loop {
                    let mut reply = Fields::default();
                    for (&subsystem, &count) in events.borrow_and_update().iter() {
                        let name: &str = subsystem.into();
                        // MPD's clients do not know about GX.
                        let wanted = if names.is_empty() {
                            subsystem != Subsystem::Gx
                        } else {
                            names.contains(&name)
                        };
                        if wanted && seen.insert(subsystem, count) != Some(count) {
                            reply.add("changed", name);
                        }
                    }
                    let reply = reply.into_text() + "OK\n";
                    if reply != "OK\n" {
                        break reply.into_bytes();
                    }
                    tokio::select! {
                        change = events.changed() => change?,
                        next = next_line(&mut read, &mut line) => match next? {
                            Some(_) => break reply.into_bytes(),
                            None => return Ok(()),
                        }
                    }
                }
            }
            _ => run(&engine, &[text], false).await,
        };
        write.write_all(&reply).await?;
    }
    Ok(())
}

/// Run commands until one fails.
async fn run(engine: &Arc<Engine>, commands: &[String], separate: bool) -> Vec<u8> {
    let before = engine.before_edits(commands).await;
    let mut batch = super::undo::PlaylistBatch::default();
    let reply = run_all(engine, commands, separate, &mut batch).await;
    engine.after_edits(before, batch).await;
    reply
}

async fn run_all(
    engine: &Arc<Engine>,
    commands: &[String],
    separate: bool,
    batch: &mut super::undo::PlaylistBatch,
) -> Vec<u8> {
    let mut replies = Vec::new();
    for (index, command) in commands.iter().enumerate() {
        match execute_with(engine, command, batch).await {
            Ok(reply) => replies.extend(reply),
            Err(error) => {
                let name = command.split_whitespace().next().unwrap_or_default();
                let error = on_one_line(&format!("{error:#}"));
                replies.extend(format!("ACK [5@{index}] {{{name}}} {error}\n").bytes());
                return replies;
            }
        }
        if separate {
            replies.extend(b"list_OK\n");
        }
    }
    replies.extend(b"OK\n");
    replies
}

#[cfg(test)]
pub async fn execute(engine: &Arc<Engine>, command: &str) -> Result<Vec<u8>> {
    let mut batch = super::undo::PlaylistBatch::default();
    let result = execute_with(engine, command, &mut batch).await;
    engine.after_edits(None, batch).await;
    result
}

async fn execute_with(
    engine: &Arc<Engine>,
    command: &str,
    batch: &mut super::undo::PlaylistBatch,
) -> Result<Vec<u8>> {
    let words = words(command)?;
    let words: Vec<_> = words.iter().map(String::as_str).collect();
    let catalog = &engine.catalog;
    let mut reply = Fields::default();
    match words.as_slice() {
        ["ping"] => {}
        ["status"] => status(engine, &mut reply).await,
        ["currentsong"] => {
            let queue = &engine.player.lock().await.queue;
            if let Some(index) = queue.cursor() {
                add_song(&mut reply, &queue.entries[index].track);
                add_place(&mut reply, index, &queue.entries[index]);
            }
        }
        ["getvol"] => reply.add("volume", engine.volume()),
        ["play"] | ["pause", "0"] => engine.pause(Some(false)).await?,
        ["play", index] => engine.play(index.parse()?).await?,
        ["playid", id] => engine.play_id(id.parse()?).await?,
        ["pause"] => engine.pause(None).await?,
        ["pause", "1"] => engine.pause(Some(true)).await?,
        ["stop"] => engine.stop().await,
        ["next"] => engine.skip(Direction::Next).await?,
        ["previous"] => engine.skip(Direction::Previous).await?,
        ["seekcur", time] => {
            let relative = time.starts_with(['+', '-']);
            let to = if relative { Change::By } else { Change::To };
            engine.seek(to(time.parse()?)).await?;
        }
        ["setvol", volume] => engine.set_volume(Change::To(volume.parse()?)).await,
        ["volume", step] => engine.set_volume(Change::By(step.parse()?)).await,
        [name @ ("repeat" | "random" | "single" | "consume"), mode] => {
            engine.set_mode(name, mode.parse()?).await;
        }

        ["playlistinfo"] => {
            let queue = &engine.player.lock().await.queue;
            for (index, entry) in queue.entries.iter().enumerate() {
                add_song(&mut reply, &entry.track);
                add_place(&mut reply, index, entry);
            }
        }
        ["add", uri] | ["add", uri, _] => {
            let position = words.get(2).map(|position| position.parse()).transpose()?;
            let tracks = catalog.resolve(uri).await?;
            let add = |queue: &mut super::queue::Queue| {
                queue.add(tracks, position.unwrap_or(queue.entries.len()))
            };
            engine.edit_queue(add).await?;
        }
        ["addyt", query @ ..] => {
            let query = query.join(" ");
            ytdlp::add(engine, &query)?;
            reply.add("Downloading", query);
        }
        ["clear"] => engine.clear_queue().await,
        ["delete", songs] => {
            let songs = range(songs)?;
            engine.edit_queue(|queue| queue.delete(songs)).await?;
        }
        ["deleteid", id] => {
            let id = id.parse()?;
            let delete = |queue: &mut super::queue::Queue| {
                let index = queue.index(id)?;
                queue.delete(index..index + 1)
            };
            engine.edit_queue(delete).await?;
        }
        ["move", songs, to] => {
            let (songs, to) = (range(songs)?, to.parse()?);
            engine
                .edit_queue(|queue| queue.move_range(songs, to))
                .await?;
        }
        ["moveid", id, to] => {
            let (id, to) = (id.parse()?, to.parse()?);
            let move_song = |queue: &mut super::queue::Queue| {
                let index = queue.index(id)?;
                queue.move_range(index..index + 1, to)
            };
            engine.edit_queue(move_song).await?;
        }
        ["shuffle", songs @ ..] => {
            let songs = songs
                .first()
                .map_or(Ok(0..usize::MAX), |songs| range(songs))?;
            engine.edit_queue(|queue| queue.shuffle(songs)).await?;
        }

        ["list", tag] => {
            for value in catalog.tags(tag).await? {
                reply.add(tag, value);
            }
        }
        [name @ ("find" | "search"), query] => {
            let search = *name == "search";
            let found = catalog.find(&filter::parse(query, search)?, search).await?;
            add_songs(&mut reply, &found);
        }
        ["lsinfo", path] => {
            let contents = open(engine, path).await?;
            for folder in contents.directories {
                let is_playlist = folder.starts_with(super::local::PLAYLISTS);
                let kind = if is_playlist { "playlist" } else { "directory" };
                reply.add(kind, folder);
            }
            add_songs(&mut reply, &contents.songs);
        }
        ["listallinfo", path] => {
            add_songs(&mut reply, &catalog.resolve_recursively(path).await?);
        }
        ["albumart", uri, offset] => {
            let cover = catalog.cover(uri).await?;
            let part = cover.get(offset.parse()?..);
            let part = part.context("the cover is not that large")?;
            let (size, length) = (cover.len(), part.len());
            let mut reply = format!("size: {size}\nbinary: {length}\n").into_bytes();
            reply.extend(part);
            reply.push(b'\n');
            return Ok(reply);
        }
        [name @ ("update" | "rescan")] => {
            catalog.invalidate().await;
            engine.changed([Subsystem::Database]);
            catalog.local.update(name).await?;
        }

        ["listplaylists"] => {
            for name in catalog.all_playlists().await? {
                reply.add("playlist", name);
            }
        }
        ["listplaylist", name] => {
            for uri in catalog
                .playlist_tracks(name)
                .await?
                .iter()
                .flat_map(|song| &song.uri)
            {
                reply.add("file", uri);
            }
        }
        ["listplaylistinfo", name] => {
            add_songs(&mut reply, &catalog.playlist_tracks(name).await?);
        }
        ["playlistadd", name, uri] => {
            engine
                .edit_playlist(
                    name,
                    vec![PlaylistEdit::Add(vec![(*uri).to_owned()])],
                    batch,
                )
                .await?;
        }
        ["playlistdelete", name, songs] => {
            engine
                .edit_playlist(name, vec![PlaylistEdit::Remove(range(songs)?)], batch)
                .await?;
        }
        ["playlistmove", name, songs, to] => {
            let (songs, to) = (range(songs)?, to.parse()?);
            engine
                .edit_playlist(name, vec![PlaylistEdit::Move { songs, to }], batch)
                .await?;
        }
        ["rename", name, new] => {
            engine
                .edit_playlist(name, vec![PlaylistEdit::Rename((*new).to_owned())], batch)
                .await?;
        }
        ["rm", name] => {
            engine
                .edit_playlist(name, vec![PlaylistEdit::Delete], batch)
                .await?
        }
        ["save", name] => {
            let entries = engine.player.lock().await.queue.entries.clone();
            let songs = entries.into_iter().map(|entry| entry.track).collect();
            catalog.create_playlist(name, songs).await?;
            engine.changed([Subsystem::StoredPlaylist]);
        }
        ["rspc_playlist_insert", name, position, uris @ ..] => {
            let to: usize = position.parse()?;
            let length = catalog.playlist_tracks_fresh(name).await?.len();
            ensure!(
                to <= length && !uris.is_empty(),
                "there is no such position"
            );
            let uris: Vec<_> = uris.iter().map(|uri| (*uri).to_owned()).collect();
            let songs = length..length + uris.len();
            let mut edits = vec![PlaylistEdit::Add(uris)];
            if to < length {
                edits.push(PlaylistEdit::Move { songs, to });
            }
            engine.edit_playlist(name, edits, batch).await?;
        }
        [name @ ("rspc_undo" | "rspc_redo"), what] => {
            let back = *name == "rspc_undo";
            match *what {
                "queue" => engine.step_queue(back).await?,
                "playlists" => engine.step_playlists(back).await?,
                _ => bail!("unknown undo target: {what}"),
            }
        }
        ["rspc_playlist_create", name, uris @ ..] => {
            ensure!(!uris.is_empty(), "expected songs");
            let mut songs = Vec::new();
            for uri in uris {
                songs.extend(catalog.resolve(uri).await?);
            }
            catalog.create_playlist(name, songs).await?;
            engine.changed([Subsystem::StoredPlaylist]);
        }

        ["rspc_identity"] => {
            reply.add("name", "rspc");
            // A daemon keeps running during an upgrade.
            reply.add("version", env!("CARGO_PKG_VERSION"));
            reply.add("demo", u8::from(catalog.account.is_demo()));
        }
        ["rspc_diagnostics"] => return Ok(engine.diagnostics().await.into_bytes()),
        ["rspc_auth_reload"] => engine.reload_auth().await,
        ["rspc_artist_albums", name, offset] => {
            let page = catalog.artist_album_page(name, offset.parse()?).await?;
            reply.add_json("album_page", &page)?;
        }
        ["rspc_selection_info", path] => {
            reply.add_json("selection_info", &catalog.selection_info(path).await?)?;
        }
        ["rspc_plays", uris @ ..] => {
            let total = catalog.total_plays(uris).await;
            let queued: HashMap<_, _> = {
                let queue = &engine.player.lock().await.queue;
                queue
                    .entries
                    .iter()
                    .filter_map(|e| Some((e.track.uri.clone()?, e.track.clone())))
                    .collect()
            };
            let plays = |uri: &&str| {
                let song = catalog.known(uri).or_else(|| queued.get(*uri).cloned());
                let plays = Plays {
                    total: total.get(*uri).copied(),
                    own: song.map_or(0, |song| engine.gx.plays(&song)),
                };
                ((*uri).to_owned(), plays)
            };
            let plays: HashMap<_, _> = uris.iter().map(plays).collect();
            reply.add_json("plays", &plays)?;
        }
        ["rspc_library_items", path] => {
            reply.add_json("library_items", &catalog.library_items(path).await?)?;
        }
        ["rspc_library", edit, uris @ ..] => {
            let uris: Vec<_> = uris.iter().map(|uri| (*uri).to_owned()).collect();
            let (added, removed) = catalog.edit_saved(&uris, edit.parse()?).await?;
            if (added, removed) != (0, 0) {
                engine.changed([Subsystem::Database]);
            }
            reply.add("library_added", added);
            reply.add("library_removed", removed);
        }

        ["rspc_gx"] => {
            engine.gx.request_map();
            reply.add("gx", serde_json::to_string(&engine.gx.session())?);
        }
        ["rspc_gx_stars"] => reply.add("gx_stars", serde_json::to_string(&engine.gx.map())?),
        ["rspc_gx_set", name, value] => engine.gx.set(name, value)?,
        ["rspc_gx_add", count @ ..] => {
            let count = count.first().map(|count| count.parse()).transpose()?;
            gx::Session::new(engine).add(count).await?;
        }
        ["rspc_gx_endless", on] => gx::Session::new(engine).set_endless(*on == "1").await,
        ["rspc_gx_play", version, stars @ ..] => {
            let stars: Result<Vec<_>, _> = stars.iter().map(|star| star.parse()).collect();
            let session = gx::Session::new(engine);
            session.play_star(version.parse()?, &stars?).await?;
        }
        _ => bail!("rspc does not understand this command"),
    }
    Ok(reply.into_text().into_bytes())
}

async fn open(engine: &Engine, path: &str) -> Result<Contents> {
    let catalog = &engine.catalog;
    let Some(folder) = Folder::parse(path)? else {
        let songs = catalog.resolve(path).await?;
        return Ok(Contents {
            songs,
            ..Contents::default()
        });
    };
    match Box::pin(catalog.open(&folder)).await {
        // The interface loads this folder on launch. Without a login it is empty,
        // which is no error for people who use local music.
        Err(error) if folder == Folder::Liked && is_signed_out(&error) => Ok(Contents::default()),
        contents => contents,
    }
}

async fn status(engine: &Engine, reply: &mut Fields) {
    let player = engine.player.lock().await;
    let seconds = |ms: u64| format!("{:.3}", ms as f64 / 1000.0);
    let state = match player.phase {
        Phase::Stopped => "stop",
        phase if phase.is_playing() => "play",
        _ => "pause",
    };
    reply.add("volume", engine.volume());
    reply.add("repeat", u8::from(player.repeat));
    reply.add("random", u8::from(player.random));
    reply.add("single", player.single);
    reply.add("consume", player.queue.consume);
    reply.add("playlist", player.queue.version);
    reply.add("playlistlength", player.queue.entries.len());
    reply.add("state", state);
    reply.add("elapsed", seconds(player.position()));
    reply.add("duration", seconds(player.duration()));
    if let Some(index) = player.queue.cursor() {
        reply.add("song", index);
        reply.add("songid", player.queue.entries[index].id);
    }
    let error = Some(player.error.clone()).filter(|error| !error.is_empty());
    if let Some(error) = error.or_else(|| engine.catalog.notice()) {
        reply.add("error", error);
    }
}

fn add_songs(reply: &mut Fields, songs: &[TrackInfo]) {
    songs.iter().for_each(|song| add_song(reply, song));
}

fn add_place(reply: &mut Fields, index: usize, entry: &Entry) {
    reply.add("Pos", index);
    reply.add("Id", entry.id);
}

pub fn add_song(reply: &mut Fields, song: &TrackInfo) {
    reply.add("file", song.uri.as_deref().unwrap_or_default());
    let date = song.release_date.as_deref().unwrap_or_default();
    // The interface shows something else in place of a missing tag.
    for (name, value) in [
        ("Title", &*song.name),
        ("Album", &song.album),
        ("Date", date),
    ] {
        if !value.is_empty() {
            reply.add(name, value);
        }
    }
    for (name, number) in [("Track", song.track_number), ("Disc", song.disc_number)] {
        if number > 0 {
            reply.add(name, number);
        }
    }
    reply.add(
        "duration",
        format!("{:.3}", song.duration_ms as f64 / 1000.0),
    );
    if let Some(added) = song.added_at {
        reply.add("Added", added.to_rfc3339());
    }
    let lists = [
        ("Artist", song.artists.as_slice()),
        ("Genre", &song.genres),
        ("AlbumArtist", song.album_artists()),
    ];
    for (name, values) in lists {
        values.iter().for_each(|value| reply.add(name, value));
    }
    song.tags
        .iter()
        .for_each(|(name, value)| reply.add(name, value));
}

/// Split a command into its arguments, which can be quoted.
pub(super) fn words(line: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut chars = line.trim().chars().peekable();
    while chars.peek().is_some() {
        let quoted = chars.next_if_eq(&'"').is_some();
        let mut word = String::new();
        loop {
            match chars.next() {
                Some('\\') => word.push(chars.next().context("truncated escape")?),
                Some('"') if quoted => break,
                Some(ch) if !quoted && ch.is_whitespace() => break,
                Some(ch) => word.push(ch),
                None if quoted => bail!("unterminated quoted argument"),
                None => break,
            }
        }
        words.push(word);
        while chars.next_if(|ch| ch.is_whitespace()).is_some() {}
    }
    Ok(words)
}

/// `2` is one song, `2:5` are three, and `2:` are all songs from there.
fn range(text: &str) -> Result<Range<usize>> {
    let (start, end) = match text.split_once(':') {
        Some((start, "")) => (start.parse()?, usize::MAX),
        Some((start, end)) => (start.parse()?, end.parse()?),
        None => (text.parse()?, text.parse::<usize>()?.saturating_add(1)),
    };
    ensure!(start <= end, "invalid range");
    Ok(start..end)
}

#[cfg(test)]
mod tests;
