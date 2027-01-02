use crate::gx::View;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{io::ErrorKind, path::PathBuf};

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

/// The config, with some of the options for Spotify.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Config<S: Default> {
    spotify: S,
    mpd: MpdSettings,
    gx: GxSettings,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Overlap {
    crossfade: Option<u8>,
}

/// How loud songs are made.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub enum Normalization {
    Off,
    Quiet,
    Normal,
    Loud,
}
impl Normalization {
    /// Decibels on top of what makes every song equally loud.
    pub fn pregain(self) -> Option<f32> {
        match self {
            Self::Off => None,
            Self::Quiet => Some(-3.0),
            Self::Normal => Some(0.0),
            Self::Loud => Some(3.0),
        }
    }
}

/// Startup options for the unified audio engine.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct PlayerSettings {
    pub device_name: String,
    pub cache_size_mb: u32,
    pub exclusive_output: bool,
    pub audio_device: Option<String>,
    pub normalization: Option<Normalization>,
}
impl Default for PlayerSettings {
    fn default() -> Self {
        Self {
            device_name: "rspc".into(),
            cache_size_mb: 256,
            exclusive_output: false,
            audio_device: None,
            normalization: None,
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

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(default)]
pub struct GxSettings {
    /// Songs to add when the Songs box is empty.
    pub songs: usize,
    /// Whether to store listening history, which separates new songs from known ones.
    pub listening_history: bool,
    pub view: View,
    /// 0 keeps the galaxy still.
    pub rotation_speed: f64,
}
impl Default for GxSettings {
    fn default() -> Self {
        Self {
            songs: 5,
            listening_history: true,
            view: View::default(),
            rotation_speed: 1.0,
        }
    }
}

/// Longest key-sequence timeout, in milliseconds.
pub const MAX_VIM_TIMEOUT: u64 = 60_000;
/// Largest scroll margin, in rows.
pub const MAX_SCROLL_OFF: usize = 1_000;

/// Options with the names and meanings that Vim has for them.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VimSettings {
    /// Show the number of each row.
    pub number: bool,
    /// Show how far away each row is from the cursor.
    pub relative_number: bool,
    /// Rows to keep visible above and below the cursor.
    pub scroll_off: usize,
    /// Go on at the other end when a search reaches one.
    pub wrap_scan: bool,
    pub ignore_case: bool,
    /// Uppercase letters in a search make it case-sensitive.
    pub smart_case: bool,
    /// Go to the first match while typing.
    pub incremental_search: bool,
    pub highlight_search: bool,
    /// Milliseconds to wait for another key if there is a longer shortcut.
    #[serde(alias = "timeoutlen", alias = "timeout_len")]
    pub timeout: u64,
    /// Whether copied songs also go to the clipboard, as links.
    pub clipboard: bool,
    /// Show the row of the cursor in the corner.
    pub ruler: bool,
}
impl VimSettings {
    pub fn clamped(mut self) -> Self {
        self.timeout = self.timeout.min(MAX_VIM_TIMEOUT);
        self.scroll_off = self.scroll_off.min(MAX_SCROLL_OFF);
        self
    }
}
impl Default for VimSettings {
    fn default() -> Self {
        Self {
            number: false,
            relative_number: false,
            scroll_off: 0,
            wrap_scan: true,
            ignore_case: true,
            smart_case: false,
            incremental_search: true,
            highlight_search: true,
            timeout: 500,
            clipboard: false,
            ruler: false,
        }
    }
}

/// The options of the interface in the same file.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub volume_step: u8,
    /// Read separately, so that a mistake in it does not matter to the rest.
    pub keybinds: Option<Box<ron::value::RawValue>>,
    pub gx: GxSettings,
    pub vim: VimSettings,
}
impl Default for UiSettings {
    fn default() -> Self {
        Self {
            volume_step: 5,
            keybinds: None,
            gx: GxSettings::default(),
            vim: VimSettings::default(),
        }
    }
}
impl UiSettings {
    pub fn read(path: &std::path::Path) -> Result<Self> {
        let error = || format!("read the config {}", path.display());
        let mut settings: Self =
            parse(&std::fs::read_to_string(path).with_context(error)?).with_context(error)?;
        settings.vim = settings.vim.clamped();
        Ok(settings)
    }
}

/// The longest overlap that Spotify offers.
pub const MAX_CROSSFADE: u8 = 12;

/// Which daemon settings changed on a config reload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SettingsChanges {
    pub rules: bool,
    pub mpd: bool,
    pub player: bool,
}

/// The part of the config that the engine uses.
#[derive(Default)]
pub struct Settings {
    /// Where the config is. Nothing is read without a path.
    pub path: Option<PathBuf>,
    /// The text of the file, or why it could not be read.
    seen: Option<Result<String, ErrorKind>>,
    pub rules: PlaylistExclusions,
    /// The seconds for which songs overlap.
    pub crossfade: u8,
    pub gx: GxSettings,
    /// Used when the audio engine opens.
    pub player: PlayerSettings,
    /// Used when the engine starts.
    pub mpd: MpdSettings,
}
impl Settings {
    pub fn refresh(&mut self) -> Result<SettingsChanges> {
        let Some(path) = &self.path else {
            return Ok(SettingsChanges::default());
        };
        let read = std::fs::read_to_string(path);
        // Report each problem once instead of on every check. The settings in use
        // stay until the file changes to something readable.
        let seen = Some(read.as_ref().map(String::clone).map_err(|e| e.kind()));
        if self.seen == seen {
            return Ok(SettingsChanges::default());
        }
        self.seen = seen;
        let problem = || format!("read the config {}", path.display());
        let text = read.with_context(problem)?;
        let config: Config<PlaylistExclusions> = parse(&text).with_context(problem)?;
        let mut player = parse::<Config<PlayerSettings>>(&text)?.spotify;
        let blank = |text: &str| text.trim().is_empty();
        if blank(&player.device_name) {
            player.device_name = "rspc".into();
        }
        player.audio_device = player.audio_device.filter(|name| !blank(name));
        if player.cache_size_mb > 0 {
            player.cache_size_mb = player.cache_size_mb.max(100);
        }
        let crossfade = parse::<Config<Overlap>>(&text)?.spotify.crossfade;
        self.crossfade = crossfade.unwrap_or(0).min(MAX_CROSSFADE);
        self.gx = config.gx;
        Ok(SettingsChanges {
            rules: std::mem::replace(&mut self.rules, config.spotify) != self.rules,
            mpd: std::mem::replace(&mut self.mpd, config.mpd) != self.mpd,
            player: std::mem::replace(&mut self.player, player) != self.player,
        })
    }
}

fn parse<T: DeserializeOwned>(text: &str) -> ron::error::SpannedResult<T> {
    // `crossfade: 6` should not need an extension at the top of the file.
    let options =
        ron::Options::default().with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME);
    let mut de = ron::de::Deserializer::from_str_with_options(text, &options)?;
    let value = T::deserialize(&mut de).map_err(|err| de.span_error(err))?;
    // Old files may have trailing text.
    if de.end().is_err() {
        log::warn!("Ignoring everything after the end of the config");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn settings_at(path: &std::path::Path) -> Settings {
        Settings {
            path: Some(path.to_owned()),
            ..Default::default()
        }
    }
    #[test]
    fn config_ignores_trailing_text_after_valid_value() {
        let config: Config<Overlap> =
            parse(r#"(spotify: (crossfade: 4), mpd: (address: "/tmp/music.sock")) ) leftover"#)
                .unwrap();
        assert_eq!(config.spotify.crossfade, Some(4));
        assert_eq!(config.mpd.address.as_deref(), Some("/tmp/music.sock"));
        assert!(parse::<Config<Overlap>>("(spotify: (crossfade: 4) leftover").is_err());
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
    fn old_configs_still_load() {
        let config: Config<PlaylistExclusions> = parse(r##"#![enable(implicit_some)]
#![enable(unwrap_newtypes)]
#![enable(unwrap_variant_newtypes)]
(address:"/tmp/mpd.sock",password:Some("fixture"),album_art:(method:Auto),
 tabs:[(name:"Queue",pane:Pane(Queue))],spotify:(exclude_folders:["archive"],exclude_playlists:["Old Mix"]))"##).unwrap();
        assert_eq!(config.spotify.exclude_folders, ["archive"]);
        assert_eq!(config.spotify.exclude_playlists, ["Old Mix"]);
    }
    #[test]
    fn a_broken_config_keeps_the_previous_rules() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ron");
        let write = |text: &str| std::fs::write(&path, text).unwrap();
        write("(spotify:(exclude_playlists:[\"Old Mix\"]))");
        let mut settings = settings_at(&path);
        settings.refresh().unwrap();
        write("(spotify:(exclude_playlists:[\"Old");
        assert!(settings.refresh().is_err());
        assert_eq!(settings.refresh().unwrap(), SettingsChanges::default());
        assert!(settings.rules.playlist("", "Old Mix"));
        write("()");
        assert!(settings.refresh().unwrap().rules);
        assert!(!settings.rules.playlist("", "Old Mix"));
        std::fs::remove_file(&path).unwrap();
        assert!(settings.refresh().is_err());
        assert_eq!(settings.refresh().unwrap(), SettingsChanges::default());
    }
    #[test]
    fn the_player_local_music_and_gx_can_be_set_up() {
        let read = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.ron");
            std::fs::write(&path, text).unwrap();
            let mut settings = settings_at(&path);
            settings.refresh().unwrap();
            settings
        };
        let usual = read("()");
        assert_eq!(usual.player, PlayerSettings::default());
        assert_eq!(usual.mpd, MpdSettings::default());
        assert_eq!(usual.gx, GxSettings::default());
        let chosen = read(
            r#"(
                spotify: (
                    backend: Librespot, device_name: "Desk", audio_device: "alsa_output.usb",
                    exclusive_output: true, normalization: Quiet, cache_size_mb: 20,
                ),
                mpd: (address: "~/mpd.sock", output: "Speakers"),
                gx: (songs: 12, listening_history: false, view: Released, rotation_speed: 0.5),
            )"#,
        );
        assert_eq!(
            chosen.player,
            PlayerSettings {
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
            ("(spotify:(crossfade:6))", 6),
            ("(spotify:(crossfade:Some(3)))", 3),
            ("(spotify:(crossfade:None))", 0),
            ("(spotify:(crossfade:90))", 12),
            ("()", 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.ron");
            std::fs::write(&path, text).unwrap();
            let mut settings = settings_at(&path);
            settings.refresh().unwrap();
            assert_eq!(settings.crossfade, expected, "{text}");
        }
    }
    #[test]
    fn vim_settings_load_aliases_and_clamp_extremes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.ron");
        std::fs::write(
            &path,
            "(vim: (number: true, timeoutlen: 999999999, scroll_off: 50000))",
        )
        .unwrap();
        let ui = UiSettings::read(&path).unwrap();
        assert!(ui.vim.number);
        assert_eq!(ui.vim.timeout, MAX_VIM_TIMEOUT);
        assert_eq!(ui.vim.scroll_off, MAX_SCROLL_OFF);
    }
}
