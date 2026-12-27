//! Playback settings that outlive the daemon. They sit beside the queue in a
//! file of their own, so a volume change does not rewrite a long queue.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Whether playback stops after a song, or removes it from the queue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "u8", into = "u8")]
pub enum Mode {
    #[default]
    Off,
    On,
    /// Only for one song.
    Oneshot,
}
impl From<u8> for Mode {
    fn from(number: u8) -> Self {
        match number {
            0 => Self::Off,
            1 => Self::On,
            _ => Self::Oneshot,
        }
    }
}
impl From<Mode> for u8 {
    fn from(mode: Mode) -> Self {
        mode as Self
    }
}
impl From<bool> for Mode {
    fn from(on: bool) -> Self {
        if on { Self::On } else { Self::Off }
    }
}
/// As in MPD's protocol.
impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Off => "0",
            Self::On => "1",
            Self::Oneshot => "oneshot",
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub repeat: bool,
    pub random: bool,
    pub single: Mode,
    /// Unset until a player reports a volume or the user sets one.
    pub volume: Option<u8>,
    /// The volume was last used with MPD, which may have been turned down since.
    pub mpd_volume: bool,
}

pub fn path(queue: &Path) -> PathBuf {
    queue.with_extension("options.json")
}

impl Options {
    pub fn load(path: &Path) -> Self {
        let options: Self = crate::paths::read_json_or_default(path);
        Self {
            volume: options.volume.map(|volume| volume.min(100)),
            ..options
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
            single: Mode::Oneshot,
            volume: Some(30),
            mpd_volume: true,
        };
        options.save(&file).unwrap();
        assert_eq!(Options::load(&file), options);
        std::fs::write(&file, "{\"repeat\":true,\"volume\":250,\"single\":9}").unwrap();
        assert_eq!(Options::load(&file).volume, Some(100));
        assert_eq!(Options::load(&file).single, Mode::Oneshot);
        std::fs::write(&file, "{\"repeat\":tr").unwrap();
        assert_eq!(Options::load(&file), Options::default());
    }
}
