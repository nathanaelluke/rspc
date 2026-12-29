//! Reading and searching MPD's library and playlists.
use super::{
    DEFAULT_BINARY_LIMIT, MAX_ARTWORK_CHUNK, ROOT, Settings, quote,
    wire::{CommandFailure, Wire, disconnected, fields, tracks},
};
use crate::config::MpdSettings;
use crate::daemon::catalog::Contents;
use crate::model::TrackInfo;
use crate::playback::{AudioEvent, AudioUpdate, Backend};
use anyhow::{Context, Result, bail, ensure};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, mpsc, watch};

enum WirePayload<'a> {
    Single(&'a str),
    Batch(&'a [String]),
}

#[derive(Default)]
struct UpdateTracker {
    job: Option<u32>,
    watching: bool,
    seq: u64,
}

pub struct Library {
    pub(super) settings: parking_lot::Mutex<Settings>,
    pub(super) wire: Mutex<Option<Wire>>,
    pub(super) cached: Mutex<Option<(Instant, Arc<Vec<TrackInfo>>)>>,
    pub(super) unavailable: Mutex<Option<Instant>>,
    pub(super) discovered_music_dir: parking_lot::Mutex<Option<PathBuf>>,
    update: parking_lot::Mutex<UpdateTracker>,
    pub(super) done: watch::Sender<bool>,
    pub(super) reload: watch::Sender<u64>,
}
impl Library {
    pub fn new() -> Self {
        Self::with_settings(Settings::none())
    }
    /// Use the MPD server from the config. Returns whether the connection settings changed.
    pub fn configure(&self, config: &MpdSettings, config_file: Option<&Path>) -> bool {
        let next = Settings::discover(config, config_file);
        let mut current = self.settings.lock();
        let changed = current.address != next.address
            || current.password != next.password
            || current.music_directory != next.music_directory;
        *current = next;
        if changed {
            *self.discovered_music_dir.lock() = None;
        }
        changed
    }
    pub fn settings(&self) -> Settings {
        self.settings.lock().clone()
    }
    /// Active MPD database update job id, when known via the idle watcher.
    pub fn updating_db(&self) -> Option<u32> {
        self.update.lock().job
    }
    /// Trigger an MPD `update` or `rescan` and track its job until MPD reports completion.
    /// Returns `(job_id, tracked_by_watcher)`.
    pub async fn start_update(&self, command: &str) -> Result<(u32, bool)> {
        let seq_before = self.update.lock().seq;
        let reply = self.write(command).await?;
        let job = fields(&reply)
            .get("updating_db")
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(1);
        let mut tracker = self.update.lock();
        if tracker.watching {
            if tracker.seq == seq_before {
                tracker.job = Some(job);
            }
            Ok((job, true))
        } else {
            Ok((job, false))
        }
    }
    pub async fn is_connected(&self) -> bool {
        if self.settings.lock().address.is_empty() {
            return false;
        }
        tokio::time::timeout(Duration::from_millis(500), self.request("ping"))
            .await
            .is_ok_and(|res| res.is_ok())
    }
    /// Resolve MPD's music directory: explicit config, MPD `config` command
    /// (Unix sockets), or local `mpd.conf` (`music_directory "..."`).
    pub async fn music_directory(&self) -> Option<PathBuf> {
        self.music_directory_with(super::discover_mpd_conf_music_dir())
            .await
    }
    pub(super) async fn music_directory_with(
        &self,
        fallback: impl Future<Output = Option<PathBuf>>,
    ) -> Option<PathBuf> {
        let settings = self.settings();
        if let Some(dir) = settings.music_directory {
            return Some(dir);
        }
        if !super::local_mpd(&settings.address) {
            return None;
        }
        if let Some(dir) = self.discovered_music_dir.lock().clone() {
            return Some(dir);
        }
        let (dir, cache) = match self.request("config").await {
            Ok(reply) => match fields(&reply).remove("music_directory") {
                Some(path) => (super::local_music_dir(&path)?, true),
                None => (fallback.await?, false),
            },
            Err(error) => {
                // A guessed root is temporary unless MPD explicitly refuses config.
                // Inspect only the command's own ACK. Connection setup wraps
                // authentication errors, including ACKs with no command name.
                let refused = (*error)
                    .downcast_ref::<CommandFailure>()
                    .is_some_and(CommandFailure::config_unavailable);
                (fallback.await?, refused)
            }
        };
        let current = self.settings.lock();
        if current.address != settings.address
            || current.password != settings.password
            || current.music_directory.is_some()
        {
            return current.music_directory.clone();
        }
        if cache {
            *self.discovered_music_dir.lock() = Some(dir.clone());
        }
        Some(dir)
    }
    /// Drop the cached MPD socket and library cache after MPD settings change.
    pub async fn reset_connection(&self) {
        self.wire.lock().await.take();
        *self.discovered_music_dir.lock() = None;
        self.invalidate().await;
        self.reload.send_modify(|n| *n = n.wrapping_add(1));
    }
    #[cfg(test)]
    pub fn set_address(&self, address: String) {
        self.settings.lock().address = address;
    }
    pub(super) fn with_settings(settings: Settings) -> Self {
        let (done, _) = watch::channel(false);
        let (reload, _) = watch::channel(0);
        Self {
            settings: parking_lot::Mutex::new(settings),
            wire: Mutex::new(None),
            cached: Mutex::new(None),
            unavailable: Mutex::new(None),
            discovered_music_dir: parking_lot::Mutex::new(None),
            update: parking_lot::Mutex::new(UpdateTracker::default()),
            done,
            reload,
        }
    }
    pub fn watch(self: &Arc<Self>, tx: mpsc::UnboundedSender<AudioUpdate>) {
        let weak = Arc::downgrade(self);
        let mut done = self.done.subscribe();
        let mut reload = self.reload.subscribe();
        tokio::spawn(async move {
            while let Some(settings) = weak.upgrade().map(|library| library.settings()) {
                let mut reloaded = false;
                let connection = tokio::select! {
                    _ = done.changed() => break,
                    _ = reload.changed() => {
                        reloaded = true;
                        Err(anyhow::anyhow!("reloaded"))
                    }
                    connection = Wire::open(&settings) => connection,
                };
                if reloaded {
                    continue;
                }
                if let Ok(mut wire) = connection {
                    if let Some(library) = weak.upgrade() {
                        library.update.lock().watching = true;
                    } else {
                        return;
                    }
                    loop {
                        let response = async {
                            wire.stream
                                .write_all(b"idle database stored_playlist update\n")
                                .await?;
                            wire.stream.flush().await?;
                            wire.response().await
                        };
                        let response = tokio::select! {
                            _ = done.changed() => {
                                if let Some(library) = weak.upgrade() {
                                    let mut tracker = library.update.lock();
                                    tracker.watching = false;
                                    tracker.job = None;
                                    tracker.seq = tracker.seq.wrapping_add(1);
                                }
                                return;
                            }
                            _ = reload.changed() => {
                                reloaded = true;
                                break;
                            }
                            response = response => response,
                        };
                        let Ok(response) = response else {
                            break;
                        };
                        // Saving a playlist does not change the files, and
                        // loading them again would reset what is on screen.
                        let text = String::from_utf8_lossy(&response);
                        let saw_update = text.lines().any(|line| line == "changed: update");
                        let files =
                            saw_update || text.lines().any(|line| line == "changed: database");
                        let mut connection_broken = false;
                        let update_job = if saw_update {
                            let status = async {
                                wire.stream.write_all(b"status\n").await?;
                                wire.stream.flush().await?;
                                wire.response().await
                            };
                            match status.await {
                                Ok(reply) => fields(&reply)
                                    .get("updating_db")
                                    .and_then(|value| value.parse::<u32>().ok()),
                                Err(_) => {
                                    connection_broken = true;
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        let Some(library) = weak.upgrade() else {
                            return;
                        };
                        if saw_update {
                            let mut tracker = library.update.lock();
                            tracker.job = update_job;
                            tracker.seq = tracker.seq.wrapping_add(1);
                        }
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
                        if connection_broken {
                            break;
                        }
                    }
                    if let Some(library) = weak.upgrade() {
                        let mut tracker = library.update.lock();
                        tracker.watching = false;
                        tracker.job = None;
                        tracker.seq = tracker.seq.wrapping_add(1);
                    }
                }
                if reloaded {
                    continue;
                }
                tokio::select! {
                    _ = done.changed() => break,
                    _ = reload.changed() => continue,
                    _ = tokio::time::sleep(Duration::from_secs(10)) => {}
                }
            }
        });
    }
    pub async fn request(&self, command: &str) -> Result<Vec<u8>> {
        self.request_inner(command, None, true).await
    }
    /// Send a non-idempotent command to MPD. Probes the cached connection
    /// first and never replays the command if the socket drops mid-flight.
    pub async fn write(&self, command: &str) -> Result<Vec<u8>> {
        self.request_inner(command, None, false).await
    }
    /// Send a non-idempotent batch of commands in one MPD `command_list`.
    pub async fn write_batch(&self, commands: &[String]) -> Result<Vec<u8>> {
        self.send_wire(WirePayload::Batch(commands), None, false)
            .await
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
            true,
        )
        .await
    }
    pub(super) async fn request_inner(
        &self,
        command: &str,
        binary_limit: Option<usize>,
        read_only: bool,
    ) -> Result<Vec<u8>> {
        self.send_wire(WirePayload::Single(command), binary_limit, read_only)
            .await
    }
    async fn send_wire(
        &self,
        payload: WirePayload<'_>,
        binary_limit: Option<usize>,
        read_only: bool,
    ) -> Result<Vec<u8>> {
        let mut slot = self.wire.lock().await;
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
            let wire = match slot.as_mut() {
                Some(wire) => wire,
                None => slot.insert(
                    Wire::open(&self.settings())
                        .await
                        .context("MPD does not answer. Check mpd.address in rspc's config")?,
                ),
            };
            let result = async {
                if let Some(limit) = binary_limit {
                    wire.set_binary_limit(limit).await?;
                }
                match payload {
                    WirePayload::Single(command) => wire.command(command).await,
                    WirePayload::Batch(commands) => wire.command_list(commands).await,
                }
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
                        "the connection to MPD broke during the change. Check whether it was made before you try again: {error:#}"
                    ));
                }
            }
            return result;
        }
    }

    /// Atomically replace an MPD playlist using a single `command_list` without
    /// creating or deleting MPD partitions.
    pub(super) async fn replace_playlist(&self, name: &str, paths: Vec<String>) -> Result<()> {
        let mut commands = Vec::with_capacity(paths.len() + 1);
        commands.push(format!("playlistclear {name}"));
        for path in paths {
            commands.push(format!("playlistadd {name} {path}"));
        }
        self.write_batch(&commands).await?;
        Ok(())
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
            bail!("MPD does not answer");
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
    pub async fn browse(&self, path: &str, recursive: bool) -> Result<Contents> {
        let command = if recursive { "listallinfo" } else { "lsinfo" };
        let reply = self.request(&format!("{command} {}", quote(path)?)).await?;
        let directories = String::from_utf8_lossy(&reply)
            .lines()
            .filter_map(|l| l.strip_prefix("directory: ").map(|p| format!("{ROOT}/{p}")))
            .collect();
        Ok(Contents {
            directories,
            songs: tracks(&reply),
        })
    }
    pub async fn resolve(&self, uri: &str) -> Result<Vec<TrackInfo>> {
        let file = uri.strip_prefix("mpd:").unwrap_or(uri);
        ensure!(!file.is_empty(), "no file given");
        if file.starts_with('/')
            || file.starts_with("file://")
            || file.starts_with("http://")
            || file.starts_with("https://")
        {
            let path = if file.starts_with("file://") {
                url::Url::parse(file)?
                    .to_file_path()
                    .map_err(|_| anyhow::anyhow!("this is not the address of a file"))?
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
                    "this is not a local audio file"
                );
            }
            if path.starts_with('/') {
                if let Some(track) = self.describe(&path).await {
                    return Ok(vec![track]);
                }
                let probe_path = PathBuf::from(&path);
                if let Ok(Some(track)) = tokio::task::spawn_blocking(move || {
                    crate::audio::probe_local_track(&probe_path)
                })
                .await
                {
                    return Ok(vec![track]);
                }
            }
            return Ok(tracks(format!("file: {path}\n").as_bytes()));
        }
        let reply = self
            .request(&format!("listallinfo {}", quote(file)?))
            .await?;
        let found = tracks(&reply);
        ensure!(
            !found.is_empty(),
            "MPD has no songs there. Its library may need an update"
        );
        Ok(found)
    }
    /// What MPD knows about a file, which it only tells through a Unix socket.
    /// A file from its library gets the name it has there.
    pub(super) async fn describe(&self, path: &str) -> Option<TrackInfo> {
        let reply = self
            .request(&format!("lsinfo {}", quote(path).ok()?))
            .await
            .ok()?;
        let track = tracks(&reply).into_iter().next()?;
        let root = self.music_directory().await;
        let known = root
            .as_deref()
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
}
impl Drop for Library {
    fn drop(&mut self) {
        self.done.send_replace(true);
    }
}
