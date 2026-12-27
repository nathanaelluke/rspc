use anyhow::{Context, Result};
use serde::Deserialize;
use std::{path::PathBuf, time::SystemTime};

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Hash)]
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
    device_name: Option<String>,
    audio_device: Option<String>,
    exclusive_output: bool,
    normalization: Option<Normalization>,
    cache_size_mb: Option<u32>,
}

/// How loud Spotify's player makes songs, so that all sound alike.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub enum Normalization {
    Off,
    Quiet,
    Normal,
    Loud,
}

/// What Spotify's player is started with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerSettings {
    pub device_name: String,
    pub audio_device: Option<String>,
    pub exclusive_output: bool,
    /// Without it, the player keeps the last choice.
    pub normalization: Option<Normalization>,
    /// Megabytes, or 0 for no limit.
    pub cache_size_mb: u32,
}
impl Default for PlayerSettings {
    fn default() -> Self {
        Self {
            device_name: "rspc".into(),
            audio_device: None,
            exclusive_output: false,
            normalization: None,
            cache_size_mb: 256,
        }
    }
}
impl From<&SpotifySettings> for PlayerSettings {
    fn from(config: &SpotifySettings) -> Self {
        let text = |text: &Option<String>| {
            let text = text.as_deref().unwrap_or_default().trim();
            (!text.is_empty()).then(|| text.to_owned())
        };
        let usual = Self::default();
        Self {
            device_name: text(&config.device_name).unwrap_or(usual.device_name),
            audio_device: text(&config.audio_device),
            exclusive_output: config.exclusive_output,
            normalization: config.normalization,
            // The player refuses to start with less.
            cache_size_mb: match config.cache_size_mb {
                Some(0) => 0,
                Some(size) => size.max(100),
                None => usual.cache_size_mb,
            },
        }
    }
}

/// How to reach the MPD server that plays local music.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MpdSettings {
    pub address: Option<String>,
    pub password: Option<String>,
    pub output: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GxSettings {
    /// How many songs to add while the box is empty.
    pub songs: usize,
    /// Remember what was played, to tell new songs from known ones.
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

/// The longest overlap that Spotify offers.
pub const MAX_CROSSFADE: u8 = 12;

/// The part of the config that the engine uses.
#[derive(Default)]
pub struct Settings {
    path: Option<PathBuf>,
    /// The version of the file seen last, whether or not it could be used.
    seen: Option<Option<SystemTime>>,
    pub rules: PlaylistExclusions,
    /// Seconds that songs overlap. Without it, Spotify's own setting stays.
    pub crossfade: Option<u8>,
    pub gx: GxSettings,
    /// Used when Spotify's player starts.
    pub player: PlayerSettings,
    /// Used when the engine starts.
    pub mpd: MpdSettings,
}
impl Settings {
    pub fn configure(&mut self, path: Option<PathBuf>) -> Result<()> {
        self.path = path;
        self.seen = None;
        self.refresh().map(|_| ())
    }
    pub fn refresh(&mut self) -> Result<bool> {
        let Some(path) = &self.path else {
            return Ok(false);
        };
        let metadata =
            std::fs::metadata(path).with_context(|| format!("read rspc config {}", path.display()));
        // Report each problem once instead of on every check. The rules in use
        // stay in force until the file changes to something readable.
        let modified = metadata.as_ref().ok().and_then(|file| file.modified().ok());
        if self.seen.replace(modified) == Some(modified) {
            return Ok(false);
        }
        metadata?;
        let text = std::fs::read_to_string(path)?;
        let config: Config =
            parse(&text).with_context(|| format!("read settings from {}", path.display()))?;
        self.player = PlayerSettings::from(&config.spotify);
        self.gx = config.gx;
        self.mpd = config.mpd;
        let rules = PlaylistExclusions {
            exclude_folders: config.spotify.exclude_folders,
            exclude_playlists: config.spotify.exclude_playlists,
        };
        let changed = rules != self.rules;
        self.rules = rules;
        self.crossfade = config
            .spotify
            .crossfade
            .map(|seconds| seconds.min(MAX_CROSSFADE));
        Ok(changed)
    }
}

fn parse(text: &str) -> ron::error::SpannedResult<Config> {
    parse_settings(text)
}

pub(crate) fn parse_settings<T: serde::de::DeserializeOwned>(
    text: &str,
) -> ron::error::SpannedResult<T> {
    // `crossfade: 6` should not need an extension at the top of the file.
    let options =
        ron::Options::default().with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME);
    let mut de = ron::de::Deserializer::from_str_with_options(text, &options)?;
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
    fn trailing_text_is_ignored_only_after_a_complete_config() {
        let config =
            parse(r#"(spotify: (crossfade: 4), mpd: (address: "/tmp/music.sock")) ) leftover"#)
                .unwrap();
        assert_eq!(config.spotify.crossfade, Some(4));
        assert_eq!(config.mpd.address.as_deref(), Some("/tmp/music.sock"));
        assert!(parse("(spotify: (crossfade: 4) leftover").is_err());
    }
    #[test]
    fn exclusions_match_names_paths_and_stable_spotify_uris() {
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
    fn a_broken_config_is_reported_once_and_keeps_the_previous_rules() {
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
        assert!(!settings.refresh().unwrap());
        assert!(settings.rules.playlist("", "Old Mix"));
        write("()", 3);
        assert!(settings.refresh().unwrap());
        assert!(!settings.rules.playlist("", "Old Mix"));
        std::fs::remove_file(&path).unwrap();
        assert!(settings.refresh().is_err());
        assert!(!settings.refresh().unwrap());
    }
    #[test]
    fn original_rmpc_example_needs_no_spotify_section() {
        let config: Config =
            parse(include_str!("../crates/rspc-ui/assets/example_config.ron")).unwrap();
        assert!(config.spotify.exclude_folders.is_empty());
        assert!(config.spotify.exclude_playlists.is_empty());
    }
    #[test]
    fn website_examples_set_the_documented_daemon_options() {
        let mut checked = 0;
        for page in [
            include_str!("../website/src/content/docs/configuration/index.mdx"),
            include_str!("../website/src/content/docs/configuration/spotify.mdx"),
            include_str!("../website/src/content/docs/guides/local-music.mdx"),
            include_str!("../website/src/content/docs/guides/youtube.mdx"),
        ] {
            for block in page.split("```ron\n").skip(1) {
                let example = block.split_once("```").unwrap().0.trim();
                if !["spotify: (", "mpd: (", "gx: ("]
                    .iter()
                    .any(|s| example.contains(s))
                {
                    continue;
                }
                let file = if example.starts_with('(') {
                    example.to_owned()
                } else {
                    format!("({example})")
                };
                let config = parse(&format!(
                    "#![enable(implicit_some, unwrap_newtypes, unwrap_variant_newtypes)]\n{file}"
                ))
                .unwrap_or_else(|e| panic!("{e}\n{example}"));
                if example.contains("mpd: (") {
                    assert_eq!(
                        config.mpd.address.as_deref(),
                        Some("~/.local/share/mpd/socket")
                    );
                    if example.contains("output:") {
                        assert_eq!(config.mpd.output.as_deref(), Some("Speakers"));
                        assert_eq!(config.mpd.password.as_deref(), Some("secret"));
                    }
                } else if example.contains("gx: (") {
                    assert_eq!(config.gx.songs, 5);
                    assert!(config.gx.listening_history);
                } else if example.contains("device_name:") {
                    let player = PlayerSettings::from(&config.spotify);
                    assert_eq!(player.device_name, "Living room");
                    assert_eq!(
                        player.audio_device.as_deref(),
                        Some("alsa_output.usb-DAC-00.analog-stereo")
                    );
                    assert!(!player.exclusive_output);
                    assert_eq!(player.normalization, Some(Normalization::Normal));
                    assert_eq!(player.cache_size_mb, 256);
                } else {
                    assert_eq!(config.spotify.crossfade, Some(6));
                    if example.starts_with('(') {
                        assert_eq!(config.spotify.exclude_folders, ["archive"]);
                        assert_eq!(config.spotify.exclude_playlists, ["Old Mix"]);
                        assert_eq!(config.spotify.normalization, Some(Normalization::Normal));
                    }
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 7, "check any new or removed daemon examples");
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
                device_name: "Desk".into(),
                audio_device: Some("alsa_output.usb".into()),
                exclusive_output: true,
                normalization: Some(Normalization::Quiet),
                cache_size_mb: 100,
            }
        );
        assert_eq!(chosen.mpd.address.as_deref(), Some("~/mpd.sock"));
        assert_eq!(chosen.mpd.password, None);
        assert_eq!(chosen.mpd.output.as_deref(), Some("Speakers"));
        assert_eq!((chosen.gx.songs, chosen.gx.listening_history), (12, false));
        let blank = read("(spotify:(device_name:\" \",cache_size_mb:0))").player;
        assert_eq!(
            (blank.device_name.as_str(), blank.cache_size_mb),
            ("rspc", 0)
        );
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
