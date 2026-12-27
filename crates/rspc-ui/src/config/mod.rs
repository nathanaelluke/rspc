use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use address::MpdPassword;
use album_art::{AlbumArtConfig, AlbumArtConfigFile, ImageMethodFile};
use anyhow::Result;
use artists::{Artists, ArtistsFile};
use cava::{Cava, CavaFile};
use cli::{Args, OnOff, OnOffOneshot};
use gx::Gx;
use itertools::Itertools;
use search::SearchFile;
use serde::{Deserialize, Serialize};
use sort_mode::{SortMode, SortModeFile, SortOptions};
use tabs::{PaneType, Tabs, TabsFile, validate_tabs};
use theme::properties::{SongProperty, SongPropertyFile};
use utils::tilde_expand;

pub mod address;
pub mod album_art;
pub mod artists;
pub mod cava;
pub mod cli;
pub mod cli_config;
mod defaults;
pub mod gx;
pub mod keys;
mod search;
pub mod sort_mode;
pub mod tabs;
pub mod theme;

pub use address::MpdAddress;
pub use search::{FilterKindFile, Search};

use self::{
    keys::{KeyConfig, KeyConfigFile},
    theme::{ConfigColor, UiConfig},
};
use crate::{
    config::{
        tabs::{SizedPaneOrSplit, Tab, TabName},
        utils::{expand_dir, tilde_expand_path},
    },
    shared::{duration_format::DurationFormat, lrc::LrcOffset, terminal::TERMINAL},
    tmux,
};

const DEFAULT_MPD_READ_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_MPD_WRITE_TIMEOUT_MS: u64 = 5_000;

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub struct Config {
    pub address: MpdAddress,
    pub password: Option<MpdPassword>,
    pub cache_dir: Option<PathBuf>,
    pub lyrics_dir: Option<String>,
    pub lyrics_offset: LrcOffset,
    pub enable_lyrics_index: bool,
    pub enable_lyrics_hot_reload: bool,
    pub volume_step: u8,
    pub max_fps: u32,
    pub song_info_max_aspect_ratio: Option<f64>,
    pub modal_max_aspect_ratio: Option<f64>,
    pub scrolloff: usize,
    pub wrap_navigation: bool,
    pub keybinds: KeyConfig,
    pub normal_timeout_ms: u64,
    pub insert_timeout_ms: u64,
    pub enable_mouse: bool,
    pub scroll_amount: usize,
    pub enable_config_hot_reload: bool,
    pub status_update_interval_ms: Option<u64>,
    pub select_current_song_on_change: bool,
    pub center_current_song_on_change: bool,
    pub reflect_changes_to_playlist: bool,
    pub rewind_to_start_sec: Option<u64>,
    pub keep_state_on_song_change: bool,
    pub mpd_read_timeout: Duration,
    pub mpd_write_timeout: Duration,
    pub mpd_idle_read_timeout_ms: Option<Duration>,
    pub theme: UiConfig,
    pub theme_name: Option<String>,
    pub album_art: AlbumArtConfig,
    pub on_song_change: Option<Arc<Vec<String>>>,
    pub exec_on_song_change_at_start: bool,
    pub on_resize: Option<Arc<Vec<String>>>,
    pub search: Search,
    pub artists: Artists,
    pub tabs: Tabs,
    pub original_tabs_definition: TabsFile,
    pub active_panes: Vec<PaneType>,
    pub browser_song_sort: Arc<SortOptions>,
    pub show_playlists_in_browser: ShowPlaylistsMode,
    pub directories_sort: Arc<SortOptions>,
    pub cava: Cava,
    pub gx: Gx,
    pub auto_open_downloads: bool,
    pub duration_format: DurationFormat,
}

impl Default for Config {
    fn default() -> Self {
        ConfigFile::default()
            .into_config(UiConfig::default(), None, None, true)
            .expect("Default config should be valid")
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum ShowPlaylistsMode {
    All,
    None,
    #[default]
    NonRoot,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(derive_more::Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ConfigFile {
    pub address: String,
    #[debug(skip)]
    password: Option<String>,
    cache_dir: Option<PathBuf>,
    lyrics_dir: Option<String>,
    lyrics_offset_ms: i64,
    enable_lyrics_index: bool,
    enable_lyrics_hot_reload: bool,
    pub theme: Option<String>,
    volume_step: u8,
    pub max_fps: u32,
    pub song_info_max_aspect_ratio: Option<f64>,
    pub modal_max_aspect_ratio: Option<f64>,
    scrolloff: usize,
    wrap_navigation: bool,
    status_update_interval_ms: Option<u64>,
    select_current_song_on_change: bool,
    center_current_song_on_change: bool,
    reflect_changes_to_playlist: bool,
    rewind_to_start_sec: Option<u64>,
    keep_state_on_song_change: bool,
    mpd_read_timeout_ms: u64,
    mpd_write_timeout_ms: u64,
    mpd_idle_read_timeout_ms: Option<u64>,
    enable_mouse: bool,
    scroll_amount: usize,
    pub enable_config_hot_reload: bool,
    keybinds: KeyConfigFile,
    pub normal_timeout_ms: u64,
    pub insert_timeout_ms: u64,
    // Deprecated
    image_method: Option<ImageMethodFile>,
    album_art_max_size_px: Size,
    pub album_art: AlbumArtConfigFile,
    on_song_change: Option<Vec<String>>,
    exec_on_song_change_at_start: bool,
    on_resize: Option<Vec<String>>,
    search: SearchFile,
    artists: ArtistsFile,
    tabs: TabsFile,
    pub ignore_leading_the: bool,
    pub browser_song_sort: Vec<SongPropertyFile>,
    pub show_playlists_in_browser: ShowPlaylistsMode,
    pub directories_sort: SortModeFile,
    pub cava: CavaFile,
    pub gx: Gx,
    pub auto_open_downloads: bool,
    pub duration_format: String,
}

#[derive(Debug, Serialize, Deserialize, Copy, Clone, PartialEq, Eq)]
pub struct Size {
    pub width: u16,
    pub height: u16,
}

impl Default for Size {
    fn default() -> Self {
        Self {
            width: 1200,
            height: 1200,
        }
    }
}

impl Default for ConfigFile {
    fn default() -> Self {
        Self {
            address: String::from("127.0.0.1:6600"),
            keybinds: KeyConfigFile::default(),
            normal_timeout_ms: 1000,
            insert_timeout_ms: 1000,
            volume_step: 5,
            scrolloff: 0,
            status_update_interval_ms: Some(1000),
            mpd_write_timeout_ms: DEFAULT_MPD_WRITE_TIMEOUT_MS,
            mpd_read_timeout_ms: DEFAULT_MPD_READ_TIMEOUT_MS,
            mpd_idle_read_timeout_ms: None,
            max_fps: 30,
            song_info_max_aspect_ratio: Some(2.0),
            modal_max_aspect_ratio: Some(2.0),
            theme: None,
            cache_dir: None,
            lyrics_dir: None,
            lyrics_offset_ms: 0,
            enable_lyrics_index: true,
            enable_lyrics_hot_reload: false,
            image_method: None,
            select_current_song_on_change: false,
            center_current_song_on_change: false,
            album_art_max_size_px: Size::default(),
            album_art: AlbumArtConfigFile {
                disabled_protocols: vec!["http://".to_string(), "https://".to_string()],
                ..Default::default()
            },
            on_song_change: None,
            exec_on_song_change_at_start: false,
            on_resize: None,
            search: SearchFile::default(),
            tabs: TabsFile::default(),
            enable_mouse: true,
            scroll_amount: 1,
            enable_config_hot_reload: true,
            wrap_navigation: false,
            password: None,
            artists: ArtistsFile::default(),
            ignore_leading_the: false,
            browser_song_sort: defaults::default_song_sort(),
            directories_sort: SortModeFile::SortFormat {
                group_by_type: true,
                reverse: false,
            },
            rewind_to_start_sec: None,
            keep_state_on_song_change: true,
            reflect_changes_to_playlist: false,
            cava: CavaFile::default(),
            gx: Gx::default(),
            show_playlists_in_browser: ShowPlaylistsMode::default(),
            auto_open_downloads: true,
            duration_format: "%m:%S".to_string(),
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        validate_tabs(&self.theme.layout, &self.tabs)
    }

    pub fn calc_active_panes(
        tabs: &HashMap<TabName, Tab>,
        layout: &SizedPaneOrSplit,
    ) -> Vec<PaneType> {
        tabs.values()
            .flat_map(|tab| tab.panes.panes_iter().map(|pane| pane.pane.clone()))
            .chain(layout.panes_iter().map(|pane| pane.pane.clone()))
            .unique()
            .collect_vec()
    }

    pub fn default_cli(args: &mut Args) -> Config {
        ConfigFile::default()
            .into_config(
                UiConfig::default(),
                args.address.take(),
                args.password.take(),
                false,
            )
            .expect("Default config should always convert")
    }

    pub fn default_with_album_art_check() -> Result<Config> {
        ConfigFile::default().into_config(UiConfig::default(), None, None, false)
    }
}

impl ConfigFile {
    pub fn into_config(
        self,
        theme: UiConfig,
        address_cli: Option<String>,
        password_cli: Option<String>,
        skip_album_art_check: bool,
    ) -> Result<Config> {
        anyhow::ensure!(self.max_fps > 0, "max_fps must be greater than zero");
        for (setting, ratio) in [
            (
                "song_info_max_aspect_ratio",
                self.song_info_max_aspect_ratio,
            ),
            ("modal_max_aspect_ratio", self.modal_max_aspect_ratio),
        ] {
            anyhow::ensure!(
                ratio.is_none_or(|ratio| ratio.is_finite() && ratio > 0.0),
                "{setting} must be a finite positive number, or None"
            );
        }
        anyhow::ensure!(
            (0.0..=10.0).contains(&self.gx.rotation_speed),
            "gx.rotation_speed must be between 0 and 10"
        );
        let original_tabs_definition = self.tabs.clone();
        let tabs: Tabs = self
            .tabs
            .convert(&theme.components, &theme.border_symbol_sets)?;
        let active_panes = Config::calc_active_panes(&tabs.tabs, &theme.layout);

        let sort_options = |mode, group_by_type, reverse| SortOptions {
            mode,
            group_by_type,
            reverse,
            ignore_leading_the: self.ignore_leading_the,
            fold_case: true,
        };
        let song_sort = SortMode::Format(
            self.browser_song_sort
                .into_iter()
                .map(SongProperty::from)
                .collect_vec(),
        );
        let browser_song_sort = sort_options(song_sort.clone(), true, false);
        let directories_sort = match self.directories_sort {
            SortModeFile::Format {
                group_by_type,
                reverse,
            } => {
                let properties = theme
                    .browser_song_format
                    .0
                    .iter()
                    .flat_map(|prop| prop.kind.collect_properties())
                    .collect_vec();
                sort_options(SortMode::Format(properties), group_by_type, reverse)
            }
            SortModeFile::SortFormat {
                group_by_type,
                reverse,
            } => sort_options(song_sort, group_by_type, reverse),
            SortModeFile::ModifiedTime {
                group_by_type,
                reverse,
            } => sort_options(SortMode::ModifiedTime, group_by_type, reverse),
        };

        let (address, password) =
            MpdAddress::resolve(address_cli, password_cli, self.address, self.password);
        let album_art_method = self.album_art.method;
        let mut config = Config {
            theme_name: self.theme,
            cache_dir: self.cache_dir.map(|v| tilde_expand_path(&v)),
            lyrics_dir: self.lyrics_dir.map(|v| expand_dir(&v)),
            lyrics_offset: LrcOffset::from_millis(self.lyrics_offset_ms),
            enable_lyrics_index: self.enable_lyrics_index,
            enable_lyrics_hot_reload: self.enable_lyrics_hot_reload,
            tabs,
            original_tabs_definition,
            active_panes,
            address,
            password,
            volume_step: self.volume_step,
            max_fps: self.max_fps,
            song_info_max_aspect_ratio: self.song_info_max_aspect_ratio,
            modal_max_aspect_ratio: self.modal_max_aspect_ratio,
            scrolloff: self.scrolloff,
            wrap_navigation: self.wrap_navigation,
            status_update_interval_ms: self.status_update_interval_ms.map(|v| v.max(100)),
            mpd_read_timeout: Duration::from_millis(self.mpd_read_timeout_ms),
            mpd_write_timeout: Duration::from_millis(self.mpd_write_timeout_ms),
            mpd_idle_read_timeout_ms: self.mpd_idle_read_timeout_ms.map(Duration::from_millis),
            enable_mouse: self.enable_mouse,
            scroll_amount: self.scroll_amount,
            enable_config_hot_reload: self.enable_config_hot_reload,
            normal_timeout_ms: self.normal_timeout_ms,
            insert_timeout_ms: self.insert_timeout_ms,
            keybinds: self.keybinds.try_into()?,
            select_current_song_on_change: self.select_current_song_on_change,
            center_current_song_on_change: self.center_current_song_on_change,
            search: self.search.try_into()?,
            artists: self.artists.into(),
            album_art: self.album_art.into(),
            on_song_change: self.on_song_change.as_deref().map(expand_command),
            exec_on_song_change_at_start: self.exec_on_song_change_at_start,
            on_resize: self.on_resize.as_deref().map(expand_command),
            show_playlists_in_browser: self.show_playlists_in_browser,
            browser_song_sort: Arc::new(browser_song_sort),
            directories_sort: Arc::new(directories_sort),
            theme,
            rewind_to_start_sec: self.rewind_to_start_sec,
            keep_state_on_song_change: self.keep_state_on_song_change,
            reflect_changes_to_playlist: self.reflect_changes_to_playlist,
            cava: self.cava.into(),
            gx: self.gx,
            auto_open_downloads: self.auto_open_downloads,
            duration_format: DurationFormat::parse(&self.duration_format)?,
        };

        if skip_album_art_check {
            return Ok(config);
        }

        // Tmux before 3.3 does not have this option
        if tmux::is_inside_tmux() && !tmux::is_passthrough_enabled().unwrap_or_default() {
            tmux::enable_passthrough();
        }

        config.album_art.method =
            TERMINAL.resolve_image_backend(self.image_method.unwrap_or(album_art_method));

        Ok(config)
    }
}

fn expand_command(command: &[String]) -> Arc<Vec<String>> {
    Arc::new(
        command
            .iter()
            .map(|arg| tilde_expand(arg).into_owned())
            .collect_vec(),
    )
}

impl From<OnOff> for bool {
    fn from(value: OnOff) -> Self {
        match value {
            OnOff::On => true,
            OnOff::Off => false,
        }
    }
}

impl From<OnOffOneshot> for crate::mpd::commands::status::OnOffOneshot {
    fn from(value: OnOffOneshot) -> Self {
        match value {
            OnOffOneshot::On => crate::mpd::commands::status::OnOffOneshot::On,
            OnOffOneshot::Off => crate::mpd::commands::status::OnOffOneshot::Off,
            OnOffOneshot::Oneshot => crate::mpd::commands::status::OnOffOneshot::Oneshot,
        }
    }
}

pub mod utils {
    use std::{
        borrow::Cow,
        path::{MAIN_SEPARATOR, Path, PathBuf},
    };

    use crate::shared::env::ENV;

    pub fn tilde_expand_path(inp: &Path) -> PathBuf {
        let Ok(home) = ENV.var("HOME") else {
            return inp.to_owned();
        };
        let home = home.strip_suffix(MAIN_SEPARATOR).unwrap_or(home.as_ref());

        if let Ok(inp) = inp.strip_prefix("~") {
            if inp.as_os_str().is_empty() {
                return home.into();
            }

            return PathBuf::from(home.to_owned()).join(inp);
        }

        inp.to_path_buf()
    }

    pub fn tilde_expand(inp: &str) -> Cow<'_, str> {
        let Ok(home) = ENV.var("HOME") else {
            return Cow::Borrowed(inp);
        };
        let home = home.strip_suffix("/").unwrap_or(home.as_ref());

        if let Some(inp) = inp.strip_prefix('~') {
            if inp.is_empty() {
                return Cow::Owned(home.to_owned());
            }

            if inp.starts_with(MAIN_SEPARATOR) {
                return Cow::Owned(format!("{home}{inp}"));
            }
        }

        Cow::Borrowed(inp)
    }

    /// Like [`tilde_expand`], but always ends with a slash.
    pub fn expand_dir(dir: &str) -> String {
        let mut dir = tilde_expand(dir).into_owned();
        if !dir.ends_with('/') {
            dir.push('/');
        }
        dir
    }

    #[cfg(test)]
    mod tests {
        use std::path::PathBuf;

        use test_case::test_case;

        use super::tilde_expand;
        use crate::{config::utils::tilde_expand_path, shared::env::ENV};

        #[test_case("~", "/home/some_user")]
        #[test_case("~enene", "~enene")]
        #[test_case("~nope/", "~nope/")]
        #[test_case("~/yes", "/home/some_user/yes")]
        #[test_case("no/~/no", "no/~/no")]
        #[test_case("basic/path", "basic/path")]
        fn home_dir_present(input: &str, expected: &str) {
            ENV.set("HOME", "/home/some_user/");
            assert_eq!(tilde_expand(input), expected);
        }

        #[test_case("~", "~")]
        #[test_case("~/yes", "~/yes")]
        fn home_dir_not_present(input: &str, expected: &str) {
            assert_eq!(tilde_expand(input), expected);
        }

        #[test_case("~", "/home/some_user")]
        #[test_case("~enene", "~enene")]
        #[test_case("~nope/", "~nope/")]
        #[test_case("~/yes", "/home/some_user/yes")]
        #[test_case("no/~/no", "no/~/no")]
        #[test_case("basic/path", "basic/path")]
        fn home_dir_present_path(input: &str, expected: &str) {
            ENV.set("HOME", "/home/some_user/");

            let got = tilde_expand_path(&PathBuf::from(input));
            assert_eq!(got, PathBuf::from(expected));
        }

        #[test_case("~", "~")]
        #[test_case("~/yes", "~/yes")]
        fn home_dir_not_present_path(input: &str, expected: &str) {
            let got = tilde_expand_path(&PathBuf::from(input));
            assert_eq!(got, PathBuf::from(expected));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::config::{ConfigFile, theme::UiConfigFile};

    #[test]
    fn command_lines_keep_empty_quoted_arguments() {
        use crate::config::cli::{Args, Command, StickerCmd};

        let args = Args::parse_cli_line(r#"sticker set 'a b.mp3' my\ key """#).unwrap();

        assert_eq!(
            args.command,
            Some(Command::Sticker {
                cmd: StickerCmd::Set {
                    uri: "a b.mp3".to_owned(),
                    key: "my key".to_owned(),
                    value: String::new(),
                }
            })
        );
        for invalid in ["", "  ", "play \"1", "play '1", "play 1\\"] {
            assert!(Args::parse_cli_line(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn zero_fps_is_rejected_before_starting_the_render_loop() {
        let config = ConfigFile {
            max_fps: 0,
            ..Default::default()
        };
        assert!(
            config
                .into_config(super::UiConfig::default(), None, None, true)
                .unwrap_err()
                .to_string()
                .contains("max_fps")
        );
    }

    #[test]
    fn song_info_aspect_ratio_defaults_can_be_overridden_or_disabled() {
        for (text, expected) in [
            ("()", Some(2.0)),
            ("(song_info_max_aspect_ratio: Some(1.5))", Some(1.5)),
            ("(song_info_max_aspect_ratio: None)", None),
        ] {
            let config: ConfigFile = ron::from_str(text).unwrap();
            assert_eq!(
                config
                    .into_config(super::UiConfig::default(), None, None, true)
                    .unwrap()
                    .song_info_max_aspect_ratio,
                expected
            );
        }
        for ratio in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let config = ConfigFile {
                song_info_max_aspect_ratio: Some(ratio),
                ..Default::default()
            };
            assert!(
                config
                    .into_config(super::UiConfig::default(), None, None, true)
                    .unwrap_err()
                    .to_string()
                    .contains("song_info_max_aspect_ratio")
            );
        }
    }

    #[test]
    fn modal_aspect_ratio_defaults_can_be_overridden_or_disabled() {
        for (text, expected) in [
            ("()", Some(2.0)),
            ("(modal_max_aspect_ratio: Some(1.5))", Some(1.5)),
            ("(modal_max_aspect_ratio: None)", None),
        ] {
            let config: ConfigFile = ron::from_str(text).unwrap();
            assert_eq!(
                config
                    .into_config(super::UiConfig::default(), None, None, true)
                    .unwrap()
                    .modal_max_aspect_ratio,
                expected
            );
        }
        let invalid = ConfigFile {
            modal_max_aspect_ratio: Some(0.0),
            ..Default::default()
        };
        assert!(
            invalid
                .into_config(super::UiConfig::default(), None, None, true)
                .unwrap_err()
                .to_string()
                .contains("modal_max_aspect_ratio")
        );
    }

    #[test]
    fn example_config_equals_default() {
        let config = ConfigFile::default();
        let path = format!(
            "{}/assets/example_config.ron",
            std::env::var("CARGO_MANIFEST_DIR").unwrap()
        );

        #[cfg_attr(not(debug_assertions), expect(unused_mut))]
        let mut f: ConfigFile = ron::de::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        #[cfg(debug_assertions)]
        {
            f.keybinds.logs = crate::config::keys::KeyConfigFile::default().logs;
        }

        assert_eq!(config, f);
    }

    #[test]
    fn example_theme_equals_default() {
        let theme = UiConfigFile::default();
        let path = format!(
            "{}/assets/example_theme.ron",
            std::env::var("CARGO_MANIFEST_DIR").unwrap()
        );

        let file = ron::de::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();

        assert_eq!(theme, file);
    }

    #[test]
    fn rspc_theme_and_tabs_use_the_original_rmpc_config_format() {
        let theme: UiConfigFile =
            ron::from_str(include_str!("../../../../config/themes/default.ron")).unwrap();
        let config: ConfigFile =
            ron::from_str(include_str!("../../../../config/config.ron")).unwrap();
        let config = config
            .into_config(theme.try_into().unwrap(), None, None, true)
            .unwrap();
        assert!(
            !config
                .active_panes
                .contains(&crate::config::tabs::PaneType::Lyrics)
        );
    }

    #[test]
    fn debug_configurations_do_not_expose_passwords() {
        let config: ConfigFile =
            ron::from_str(r#"(password: Some("fixture-password"))"#).expect("config");
        assert!(!format!("{config:?}").contains("fixture-password"));
        let cli: crate::config::cli_config::CliConfigFile = config.into();
        assert!(!format!("{cli:?}").contains("fixture-password"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod website_examples {
    use super::{ConfigFile, theme::UiConfig, theme::UiConfigFile};

    const EXTENSIONS: &str =
        "#![enable(implicit_some, unwrap_newtypes, unwrap_variant_newtypes)]\n";

    /// The names of the options in a piece of RON. Those set to `None` can be
    /// missing when it is written again.
    fn options(ron: &str) -> impl Iterator<Item = &str> {
        ron.split(['(', '{', ',', '\n']).filter_map(|part| {
            let (name, value) = part.split_once(':')?;
            let name = name.trim();
            (!name.is_empty()
                && !value.trim().starts_with("None")
                && name.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
            .then_some(name)
        })
    }

    fn check(example: &str) -> anyhow::Result<()> {
        let pane = |pane: &str| {
            format!("(tabs: [(name: \"a\", pane: Split(direction: Vertical, panes: [{pane}]))])")
        };
        let file = match example {
            e if e.starts_with("(\n    name:") => format!("(tabs: [{e}])"),
            e if e.starts_with("(size:") => pane(e),
            e if e.starts_with("Pane(") => {
                format!("(tabs: [(name: \"a\", pane: {})])", e.trim_end_matches(','))
            }
            e if e.starts_with("border_symbols:") => {
                pane(&format!("(size: \"1\", pane: Pane(Queue), {e})"))
            }
            e if e.starts_with("global:") => format!("(keybinds: ({e}))"),
            e if e.starts_with('"') => {
                // Every action is allowed in one of the two.
                return check(&format!("keybinds: (navigation: {{{e}}})"))
                    .or_else(|_| check(&format!("keybinds: (queue: {{{e}}})")));
            }
            e => format!("({e})"),
        };
        // Some examples only work together with the ones next to them.
        let partial = ["Component(", "Library(", "components:"]
            .iter()
            .any(|s| example.contains(s));
        let kept = |written: &str| {
            let missing: Vec<_> = options(&file)
                .filter(|o| !written.contains(&format!("{o}:")))
                .collect();
            anyhow::ensure!(missing.is_empty(), "unknown options {missing:?}");
            Ok(())
        };
        let text = format!("{EXTENSIONS}{file}");
        let as_config = (|| {
            let config: ConfigFile = ron::from_str(&text)?;
            kept(&ron::to_string(&config)?)?;
            if !partial {
                config.into_config(UiConfig::default(), None, None, true)?;
            }
            Ok(())
        })();
        as_config.or_else(|error: anyhow::Error| {
            let theme: UiConfigFile =
                ron::from_str(&text).map_err(|e| anyhow::anyhow!("{error:#}; {e}"))?;
            kept(&ron::to_string(&theme)?).map_err(|_| error)?;
            if partial {
                Ok(())
            } else {
                UiConfig::try_from(theme).map(drop)
            }
        })
    }

    #[test]
    fn website_interface_examples_are_valid() {
        let docs = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../website/src/content/docs"
        );
        let mut wrong = Vec::new();
        let mut checked = 0;
        for page in walkdir::WalkDir::new(docs) {
            let page = page.expect("read website documentation");
            if page.path().extension().is_none_or(|e| e != "mdx") {
                continue;
            }
            let text = std::fs::read_to_string(page.path()).unwrap();
            for example in text.split("```ron\n").skip(1) {
                let example = example.split_once("```").expect("closing RON fence").0;
                let indent = example.len() - example.trim_start().len();
                let example = example
                    .trim()
                    .replace(&format!("\n{}", " ".repeat(indent)), "\n");
                // The daemon checks these in src/config.rs, including the shared GX example.
                let example = example.replace("listening_history: true,", "");
                if ["spotify: (", "mpd: ("].iter().any(|s| example.contains(s)) {
                    continue;
                }
                checked += 1;
                if let Err(error) = check(&example) {
                    wrong.push(format!("{}: {error:#}\n{example}", page.path().display()));
                }
            }
        }
        assert!(checked > 0, "no RON examples in {docs}");
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }
}
