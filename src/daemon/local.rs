//! MPD library reads and an isolated single-track player for the shared queue.
mod library;
mod player;
mod wire;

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

pub use library::Library;
pub use player::Player;
pub use wire::tracks;
use wire::*;

pub const ROOT: &str = "Local Files";
pub const PLAYLISTS: &str = "Local Playlists/";
const PARTITION: &str = "rspc";
/// Large enough to list several hundred thousand songs.
const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;
pub(super) const DEFAULT_BINARY_LIMIT: usize = 8192;
pub(super) const MAX_ARTWORK_CHUNK: usize = 1024 * 1024;

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub address: String,
    password: Option<String>,
    /// Name of the output to use. Only set in rspc's own config.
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
pub fn playlist_uri(uri: &str) -> String {
    let file = uri.strip_prefix("mpd:").unwrap_or(uri);
    // playlistadd treats bare absolute paths as database directories.
    // MPD reads the path after file:// literally, without percent-decoding.
    if file.starts_with('/') {
        format!("file://{file}")
    } else {
        file.to_owned()
    }
}
#[cfg(test)]
pub(super) mod tests;
