//! MPD library reads and an isolated single-track player for the shared queue.
use crate::{
    config::MpdSettings,
    model::TrackInfo,
    playback::{AudioEvent, AudioUpdate, Backend},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream},
    net::{TcpStream, UnixStream},
    sync::{Mutex, mpsc, watch},
};

pub const ROOT: &str = "Local Files";
pub const PLAYLISTS: &str = "Local Playlists/";
const PARTITION: &str = "rspc";
/// Enough to list a library of several hundred thousand songs.
const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;
pub(super) const DEFAULT_BINARY_LIMIT: usize = 8192;
pub(super) const MAX_ARTWORK_CHUNK: usize = 1024 * 1024;

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub address: String,
    password: Option<String>,
    /// The name of the output to play on. Other programs' configs lack it.
    #[serde(skip)]
    output: Option<String>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            address: "127.0.0.1:6600".into(),
            password: None,
            output: None,
        }
    }
}
impl Settings {
    // Keep real defaults for parsing, but never connect unit tests to the user's MPD.
    fn unconfigured() -> Self {
        let mut settings = Self::default();
        if cfg!(test) {
            settings.address = format!("/tmp/rspc-offline-{}.sock", uuid::Uuid::new_v4());
        }
        settings
    }
    /// The environment comes first, then rspc's own config, then rmpc's.
    fn discover(config: &MpdSettings, config_file: Option<&Path>) -> Self {
        if cfg!(test) {
            return Self::unconfigured();
        }
        let file = config_file
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("RSPC_MPD_CONFIG").map(PathBuf::from))
            .unwrap_or_else(|| {
                crate::paths::xdg("XDG_CONFIG_HOME", ".config").join("rmpc/config.ron")
            });
        let mut value = match std::fs::read_to_string(file) {
            Ok(text) => crate::config::parse_settings(&text).unwrap_or_else(|_| {
                log::warn!("could not read the fallback MPD settings");
                Self::default()
            }),
            Err(_) => Self::default(),
        };
        value.apply(config);
        value.apply(&MpdSettings {
            address: std::env::var("RSPC_MPD_ADDRESS").ok(),
            password: std::env::var("RSPC_MPD_PASSWORD").ok(),
            output: std::env::var("RSPC_MPD_OUTPUT").ok(),
        });
        if let Some(path) = value.address.strip_prefix("~/") {
            value.address = PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(path)
                .to_string_lossy()
                .into_owned();
        }
        value
    }
    fn apply(&mut self, chosen: &MpdSettings) {
        if let Some(address) = &chosen.address
            && *address != self.address
        {
            // A password from a lower-priority source belongs to its server.
            self.password = None;
            self.address.clone_from(address);
        }
        if chosen.password.is_some() {
            self.password.clone_from(&chosen.password);
        }
        if chosen.output.is_some() {
            self.output.clone_from(&chosen.output);
        }
    }
}
pub fn quote(text: &str) -> Result<String> {
    ensure!(!text.contains(['\n', '\r', '\0']), "invalid MPD argument");
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}
pub fn playlist_uri(uri: &str) -> Result<String> {
    let file = uri.strip_prefix("mpd:").unwrap_or(uri);
    // playlistadd treats a bare absolute path as a database directory;
    // unlike addid, it needs the file URL form for files outside the library.
    if file.starts_with('/') {
        Ok(url::Url::from_file_path(file)
            .map_err(|_| anyhow::anyhow!("invalid local file path"))?
            .into())
    } else {
        Ok(file.to_owned())
    }
}
trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
struct Wire {
    stream: BufStream<Box<dyn Io>>,
    synchronized: bool,
    binary_limit: Option<usize>,
}
#[derive(Debug)]
struct CommandFailure(String);
impl std::fmt::Display for CommandFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "MPD: {}", self.0)
    }
}
impl std::error::Error for CommandFailure {}
fn mixer_unavailable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<CommandFailure>()
        .and_then(|failure| failure.0.trim_end().split_once("] {setvol} "))
        .is_some_and(|(_, message)| {
            message == "All outputs are disabled"
                || (message.starts_with("Failed to set mixer for ")
                    && message.ends_with("; disconnected"))
        })
}
fn output_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<CommandFailure>()
        .is_some_and(|failure| {
            failure.0.starts_with("ACK [50@") && failure.0.contains("] {moveoutput} ")
        })
}
fn disconnected(error: &anyhow::Error) -> bool {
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
    fn new(stream: Box<dyn Io>) -> Self {
        Self {
            stream: BufStream::new(stream),
            synchronized: true,
            binary_limit: Some(DEFAULT_BINARY_LIMIT),
        }
    }
    async fn open(settings: &Settings) -> Result<Self> {
        let address = &settings.address;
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
            .context("MPD connection timed out")??;
        let mut wire = Self::new(stream);
        let mut hello = String::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            (&mut wire.stream).take(1024).read_line(&mut hello),
        )
        .await??;
        ensure!(
            hello.starts_with("OK MPD ") && hello.ends_with('\n'),
            "server is not an MPD instance"
        );
        if let Some(password) = &settings.password {
            wire.command(&format!("password {}", quote(password)?))
                .await
                .context("MPD authentication failed")?;
        }
        Ok(wire)
    }
    /// Connect to rspc's own partition, which must exist.
    async fn open_player(settings: &Settings) -> Result<Self> {
        let mut wire = Self::open(settings).await?;
        wire.enter(PARTITION).await?;
        Ok(wire)
    }
    async fn enter(&mut self, partition: &str) -> Result<()> {
        self.command(&format!("partition {}", quote(partition)?))
            .await
            .map(|_| ())
    }
    async fn has_player_partition(&mut self) -> Result<bool> {
        let partitions = self.command("listpartitions").await?;
        Ok(String::from_utf8_lossy(&partitions)
            .lines()
            .any(|line| line.strip_prefix("partition: ") == Some(PARTITION)))
    }
    async fn command(&mut self, command: &str) -> Result<Vec<u8>> {
        ensure!(!command.contains(['\n', '\r', '\0']), "invalid MPD command");
        if !self.synchronized {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "MPD connection needs to be re-established",
            )
            .into());
        }
        self.synchronized = false;
        let result = tokio::time::timeout(Duration::from_secs(12), async {
            self.stream.write_all(command.as_bytes()).await?;
            self.stream.write_all(b"\n").await?;
            self.stream.flush().await?;
            self.response().await
        })
        .await
        .context("MPD request timed out")
        .and_then(|result| result);
        self.synchronized = result.is_ok()
            || result
                .as_ref()
                .err()
                .is_some_and(|error| error.is::<CommandFailure>());
        result
    }
    async fn set_binary_limit(&mut self, limit: usize) -> Result<()> {
        if self.binary_limit.is_some_and(|current| current != limit) {
            self.binary_limit = match self.command(&format!("binarylimit {limit}")).await {
                Ok(_) => Some(limit),
                Err(error) if error.is::<CommandFailure>() => None,
                Err(error) => return Err(error),
            };
        }
        Ok(())
    }

    async fn volume(&mut self, volume: u8, starting: bool) -> Result<()> {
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
    async fn confirm_start_volume(&mut self, requested: u8) -> Result<()> {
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
    async fn response(&mut self) -> Result<Vec<u8>> {
        self.read_response(MAX_RESPONSE_BYTES).await
    }

    async fn read_response(&mut self, limit: usize) -> Result<Vec<u8>> {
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
                    "MPD disconnected",
                )
                .into());
            }
            if line.starts_with(b"ACK ") {
                return Err(
                    CommandFailure(String::from_utf8_lossy(&line).trim().to_owned()).into(),
                );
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
fn fields(bytes: &[u8]) -> HashMap<String, String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter_map(|l| l.split_once(": ").map(|(k, v)| (k.into(), v.into())))
        .collect()
}
fn status_volume(status: &HashMap<String, String>) -> Option<u8> {
    status
        .get("volume")?
        .parse::<u8>()
        .ok()
        .map(|value| value.min(100))
}
fn outputs(bytes: &[u8]) -> Vec<HashMap<String, String>> {
    String::from_utf8_lossy(bytes)
        .split("outputid: ")
        .skip(1)
        .map(|record| fields(format!("outputid: {record}").as_bytes()))
        .collect()
}
/// The fields that have a place of their own in [`TrackInfo`], or belong to
/// MPD's queue.
const KNOWN_FIELDS: [&str; 16] = [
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
    let mut records: Vec<Vec<(&str, &str)>> = Vec::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once(": ") else {
            continue;
        };
        if matches!(k, "file" | "directory" | "playlist") {
            records.push(Vec::new());
        }
        if let Some(record) = records.last_mut() {
            record.push((k, v));
        }
    }
    records
        .into_iter()
        .filter_map(|r| {
            let values = |key: &'static str| {
                r.iter()
                    .filter(move |(k, _)| k.eq_ignore_ascii_case(key))
                    .map(|(_, v)| *v)
            };
            let get = |key| values(key).next();
            let all = |key| values(key).map(str::to_owned).collect::<Vec<_>>();
            let file = get("file")?;
            let mut artists = all("Artist");
            if artists.is_empty() {
                artists.extend(get("AlbumArtist").map(str::to_owned));
            }
            let duration = get("duration")
                .or_else(|| get("Time"))
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|n| n.is_finite() && *n >= 0.0)
                .unwrap_or(0.0);
            Some(TrackInfo {
                uri: Some(format!("mpd:{file}")),
                name: get("Title")
                    .unwrap_or_else(|| file.rsplit('/').next().unwrap_or(file))
                    .into(),
                artists,
                album_artists: all("AlbumArtist"),
                album: get("Album").unwrap_or_default().into(),
                genres: all("Genre"),
                duration_ms: (duration * 1000.0) as u64,
                id: None,
                album_id: None,
                artist_refs: Vec::new(),
                is_playable: true,
                is_local: file.starts_with("file://") || !file.contains("://"),
                track_number: get("Track")
                    .and_then(|s| s.split('/').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0),
                disc_number: get("Disc")
                    .and_then(|s| s.split('/').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0),
                explicit: false,
                image_url: None,
                release_date: get("Date").map(str::to_owned),
                added_at: get("Added").and_then(|date| date.parse().ok()),
                tags: r
                    .iter()
                    .filter(|(k, _)| {
                        !KNOWN_FIELDS
                            .iter()
                            .any(|known| known.eq_ignore_ascii_case(k))
                    })
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            })
        })
        .collect()
}
pub struct Browse {
    pub directories: Vec<String>,
    pub tracks: Vec<TrackInfo>,
}
pub struct Library {
    settings: std::sync::Mutex<Settings>,
    wire: Mutex<Option<Wire>>,
    cached: Mutex<Option<(Instant, Arc<Vec<TrackInfo>>)>>,
    unavailable: Mutex<Option<Instant>>,
    done: watch::Sender<bool>,
}
impl Library {
    pub fn new() -> Self {
        Self::with_settings(Settings::unconfigured())
    }
    /// Use the MPD server from the config. Call this before the first request.
    pub fn configure(&self, config: &MpdSettings, config_file: Option<&Path>) {
        *self.settings.lock().unwrap() = Settings::discover(config, config_file);
    }
    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }
    #[cfg(test)]
    pub fn set_address(&self, address: String) {
        self.settings.lock().unwrap().address = address;
    }
    fn with_settings(settings: Settings) -> Self {
        let (done, _) = watch::channel(false);
        Self {
            settings: std::sync::Mutex::new(settings),
            wire: Mutex::new(None),
            cached: Mutex::new(None),
            unavailable: Mutex::new(None),
            done,
        }
    }
    pub fn watch(self: &Arc<Self>, tx: mpsc::UnboundedSender<AudioUpdate>) {
        let weak = Arc::downgrade(self);
        let settings = self.settings();
        let mut done = self.done.subscribe();
        tokio::spawn(async move {
            loop {
                let connection = tokio::select! {
                    _ = done.changed() => break,
                    connection = Wire::open(&settings) => connection,
                };
                if let Ok(mut wire) = connection {
                    loop {
                        let response = async {
                            wire.stream
                                .write_all(b"idle database stored_playlist update\n")
                                .await?;
                            wire.stream.flush().await?;
                            wire.response().await
                        };
                        let response = tokio::select! {
                            _ = done.changed() => return,
                            response = response => response,
                        };
                        let Ok(response) = response else {
                            break;
                        };
                        // Saving a playlist does not change the files, and
                        // loading them again would reset what is on screen.
                        let files = String::from_utf8_lossy(&response)
                            .lines()
                            .any(|line| matches!(line, "changed: database" | "changed: update"));
                        let Some(library) = weak.upgrade() else {
                            return;
                        };
                        // This may wait for a long listing, so it must not
                        // happen where the events of the player are handled.
                        if files {
                            library.invalidate().await;
                        }
                        drop(library);
                        if tx
                            .send(AudioUpdate {
                                backend: Backend::Mpd,
                                epoch: 0,
                                event: AudioEvent::LibraryChanged { files },
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                tokio::select! {
                    _ = done.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(10)) => {}
                }
            }
        });
    }
    pub async fn request(&self, command: &str) -> Result<Vec<u8>> {
        self.request_inner(command, None).await
    }
    /// The volume MPD reports before rspc has taken over its output.
    pub async fn volume(&self) -> Option<u8> {
        status_volume(&fields(&self.request("status").await.ok()?))
    }
    pub async fn artwork(
        &self,
        command: &str,
        file: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>> {
        self.request_inner(
            &format!("{command} {} {offset}", quote(file)?),
            Some(limit.clamp(DEFAULT_BINARY_LIMIT, MAX_ARTWORK_CHUNK)),
        )
        .await
    }
    async fn request_inner(&self, command: &str, binary_limit: Option<usize>) -> Result<Vec<u8>> {
        let mut slot = self.wire.lock().await;
        let read_only = matches!(
            command.split_ascii_whitespace().next(),
            Some(
                "listallinfo"
                    | "lsinfo"
                    | "listplaylists"
                    | "listplaylistinfo"
                    | "readpicture"
                    | "albumart"
                    | "decoders"
                    | "status"
                    | "config"
            )
        );
        if !read_only && let Some(wire) = slot.as_mut() {
            // Check the cached connection before sending a non-idempotent
            // edit. Reconnecting here cannot duplicate an edit not yet sent.
            if let Err(error) = wire.command("ping").await {
                slot.take();
                if !disconnected(&error) {
                    return Err(error);
                }
            }
        }
        let mut retried = false;
        loop {
            if slot.is_none() {
                *slot = Some(
                    Wire::open(&self.settings())
                        .await
                        .context("Local MPD unavailable; check mpd.address in the rspc config")?,
                );
            }
            let wire = slot.as_mut().unwrap();
            let result = async {
                if let Some(limit) = binary_limit {
                    wire.set_binary_limit(limit).await?;
                }
                wire.command(command).await
            }
            .await;
            if let Err(error) = &result {
                if !wire.synchronized {
                    slot.take();
                }
                // Reads may be replayed after MPD expires an idle socket.
                // Never replay a playlist edit that might already have applied.
                if read_only && !retried && disconnected(error) {
                    retried = true;
                    continue;
                }
                if !read_only && disconnected(error) {
                    return Err(anyhow::anyhow!(
                        "MPD disconnected during an edit; it may have applied. Refresh before retrying: {error:#}"
                    ));
                }
            }
            return result;
        }
    }

    pub(super) async fn replace_playlist(&self, name: &str, paths: Vec<String>) -> Result<()> {
        let partition = quote(&format!("rspc-save-{}", uuid::Uuid::new_v4().simple()))?;
        let mut wire = Wire::open(&self.settings()).await?;
        let result = async {
            wire.command(&format!("newpartition {partition}")).await?;
            wire.command(&format!("partition {partition}")).await?;
            for path in paths {
                wire.command(&format!("add {path}")).await?;
            }
            match wire.command(&format!("save {name} replace")).await {
                Err(error) if disconnected(&error) => Err(error.context(
                    "MPD disconnected while saving the playlist. Refresh before retrying",
                )),
                result => result.map(|_| ()),
            }
        }
        .await;
        let cleanup = async {
            if !wire.synchronized {
                wire = Wire::open(&self.settings()).await?;
            }
            wire.enter("default").await?;
            wire.command(&format!("delpartition {partition}")).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = cleanup {
            log::warn!("Removing temporary MPD playlist partition: {error:#}");
        }
        result
    }

    pub async fn invalidate(&self) {
        self.cached.lock().await.take();
        self.unavailable.lock().await.take();
    }
    pub async fn all(&self) -> Result<Arc<Vec<TrackInfo>>> {
        let mut cached = self.cached.lock().await;
        if let Some((at, tracks)) = &*cached
            && at.elapsed() < Duration::from_secs(30)
        {
            return Ok(Arc::clone(tracks));
        }
        if self
            .unavailable
            .lock()
            .await
            .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            bail!("Local MPD is unavailable");
        }
        match self.request("listallinfo").await {
            Ok(reply) => {
                let tracks = Arc::new(tracks(&reply));
                *cached = Some((Instant::now(), Arc::clone(&tracks)));
                Ok(tracks)
            }
            Err(e) => {
                *self.unavailable.lock().await = Some(Instant::now());
                Err(e)
            }
        }
    }
    pub async fn browse(&self, path: &str, recursive: bool) -> Result<Browse> {
        let command = if recursive { "listallinfo" } else { "lsinfo" };
        let reply = self.request(&format!("{command} {}", quote(path)?)).await?;
        let directories = String::from_utf8_lossy(&reply)
            .lines()
            .filter_map(|l| l.strip_prefix("directory: ").map(|p| format!("{ROOT}/{p}")))
            .collect();
        Ok(Browse {
            directories,
            tracks: tracks(&reply),
        })
    }
    pub async fn resolve(&self, uri: &str) -> Result<Vec<TrackInfo>> {
        let file = uri.strip_prefix("mpd:").unwrap_or(uri);
        ensure!(!file.is_empty(), "empty local file URI");
        if file.starts_with('/')
            || file.starts_with("file://")
            || file.starts_with("http://")
            || file.starts_with("https://")
        {
            let path = if file.starts_with("file://") {
                url::Url::parse(file)?
                    .to_file_path()
                    .map_err(|_| anyhow::anyhow!("invalid file URL"))?
                    .to_string_lossy()
                    .into_owned()
            } else {
                file.into()
            };
            // The path becomes a line of its own, even if a URL hid a line break.
            quote(&path)?;
            if path.starts_with('/') {
                ensure!(
                    tokio::fs::metadata(&path)
                        .await
                        .context("local file not found")?
                        .is_file(),
                    "expected a local audio file"
                );
            }
            if path.starts_with('/')
                && let Some(track) = self.describe(&path).await
            {
                return Ok(vec![track]);
            }
            return Ok(tracks(format!("file: {path}\n").as_bytes()));
        }
        let reply = self
            .request(&format!("listallinfo {}", quote(file)?))
            .await?;
        let found = tracks(&reply);
        ensure!(
            !found.is_empty(),
            "MPD file or directory has no indexed songs"
        );
        Ok(found)
    }
    /// What MPD knows about a file, which it only tells through a Unix socket.
    /// A file from its library gets the name it has there.
    async fn describe(&self, path: &str) -> Option<TrackInfo> {
        let reply = self
            .request(&format!("lsinfo {}", quote(path).ok()?))
            .await
            .ok()?;
        let track = tracks(&reply).into_iter().next()?;
        let config = fields(&self.request("config").await.unwrap_or_default());
        let known = config
            .get("music_directory")
            .and_then(|root| std::path::Path::new(path).strip_prefix(root).ok())
            .and_then(|file| file.to_str());
        if let Some(file) = known
            && let Ok(reply) = self
                .request(&format!("listallinfo {}", quote(file).ok()?))
                .await
            && let Some(track) = tracks(&reply).into_iter().next()
        {
            return Some(track);
        }
        Some(track)
    }
    pub async fn playlists(&self) -> Result<Vec<String>> {
        let reply = self.request("listplaylists").await?;
        Ok(String::from_utf8_lossy(&reply)
            .lines()
            .filter_map(|l| {
                l.strip_prefix("playlist: ")
                    .map(|name| format!("{PLAYLISTS}{name}"))
            })
            .collect())
    }
    pub async fn playlist(&self, name: &str) -> Result<Vec<TrackInfo>> {
        Ok(tracks(
            &self
                .request(&format!("listplaylistinfo {}", quote(name)?))
                .await?,
        ))
    }
}
impl Drop for Library {
    fn drop(&mut self) {
        self.done.send_replace(true);
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Lease {
    name: String,
    origin: String,
    enabled: bool,
    volume: Option<u8>,
}
async fn read_lease(path: &Path) -> Option<Lease> {
    let result = match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(anyhow::Error::from),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => Err(error.into()),
    };
    result
        .inspect_err(|error| log::warn!("cannot tell which MPD output rspc borrowed: {error:#}"))
        .ok()
}
struct PlayerState {
    wire: Wire,
    lease: Option<Lease>,
    current: Option<String>,
    observed: bool,
    ended: bool,
}
pub struct Player {
    settings: Settings,
    state: Mutex<PlayerState>,
    generation: AtomicU64,
    closed: AtomicBool,
    tx: mpsc::UnboundedSender<AudioUpdate>,
    done: watch::Sender<bool>,
    lease_path: PathBuf,
    /// Bitrate and format of what plays, as fields of a status reply.
    format: std::sync::Mutex<String>,
}
impl Player {
    pub async fn connect(
        settings: Settings,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Arc<Self>> {
        let mut wire = Wire::open(&settings).await?;
        if !wire.has_player_partition().await? {
            wire.command(&format!("newpartition {}", quote(PARTITION)?))
                .await?;
        }
        wire.enter(PARTITION).await?;
        let mut monitor = Wire::open_player(&settings).await?;
        let lease_path = crate::paths::state().join("mpd-output-lease.json");
        let lease = read_lease(&lease_path).await;
        let (done, _) = watch::channel(false);
        let player = Arc::new(Self {
            settings,
            state: Mutex::new(PlayerState {
                wire,
                lease,
                current: None,
                observed: false,
                ended: false,
            }),
            generation: AtomicU64::new(0),
            format: std::sync::Mutex::default(),
            closed: AtomicBool::new(false),
            tx,
            done,
            lease_path,
        });
        let weak = Arc::downgrade(&player);
        let mut stop = player.done.subscribe();
        tokio::spawn(async move {
            loop {
                // idle has no timeout: MPD pushes state changes. Progress is
                // interpolated by Engine between these anchors.
                let result = async {
                    monitor.stream.write_all(b"idle player mixer\n").await?;
                    monitor.stream.flush().await?;
                    monitor.response().await
                };
                let reply = tokio::select! {
                    _ = stop.changed() => break,
                    reply = result => reply,
                };
                let Some(player) = weak.upgrade() else { break };
                let result = match reply {
                    // The idle connection and command connection have separate
                    // lifetimes. Reattach the watcher before interrupting audio.
                    Err(error) if disconnected(&error) => {
                        let connection = tokio::select! {
                            _ = stop.changed() => break,
                            connection = Wire::open_player(&player.settings) => connection,
                        };
                        match connection {
                            Ok(wire) => {
                                monitor = wire;
                                player.observe().await
                            }
                            Err(_) => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                    Ok(_) => player.observe().await,
                };
                if let Err(error) = result {
                    player.closed.store(true, Ordering::Relaxed);
                    player.emit(
                        player.generation.load(Ordering::Relaxed),
                        if disconnected(&error) {
                            AudioEvent::ConnectionLost(error.to_string())
                        } else {
                            AudioEvent::Error(error.to_string())
                        },
                    );
                    break;
                }
            }
        });
        Ok(player)
    }
    fn emit(&self, epoch: u64, event: AudioEvent) {
        let _ = self.tx.send(AudioUpdate {
            backend: Backend::Mpd,
            epoch,
            event,
        });
    }
    pub fn invalid(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
    async fn ensure_connected(&self, p: &mut PlayerState) -> Result<()> {
        match p.wire.command("ping").await {
            Err(error) if disconnected(&error) => {
                p.wire = Wire::open_player(&self.settings).await?;
                Ok(())
            }
            result => result.map(|_| ()),
        }
    }
    /// Move an output into the wire's current partition. This is a no-op when
    /// it is already there. Returns false if MPD no longer has the output.
    ///
    /// Ownership cannot be read from `outputs`: MPD 0.24 reports an output held
    /// by another partition as a "dummy", but 0.25 reports its real plugin.
    async fn move_output(wire: &mut Wire, name: &str) -> Result<bool> {
        match wire.command(&format!("moveoutput {}", quote(name)?)).await {
            Ok(_) => Ok(true),
            Err(error) if output_missing(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }
    /// Move an output into rspc's partition and switch it on.
    async fn take_output(wire: &mut Wire, name: &str) -> Result<bool> {
        wire.enter(PARTITION).await?;
        if !Self::move_output(wire, name).await? {
            return Ok(false);
        }
        let reply = wire.command("outputs").await?;
        let id = outputs(&reply)
            .into_iter()
            .find(|output| output.get("outputname").is_some_and(|other| other == name))
            .and_then(|mut output| output.remove("outputid"))
            .context("MPD output is missing")?;
        wire.command(&format!("enableoutput {id}")).await?;
        Ok(true)
    }
    async fn forget_lease(&self, p: &mut PlayerState) {
        p.lease = None;
        if let Err(error) = tokio::fs::remove_file(&self.lease_path).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("removing {}: {error}", self.lease_path.display());
        }
    }
    async fn claim(&self, p: &mut PlayerState) -> Result<()> {
        if let Some(lease) = p.lease.clone() {
            // A saved lease can survive a crash or an MPD restart. Reclaim
            // the recorded output if it has returned to the default partition.
            if Self::take_output(&mut p.wire, &lease.name).await? {
                return Ok(());
            }
            log::warn!(
                "MPD output {:?} no longer exists; selecting another output",
                lease.name
            );
            self.forget_lease(p).await;
        }
        p.wire.enter("default").await?;
        let status = fields(&p.wire.command("status").await?);
        let reply = p.wire.command("outputs").await?;
        let wanted = &self.settings.output;
        let output = outputs(&reply)
            .into_iter()
            .find(|r| {
                r.get("plugin").is_none_or(|p| p != "dummy")
                    && match wanted {
                        Some(name) => r.get("outputname") == Some(name),
                        None => r.get("outputenabled").is_some_and(|v| v == "1"),
                    }
            })
            .context("No enabled MPD output in the default partition; check mpd.output in the rspc config")?;
        let lease = Lease {
            name: output
                .get("outputname")
                .context("MPD output has no name")?
                .clone(),
            origin: "default".into(),
            enabled: output.get("outputenabled").is_some_and(|v| v == "1"),
            volume: status_volume(&status),
        };
        if status.get("state").is_some_and(|s| s == "play") {
            p.wire.command("pause 1").await?;
        }
        let bytes = serde_json::to_vec(&lease)?;
        let path = self.lease_path.clone();
        tokio::task::spawn_blocking(move || crate::paths::write_private_file_atomic(&path, &bytes))
            .await??;
        let name = lease.name.clone();
        p.lease = Some(lease);
        ensure!(
            Self::take_output(&mut p.wire, &name).await?,
            "MPD output move failed"
        );
        Ok(())
    }
    /// Start a track. Without a requested volume, MPD keeps its own.
    pub async fn load(
        &self,
        uri: &str,
        request: u64,
        volume: Option<u8>,
        position_ms: u64,
    ) -> Result<()> {
        let mut p = self.state.lock().await;
        let result = match self
            .load_inner(&mut p, uri, request, volume, position_ms)
            .await
        {
            Err(error) if disconnected(&error) => {
                // The owned partition is rebuilt from scratch, so replaying
                // this whole transaction cannot append a duplicate queue item.
                self.load_inner(&mut p, uri, request, volume, position_ms)
                    .await
            }
            result => result,
        };
        drop(p);
        result?;
        self.observe().await
    }
    async fn load_inner(
        &self,
        p: &mut PlayerState,
        uri: &str,
        request: u64,
        volume: Option<u8>,
        position_ms: u64,
    ) -> Result<()> {
        let file = uri.strip_prefix("mpd:").context("expected an MPD URI")?;
        self.ensure_connected(p).await?;
        // Some hardware mixers do not send idle mixer events for changes
        // made through the desktop. Read their live volume before stop closes
        // the mixer, rather than reapplying the engine's last observed value.
        let volume = if p.current.is_some() {
            status_volume(&fields(&p.wire.command("status").await?))
        } else {
            volume
        };
        self.claim(p).await?;
        for command in [
            "stop".to_string(),
            "clear".into(),
            "repeat 0".into(),
            "random 0".into(),
            "single 1".into(),
            "consume 0".into(),
            format!("addid {}", quote(file)?),
        ] {
            p.wire.command(&command).await?;
        }
        // At natural track end a hardware mixer may already be closed. Leave
        // its volume alone when status has no value; the engine's cached value
        // can predate a desktop volume change.
        let deferred_volume = if let Some(volume) = volume {
            match p.wire.volume(volume, false).await {
                Ok(()) => None,
                Err(error) if mixer_unavailable(&error) => Some(volume),
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        // Start at the requested offset in one command. Starting at zero
        // then seeking can race decoder startup for short files on MPD.
        let start = if position_ms == 0 {
            "play 0".into()
        } else {
            format!("seek 0 {:.3}", position_ms as f64 / 1000.0)
        };
        p.wire.command(&start).await?;
        if let Some(volume) = deferred_volume {
            p.wire.volume(volume, true).await?;
        }
        if let Some(volume) = volume {
            p.wire.confirm_start_volume(volume).await?;
        }
        self.generation.store(request, Ordering::Relaxed);
        p.current = Some(format!("mpd:{file}"));
        p.observed = false;
        p.ended = false;
        Ok(())
    }
    async fn observe(&self) -> Result<()> {
        let mut p = self.state.lock().await;
        let request = self.generation.load(Ordering::Relaxed);
        if request == 0 || p.current.is_none() {
            return Ok(());
        }
        self.ensure_connected(&mut p).await?;
        let observed_at = Instant::now();
        let status = fields(&p.wire.command("status").await?);
        if let Some(error) = status.get("error").filter(|e| !e.is_empty()) {
            self.emit(request, AudioEvent::Error(error.clone()));
            return Ok(());
        }
        let reply = p.wire.command("currentsong").await?;
        let song = tracks(&reply).into_iter().next();
        if let Some(track) = song {
            // MPD shortens the path of a file in its music directory.
            let path = fields(&reply)
                .get("RealUri")
                .map(|uri| format!("mpd:{uri}"));
            if track.uri != p.current && path != p.current {
                bail!("MPD rspc partition was changed by another client");
            }
            self.emit(request, AudioEvent::Metadata { request, track });
        }
        if let Some(value) = status_volume(&status) {
            self.emit(request, AudioEvent::Volume { value, observed_at });
        }
        *self.format.lock().unwrap() = ["bitrate", "audio"]
            .iter()
            .filter_map(|&name| Some(format!("{name}: {}\n", status.get(name)?)))
            .collect();
        let state = status.get("state").map(String::as_str).unwrap_or("stop");
        let position = status
            .get("elapsed")
            .and_then(|n| n.parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map_or(0, |n| (n * 1000.0) as u64);
        if state == "play" || state == "pause" {
            p.observed = true;
            self.emit(
                request,
                AudioEvent::State {
                    request,
                    position,
                    playing: state == "play",
                },
            );
        } else if p.observed && !p.ended {
            p.ended = true;
            self.emit(request, AudioEvent::Ended { request });
        }
        Ok(())
    }
    /// Empty while no local file plays.
    pub fn format(&self) -> String {
        if self.generation.load(Ordering::Relaxed) == 0 {
            return String::new();
        }
        self.format.lock().unwrap().clone()
    }
    pub async fn pause(&self, paused: bool) -> Result<()> {
        let mut p = self.state.lock().await;
        self.control(&mut p, if paused { "pause 1" } else { "pause 0" })
            .await?;
        drop(p);
        self.observe().await
    }
    pub async fn seek(&self, position: u64) -> Result<()> {
        let mut p = self.state.lock().await;
        let command = format!("seekcur {:.3}", position as f64 / 1000.0);
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            match self.control(&mut p, &command).await {
                Ok(()) => break,
                Err(error)
                    if error
                        .downcast_ref::<CommandFailure>()
                        .is_some_and(|failure| failure.0.ends_with("{seekcur} Not seekable"))
                        && Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Err(error) => return Err(error),
            }
        }
        drop(p);
        self.observe().await
    }
    pub async fn volume(&self, volume: u8) -> Result<()> {
        let mut p = self.state.lock().await;
        self.control(&mut p, &format!("setvol {volume}")).await?;
        Ok(())
    }
    pub async fn mixer_volume(&self) -> Option<u8> {
        let mut p = self.state.lock().await;
        p.current.as_ref()?;
        status_volume(&fields(&p.wire.command("status").await.ok()?))
    }
    async fn control(&self, p: &mut PlayerState, command: &str) -> Result<()> {
        self.ensure_connected(p).await?;
        match p.wire.command(command).await {
            Err(error) if disconnected(&error) => {
                self.ensure_connected(p).await?;
                p.wire.command(command).await?;
                Ok(())
            }
            result => result.map(|_| ()),
        }
    }
    pub async fn stop(&self) -> Result<()> {
        let mut p = self.state.lock().await;
        self.generation.store(0, Ordering::Relaxed);
        let needs_stop = p.current.take().is_some() || p.lease.is_some();
        p.observed = false;
        p.ended = true;
        // A previously released local player must not make Spotify playback
        // depend on an idle MPD connection that is no longer needed.
        if !needs_stop {
            return Ok(());
        }
        match self.stop_inner(&mut p).await {
            Err(error) if disconnected(&error) => {
                p.wire = Wire::open(&self.settings)
                    .await
                    .context("Reconnect MPD to stop local playback")?;
                // Cleanup is idempotent: check output ownership again in case
                // the first attempt moved it before the connection was lost.
                self.stop_inner(&mut p).await
            }
            result => result,
        }
    }
    async fn release(&self, p: &mut PlayerState, lease: &Lease) -> Result<()> {
        p.wire.enter(&lease.origin).await?;
        if Self::move_output(&mut p.wire, &lease.name).await? {
            let reply = p.wire.command("outputs").await?;
            let output = outputs(&reply)
                .into_iter()
                .find(|o| o.get("outputname") == Some(&lease.name))
                .context("MPD output return failed")?;
            if !lease.enabled
                && let Some(id) = output.get("outputid")
            {
                p.wire.command(&format!("disableoutput {id}")).await?;
            }
            if let Some(volume) = lease.volume
                && let Err(error) = p.wire.command(&format!("setvol {volume}")).await
                && !mixer_unavailable(&error)
            {
                return Err(error);
            }
        } else {
            // There is nothing left to return. Keeping the lease would block
            // both players until its file was deleted by hand.
            log::warn!("MPD output {:?} no longer exists", lease.name);
        }
        self.forget_lease(p).await;
        Ok(())
    }
    async fn stop_inner(&self, p: &mut PlayerState) -> Result<()> {
        let exists = p.wire.has_player_partition().await?;
        if exists {
            p.wire.enter(PARTITION).await?;
            p.wire.command("stop").await?;
        }
        if let Some(lease) = p.lease.clone() {
            self.release(p, &lease).await?;
        }
        if exists {
            p.wire.enter(PARTITION).await?;
        }
        Ok(())
    }
    pub async fn shutdown(&self) {
        if let Err(error) = self.stop().await {
            log::warn!("returning the MPD output: {error:#}");
        }
        self.done.send_replace(true);
    }
    pub fn diagnostics(&self) -> String {
        format!(
            "mpd_connected: {}\nmpd_partition: {PARTITION}\n",
            u8::from(!self.invalid())
        )
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.done.send_replace(true);
    }
}

#[cfg(test)]
pub(super) mod tests;
