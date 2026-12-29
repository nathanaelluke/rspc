use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::SystemTime};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(default)]
pub struct PlaylistExclusions {
    pub exclude_folders: Vec<String>,
    pub exclude_playlists: Vec<String>,
}

impl PlaylistExclusions {
    pub fn folder(&self, id: &str, name: &str, path: &str) -> bool {
        self.exclude_folders.iter().any(|rule| {
            if let Some(folder) = rule.strip_prefix("spotify:folder:") {
                folder == id
            } else {
                same_name(rule, name) || same_name(rule, path)
            }
        })
    }
    pub fn playlist(&self, uri: &str, name: &str) -> bool {
        self.exclude_playlists.iter().any(|rule| {
            if rule.starts_with("spotify:playlist:") {
                rule == uri
            } else {
                same_name(rule, name)
            }
        })
    }
}

/// Names on Spotify can have spaces at the end that nobody sees.
fn same_name(a: &str, b: &str) -> bool {
    let lower = |name: &str| name.to_lowercase();
    lower(a).split_whitespace().eq(lower(b).split_whitespace())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Config {
    spotify: SpotifySettings,
    mpd: MpdSettings,
    gx: GxSettings,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SpotifySettings {
    exclude_folders: Vec<String>,
    exclude_playlists: Vec<String>,
    crossfade: Option<u8>,
    backend: SpotifyBackend,
    device_name: Option<String>,
    cache_size_mb: Option<u32>,
    exclusive_output: bool,
    audio_device: Option<String>,
    normalization: Option<Normalization>,
}

/// Which playback engine to use for Spotify tracks.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
pub enum SpotifyBackend {
    /// Use Spotify Soloist when installed and configured; otherwise use in-process librespot.
    #[default]
    Auto,
    /// Require Spotify Soloist.
    Soloist,
    /// Always use in-process librespot-playback.
    Librespot,
}

/// Loudness normalization applied to Spotify tracks.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub enum Normalization {
    Off,
    Quiet,
    Normal,
    Loud,
}

/// Startup options for the unified audio engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerSettings {
    pub backend: SpotifyBackend,
    pub device_name: String,
    pub cache_size_mb: u32,
    pub exclusive_output: bool,
    pub audio_device: Option<String>,
    pub normalization: Option<Normalization>,
}
impl PlayerSettings {
    /// Whether two configurations launch Soloist with identical arguments.
    pub fn same_soloist_config(&self, other: &Self) -> bool {
        self.device_name == other.device_name
            && self.cache_size_mb == other.cache_size_mb
            && self.exclusive_output == other.exclusive_output
            && self.audio_device == other.audio_device
            && self.normalization == other.normalization
    }
}
impl Default for PlayerSettings {
    fn default() -> Self {
        Self {
            backend: SpotifyBackend::Auto,
            device_name: "rspc".into(),
            cache_size_mb: 256,
            exclusive_output: false,
            audio_device: None,
            normalization: None,
        }
    }
}
impl From<&SpotifySettings> for PlayerSettings {
    fn from(config: &SpotifySettings) -> Self {
        let device_name = config
            .device_name
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("rspc")
            .to_owned();
        let audio_device = config
            .audio_device
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        Self {
            backend: config.backend,
            device_name,
            cache_size_mb: match config.cache_size_mb {
                Some(0) => 0,
                Some(mb) => mb.max(100),
                None => 256,
            },
            exclusive_output: config.exclusive_output,
            audio_device,
            normalization: config.normalization,
        }
    }
}

/// How to reach the optional MPD server for local library browsing and playlists.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MpdSettings {
    pub address: Option<String>,
    pub password: Option<String>,
    /// Local library root, discovered from MPD or mpd.conf for local servers.
    pub music_directory: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GxSettings {
    /// Songs to add when the Songs box is empty.
    pub songs: usize,
    /// Whether to store listening history, which separates new songs from known ones.
    pub listening_history: bool,
}
impl Default for GxSettings {
    fn default() -> Self {
        Self {
            songs: 5,
            listening_history: true,
        }
    }
}

/// How the galaxy of GX is divided.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
pub enum GxView {
    #[default]
    Genre,
    Released,
    Plays,
    Listeners,
}

/// The options of the interface in the same file.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub volume_step: u8,
    pub gx: GxUiSettings,
}
impl Default for UiSettings {
    fn default() -> Self {
        Self {
            volume_step: 5,
            gx: GxUiSettings::default(),
        }
    }
}
impl UiSettings {
    pub fn read(path: &std::path::Path) -> Result<Self> {
        let error = || format!("read the config {}", path.display());
        parse_settings(&std::fs::read_to_string(path).with_context(error)?).with_context(error)
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default)]
pub struct GxUiSettings {
    pub songs: usize,
    pub view: GxView,
    /// 0 keeps the galaxy still.
    pub rotation_speed: f64,
}
impl Default for GxUiSettings {
    fn default() -> Self {
        Self {
            songs: 5,
            view: GxView::default(),
            rotation_speed: 1.0,
        }
    }
}

/// The longest overlap that Spotify offers.
pub const MAX_CROSSFADE: u8 = 12;

/// The modification time and size of the config file seen last.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum FileStamp {
    #[default]
    Unchecked,
    Missing,
    Modified(SystemTime, u64),
}

/// Which daemon settings changed on a config reload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SettingsChanges {
    pub rules: bool,
    pub mpd: bool,
    pub player: bool,
}

#[cfg(test)]
impl SettingsChanges {
    pub fn any(self) -> bool {
        self.rules || self.mpd || self.player
    }
}

/// The part of the config that the engine uses.
#[derive(Default)]
pub struct Settings {
    path: Option<PathBuf>,
    seen: FileStamp,
    pub rules: PlaylistExclusions,
    /// Crossfade in seconds (0..=12), applied locally in the shared audio mixer.
    pub crossfade: Option<u8>,
    pub gx: GxSettings,
    /// Used when the audio engine opens.
    pub player: PlayerSettings,
    /// Used when the engine starts.
    pub mpd: MpdSettings,
}
impl Settings {
    pub fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }
    pub fn configure(&mut self, path: Option<PathBuf>) -> Result<()> {
        self.path = path;
        self.seen = FileStamp::Unchecked;
        self.refresh().map(|_| ())
    }
    pub fn refresh(&mut self) -> Result<SettingsChanges> {
        let Some(path) = &self.path else {
            return Ok(SettingsChanges::default());
        };
        let metadata =
            std::fs::metadata(path).with_context(|| format!("read rspc config {}", path.display()));
        // Report each problem once instead of on every check. The rules in use
        // stay in force until the file changes to something readable.
        let stamp = metadata
            .as_ref()
            .ok()
            .and_then(|file| Some(FileStamp::Modified(file.modified().ok()?, file.len())))
            .unwrap_or(FileStamp::Missing);
        if std::mem::replace(&mut self.seen, stamp) == stamp {
            return Ok(SettingsChanges::default());
        }
        metadata?;
        let text = std::fs::read_to_string(path)?;
        let config: Config =
            parse(&text).with_context(|| format!("read settings from {}", path.display()))?;
        let next_player = PlayerSettings::from(&config.spotify);
        let player_changed = next_player != self.player;
        self.player = next_player;
        self.gx = config.gx;
        let mpd_changed = config.mpd != self.mpd;
        self.mpd = config.mpd;
        let rules = PlaylistExclusions {
            exclude_folders: config.spotify.exclude_folders,
            exclude_playlists: config.spotify.exclude_playlists,
        };
        let rules_changed = rules != self.rules;
        self.rules = rules;
        self.crossfade = config
            .spotify
            .crossfade
            .map(|seconds| seconds.min(MAX_CROSSFADE));
        Ok(SettingsChanges {
            rules: rules_changed,
            mpd: mpd_changed,
            player: player_changed,
        })
    }
}

fn parse(text: &str) -> ron::error::SpannedResult<Config> {
    parse_settings(text)
}

fn deserializer(text: &str) -> ron::error::SpannedResult<ron::de::Deserializer<'_>> {
    // `crossfade: 6` should not need an extension at the top of the file.
    let options =
        ron::Options::default().with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME);
    ron::de::Deserializer::from_str_with_options(text, &options)
}
pub(crate) fn parse_settings<T: serde::de::DeserializeOwned>(
    text: &str,
) -> ron::error::SpannedResult<T> {
    let mut de = deserializer(text)?;
    let value = T::deserialize(&mut de).map_err(|err| de.span_error(err))?;
    // Match the interface's handling of legacy files with trailing text.
    if de.end().is_err() {
        log::warn!("Ignoring everything after the end of the config");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_ignores_trailing_text_after_valid_value() {
        let config =
            parse(r#"(spotify: (crossfade: 4), mpd: (address: "/tmp/music.sock")) ) leftover"#)
                .unwrap();
        assert_eq!(config.spotify.crossfade, Some(4));
        assert_eq!(config.mpd.address.as_deref(), Some("/tmp/music.sock"));
        assert!(parse("(spotify: (crossfade: 4) leftover").is_err());
    }
    #[test]
    fn exclusions_match_names_paths_and_uris() {
        let rules = PlaylistExclusions {
            exclude_folders: vec![
                "archive".into(),
                "Music/Old".into(),
                "spotify:folder:AbC".into(),
            ],
            exclude_playlists: vec!["Old Mix".into(), "spotify:playlist:XyZ".into()],
        };
        assert!(rules.folder("a", "ARCHIVE", "Parent/ARCHIVE"));
        assert!(rules.folder("b", "Old", "Music/Old"));
        assert!(!rules.folder("b", "Old", "Other/Old"));
        assert!(rules.folder("AbC", "Renamed", "Renamed"));
        assert!(!rules.folder("abc", "Renamed", "Renamed"));
        assert!(rules.playlist("spotify:playlist:other", "old mix"));
        assert!(rules.playlist("spotify:playlist:other", "Old\u{a0} Mix "));
        assert!(!rules.playlist("spotify:playlist:other", "OldMix"));
        assert!(rules.playlist("spotify:playlist:XyZ", "Renamed"));
        assert!(!rules.playlist("spotify:playlist:xyz", "Renamed"));
    }
    #[test]
    fn spotify_options_can_share_an_existing_rmpc_config() {
        let config: Config = parse(r##"#![enable(implicit_some)]
#![enable(unwrap_newtypes)]
#![enable(unwrap_variant_newtypes)]
(address:"/tmp/mpd.sock",password:Some("fixture"),album_art:(method:Auto),
 tabs:[(name:"Queue",pane:Pane(Queue))],spotify:(exclude_folders:["archive"],exclude_playlists:["Old Mix"]))"##).unwrap();
        assert_eq!(config.spotify.exclude_folders, ["archive"]);
        assert_eq!(config.spotify.exclude_playlists, ["Old Mix"]);
        let defaults: Config = parse("(address: \"/tmp/mpd.sock\",)").unwrap();
        assert!(defaults.spotify.exclude_folders.is_empty());
        assert_eq!(defaults.spotify.crossfade, None);
    }
    #[test]
    fn a_broken_config_keeps_the_previous_rules() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ron");
        let write = |text: &str, second: u64| {
            std::fs::write(&path, text).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(second))
                .unwrap();
        };
        write("(spotify:(exclude_playlists:[\"Old Mix\"]))", 1);
        let mut settings = Settings::default();
        settings.configure(Some(path.clone())).unwrap();
        write("(spotify:(exclude_playlists:[\"Old", 2);
        assert!(settings.refresh().is_err());
        assert!(!settings.refresh().unwrap().any());
        assert!(settings.rules.playlist("", "Old Mix"));
        write("()", 3);
        assert!(settings.refresh().unwrap().rules);
        assert!(!settings.rules.playlist("", "Old Mix"));
        std::fs::remove_file(&path).unwrap();
        assert!(settings.refresh().is_err());
        assert!(!settings.refresh().unwrap().any());
    }
    #[test]
    fn the_player_local_music_and_gx_can_be_set_up() {
        let read = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.ron");
            std::fs::write(&path, text).unwrap();
            let mut settings = Settings::default();
            settings.configure(Some(path)).unwrap();
            settings
        };
        let usual = read("()");
        assert_eq!(usual.player, PlayerSettings::default());
        assert_eq!(usual.mpd, MpdSettings::default());
        assert_eq!(usual.gx, GxSettings::default());
        let chosen = read(
            r#"(
                spotify: (
                    device_name: "Desk", audio_device: "alsa_output.usb",
                    exclusive_output: true, normalization: Quiet, cache_size_mb: 20,
                ),
                mpd: (address: "~/mpd.sock", output: "Speakers"),
                gx: (songs: 12, listening_history: false, view: Released, rotation_speed: 0.5),
            )"#,
        );
        assert_eq!(
            chosen.player,
            PlayerSettings {
                backend: SpotifyBackend::Auto,
                device_name: "Desk".into(),
                cache_size_mb: 100,
                exclusive_output: true,
                audio_device: Some("alsa_output.usb".into()),
                normalization: Some(Normalization::Quiet),
            }
        );
        assert_eq!(chosen.mpd.address.as_deref(), Some("~/mpd.sock"));
        assert_eq!(chosen.mpd.password, None);
        assert_eq!((chosen.gx.songs, chosen.gx.listening_history), (12, false));
        let blank = read("(spotify:(audio_device:\" \"))").player;
        assert_eq!(blank, PlayerSettings::default());
    }
    #[test]
    fn the_overlap_between_songs_is_read_and_limited() {
        for (text, expected) in [
            ("(spotify:(crossfade:6))", Some(6)),
            ("(spotify:(crossfade:Some(0)))", Some(0)),
            ("(spotify:(crossfade:None))", None),
            ("(spotify:(crossfade:90))", Some(12)),
            ("()", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.ron");
            std::fs::write(&path, text).unwrap();
            let mut settings = Settings::default();
            settings.configure(Some(path)).unwrap();
            assert_eq!(settings.crossfade, expected, "{text}");
        }
    }
}
