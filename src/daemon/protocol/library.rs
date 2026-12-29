//! Browsing, searching and artwork.
use super::{
    Command, TagTypes, arg, range,
    reply::{fields, push_song},
    server::supported_tag,
};
use crate::{
    daemon::{
        Subsystem,
        catalog::{Contents, Folder},
        command_error::CommandError,
        engine::Engine,
        filter,
        local::MAX_ARTWORK_CHUNK,
        queue::Entry,
    },
    fields::on_one_line,
    model::TrackInfo,
    spotify::connection::is_signed_out,
};
use anyhow::{Context, Result, ensure};
use std::cmp::Ordering;

pub async fn list_songs(engine: &Engine, tracks: Vec<TrackInfo>, tags: TagTypes) -> String {
    let tracks = engine.catalog.remember(tracks).await;
    let mut reply = String::with_capacity(tracks.len().min(4096) * 256);
    for track in tracks {
        push_song(&mut reply, &Entry { id: 0, track }, None, tags);
    }
    reply
}

pub async fn tags(engine: &Engine, args: &[String]) -> Result<String> {
    let tag = arg(args, 1)?;
    let filter = args.get(2).map_or("", String::as_str);
    let tags = engine.catalog.tags(tag, filter).await?;
    Ok(fields(&format!("{}: ", on_one_line(tag)), tags))
}

pub async fn update(engine: &Engine, args: &[String]) -> Result<String> {
    ensure!(
        args.len() <= 2,
        CommandError::argument("too many arguments for update")
    );
    engine.catalog.invalidate().await;
    if engine.catalog.local.settings().address.is_empty() {
        engine.changed([Subsystem::Database, Subsystem::Update]);
        return Ok("updating_db: 1\n".into());
    }
    let command = match args.get(1).map(String::as_str) {
        Some("" | "Local Files") | None => args[0].clone(),
        Some(path) => {
            let local_path = path.strip_prefix("Local Files/").unwrap_or(path);
            if local_path.is_empty() {
                args[0].clone()
            } else {
                format!("{} {}", args[0], crate::daemon::local::quote(local_path)?)
            }
        }
    };
    let (job, tracked) = engine.catalog.local.start_update(&command).await?;
    if tracked {
        engine.changed([Subsystem::Database]);
    } else {
        engine.changed([Subsystem::Database, Subsystem::Update]);
    }
    Ok(format!("updating_db: {job}\n"))
}

struct FindModifiers<'a> {
    sort: Option<(&'a str, bool)>,
    window: Option<&'a str>,
    position: Option<&'a String>,
}

fn parse_find_modifiers<'a>(
    tokens: &'a [String],
    allow_position: bool,
) -> Result<FindModifiers<'a>> {
    let mut mods = FindModifiers {
        sort: None,
        window: None,
        position: None,
    };
    let mut i = 0;
    while i < tokens.len() {
        let key = tokens[i].as_str();
        let val = tokens
            .get(i + 1)
            .ok_or(CommandError::argument("missing search modifier value"))?;
        match key {
            "sort" => {
                ensure!(
                    mods.sort.is_none(),
                    CommandError::argument("duplicate sort modifier")
                );
                let (tag, desc) = match val.strip_prefix('-') {
                    Some(rest) => (rest, true),
                    None => (val.as_str(), false),
                };
                ensure!(
                    supported_tag(tag)
                        || tag.eq_ignore_ascii_case("last-modified")
                        || tag.eq_ignore_ascii_case("added")
                        || tag.eq_ignore_ascii_case("file"),
                    CommandError::argument("unsupported sort tag")
                );
                mods.sort = Some((tag, desc));
            }
            "window" => {
                ensure!(
                    mods.window.is_none(),
                    CommandError::argument("duplicate window modifier")
                );
                mods.window = Some(val.as_str());
            }
            "position" if allow_position => {
                ensure!(
                    mods.position.is_none(),
                    CommandError::argument("duplicate position modifier")
                );
                mods.position = Some(val);
            }
            _ => return Err(CommandError::argument("unsupported search modifier").into()),
        }
        i += 2;
    }
    Ok(mods)
}

fn is_modifier(token: &str, allow_position: bool) -> bool {
    matches!(token, "sort" | "window") || (allow_position && token == "position")
}

fn sort_key(track: &TrackInfo, tag: &str) -> String {
    if tag.eq_ignore_ascii_case("file") {
        return track.uri.clone().unwrap_or_default().to_lowercase();
    }
    if tag.eq_ignore_ascii_case("title") {
        return track.name.to_lowercase();
    }
    if tag.eq_ignore_ascii_case("artist") {
        return track
            .artists
            .first()
            .cloned()
            .unwrap_or_default()
            .to_lowercase();
    }
    if tag.eq_ignore_ascii_case("albumartist") {
        return track
            .album_artists
            .first()
            .or_else(|| track.artists.first())
            .cloned()
            .unwrap_or_default()
            .to_lowercase();
    }
    if tag.eq_ignore_ascii_case("album") {
        return track.album.to_lowercase();
    }
    if tag.eq_ignore_ascii_case("date") {
        return track.release_date.clone().unwrap_or_default();
    }
    if tag.eq_ignore_ascii_case("genre") {
        return track
            .genres
            .first()
            .cloned()
            .unwrap_or_default()
            .to_lowercase();
    }
    if tag.eq_ignore_ascii_case("added") {
        return track.added_at.map(|dt| dt.to_rfc3339()).unwrap_or_default();
    }
    track.tag(tag).next().unwrap_or_default().to_lowercase()
}

fn sort_tracks(tracks: &mut [TrackInfo], tag: &str, descending: bool) {
    tracks.sort_by(|a, b| {
        let ord = if tag.eq_ignore_ascii_case("track") {
            a.track_number.cmp(&b.track_number)
        } else if tag.eq_ignore_ascii_case("disc") {
            a.disc_number.cmp(&b.disc_number)
        } else {
            sort_key(a, tag).cmp(&sort_key(b, tag))
        };
        let ord = if ord == Ordering::Equal {
            a.uri.cmp(&b.uri)
        } else {
            ord
        };
        if descending { ord.reverse() } else { ord }
    });
}

pub async fn find(
    engine: &Engine,
    command: Command,
    args: &[String],
    ignore_diacritics: bool,
    tags: TagTypes,
) -> Result<String> {
    let search = matches!(command, Command::Search | Command::SearchAdd);
    let add = matches!(command, Command::FindAdd | Command::SearchAdd);
    let query = arg(args, 1)?;
    let rest = &args[1..];
    let expression = query.trim_start().starts_with('(');
    let (filter_args, mod_args) = if expression {
        (&rest[..1], &rest[1..])
    } else if rest.len() == 1 {
        (rest, &rest[1..])
    } else {
        let mut split = rest.len();
        let mut i = 0;
        while i + 1 < rest.len() {
            if is_modifier(&rest[i], add) {
                split = i;
                break;
            }
            i += 2;
        }
        if split == rest.len() && rest.len() % 2 == 1 {
            return Err(CommandError::argument("incomplete filter or search modifier").into());
        }
        ensure!(split > 0, CommandError::argument("missing search filter"));
        (&rest[..split], &rest[split..])
    };
    let mods = parse_find_modifiers(mod_args, add)?;
    let window = mods
        .window
        .map(|text| range(text, usize::MAX))
        .transpose()?;
    let mut filters = if expression || filter_args.len() == 1 {
        filter::parse(query)?
    } else {
        filter::parse_pairs(filter_args, search)?
    };
    for filter in &mut filters {
        filter.ignore_diacritics = ignore_diacritics;
    }
    let mut tracks = engine.catalog.find_filtered(&filters, search).await?;
    if let Some((tag, desc)) = mods.sort {
        sort_tracks(&mut tracks, tag, desc);
    }
    if let Some((start, end)) = window {
        let len = tracks.len();
        tracks.truncate(end.min(len));
        tracks.drain(..start.min(len));
    }
    if add {
        engine
            .edit_queue(|queue| {
                let position = queue.position_or_end(mods.position)?;
                queue.add(tracks, position)
            })
            .await?;
        Ok(String::new())
    } else {
        Ok(list_songs(engine, tracks, tags).await)
    }
}

pub async fn browse(
    engine: &Engine,
    command: Command,
    args: &[String],
    tags: TagTypes,
) -> Result<String> {
    let catalog = &engine.catalog;
    let path = args.get(1).map_or("", String::as_str);
    if command == Command::ListAllInfo {
        return Ok(list_songs(engine, catalog.resolve_recursively(path).await?, tags).await);
    }
    if command == Command::ListAll {
        let tracks = match Folder::parse(path)? {
            Some(Folder::Top) => catalog.library_tracks().await?,
            Some(Folder::LocalPlaylists) => {
                return Ok(fields("playlist: ", catalog.local.playlists().await?));
            }
            Some(Folder::LocalFiles(local)) => {
                let contents = catalog.local.browse(local, true).await?;
                let uris = contents.songs.iter().filter_map(|track| track.uri.as_ref());
                return Ok(fields("directory: ", contents.directories) + &fields("file: ", uris));
            }
            _ => catalog.resolve_recursively(path).await?,
        };
        let uris = tracks.iter().filter_map(|track| track.uri.as_ref());
        return Ok(fields("file: ", uris));
    }
    let contents = match Folder::parse(path)? {
        Some(Folder::LocalPlaylists) => {
            return Ok(fields("playlist: ", catalog.local.playlists().await?));
        }
        Some(Folder::LocalFiles(path)) => catalog.local.browse(path, false).await?,
        Some(folder) => {
            let is_first = folder == Folder::Liked && command == Command::LsInfo;
            match Box::pin(catalog.open(&folder)).await {
                // The interface loads this folder on launch. Without a login it is
                // empty, which is no error for people who use local music.
                Err(error) if is_first && is_signed_out(&error) => Contents::default(),
                contents => contents?,
            }
        }
        None => Contents {
            directories: Vec::new(),
            songs: catalog.resolve(path).await?,
        },
    };
    if command == Command::ListFiles {
        let uris = contents.songs.iter().filter_map(|track| track.uri.as_ref());
        return Ok(fields("directory: ", contents.directories) + &fields("file: ", uris));
    }
    let songs = list_songs(engine, contents.songs, tags).await;
    Ok(fields("directory: ", contents.directories) + &songs)
}

pub async fn artwork(engine: &Engine, args: &[String], limit: usize) -> Result<Vec<u8>> {
    let uri = arg(args, 1)?;
    let offset: usize = arg(args, 2)?.parse()?;
    if let Some(file) = uri.strip_prefix("mpd:") {
        if let Ok(reply) = engine
            .catalog
            .local
            .artwork(&args[0], file, offset, limit)
            .await
        {
            return limit_binary_response(reply, limit);
        }
        // Fallback: read embedded artwork directly from the local audio file.
        let local_path = if file.starts_with('/') {
            Some(std::path::PathBuf::from(file))
        } else {
            engine
                .catalog
                .local
                .music_directory()
                .await
                .map(|dir| dir.join(file))
        };
        if let Some(path) = local_path
            && let Ok(Some((mime, data))) =
                tokio::task::spawn_blocking(move || crate::audio::read_local_artwork(&path)).await
        {
            ensure!(offset <= data.len(), "artwork offset out of range");
            let end = (offset + limit.min(MAX_ARTWORK_CHUNK)).min(data.len());
            let mut reply = format!(
                "size: {}\ntype: {}\nbinary: {}\n",
                data.len(),
                on_one_line(&mime),
                end - offset
            )
            .into_bytes();
            reply.extend_from_slice(&data[offset..end]);
            reply.push(b'\n');
            return Ok(reply);
        }
        return Err(CommandError::not_found("this song has no cover").into());
    }
    let tracks = engine.catalog.resolve(uri).await?;
    let track = tracks.first().context("track not found")?;
    let uri = track
        .image_url
        .as_deref()
        .ok_or(CommandError::not_found("this song has no cover"))?;
    let data = engine.catalog.artwork(uri).await?;
    ensure!(offset <= data.len(), "artwork offset out of range");
    let end = (offset + limit.min(MAX_ARTWORK_CHUNK)).min(data.len());
    let mut reply = format!(
        "size: {}\ntype: image/jpeg\nbinary: {}\n",
        data.len(),
        end - offset
    )
    .into_bytes();
    reply.extend_from_slice(&data[offset..end]);
    reply.push(b'\n');
    Ok(reply)
}

/// MPD's own binary limit cannot be set as low as a client may ask.
fn limit_binary_response(reply: Vec<u8>, limit: usize) -> Result<Vec<u8>> {
    let mut start = 0;
    while let Some(end) = reply[start..].iter().position(|&byte| byte == b'\n') {
        let end = start + end;
        if let Some(length) = reply[start..end].strip_prefix(b"binary: ") {
            let length = std::str::from_utf8(length)?.parse::<usize>()?;
            let data = &reply[end + 1..];
            ensure!(
                length.checked_add(1) == Some(data.len()) && data.last() == Some(&b'\n'),
                "invalid binary response"
            );
            if length <= limit {
                return Ok(reply);
            }
            let mut limited = reply[..start].to_vec();
            limited.extend_from_slice(format!("binary: {limit}\n").as_bytes());
            limited.extend_from_slice(&data[..limit]);
            limited.push(b'\n');
            return Ok(limited);
        }
        start = end + 1;
    }
    Ok(reply)
}
