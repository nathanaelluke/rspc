//! Reading and searching MPD's library and playlists.
use super::{
    DEFAULT_BINARY_LIMIT, MAX_ARTWORK_CHUNK, ROOT, Settings, quote,
    wire::{Wire, disconnected, fields, tracks},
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

pub struct Library {
    pub(super) settings: parking_lot::Mutex<Settings>,
    pub(super) wire: Mutex<Option<Wire>>,
    pub(super) cached: Mutex<Option<(Instant, Arc<Vec<TrackInfo>>)>>,
    pub(super) unavailable: Mutex<Option<Instant>>,
    pub(super) discovered_music_dir: parking_lot::Mutex<Option<PathBuf>>,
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
    pub async fn is_connected(&self) -> bool {
        if self.settings.lock().address.is_empty() {
            return false;
        }
        self.request("ping").await.is_ok()
    }
    /// Resolve MPD's music directory (configured explicitly or queried via Unix socket `config`).
    pub async fn music_directory(&self) -> Option<PathBuf> {
        if let Some(dir) = self.settings.lock().music_directory.clone() {
            return Some(dir);
        }
        if let Some(dir) = self.discovered_music_dir.lock().clone() {
            return Some(dir);
        }
        let reply = self.request("config").await.ok()?;
        let dir = fields(&reply)
            .remove("music_directory")
            .map(PathBuf::from)?;
        *self.discovered_music_dir.lock() = Some(dir.clone());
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
            if slot.is_none() {
                *slot = Some(
                    Wire::open(&self.settings())
                        .await
                        .context("MPD does not answer. Check mpd.address in rspc's config")?,
                );
            }
            let wire = slot.as_mut().unwrap();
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

    pub(super) async fn replace_playlist(&self, name: &str, paths: Vec<String>) -> Result<()> {
        let partition = quote(&format!("rspc-save-{}", uuid::Uuid::new_v4().simple()))?;
        let mut wire = Wire::open(&self.settings()).await?;
        let result = async {
            wire.command(&format!("newpartition {partition}")).await?;
            wire.command(&format!("partition {partition}")).await?;
            if paths.len() == 1 {
                wire.command(&format!("add {}", paths[0])).await?;
            } else if !paths.is_empty() {
                let adds: Vec<_> = paths.iter().map(|path| format!("add {path}")).collect();
                wire.command_list(&adds).await?;
            }
            match wire.command(&format!("save {name} replace")).await {
                Err(error) if disconnected(&error) => Err(error.context(
                    "the connection to MPD broke while saving the playlist. Check it before you try again",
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
}
impl Drop for Library {
    fn drop(&mut self) {
        self.done.send_replace(true);
    }
}
