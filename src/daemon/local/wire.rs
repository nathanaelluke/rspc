//! A connection to MPD, and what its replies contain.
use super::{
    DEFAULT_BINARY_LIMIT, MAX_ARTWORK_CHUNK, MAX_RESPONSE_BYTES, PARTITION, Settings, quote,
};
use crate::model::TrackInfo;
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream};
use tokio::net::{TcpStream, UnixStream};

pub(super) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub(super) struct Wire {
    pub(super) stream: BufStream<Box<dyn Io>>,
    pub(super) synchronized: bool,
    pub(super) binary_limit: Option<usize>,
}
#[derive(Debug)]
pub(super) struct CommandFailure {
    pub(super) code: Option<u32>,
    pub(super) command: String,
    pub(super) message: String,
    pub(super) raw: String,
}
impl CommandFailure {
    /// Parse an MPD `ACK [code@index] {command} message` response line.
    pub(super) fn parse(line: &str) -> Self {
        let raw = line.trim().to_owned();
        let Some(rest) = raw.strip_prefix("ACK [") else {
            return Self {
                code: None,
                command: String::new(),
                message: raw.clone(),
                raw,
            };
        };
        let (code, rest) = match rest.split_once("] ") {
            Some((head, tail)) => (
                head.split('@').next().and_then(|n| n.parse::<u32>().ok()),
                tail,
            ),
            None => (None, rest),
        };
        let (command, message) = match rest.strip_prefix('{').and_then(|s| s.split_once("} ")) {
            Some((cmd, msg)) => (cmd.to_owned(), msg.to_owned()),
            None => (String::new(), rest.to_owned()),
        };
        Self {
            code,
            command,
            message,
            raw,
        }
    }
}
impl std::fmt::Display for CommandFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "MPD: {}", self.raw)
    }
}
impl std::error::Error for CommandFailure {}
pub(super) fn mixer_unavailable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<CommandFailure>()
        .is_some_and(|failure| {
            failure.command == "setvol"
                && (failure.message == "All outputs are disabled"
                    || (failure.message.starts_with("Failed to set mixer for ")
                        && failure.message.ends_with("; disconnected")))
        })
}
pub(super) fn output_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<CommandFailure>()
        .is_some_and(|failure| failure.code == Some(50) && failure.command == "moveoutput")
}
pub(super) fn not_seekable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<CommandFailure>()
        .is_some_and(|failure| failure.command == "seekcur" && failure.message == "Not seekable")
}
pub(super) fn disconnected(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<tokio::time::error::Elapsed>()
            || cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::NotConnected
                        | std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::HostUnreachable
                        | std::io::ErrorKind::NetworkUnreachable
                        | std::io::ErrorKind::TimedOut
                )
            })
    })
}
impl Wire {
    pub(super) fn new(stream: Box<dyn Io>) -> Self {
        Self {
            stream: BufStream::new(stream),
            synchronized: true,
            binary_limit: Some(DEFAULT_BINARY_LIMIT),
        }
    }
    pub(super) async fn open(settings: &Settings) -> Result<Self> {
        let address = &settings.address;
        ensure!(!address.is_empty(), "no MPD server is configured");
        let connect = async {
            let stream: Box<dyn Io> = if address.starts_with('/') {
                Box::new(UnixStream::connect(address).await?)
            } else {
                Box::new(TcpStream::connect(address).await?)
            };
            Ok::<_, std::io::Error>(stream)
        };
        let stream = tokio::time::timeout(Duration::from_secs(2), connect)
            .await
            .context("MPD does not answer")??;
        let mut wire = Self::new(stream);
        let mut hello = String::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            (&mut wire.stream).take(1024).read_line(&mut hello),
        )
        .await??;
        ensure!(
            hello.starts_with("OK MPD ") && hello.ends_with('\n'),
            "the server at mpd.address is not MPD"
        );
        if let Some(password) = &settings.password {
            wire.command(&format!("password {}", quote(password)?))
                .await
                .context("MPD refused the password")?;
        }
        Ok(wire)
    }
    /// Connect to rspc's own partition, which must exist.
    pub(super) async fn open_player(settings: &Settings) -> Result<Self> {
        let mut wire = Self::open(settings).await?;
        wire.enter(PARTITION).await?;
        Ok(wire)
    }
    pub(super) async fn enter(&mut self, partition: &str) -> Result<()> {
        self.command(&format!("partition {}", quote(partition)?))
            .await
            .map(|_| ())
    }
    pub(super) async fn has_player_partition(&mut self) -> Result<bool> {
        let partitions = self.command("listpartitions").await?;
        Ok(String::from_utf8_lossy(&partitions)
            .lines()
            .any(|line| line.strip_prefix("partition: ") == Some(PARTITION)))
    }
    pub(super) async fn command(&mut self, command: &str) -> Result<Vec<u8>> {
        self.send_lines(std::slice::from_ref(&command)).await
    }
    pub(super) async fn command_list(&mut self, commands: &[String]) -> Result<Vec<u8>> {
        let mut lines = Vec::with_capacity(commands.len() + 2);
        lines.push("command_list_begin");
        lines.extend(commands.iter().map(String::as_str));
        lines.push("command_list_end");
        self.send_lines(&lines).await
    }
    async fn send_lines(&mut self, lines: &[&str]) -> Result<Vec<u8>> {
        for line in lines {
            ensure!(!line.contains(['\n', '\r', '\0']), "invalid MPD command");
        }
        if !self.synchronized {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "the connection to MPD is broken",
            )
            .into());
        }
        self.synchronized = false;
        let result = tokio::time::timeout(Duration::from_secs(12), async {
            for line in lines {
                self.stream.write_all(line.as_bytes()).await?;
                self.stream.write_all(b"\n").await?;
            }
            self.stream.flush().await?;
            self.response().await
        })
        .await
        .context("MPD does not answer")
        .and_then(|result| result);
        self.synchronized = result.is_ok()
            || result
                .as_ref()
                .err()
                .is_some_and(|error| error.is::<CommandFailure>());
        result
    }
    pub(super) async fn set_binary_limit(&mut self, limit: usize) -> Result<()> {
        if self.binary_limit.is_some_and(|current| current != limit) {
            self.binary_limit = match self.command(&format!("binarylimit {limit}")).await {
                Ok(_) => Some(limit),
                Err(error) if error.is::<CommandFailure>() => None,
                Err(error) => return Err(error),
            };
        }
        Ok(())
    }

    pub(super) async fn volume(&mut self, volume: u8, starting: bool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.command(&format!("setvol {volume}")).await {
                Ok(_) => return Ok(()),
                // Hardware mixers (including PulseAudio) may not exist until
                // the output opens asynchronously after play/seek.
                Err(error)
                    if starting && mixer_unavailable(&error) && Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }
    pub(super) async fn confirm_start_volume(&mut self, requested: u8) -> Result<()> {
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            let status = fields(&self.command("status").await?);
            if let Some(actual) = status_volume(&status) {
                if actual != requested {
                    self.volume(requested, true).await?;
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }
    pub(super) async fn response(&mut self) -> Result<Vec<u8>> {
        self.read_response(MAX_RESPONSE_BYTES).await
    }

    pub(super) async fn read_response(&mut self, limit: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut line = Vec::new();
        loop {
            line.clear();
            // Bound the read itself, including when the peer never sends a newline.
            let remaining = limit - out.len();
            (&mut self.stream)
                .take(remaining.max(3) as u64 + 1)
                .read_until(b'\n', &mut line)
                .await?;
            if line == b"OK\n" {
                return Ok(out);
            }
            ensure!(line.len() <= remaining, "MPD response is too large");
            if line.last() != Some(&b'\n') {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "MPD closed the connection",
                )
                .into());
            }
            if line.starts_with(b"ACK ") {
                return Err(CommandFailure::parse(&String::from_utf8_lossy(&line)).into());
            }
            let binary = line
                .strip_prefix(b"binary: ")
                .map(|n| {
                    std::str::from_utf8(n)?
                        .trim()
                        .parse::<usize>()
                        .map_err(anyhow::Error::from)
                })
                .transpose()?;
            out.extend_from_slice(&line);
            if let Some(n) = binary {
                ensure!(n <= MAX_ARTWORK_CHUNK, "MPD binary chunk is too large");
                let start = out.len();
                ensure!(n < limit - start, "MPD response is too large");
                out.resize(start + n + 1, 0);
                self.stream.read_exact(&mut out[start..]).await?;
                ensure!(out.last() == Some(&b'\n'), "invalid MPD binary terminator");
            }
        }
    }
}
pub(super) fn fields(bytes: &[u8]) -> HashMap<String, String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|l| l.split_once(": ").map(|(k, v)| (k.into(), v.into())))
        .collect()
}
pub(super) fn status_volume(status: &HashMap<String, String>) -> Option<u8> {
    status
        .get("volume")?
        .parse::<u8>()
        .ok()
        .map(|value| value.min(100))
}
pub(super) fn outputs(bytes: &[u8]) -> Vec<HashMap<String, String>> {
    let text = String::from_utf8_lossy(bytes);
    let mut list: Vec<HashMap<String, String>> = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(": ") else {
            continue;
        };
        if key == "outputid" {
            list.push(HashMap::new());
        }
        if let Some(current) = list.last_mut() {
            current.insert(key.into(), value.into());
        }
    }
    list
}
/// The fields that have a place of their own in [`TrackInfo`], or belong to
/// MPD's queue.
pub(super) const KNOWN_FIELDS: [&str; 16] = [
    "file",
    "Title",
    "Artist",
    "AlbumArtist",
    "Album",
    "Genre",
    "duration",
    "Time",
    "Track",
    "Disc",
    "Date",
    "Added",
    "Pos",
    "Id",
    "Prio",
    "Range",
];

pub fn tracks(bytes: &[u8]) -> Vec<TrackInfo> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    let mut current: Option<TrackInfo> = None;
    let mut has_title = false;
    let mut has_duration = false;
    let flush = |out: &mut Vec<TrackInfo>, current: &mut Option<TrackInfo>| {
        if let Some(mut track) = current.take() {
            if track.artists.is_empty()
                && let Some(artist) = track.album_artists.first()
            {
                track.artists.push(artist.clone());
            }
            out.push(track);
        }
    };
    for line in text.lines() {
        let Some((k, v)) = line.split_once(": ") else {
            continue;
        };
        if matches!(k, "directory" | "playlist") {
            flush(&mut out, &mut current);
            continue;
        }
        if k == "file" {
            flush(&mut out, &mut current);
            has_title = false;
            has_duration = false;
            current = Some(TrackInfo {
                uri: Some(format!("mpd:{v}")),
                name: v.rsplit('/').next().unwrap_or(v).into(),
                is_playable: true,
                is_local: v.starts_with("file://") || !v.contains("://"),
                ..TrackInfo::default()
            });
            continue;
        }
        let Some(track) = current.as_mut() else {
            continue;
        };
        if k.eq_ignore_ascii_case("Title") {
            if !has_title {
                track.name = v.into();
                has_title = true;
            }
        } else if k.eq_ignore_ascii_case("Artist") {
            track.artists.push(v.into());
        } else if k.eq_ignore_ascii_case("AlbumArtist") {
            track.album_artists.push(v.into());
        } else if k.eq_ignore_ascii_case("Album") {
            if track.album.is_empty() {
                track.album = v.into();
            }
        } else if k.eq_ignore_ascii_case("Genre") {
            track.genres.push(v.into());
        } else if k.eq_ignore_ascii_case("duration") {
            if !has_duration
                && let Ok(secs) = v.parse::<f64>()
                && secs.is_finite()
                && secs >= 0.0
            {
                track.duration_ms = (secs * 1000.0) as u64;
                has_duration = true;
            }
        } else if k.eq_ignore_ascii_case("Time") {
            if !has_duration
                && track.duration_ms == 0
                && let Ok(secs) = v.parse::<f64>()
                && secs.is_finite()
                && secs >= 0.0
            {
                track.duration_ms = (secs * 1000.0) as u64;
            }
        } else if k.eq_ignore_ascii_case("Track") {
            if track.track_number == 0
                && let Some(number) = v.split('/').next().and_then(|s| s.parse().ok())
            {
                track.track_number = number;
            }
        } else if k.eq_ignore_ascii_case("Disc") {
            if track.disc_number == 0
                && let Some(number) = v.split('/').next().and_then(|s| s.parse().ok())
            {
                track.disc_number = number;
            }
        } else if k.eq_ignore_ascii_case("Date") {
            if track.release_date.is_none() {
                track.release_date = Some(v.into());
            }
        } else if k.eq_ignore_ascii_case("Added") {
            if track.added_at.is_none() {
                track.added_at = v.parse().ok();
            }
        } else if !KNOWN_FIELDS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(k))
        {
            track.tags.push((k.into(), v.into()));
        }
    }
    flush(&mut out, &mut current);
    out
}
