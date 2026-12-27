//! MPD protocol server for the shared queue.
use super::{
    engine::Engine,
    filter,
    queue::{Entry, InvalidArgument, MissingQueueId, Queue},
};
use crate::playback::Backend;
use anyhow::{Context, Result, bail, ensure};
use std::{fmt::Write as _, sync::Arc};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

#[derive(Debug)]
struct UnknownCommand(String);
impl std::fmt::Display for UnknownCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unsupported command '{}' for the Spotify backend",
            self.0
        )
    }
}
impl std::error::Error for UnknownCommand {}

#[derive(Debug)]
struct MissingArtwork;
impl std::fmt::Display for MissingArtwork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("track has no album artwork")
    }
}
impl std::error::Error for MissingArtwork {}

fn failure(command: &str, index: usize, error: &anyhow::Error) -> String {
    let code = if error.is::<UnknownCommand>() {
        5
    } else if error.is::<MissingQueueId>() || error.is::<MissingArtwork>() {
        50
    } else if error.is::<InvalidArgument>()
        || error.is::<std::num::ParseIntError>()
        || error.is::<std::num::ParseFloatError>()
    {
        2
    } else {
        52
    };
    format!(
        "ACK [{code}@{index}] {{{command}}} {}\n",
        clean(&format!("{error:#}"))
    )
}

fn unparsable(index: usize, error: &anyhow::Error) -> String {
    format!("ACK [2@{index}] {{}} {}\n", clean(&error.to_string()))
}

const COMMANDS: &[&str] = &[
    "rspc_identity",
    "rspc_artist_albums",
    "rspc_selection_info",
    "rspc_library_add",
    "rspc_library_remove",
    "rspc_library_toggle",
    "rspc_library_items",
    "rspc_library_update",
    "rspc_gx",
    "rspc_gx_stars",
    "rspc_gx_set",
    "rspc_gx_add",
    "rspc_gx_endless",
    "rspc_gx_play",
    "rspc_gx_reload",
    "rspc_diagnostics",
    "rspc_pair",
    "rspc_login",
    "rspc_check_spotify",
    "ping",
    "password",
    "close",
    "commands",
    "notcommands",
    "binarylimit",
    "tagtypes",
    "stringnormalization",
    "status",
    "stats",
    "currentsong",
    "playlistinfo",
    "playlistid",
    "plchanges",
    "plchangesposid",
    "add",
    "addid",
    "clear",
    "delete",
    "deleteid",
    "move",
    "moveid",
    "swap",
    "swapid",
    "shuffle",
    "play",
    "playid",
    "pause",
    "stop",
    "next",
    "previous",
    "seek",
    "seekid",
    "seekcur",
    "setvol",
    "volume",
    "getvol",
    "repeat",
    "random",
    "single",
    "consume",
    "crossfade",
    "idle",
    "noidle",
    "list",
    "find",
    "search",
    "findadd",
    "searchadd",
    "lsinfo",
    "listall",
    "listallinfo",
    "listfiles",
    "listplaylists",
    "listplaylist",
    "listplaylistinfo",
    "load",
    "playlistadd",
    "playlistdelete",
    "playlistmove",
    "playlistclear",
    "save",
    "rename",
    "rm",
    "albumart",
    "readpicture",
    "outputs",
    "decoders",
    "getpartitions",
    "listpartitions",
    "partition",
    "clearerror",
    "update",
    "rescan",
    "config",
    "urlhandlers",
    "channels",
];

const MAX_COMMAND_BYTES: usize = 65_536;
const MAX_COMMAND_LIST_BYTES: usize = 4 * 1024 * 1024;
const MAX_COMMAND_LIST_LENGTH: usize = 10_000;
const MIN_BINARY_LIMIT: usize = 64;
const MAX_BINARY_LIMIT: usize = 8_400_896;

struct ClientState {
    binary_limit: usize,
    ignore_diacritics: bool,
}

impl ClientState {
    fn new() -> Self {
        Self {
            binary_limit: super::local::DEFAULT_BINARY_LIMIT,
            ignore_diacritics: false,
        }
    }

    async fn execute(&mut self, engine: &Engine, args: &[String]) -> Result<Vec<u8>> {
        if arg(args, 0)? == "binarylimit" {
            if args.len() != 2 {
                return Err(InvalidArgument("expected one binary limit").into());
            }
            let limit = args[1].parse::<usize>()?;
            if !(MIN_BINARY_LIMIT..=MAX_BINARY_LIMIT).contains(&limit) {
                return Err(InvalidArgument("binary limit out of range").into());
            }
            self.binary_limit = limit;
            return Ok(Vec::new());
        }
        if args[0] == "stringnormalization" {
            return self.string_normalization(&args[1..]);
        }
        execute_command(engine, args, self).await
    }

    /// Which differences between letters a search ignores.
    fn string_normalization(&mut self, args: &[String]) -> Result<Vec<u8>> {
        const NAME: &str = "strip_diacritics";
        let Some((action, names)) = args.split_first() else {
            let enabled = self.ignore_diacritics.then_some(NAME);
            return Ok(fields("stringnormalization: ", enabled).into_bytes());
        };
        let enable = match action.as_str() {
            "available" => return Ok(fields("stringnormalization: ", [NAME]).into_bytes()),
            "all" | "enable" => true,
            "clear" | "disable" => false,
            _ => return Err(InvalidArgument("unknown sub command").into()),
        };
        if matches!(action.as_str(), "enable" | "disable")
            && (names.is_empty() || names.iter().any(|name| name != NAME))
        {
            return Err(InvalidArgument("unknown string normalization").into());
        }
        self.ignore_diacritics = enable;
        Ok(Vec::new())
    }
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

struct CommandList {
    separators: bool,
    bytes: usize,
    /// A line that cannot be parsed fails only when its turn comes.
    commands: Vec<Result<Vec<String>>>,
}

impl CommandList {
    fn push(&mut self, args: Result<Vec<String>>, bytes: usize) -> Result<()> {
        ensure!(
            self.commands.len() < MAX_COMMAND_LIST_LENGTH
                && self.bytes + bytes <= MAX_COMMAND_LIST_BYTES,
            "command list too large"
        );
        self.bytes += bytes;
        self.commands.push(args);
        Ok(())
    }
}

/// Read one line. Returns false at the end of the stream, where an unfinished
/// line must not run: `delete 1` may have been the start of `delete 12`.
async fn read_command(read: &mut (impl AsyncBufRead + Unpin), line: &mut Vec<u8>) -> Result<bool> {
    // Keep partial bytes in `line` when an idle event cancels the read. Limit
    // the read itself so a missing newline cannot grow the buffer indefinitely.
    let remaining = MAX_COMMAND_BYTES.saturating_sub(line.len()) + 1;
    read.take(remaining as u64).read_until(b'\n', line).await?;
    ensure!(line.len() <= MAX_COMMAND_BYTES, "command too long");
    Ok(line.ends_with(b"\n"))
}

pub fn words(line: &str) -> Result<Vec<String>> {
    let mut result = Vec::new();
    let mut chars = line.trim().chars().peekable();
    while chars.peek().is_some() {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut token = String::new();
        let quote = if matches!(chars.peek(), Some('"') | Some('\'')) {
            chars.next()
        } else {
            None
        };
        let mut closed = quote.is_none();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                token.push(chars.next().context("truncated escape")?);
            } else if Some(ch) == quote {
                closed = true;
                break;
            } else if quote.is_none() && ch.is_whitespace() {
                break;
            } else {
                token.push(ch);
            }
        }
        ensure!(closed, "unterminated quoted argument");
        result.push(token);
    }
    Ok(result)
}
pub fn clean(value: &str) -> String {
    value.replace(['\n', '\r', '\0'], " ")
}
fn append_field(reply: &mut String, prefix: &str, value: &str) {
    reply.push_str(prefix);
    let mut start = 0;
    for (i, byte) in value.bytes().enumerate() {
        if matches!(byte, b'\n' | b'\r' | 0) {
            // These single-byte characters are always UTF-8 boundaries.
            reply.push_str(&value[start..i]);
            reply.push(' ');
            start = i + 1;
        }
    }
    reply.push_str(&value[start..]);
    reply.push('\n');
}

fn fields(prefix: &str, values: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let mut reply = String::new();
    for value in values {
        append_field(&mut reply, prefix, value.as_ref());
    }
    reply
}

pub fn song(entry: &Entry, position: Option<usize>) -> String {
    let mut reply = String::with_capacity(256);
    append_song(&mut reply, entry, position);
    reply
}

/// Encode directly into the shared response buffer, including for large queues.
fn append_song(s: &mut String, entry: &Entry, position: Option<usize>) {
    let t = &entry.track;
    append_field(s, "file: ", t.uri.as_deref().unwrap_or_default());
    let date = t.release_date.as_deref().unwrap_or_default();
    // An empty tag would count as known and hide what a theme shows instead.
    for (field, value) in [
        ("Title: ", &*t.name),
        ("Album: ", &t.album),
        ("Date: ", date),
    ] {
        if !value.is_empty() {
            append_field(s, field, value);
        }
    }
    if t.track_number > 0 {
        writeln!(s, "Track: {}", t.track_number).unwrap();
    }
    writeln!(
        s,
        "Time: {}\nduration: {:.3}",
        t.duration_ms / 1000,
        t.duration_ms as f64 / 1000.0
    )
    .unwrap();
    if t.disc_number > 0 {
        writeln!(s, "Disc: {}", t.disc_number).unwrap();
    }
    for artist in &t.artists {
        append_field(s, "Artist: ", artist);
    }
    if let Some(added_at) = t.added_at {
        writeln!(s, "Added: {}", added_at.to_rfc3339()).unwrap();
    }
    for genre in &t.genres {
        append_field(s, "Genre: ", genre);
    }
    for artist in t.album_artists() {
        append_field(s, "AlbumArtist: ", artist);
    }
    for (tag, value) in &t.tags {
        if !tag.is_empty() && !tag.contains(['\n', '\r', '\0', ':']) {
            append_field(s, &format!("{tag}: "), value);
        }
    }
    if let Some(position) = position {
        writeln!(s, "Pos: {position}\nId: {}", entry.id).unwrap();
    }
}
fn arg(args: &[String], n: usize) -> Result<&str> {
    args.get(n)
        .map(String::as_str)
        .context(InvalidArgument("missing command argument"))
}
fn range(text: &str, len: usize) -> Result<(usize, usize)> {
    if let Some((start, end)) = text.split_once(':') {
        Ok((
            start.parse()?,
            if end.is_empty() { len } else { end.parse()? },
        ))
    } else {
        let start: usize = text.parse()?;
        let end = start
            .checked_add(1)
            .context(InvalidArgument("queue position is too large"))?;
        Ok((start, end))
    }
}

fn queue_index(queue: &Queue, text: &str, by_id: bool) -> Result<usize> {
    if by_id {
        queue.index(text.parse()?)
    } else {
        Ok(text.parse()?)
    }
}

fn queue_range(queue: &Queue, text: &str, by_id: bool) -> Result<(usize, usize)> {
    if by_id {
        let index = queue.index(text.parse()?)?;
        Ok((index, index + 1))
    } else {
        range(text, queue.entries.len())
    }
}
async fn list_songs(engine: &Engine, tracks: Vec<crate::model::TrackInfo>) -> Vec<u8> {
    let tracks = engine.catalog.remember(tracks).await;
    let mut reply = String::with_capacity(tracks.len().min(4096) * 256);
    for track in tracks {
        append_song(&mut reply, &Entry { id: 0, track }, None);
    }
    reply.into_bytes()
}

#[cfg(test)]
pub async fn execute(engine: &Engine, args: &[String]) -> Result<Vec<u8>> {
    ClientState::new().execute(engine, args).await
}

async fn execute_command(
    engine: &Engine,
    args: &[String],
    client: &ClientState,
) -> Result<Vec<u8>> {
    let command = arg(args, 0)?;
    let text = match command {
        "ping" | "password" | "noidle" => String::new(),
        "rspc_library_add" | "rspc_library_remove" => {
            let (count, label) = if command == "rspc_library_add" {
                (engine.catalog.add_liked(&args[1..]).await?, "added")
            } else {
                (engine.catalog.remove_liked(&args[1..]).await?, "removed")
            };
            if count > 0 {
                engine.changed(vec!["database"]);
            }
            format!("library_{label}: {count}\n")
        }
        "rspc_library_toggle" => {
            let (added, removed) = engine.catalog.toggle_liked(&args[1..]).await?;
            if added + removed > 0 {
                engine.changed(vec!["database"]);
            }
            format!("library_added: {added}\nlibrary_removed: {removed}\n")
        }
        "rspc_library_items" => {
            let items = engine
                .catalog
                .library_items(arg(args, 1)?, arg(args, 2)?)
                .await?;
            format!("library_items: {}\n", serde_json::to_string(&items)?)
        }
        "rspc_library_update" => {
            let remove = match arg(args, 2)? {
                "save" => false,
                "remove" => true,
                _ => bail!("Expected save or remove"),
            };
            let count = engine
                .catalog
                .update_saved_item(arg(args, 1)?, remove)
                .await?;
            if count > 0 {
                engine.changed(vec!["database"]);
            }
            format!("library_updated: {count}\n")
        }
        "rspc_selection_info" => {
            let info = engine
                .catalog
                .selection_info(arg(args, 1)?, arg(args, 2)?)
                .await?;
            format!("selection_info: {}\n", serde_json::to_string(&info)?)
        }
        "rspc_artist_albums" => {
            let page = engine
                .catalog
                .artist_album_page(arg(args, 1)?, arg(args, 2)?.parse()?)
                .await?;
            format!("album_page: {}\n", serde_json::to_string(&page)?)
        }
        "rspc_gx" => {
            engine.gx_wanted();
            format!("gx: {}\n", engine.gx.session_json())
        }
        "rspc_gx_stars" => format!("gx_stars: {}\n", engine.gx.stars()),
        "rspc_gx_set" => {
            engine.gx_set(arg(args, 1)?, arg(args, 2)?)?;
            String::new()
        }
        "rspc_gx_add" => {
            let count = args.get(1).map(|count| count.parse()).transpose()?;
            engine.gx_add(count).await?;
            String::new()
        }
        "rspc_gx_endless" => {
            engine.gx_endless(arg(args, 1)? == "1").await;
            String::new()
        }
        "rspc_gx_play" => {
            engine
                .gx_play(arg(args, 1)?, args.get(2).map_or("", String::as_str))
                .await?;
            String::new()
        }
        "rspc_gx_reload" => {
            engine.gx_reload();
            String::new()
        }
        "rspc_diagnostics" => engine.diagnostics().await,
        "rspc_pair" => {
            let reply = engine.prepare_audio().await?;
            let device = engine
                .catalog
                .settings
                .lock()
                .unwrap()
                .player
                .device_name
                .clone();
            format!("{reply}device: {}\n", clean(&device))
        }
        "rspc_login" => engine.login_spotify().await?,
        "rspc_check_spotify" => {
            ensure!(
                !engine.catalog.demo,
                "Spotify login is unavailable in demo mode"
            );
            crate::spotify::connection::check_pairing().await?;
            format!(
                "catalog_auth: {}\n",
                crate::spotify::connection::description()
            )
        }
        "rspc_identity" => format!(
            "name: rspc\nengine: rspc\nfrontend: rspc-ui\ndemo: {}\n",
            u8::from(engine.catalog.demo)
        ),
        "commands" => fields("command: ", COMMANDS),
        "notcommands" | "channels" | "urlhandlers" => String::new(),
        "tagtypes" => {
            if args.len() == 1 {
                fields(
                    "tagtype: ",
                    [
                        "Artist",
                        "AlbumArtist",
                        "Album",
                        "Title",
                        "Track",
                        "Disc",
                        "Date",
                        "OriginalDate",
                        "Genre",
                        "Composer",
                    ],
                )
            } else {
                String::new()
            }
        }
        "config" => "music_directory: /rspc\n".into(),
        "status" => {
            let format = engine.local_format();
            let p = engine.player.lock().await;
            let state = p.playback();
            let mode = if state.stopped {
                "stop"
            } else if state.playing {
                "play"
            } else {
                "pause"
            };
            let single = if p.single == 2 {
                "oneshot".into()
            } else {
                p.single.to_string()
            };
            let mut s = format!(
                "partition: default\nvolume: {}\nrepeat: {}\nrandom: {}\nsingle: {}\nconsume: {}\nplaylist: {}\nplaylistlength: {}\nstate: {mode}\nelapsed: {:.3}\nduration: {:.3}\n",
                state.volume,
                u8::from(p.repeat),
                u8::from(p.random),
                single,
                if p.queue.consume_oneshot {
                    "oneshot".to_owned()
                } else {
                    u8::from(p.queue.consume).to_string()
                },
                p.queue.version,
                p.queue.entries.len(),
                state.position_ms as f64 / 1000.0,
                state.entry.as_ref().map_or(0, |e| e.track.duration_ms) as f64 / 1000.0
            );
            if let Some(seconds) = engine.crossfade().filter(|seconds| *seconds > 0) {
                s.push_str(&format!("xfade: {seconds}\n"));
            }
            if let Some(i) = p.queue.cursor() {
                s.push_str(&format!("song: {i}\nsongid: {}\n", p.queue.entries[i].id));
                if let Some(index) = p.next_song_position(i)
                    && let Some(next) = p.queue.entries.get(index)
                {
                    s.push_str(&format!("nextsong: {index}\nnextsongid: {}\n", next.id));
                }
            }
            if !state.stopped && matches!(p.backend, Some(Backend::Mpd)) {
                s.push_str(&format);
            }
            let error = Some(state.error)
                .filter(|error| !error.is_empty())
                .or_else(|| engine.catalog.notice());
            if let Some(error) = error {
                s.push_str(&format!("error: {}\n", clean(&error)));
            }
            s
        }
        "stats" => {
            let p = engine.player.lock().await;
            format!(
                "artists: 0\nalbums: 0\nsongs: {}\nuptime: 0\ndb_playtime: {}\ndb_update: 0\nplaytime: 0\n",
                p.queue.entries.len(),
                p.queue
                    .entries
                    .iter()
                    .map(|e| e.track.duration_ms / 1000)
                    .sum::<u64>()
            )
        }
        "getvol" => format!("volume: {}\n", engine.playback().await.volume),
        "currentsong" => {
            let p = engine.player.lock().await;
            p.queue
                .cursor()
                .map(|i| song(&p.queue.entries[i], Some(i)))
                .unwrap_or_default()
        }
        "playlistinfo" | "playlistid" | "plchanges" | "plchangesposid" => {
            let p = engine.player.lock().await;
            let (start, end) = match args.get(1) {
                // Every song is reported as changed, whatever version is given.
                Some(text) if command.starts_with("playlist") => {
                    queue_range(&p.queue, text, command == "playlistid")?
                }
                _ => (0, p.queue.entries.len()),
            };
            let entries = p
                .queue
                .entries
                .iter()
                .enumerate()
                .skip(start)
                .take(end.saturating_sub(start));
            let mut reply = String::with_capacity(entries.len().min(4096) * 256);
            for (i, entry) in entries {
                if command == "plchangesposid" {
                    writeln!(reply, "cpos: {i}\nId: {}", entry.id).unwrap();
                } else {
                    append_song(&mut reply, entry, Some(i));
                }
            }
            reply
        }
        "add" | "addid" => {
            let tracks = engine.catalog.resolve(arg(args, 1)?).await?;
            ensure!(
                command != "addid" || !tracks.is_empty(),
                "no playable tracks"
            );
            let ids = engine
                .edit_queue(|queue| {
                    let position = args
                        .get(2)
                        .map(|v| queue.position(v))
                        .transpose()?
                        .unwrap_or(queue.entries.len());
                    queue.add(tracks, position)
                })
                .await?;
            if command == "addid" {
                format!("Id: {}\n", ids.first().context("no playable tracks")?)
            } else {
                String::new()
            }
        }
        "clear" => {
            engine.clear_queue().await;
            String::new()
        }
        "delete" | "deleteid" => {
            engine
                .edit_queue(|queue| {
                    let (a, b) = queue_range(queue, arg(args, 1)?, command == "deleteid")?;
                    queue.delete(a, b)
                })
                .await?;
            String::new()
        }
        "move" | "moveid" => {
            engine
                .edit_queue(|queue| {
                    let (a, b) = queue_range(queue, arg(args, 1)?, command == "moveid")?;
                    queue.move_range(a, b, arg(args, 2)?)
                })
                .await?;
            String::new()
        }
        "shuffle" => {
            engine
                .edit_queue(|queue| {
                    let (a, b) = args
                        .get(1)
                        .map(|v| range(v, queue.entries.len()))
                        .transpose()?
                        .unwrap_or((0, queue.entries.len()));
                    ensure!(
                        a <= b && b <= queue.entries.len(),
                        InvalidArgument("invalid shuffle range")
                    );
                    use rand::seq::SliceRandom;
                    queue.entries[a..b].shuffle(&mut rand::rng());
                    queue.changed();
                    Ok(())
                })
                .await?;
            String::new()
        }
        "swap" | "swapid" => {
            engine
                .edit_queue(|queue| {
                    let a = queue_index(queue, arg(args, 1)?, command == "swapid")?;
                    let b = queue_index(queue, arg(args, 2)?, command == "swapid")?;
                    ensure!(
                        a < queue.entries.len() && b < queue.entries.len(),
                        InvalidArgument("queue index out of range")
                    );
                    queue.entries.swap(a, b);
                    queue.changed();
                    Ok(())
                })
                .await?;
            String::new()
        }
        "play" | "playid" => {
            if command == "play" && args.len() == 1 {
                engine.pause(Some(false)).await?;
                return Ok(Vec::new());
            }
            if command == "playid" {
                engine.play_id(arg(args, 1)?.parse()?).await?;
            } else {
                engine.play(arg(args, 1)?.parse()?).await?;
            }
            String::new()
        }
        "pause" => {
            let paused = match args.get(1).map(String::as_str) {
                None => None,
                Some("0") => Some(false),
                Some("1") => Some(true),
                Some(_) => bail!(InvalidArgument("expected 0 or 1")),
            };
            engine.pause(paused).await?;
            String::new()
        }
        "stop" => {
            engine.stop().await;
            String::new()
        }
        "next" | "previous" => {
            engine.next(command == "previous").await?;
            String::new()
        }
        "seekcur" => {
            let value = arg(args, 1)?;
            engine
                .seek(
                    value.parse()?,
                    value.starts_with('+') || value.starts_with('-'),
                )
                .await?;
            String::new()
        }
        "seek" | "seekid" => {
            let seconds = arg(args, 2)?.parse()?;
            if command == "seekid" {
                engine.seek_id(arg(args, 1)?.parse()?, seconds).await?;
            } else {
                engine
                    .seek_position(arg(args, 1)?.parse()?, seconds)
                    .await?;
            }
            String::new()
        }
        "setvol" | "volume" => {
            engine
                .volume(arg(args, 1)?.parse()?, command == "volume")
                .await;
            String::new()
        }
        "repeat" | "random" | "single" | "consume" => {
            let mode = match arg(args, 1)? {
                "0" => 0,
                "1" => 1,
                "oneshot" if matches!(command, "single" | "consume") => 2,
                _ => bail!(InvalidArgument("invalid playback mode")),
            };
            {
                let mut p = engine.player.lock().await;
                match command {
                    "repeat" => p.repeat = mode != 0,
                    "random" => p.random = mode != 0,
                    "single" => p.single = mode,
                    "consume" => {
                        p.queue.consume = mode != 0;
                        p.queue.consume_oneshot = mode == 2;
                    }
                    _ => unreachable!(),
                }
            }
            engine.sync_pending().await;
            engine.mark_dirty();
            engine.changed(vec!["options"]);
            String::new()
        }
        "crossfade" => {
            let seconds: u32 = arg(args, 1)?.parse()?;
            engine.set_crossfade(u8::try_from(seconds).unwrap_or(u8::MAX));
            String::new()
        }
        "list" => {
            let tag = arg(args, 1)?;
            let tags = engine
                .catalog
                .tags(tag, args.get(2).map(String::as_str).unwrap_or(""))
                .await?;
            fields(&format!("{}: ", clean(tag)), tags)
        }
        "find" | "search" | "findadd" | "searchadd" => {
            let search = command.starts_with("search");
            let add = command.ends_with("add");
            let query = arg(args, 1)?;
            let mut filter_args = &args[1..];
            let expression = query.trim_start().starts_with('(');
            let mut position = None;
            if add && args.get(2).is_some_and(|key| key == "position") && expression {
                position = Some(arg(args, 3)?);
            } else if add
                && let [filters @ .., key, value] = filter_args
                && key == "position"
                && (filters.len() == 1 || filters.len().is_multiple_of(2))
            {
                filter_args = filters;
                position = Some(value.as_str());
            }
            let mut filters = if expression || filter_args.len() == 1 {
                filter::parse(query)?
            } else {
                filter::parse_pairs(filter_args, search)?
            };
            for filter in &mut filters {
                filter.ignore_diacritics = client.ignore_diacritics;
            }
            let tracks = engine.catalog.find_filtered(&filters, search).await?;
            if add {
                engine
                    .edit_queue(|queue| {
                        let position = position
                            .map(|value| queue.position(value))
                            .transpose()?
                            .unwrap_or(queue.entries.len());
                        queue.add(tracks, position)
                    })
                    .await?;
                String::new()
            } else {
                return Ok(list_songs(engine, tracks).await);
            }
        }
        "listplaylists" => {
            let (spotify, local) = tokio::join!(engine.catalog.playlist_names(), async {
                if engine.catalog.demo {
                    Ok(Vec::new())
                } else {
                    engine.catalog.local.playlists().await
                }
            });
            let local_available = local.is_ok();
            let mut names = local.unwrap_or_default();
            match spotify {
                Ok(p) => names.extend(p.into_keys()),
                Err(e) if !local_available => return Err(e),
                Err(e) => engine.catalog.report_partial(&e),
            }
            names.sort();
            fields("playlist: ", names)
        }
        "playlistadd" | "playlistdelete" | "playlistmove" | "playlistclear" | "save" | "rename"
        | "rm" => {
            let name = arg(args, 1)?;
            match command {
                "playlistadd" => {
                    engine
                        .catalog
                        .playlist_add(
                            name,
                            arg(args, 2)?,
                            args.get(3).map(|s| s.parse()).transpose()?,
                        )
                        .await?
                }
                "playlistdelete" => {
                    let len = engine.catalog.playlist_tracks(name).await?.len();
                    let (start, end) = range(arg(args, 2)?, len)?;
                    engine.catalog.playlist_remove(name, start, end).await?;
                }
                "playlistmove" => {
                    let len = engine.catalog.playlist_tracks(name).await?.len();
                    let (start, end) = range(arg(args, 2)?, len)?;
                    engine
                        .catalog
                        .playlist_move(name, start, end, arg(args, 3)?.parse()?)
                        .await?
                }
                "playlistclear" => engine.catalog.playlist_clear(name).await?,
                "rename" => engine.catalog.playlist_rename(name, arg(args, 2)?).await?,
                "rm" => engine.catalog.playlist_delete(name).await?,
                "save" => {
                    let tracks = engine
                        .player
                        .lock()
                        .await
                        .queue
                        .entries
                        .iter()
                        .map(|e| e.track.clone())
                        .collect();
                    if let Some(mode) = args.get(2) {
                        engine
                            .catalog
                            .playlist_save_with_mode(name, tracks, mode)
                            .await?;
                    } else {
                        engine.catalog.playlist_save(name, tracks).await?;
                    }
                }
                _ => unreachable!(),
            }
            engine.changed(vec!["stored_playlist"]);
            String::new()
        }
        "listplaylist" | "listplaylistinfo" | "load" => {
            let mut tracks = engine.catalog.playlist_tracks(arg(args, 1)?).await?;
            if matches!(command, "listplaylistinfo" | "load")
                && let Some(r) = args.get(2)
            {
                let len = tracks.len();
                let (a, b) = range(r, if command == "load" { usize::MAX } else { len })?;
                ensure!(
                    a <= b && (command == "load" || b <= len),
                    InvalidArgument("invalid playlist range")
                );
                tracks = tracks[a.min(len)..b.min(len)].to_vec();
            }
            if command == "load" {
                engine
                    .edit_queue(|queue| {
                        let position = args
                            .get(3)
                            .map(|value| queue.position(value))
                            .transpose()?
                            .unwrap_or(queue.entries.len());
                        queue.add(tracks, position)
                    })
                    .await?;
                String::new()
            } else if command == "listplaylist" {
                fields(
                    "file: ",
                    tracks.iter().map(|t| t.uri.as_deref().unwrap_or("")),
                )
            } else {
                return Ok(list_songs(engine, tracks).await);
            }
        }
        "lsinfo" | "listfiles" | "listall" | "listallinfo" => {
            let path = args.get(1).map(String::as_str).unwrap_or("");
            if command == "listallinfo" {
                return Ok(list_songs(engine, engine.catalog.selection_tracks(path).await?).await);
            }
            if command == "listall" && (path.is_empty() || path == "/") {
                let tracks = engine.catalog.library_tracks().await?;
                return Ok(fields(
                    "file: ",
                    tracks.iter().filter_map(|track| track.uri.as_ref()),
                )
                .into_bytes());
            }
            if path == "People" || path.starts_with("People/") {
                let (directories, tracks) = engine.catalog.browse_people(path).await?;
                let mut reply = fields("directory: ", directories).into_bytes();
                reply.extend(list_songs(engine, tracks).await);
                return Ok(reply);
            }
            if path.starts_with("rspc://artist-album/") || path.starts_with("rspc://library/") {
                return Ok(list_songs(engine, engine.catalog.resolve(path).await?).await);
            }
            if path.starts_with("rspc://catalog/") {
                let (directories, tracks) = engine.catalog.browse_catalog(path).await?;
                let mut reply = fields("directory: ", directories).into_bytes();
                reply.extend(list_songs(engine, tracks).await);
                return Ok(reply);
            }
            if path.is_empty() || path == "/" {
                fields(
                    "directory: ",
                    [
                        "Liked Songs",
                        "Recently Played",
                        "Playlists",
                        "Albums",
                        "Artists",
                        "People",
                        "Local Files",
                        "Local Playlists",
                    ],
                )
            } else if path == "Local Files" || path.starts_with("Local Files/") {
                let local_path = path.strip_prefix("Local Files/").unwrap_or("");
                let browse = engine
                    .catalog
                    .local
                    .browse(local_path, command == "listall")
                    .await?;
                let mut reply = fields("directory: ", browse.directories).into_bytes();
                reply.extend(list_songs(engine, browse.tracks).await);
                return Ok(reply);
            } else if path == "Local Playlists" {
                fields("playlist: ", engine.catalog.local.playlists().await?)
            } else if path == "Liked Songs" && command == "lsinfo" {
                // The interface loads this folder on launch. Without a login it
                // is empty, which is no error for people who use local music.
                let tracks = match engine.catalog.liked().await {
                    Err(error) if crate::spotify::connection::is_signed_out(&error) => vec![],
                    tracks => tracks?,
                };
                return Ok(list_songs(engine, tracks).await);
            } else if path == "Playlists" {
                fields(
                    "directory: Playlists/",
                    engine.catalog.playlist_names().await?.keys(),
                )
            } else if path == "Albums" || path == "Artists" {
                let (tag, kind) = if path == "Albums" {
                    ("Album", "album")
                } else {
                    ("Artist", "artist")
                };
                fields(
                    "directory: ",
                    super::catalog::Catalog::library_directories(
                        kind,
                        engine.catalog.tags(tag, "").await?,
                    ),
                )
            } else {
                return Ok(list_songs(engine, engine.catalog.resolve(path).await?).await);
            }
        }
        "albumart" | "readpicture" => {
            let uri = arg(args, 1)?;
            let offset: usize = arg(args, 2)?.parse()?;
            if let Some(file) = uri.strip_prefix("mpd:") {
                let reply = engine
                    .catalog
                    .local
                    .artwork(command, file, offset, client.binary_limit)
                    .await?;
                return limit_binary_response(reply, client.binary_limit);
            }
            let tracks = engine.catalog.resolve(uri).await?;
            let track = tracks.first().context("track not found")?;
            let uri = track.image_url.as_deref().ok_or(MissingArtwork)?;
            let data = engine.catalog.artwork(uri).await?;
            ensure!(offset <= data.len(), "artwork offset out of range");
            let end =
                (offset + client.binary_limit.min(super::local::MAX_ARTWORK_CHUNK)).min(data.len());
            let mut reply = format!(
                "size: {}\ntype: image/jpeg\nbinary: {}\n",
                data.len(),
                end - offset
            )
            .into_bytes();
            reply.extend_from_slice(&data[offset..end]);
            reply.push(b'\n');
            return Ok(reply);
        }
        "outputs" => {
            "outputid: 0\noutputname: rspc shared queue\noutputenabled: 1\nplugin: Soloist+MPD\n"
                .into()
        }
        "decoders" => {
            let mut reply = b"plugin: Soloist\nsuffix: ogg\nsuffix: flac\nsuffix: aac\nmime_type: audio/ogg\nmime_type: audio/flac\nmime_type: audio/aac\n".to_vec();
            if !engine.catalog.demo
                && let Ok(local) = engine.catalog.local.request("decoders").await
            {
                reply.extend(local);
            }
            return Ok(reply);
        }
        "listpartitions" | "getpartitions" => "partition: default\n".into(),
        "partition" => {
            ensure!(arg(args, 1)? == "default", "rspc has one Spotify session");
            String::new()
        }
        "clearerror" => {
            engine.clear_error().await;
            String::new()
        }
        "update" | "rescan" => {
            engine.catalog.invalidate().await;
            if !engine.catalog.demo
                && let Err(error) = engine.catalog.local.request(command).await
            {
                log::info!("MPD does not look for new files: {error:#}");
            }
            engine.changed(vec!["database", "update"]);
            "updating_db: 1\n".into()
        }
        "rspc_shutdown" => bail!("shutdown is not allowed in a command list"),
        _ => return Err(UnknownCommand(command.to_owned()).into()),
    };
    Ok(text.into_bytes())
}
pub async fn serve(stream: UnixStream, engine: Arc<Engine>) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    write.write_all(b"OK MPD 0.24.0\n").await?;
    let mut pending: Option<CommandList> = None;
    let mut client = ClientState::new();
    let mut events = engine.events.subscribe();
    let mut seen = events.borrow_and_update().clone();
    // Shared with the idle wait so a cancelled read keeps any partial command.
    let mut line = Vec::new();
    loop {
        if !read_command(&mut read, &mut line).await? {
            return Ok(());
        }
        let command_bytes = line.len();
        let args = words(std::str::from_utf8(&line)?);
        line.clear();
        let args = match args {
            Ok(a) if !a.is_empty() => a,
            Ok(_) => continue,
            Err(e) => {
                match &mut pending {
                    Some(list) => list.push(Err(e), command_bytes)?,
                    None => write.write_all(unparsable(0, &e).as_bytes()).await?,
                }
                continue;
            }
        };
        let cmd = args[0].as_str();
        if cmd == "close" && pending.is_none() {
            return Ok(());
        }
        // An event may have completed idle before its cancellation arrives.
        // MPD ignores noidle in that case; another OK would desynchronize the frontend.
        if cmd == "noidle" && pending.is_none() {
            continue;
        }
        if cmd == "rspc_shutdown" && pending.is_none() {
            write.write_all(b"OK\n").await?;
            engine.shutdown.send_replace(true);
            return Ok(());
        }
        if cmd == "command_list_begin" || cmd == "command_list_ok_begin" {
            ensure!(pending.is_none(), "nested command list");
            pending = Some(CommandList {
                separators: cmd == "command_list_ok_begin",
                bytes: 0,
                commands: Vec::new(),
            });
            continue;
        }
        if cmd == "command_list_end" {
            let CommandList {
                separators,
                commands,
                ..
            } = pending.take().context("no active command list")?;
            let mut failed = false;
            for (i, args) in commands.iter().enumerate() {
                let args = match args {
                    Ok(args) => args,
                    Err(e) => {
                        write.write_all(unparsable(i, e).as_bytes()).await?;
                        failed = true;
                        break;
                    }
                };
                if args[0] == "close" {
                    return Ok(());
                }
                match client.execute(&engine, args).await {
                    Ok(reply) => {
                        write.write_all(&reply).await?;
                        if separators {
                            write.write_all(b"list_OK\n").await?;
                        }
                    }
                    Err(e) => {
                        write.write_all(failure(&args[0], i, &e).as_bytes()).await?;
                        failed = true;
                        break;
                    }
                }
            }
            if !failed {
                write.write_all(b"OK\n").await?;
            }
            continue;
        }
        if let Some(list) = &mut pending {
            list.push(Ok(args), command_bytes)?;
            continue;
        }
        if cmd == "idle" {
            loop {
                let versions = events.borrow_and_update().clone();
                let changed: Vec<_> = versions
                    .iter()
                    .filter(|(key, n)| {
                        seen.get(*key).copied().unwrap_or(0) != **n
                            // Other MPD clients may not accept unknown names.
                            && (args.len() == 1 && !key.starts_with("rspc_")
                                || args.iter().skip(1).any(|s| s == *key))
                    })
                    .map(|(key, n)| (*key, *n))
                    .collect();
                if !changed.is_empty() {
                    for (subsystem, n) in changed {
                        seen.insert(subsystem, n);
                        write
                            .write_all(format!("changed: {subsystem}\n").as_bytes())
                            .await?;
                    }
                    write.write_all(b"OK\n").await?;
                    break;
                }
                tokio::select! {
                    result = events.changed() => {
                        if result.is_err() {
                            return Ok(());
                        }
                    }
                    complete = read_command(&mut read, &mut line) => {
                        if !complete? {
                            return Ok(());
                        }
                        let cancel = std::str::from_utf8(&line)?.trim() == "noidle";
                        line.clear();
                        if cancel {
                            write.write_all(b"OK\n").await?;
                        } else {
                            write.write_all(b"ACK [2@0] {idle} expected noidle\n").await?;
                        }
                        break;
                    }
                }
            }
            continue;
        }
        match client.execute(&engine, &args).await {
            Ok(reply) => {
                write.write_all(&reply).await?;
                write.write_all(b"OK\n").await?;
            }
            Err(e) => write.write_all(failure(cmd, 0, &e).as_bytes()).await?,
        }
    }
}
#[cfg(test)]
mod tests;
