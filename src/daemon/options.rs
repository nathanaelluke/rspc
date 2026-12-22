//! Playback settings that outlive the daemon. They sit beside the queue in a
//! file of their own, so a volume change does not rewrite a long queue.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub repeat: bool,
    pub random: bool,
    pub single: u8,
    /// Absent until a player in use reports a volume or the user sets one.
    pub volume: Option<u8>,
    /// The volume was last used with MPD, which keeps the current level itself.
    pub mpd_volume: bool,
}

pub fn path(queue: &Path) -> PathBuf {
    queue.with_extension("options.json")
}

impl Options {
    /// Settings are a convenience, so an unusable file only costs the defaults.
    pub fn load(path: &Path) -> Self {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                if !matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) {
                    log::warn!("could not read playback settings: {error}");
                }
                return Self::default();
            }
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(options) => Self {
                single: options.single.min(2),
                volume: options.volume.map(|volume| volume.min(100)),
                ..options
            },
            Err(error) => {
                log::warn!("ignoring unreadable playback settings: {error}");
                Self::default()
            }
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        crate::paths::write_private_file_atomic(path, &serde_json::to_vec(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip_and_damage_falls_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&dir.path().join("queue.json"));
        assert_eq!(file.file_name().unwrap(), "queue.options.json");
        assert_eq!(Options::load(&file), Options::default());
        let options = Options {
            repeat: true,
            random: true,
            single: 2,
            volume: Some(30),
            mpd_volume: true,
        };
        options.save(&file).unwrap();
        assert_eq!(Options::load(&file), options);
        std::fs::write(&file, "{\"repeat\":true,\"volume\":250,\"single\":9}").unwrap();
        assert_eq!(Options::load(&file).volume, Some(100));
        assert_eq!(Options::load(&file).single, 2);
        std::fs::write(&file, "{\"repeat\":tr").unwrap();
        assert_eq!(Options::load(&file), Options::default());
    }
}
