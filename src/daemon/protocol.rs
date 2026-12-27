//! MPD protocol server for the shared queue.
mod extensions;
mod library;
mod playback;
mod playlists;
mod queue;
mod server;

use super::{
    engine::Engine,
    filter,
    queue::{Entry, InvalidArgument, MissingQueueId, Queue},
};
use crate::playback::Backend;
use anyhow::{Context, Result, bail, ensure};
use std::{collections::HashMap, fmt::Write as _, sync::Arc};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::watch,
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

/// A reply with a single field that holds JSON.
fn json(name: &str, value: &impl serde::Serialize) -> Result<String> {
    Ok(format!("{name}: {}\n", serde_json::to_string(value)?))
}

async fn execute_command(
    engine: &Engine,
    args: &[String],
    client: &ClientState,
) -> Result<Vec<u8>> {
    let command = arg(args, 0)?;
    if let Some(reply) = playback::run(engine, command, args).await? {
        return Ok(reply);
    }
    if let Some(reply) = queue::run(engine, command, args).await? {
        return Ok(reply);
    }
    if let Some(reply) = playlists::run(engine, command, args).await? {
        return Ok(reply);
    }
    if let Some(reply) = library::run(engine, command, args, client).await? {
        return Ok(reply);
    }
    if let Some(reply) = extensions::run(engine, command, args).await? {
        return Ok(reply);
    }
    if let Some(reply) = server::run(engine, command, args).await? {
        return Ok(reply);
    }
    Err(UnknownCommand(command.to_owned()).into())
}

/// Run `idle`: wait for a change that the client asked about, or for `noidle`.
/// Returns false at the end of the stream.
async fn idle(
    read: &mut (impl AsyncBufRead + Unpin),
    write: &mut (impl AsyncWriteExt + Unpin),
    events: &mut Events,
    line: &mut Vec<u8>,
    subsystems: &[String],
) -> Result<bool> {
    loop {
        let changed = events.news(subsystems);
        if !changed.is_empty() {
            write
                .write_all(fields("changed: ", changed).as_bytes())
                .await?;
            write.write_all(b"OK\n").await?;
            return Ok(true);
        }
        tokio::select! {
            result = events.latest.changed() => {
                if result.is_err() {
                    return Ok(false);
                }
            }
            complete = read_command(read, line) => {
                if !complete? {
                    return Ok(false);
                }
                let cancel = std::str::from_utf8(line)?.trim() == "noidle";
                line.clear();
                let reply: &[u8] = if cancel {
                    b"OK\n"
                } else {
                    b"ACK [2@0] {idle} expected noidle\n"
                };
                write.write_all(reply).await?;
                return Ok(true);
            }
        }
    }
}

/// How often each subsystem has changed, and what the client knows of it.
struct Events {
    latest: watch::Receiver<HashMap<&'static str, u64>>,
    seen: HashMap<&'static str, u64>,
}
impl Events {
    fn new(engine: &Engine) -> Self {
        let mut latest = engine.events.subscribe();
        let seen = latest.borrow_and_update().clone();
        Self { latest, seen }
    }
    /// The changes since the last call. Without names, all but rspc's own, as
    /// other clients may not accept unknown ones.
    fn news(&mut self, names: &[String]) -> Vec<&'static str> {
        let latest = self.latest.borrow_and_update();
        let mut changed = Vec::new();
        for (name, count) in latest.iter() {
            let wanted = if names.is_empty() {
                !name.starts_with("rspc_")
            } else {
                names.iter().any(|wanted| wanted == name)
            };
            if wanted && self.seen.insert(name, *count).unwrap_or(0) != *count {
                changed.push(*name);
            }
        }
        changed
    }
}

/// Run the commands of a list until one fails. Returns false if the client closed
/// the connection.
async fn run_list(
    list: CommandList,
    client: &mut ClientState,
    engine: &Engine,
    write: &mut (impl AsyncWriteExt + Unpin),
) -> Result<bool> {
    for (index, args) in list.commands.iter().enumerate() {
        let args = match args {
            Ok(args) => args,
            Err(error) => {
                write.write_all(unparsable(index, error).as_bytes()).await?;
                return Ok(true);
            }
        };
        if args[0] == "close" {
            return Ok(false);
        }
        match client.execute(engine, args).await {
            Ok(reply) => {
                write.write_all(&reply).await?;
                if list.separators {
                    write.write_all(b"list_OK\n").await?;
                }
            }
            Err(error) => {
                let reply = failure(&args[0], index, &error);
                write.write_all(reply.as_bytes()).await?;
                return Ok(true);
            }
        }
    }
    write.write_all(b"OK\n").await?;
    Ok(true)
}

pub async fn serve(stream: UnixStream, engine: Arc<Engine>) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    write.write_all(b"OK MPD 0.24.0\n").await?;
    let mut pending: Option<CommandList> = None;
    let mut client = ClientState::new();
    let mut events = Events::new(&engine);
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
            let list = pending.take().context("no active command list")?;
            if !run_list(list, &mut client, &engine, &mut write).await? {
                return Ok(());
            }
            continue;
        }
        if let Some(list) = &mut pending {
            list.push(Ok(args), command_bytes)?;
            continue;
        }
        if cmd == "idle" {
            if !idle(&mut read, &mut write, &mut events, &mut line, &args[1..]).await? {
                return Ok(());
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
