//! Read-only MPD library browser and playlist adapter for the shared queue.
mod library;
mod playlists;
mod wire;

use crate::config::MpdSettings;
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub use library::Library;
#[cfg(test)]
pub use wire::tracks;

const ROOT: &str = "Local Files";
pub const PLAYLISTS: &str = "Local Playlists/";
/// Large enough to list several hundred thousand songs.
const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;
pub(super) const DEFAULT_BINARY_LIMIT: usize = 8192;
pub(super) const MAX_ARTWORK_CHUNK: usize = 1024 * 1024;

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub address: String,
    password: Option<String>,
    #[serde(skip)]
    pub music_directory: Option<PathBuf>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            address: "127.0.0.1:6600".into(),
            password: None,
            music_directory: None,
        }
    }
}
impl Settings {
    fn none() -> Self {
        Self {
            address: String::new(),
            ..Self::default()
        }
    }
    /// Precedence: environment variables, rspc config, fallback rmpc config.
    fn discover(config: &MpdSettings, config_file: Option<&Path>) -> Self {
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
            music_directory: std::env::var("RSPC_MPD_MUSIC_DIR").ok(),
        });
        if let Some(path) = value.address.strip_prefix("~/")
            && let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty())
        {
            value.address = PathBuf::from(home)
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
            self.password = None;
            self.address.clone_from(address);
        }
        if chosen.password.is_some() {
            self.password.clone_from(&chosen.password);
        }
        if let Some(dir) = &chosen.music_directory {
            let expanded = if let Some(rest) = dir.strip_prefix("~/")
                && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
            {
                PathBuf::from(home).join(rest)
            } else {
                PathBuf::from(dir)
            };
            self.music_directory = Some(expanded);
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
fn playlist_uri(uri: &str) -> String {
    let file = uri.strip_prefix("mpd:").unwrap_or(uri);
    if file.starts_with('/') {
        format!("file://{file}")
    } else {
        file.to_owned()
    }
}
#[cfg(test)]
pub(super) mod tests;
