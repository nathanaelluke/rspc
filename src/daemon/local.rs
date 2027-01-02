//! The user's own music, from an MPD server. Its player is not used.
pub(super) mod playlists;
#[cfg(test)]
mod tests;
mod wire;

use super::{catalog::Contents, protocol::words};
use crate::{config::MpdSettings, model::TrackInfo};
use anyhow::{Context, Result, anyhow, bail, ensure};
use parking_lot::Mutex;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use wire::{Refused, Reply, Wire, songs};

pub const PLAYLISTS: &str = "Local Playlists/";

type Songs = Arc<Vec<TrackInfo>>;

/// Without an address there is no MPD.
#[derive(Default)]
pub struct Library {
    settings: Mutex<MpdSettings>,
    wire: tokio::sync::Mutex<Option<Wire>>,
    /// All songs and when they were loaded. There are none if that failed.
    songs: tokio::sync::Mutex<Option<(Instant, Option<Songs>)>>,
    music_directory: Mutex<Option<PathBuf>>,
    reload: watch::Sender<()>,
}

fn with_home(path: &str) -> String {
    match (path.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}/{rest}"),
        _ => path.to_owned(),
    }
}

/// Whether the server is on this computer, so that its files are as well.
fn is_here(address: &str) -> bool {
    let host = address.rsplit_once(':').map_or("", |(host, _)| host);
    address.starts_with('/') || ["localhost", "127.0.0.1", "[::1]"].contains(&host)
}

/// MPD only tells its folder through a Unix socket.
fn configured_music_directory() -> Option<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let config = crate::paths::xdg("XDG_CONFIG_HOME", ".config").join("mpd/mpd.conf");
    let others = [
        format!("{home}/.mpdconf"),
        format!("{home}/.mpd/mpd.conf"),
        "/etc/mpd.conf".into(),
    ];
    let mut files = [config].into_iter().chain(others.map(PathBuf::from));
    let text = files.find_map(|file| std::fs::read_to_string(file).ok())?;
    music_directory_in(&text)
}
fn music_directory_in(config: &str) -> Option<String> {
    config
        .lines()
        .find_map(|line| match words(line).ok()?.as_slice() {
            [key, path, ..] if key == "music_directory" => Some(path.clone()),
            _ => None,
        })
}

pub fn quote(text: &str) -> Result<String> {
    ensure!(!text.contains(['\n', '\r', '\0']), "invalid MPD argument");
    let text = text.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{text}\""))
}

impl Library {
    /// Use the MPD server from the config.
    pub async fn configure(&self, config: &MpdSettings) {
        let variable = |name| std::env::var(name).ok();
        let address = variable("RSPC_MPD_ADDRESS").or_else(|| config.address.clone());
        *self.settings.lock() = MpdSettings {
            address: Some(with_home(address.as_deref().unwrap_or("127.0.0.1:6600"))),
            password: variable("RSPC_MPD_PASSWORD").or_else(|| config.password.clone()),
            music_directory: config.music_directory.clone(),
        };
        self.wire.lock().await.take();
        self.invalidate().await;
        self.reload.send_replace(());
    }
    pub fn is_configured(&self) -> bool {
        self.settings.lock().address.is_some()
    }
    pub async fn is_connected(&self) -> bool {
        let ping = tokio::time::timeout(Duration::from_millis(500), self.read("ping"));
        ping.await.is_ok_and(|reply| reply.is_ok())
    }

    /// Where the files of MPD's library are on this computer.
    pub async fn music_directory(&self) -> Option<PathBuf> {
        let settings = self.settings.lock().clone();
        if let Some(directory) = &settings.music_directory {
            return Some(with_home(directory).into());
        }
        if !is_here(&settings.address?) {
            return None;
        }
        if let Some(directory) = &*self.music_directory.lock() {
            return Some(directory.clone());
        }
        let told = self.read("config").await;
        let told = told
            .ok()
            .and_then(|reply| reply.field("music_directory").map(PathBuf::from));
        if told.is_some() {
            self.music_directory.lock().clone_from(&told);
        }
        let directory = told.or_else(|| Some(with_home(&configured_music_directory()?).into()));
        // It can also be the address of another computer.
        directory.filter(|directory| directory.is_absolute())
    }

    /// Call `changed` when files or playlists change. The former is true if files
    /// did.
    pub async fn watch(&self, changed: impl Fn(bool)) {
        let mut reload = self.reload.subscribe();
        loop {
            let watch = async {
                if let Err(error) = self.watch_connection(&changed).await {
                    log::debug!("MPD: {error:#}");
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
            };
            tokio::select! {
                () = watch => {}
                _ = reload.changed() => {}
            }
        }
    }
    async fn watch_connection(&self, changed: &impl Fn(bool)) -> Result<()> {
        let settings = self.settings.lock().clone();
        let mut wire = Wire::open(&settings).await?;
        loop {
            wire.send(&["idle database stored_playlist"]).await?;
            let reply = wire.receive().await?;
            // Saving a playlist does not change the files, and loading them again
            // would reset what is on screen.
            let files = reply.text.contains("changed: database");
            if files {
                self.invalidate().await;
            }
            changed(files);
        }
    }

    pub(super) async fn read(&self, command: &str) -> Result<Reply> {
        self.run(&[command], true).await
    }
    /// Run commands that change something, all of them or none.
    async fn write(&self, commands: &[String]) -> Result<()> {
        let mut lines: Vec<_> = commands.iter().map(String::as_str).collect();
        if lines.len() > 1 {
            lines.insert(0, "command_list_begin");
            lines.push("command_list_end");
        }
        self.run(&lines, false).await.map(|_| ())
    }
    async fn run(&self, lines: &[&str], again: bool) -> Result<Reply> {
        let mut slot = self.wire.lock().await;
        // Nothing is in the slot meanwhile, so that a cancelled command leaves no
        // connection with a late reply.
        let mut old = slot.take();
        // MPD closes unused connections. Check that before a change, because it
        // must not be sent twice.
        if !again
            && let Some(wire) = &mut old
            && wire.run(&["ping"]).await.is_err()
        {
            old = None;
        }
        loop {
            let reused = old.is_some();
            let mut wire = match old.take() {
                Some(wire) => wire,
                None => {
                    let settings = self.settings.lock().clone();
                    let wire = Wire::open(&settings).await;
                    wire.context("MPD does not answer. Check mpd.address in rspc's config")?
                }
            };
            let reply = wire.run(lines).await;
            match &reply {
                Err(error) if !error.is::<Refused>() => {
                    if again && reused {
                        continue;
                    }
                    ensure!(
                        again,
                        "the connection to MPD broke during the change. Check whether it was made before you try again: {error:#}"
                    );
                }
                _ => *slot = Some(wire),
            }
            return reply;
        }
    }

    /// Let MPD look for changed files, if there is an MPD.
    pub async fn update(&self, command: &str) -> Result<()> {
        match self.write(&[command.to_owned()]).await {
            Err(error) if !error.is::<Refused>() => {
                log::debug!("MPD could not update: {error:#}");
                Ok(())
            }
            result => result,
        }
    }
    pub async fn invalidate(&self) {
        self.songs.lock().await.take();
        self.music_directory.lock().take();
    }

    pub async fn all(&self) -> Result<Songs> {
        let mut cached = self.songs.lock().await;
        match &*cached {
            Some((at, Some(songs))) if at.elapsed().as_secs() < 30 => return Ok(Arc::clone(songs)),
            Some((at, None)) if at.elapsed().as_secs() < 5 => bail!("MPD does not answer"),
            _ => {}
        }
        let reply = self.read("listallinfo").await;
        let songs = reply.map(|reply| Arc::new(songs(&reply.text)));
        *cached = Some((Instant::now(), songs.as_ref().ok().cloned()));
        songs
    }
    pub async fn browse(&self, path: &str) -> Result<Contents> {
        let reply = self.read(&format!("lsinfo {}", quote(path)?)).await?.text;
        let folders = reply
            .lines()
            .filter_map(|line| line.strip_prefix("directory: "));
        Ok(Contents {
            directories: folders.map(|path| format!("Local Files/{path}")).collect(),
            songs: songs(&reply),
        })
    }
    /// All songs below a path, which can also be a file.
    pub async fn files_in(&self, path: &str) -> Result<Vec<TrackInfo>> {
        let reply = self.read(&format!("listallinfo {}", quote(path)?)).await?;
        Ok(songs(&reply.text))
    }

    pub async fn resolve(&self, uri: &str) -> Result<Vec<TrackInfo>> {
        let file = uri.strip_prefix("mpd:").unwrap_or(uri);
        // This becomes a line of its own, even if a URL hides a line break.
        let bare = |file: &str| quote(file).map(|_| songs(&format!("file: {file}\n")));
        if file.starts_with("http://") || file.starts_with("https://") {
            return bare(file);
        }
        let path = if file.starts_with("file://") {
            let path = url::Url::parse(file)?.to_file_path();
            path.map_err(|()| anyhow!("this is not the address of a file"))?
        } else {
            PathBuf::from(file)
        };
        if !path.is_absolute() {
            let found = self.files_in(file).await?;
            ensure!(
                !found.is_empty(),
                "MPD has no songs there. Its library may need an update"
            );
            return Ok(found);
        }
        ensure!(path.is_file(), "this is not a local audio file");
        // A file from the library gets the name it has there.
        let root = self.music_directory().await;
        let known = root
            .as_deref()
            .and_then(|root| path.strip_prefix(root).ok()?.to_str());
        if let Some(known) = known
            && let Ok(found) = self.files_in(known).await
            && !found.is_empty()
        {
            return Ok(found);
        }
        let name = path.to_string_lossy().into_owned();
        let probe = move || crate::audio::info(&path);
        match tokio::task::spawn_blocking(probe).await? {
            Some(song) => quote(&name).map(|_| vec![song]),
            None => bare(&name),
        }
    }

    pub async fn cover(&self, file: &str) -> Result<Vec<u8>> {
        for command in ["albumart", "readpicture"] {
            match self.read_cover(command, file).await {
                Ok(cover) if !cover.is_empty() => return Ok(cover),
                _ => {}
            }
        }
        let root = self.music_directory().await.unwrap_or_default();
        let path = root.join(Path::new(file));
        let cover = move || {
            // yt-dlp puts the picture next to the song.
            let pictures = ["webp", "jpg", "png"].map(|kind| path.with_extension(kind));
            let picture = || pictures.iter().find_map(|file| std::fs::read(file).ok());
            crate::audio::cover(&path).or_else(picture)
        };
        let cover = tokio::task::spawn_blocking(cover).await?;
        cover.context("this song has no cover")
    }
    async fn read_cover(&self, command: &str, file: &str) -> Result<Vec<u8>> {
        let mut cover = Vec::new();
        loop {
            let command = format!("{command} {} {}", quote(file)?, cover.len());
            let reply = self.read(&command).await?;
            let size: usize = reply.field("size").unwrap_or("0").parse()?;
            let end = reply.binary.is_empty() || cover.len() + reply.binary.len() >= size;
            cover.extend(reply.binary);
            if end {
                return Ok(cover);
            }
        }
    }
}
