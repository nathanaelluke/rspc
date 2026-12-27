use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use ::serde::{Deserialize, Serialize};
use anyhow::{Context, Result, bail};
use cava::{CavaTheme, CavaThemeFile};
use level_styles::{LevelStyles, LevelStylesFile};
use properties::{Alignment, SongFormat, SongFormatFile};
use ratatui::style::{Color, Style};

use self::{
    header::{HeaderConfig, HeaderConfigFile},
    lyrics::{LyricsConfig, LyricsConfigFile},
    progress_bar::{ProgressBarConfig, ProgressBarConfigFile},
    queue_table::{QueueTableColumns, QueueTableColumnsFile},
    scrollbar::ScrollbarConfig,
    style::{ToConfigOr, parse_color},
};
use crate::{
    config::theme::borders::{BorderSetLib, BorderSetLibFile},
    mpd::commands::metadata_tag::MetadataTag,
};

pub mod borders;
pub mod cava;
mod header;
pub mod level_styles;
mod lyrics;
mod progress_bar;
pub mod properties;
pub mod queue_table;
mod scrollbar;
pub mod style;
pub mod volume_slider;

pub use style::{ConfigColor, Modifiers, StyleFile};

pub use self::{
    queue_table::{PercentOrLength, SongTableColumn},
    scrollbar::ScrollbarConfigFile,
};
use super::{
    defaults,
    tabs::{PaneConversionError, PaneOrSplitFile, SizedPaneOrSplit},
    utils::tilde_expand,
};

const DEFAULT_ART: &[u8] = include_bytes!("../../../assets/default.png");

#[derive(derive_more::Debug, Clone)]
pub struct UiConfig {
    pub draw_borders: bool,
    pub join_borders: bool,
    pub background_color: Option<Color>,
    pub header_background_color: Option<Color>,
    pub modal_background_color: Option<Color>,
    pub modal_backdrop: bool,
    pub text_color: Option<Color>,
    pub preview_label_style: Style,
    pub preview_metadata_group_style: Style,
    pub borders_style: Style,
    pub highlighted_item_style: Style,
    pub current_item_style: Style,
    pub highlight_border_style: Style,
    pub column_widths: [u16; 3],
    pub browser_song_format: SongFormat,
    pub symbols: SymbolsConfig,
    pub progress_bar: ProgressBarConfig,
    pub tab_bar: TabBar,
    pub scrollbar: Option<ScrollbarConfig>,
    pub song_table_format: Vec<SongTableColumn>,
    pub song_table_column_spacing: u16,
    pub song_table_album_separator: AlbumSeparator,
    pub header_column_widths: [u16; 3],
    pub header: HeaderConfig,
    #[debug("{}", default_album_art.len())]
    pub default_album_art: Cow<'static, [u8]>,
    pub layout: SizedPaneOrSplit,
    pub components: HashMap<String, SizedPaneOrSplit>,
    pub format_tag_separator: String,
    pub multiple_tag_resolution_strategy: TagResolutionStrategy,
    pub level_styles: LevelStyles,
    pub lyrics: LyricsConfig,
    pub cava: CavaTheme,
    pub border_symbol_sets: BorderSetLib,
}

impl Default for UiConfig {
    fn default() -> Self {
        UiConfigFile::default()
            .try_into()
            .expect("Default UiConfigFile should convert successfully")
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools, reason = "independent theme settings")]
pub struct UiConfigFile {
    pub(super) draw_borders: bool,
    pub(super) join_borders: bool,
    pub(super) symbols: SymbolsFile,
    pub(super) tab_bar: TabBarFile,
    pub(super) progress_bar: ProgressBarConfigFile,
    pub(super) scrollbar: Option<ScrollbarConfigFile>,
    pub(super) browser_column_widths: Vec<u16>,
    pub(super) browser_song_format: SongFormatFile,
    pub(super) background_color: Option<String>,
    pub(super) text_color: Option<String>,
    pub(super) preview_label_style: StyleFile,
    pub(super) preview_metadata_group_style: StyleFile,
    #[deprecated(since = "0.1.0")]
    pub(super) header_background_color: Option<String>,
    pub(super) modal_background_color: Option<String>,
    pub(super) modal_backdrop: bool,
    pub(super) borders_style: Option<StyleFile>,
    pub(super) highlighted_item_style: Option<StyleFile>,
    pub(super) current_item_style: Option<StyleFile>,
    pub(super) highlight_border_style: Option<StyleFile>,
    #[deprecated(since = "0.1.0")]
    pub(super) show_song_table_header: bool,
    pub(super) song_table_format: QueueTableColumnsFile,
    pub(super) song_table_column_spacing: u16,
    pub(super) song_table_album_separator: AlbumSeparator,
    pub(super) header_column_widths: Vec<u16>,
    pub(super) header: HeaderConfigFile,
    pub(super) default_album_art_path: Option<String>,
    pub(super) layout: PaneOrSplitFile,
    pub(super) components: HashMap<String, PaneOrSplitFile>,
    pub(super) format_tag_separator: String,
    pub(super) multiple_tag_resolution_strategy: TagResolutionStrategy,
    pub(super) level_styles: LevelStylesFile,
    pub(super) lyrics: LyricsConfigFile,
    pub(super) cava: CavaThemeFile,
    pub border_symbol_sets: BorderSetLibFile,
}

impl Default for UiConfigFile {
    fn default() -> Self {
        Self {
            layout: PaneOrSplitFile::default(),
            default_album_art_path: None,
            draw_borders: true,
            join_borders: false,
            background_color: None,
            text_color: None,
            header_background_color: None,
            show_song_table_header: false,
            header_column_widths: vec![30, 40, 30],
            header: HeaderConfigFile::default(),
            modal_background_color: None,
            modal_backdrop: false,
            borders_style: Some(StyleFile {
                fg: Some("blue".to_string()),
                ..Default::default()
            }),
            highlighted_item_style: Some(StyleFile {
                fg: Some("blue".to_string()),
                modifiers: Some(Modifiers::Bold),
                ..Default::default()
            }),
            current_item_style: Some(StyleFile {
                fg: Some("black".to_string()),
                bg: Some("blue".to_string()),
                modifiers: Some(Modifiers::Bold),
            }),
            highlight_border_style: Some(StyleFile {
                fg: Some("blue".to_string()),
                ..Default::default()
            }),
            tab_bar: TabBarFile {
                enabled: false,
                fill: false,
                padding: default_tab_padding(),
                min_width: default_tab_min_width(),
                alignment: default_tab_alignment(),
                active_style: Some(StyleFile {
                    fg: Some("black".to_string()),
                    bg: Some("blue".to_string()),
                    modifiers: Some(Modifiers::Bold),
                }),
                inactive_style: Some(StyleFile::default()),
            },
            browser_column_widths: vec![20, 38, 42],
            progress_bar: ProgressBarConfigFile::default(),
            song_table_column_spacing: 1,
            scrollbar: Some(ScrollbarConfigFile::default()),
            symbols: SymbolsFile {
                song: "S".to_owned(),
                dir: "D".to_owned(),
                playlist: defaults::playlist_symbol(),
                marker: "M ".to_owned(),
                ellipsis: Some("...".to_owned()),
                song_style: None,
                dir_style: None,
                playlist_style: None,
            },
            song_table_format: QueueTableColumnsFile::default(),
            song_table_album_separator: AlbumSeparator::default(),
            browser_song_format: SongFormatFile::default(),
            format_tag_separator: " | ".to_owned(),
            multiple_tag_resolution_strategy: TagResolutionStrategy::default(),
            preview_label_style: StyleFile {
                fg: Some("yellow".to_string()),
                ..Default::default()
            },
            preview_metadata_group_style: StyleFile {
                fg: Some("yellow".to_string()),
                modifiers: Some(Modifiers::Bold),
                ..Default::default()
            },
            level_styles: LevelStylesFile::default(),
            components: defaults::components(),
            lyrics: LyricsConfigFile::default(),
            cava: CavaThemeFile::default(),
            border_symbol_sets: BorderSetLibFile::default(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum AlbumSeparator {
    #[default]
    None,
    Underline,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabBarFile {
    // deprecated
    #[serde(default)]
    pub(super) enabled: bool,
    pub(super) active_style: Option<StyleFile>,
    pub(super) inactive_style: Option<StyleFile>,
    #[serde(default = "default_tab_padding")]
    pub(super) padding: u16,
    #[serde(default = "default_tab_min_width")]
    pub(super) min_width: u16,
    #[serde(default = "default_tab_alignment")]
    pub(super) alignment: Alignment,
    #[serde(default)]
    pub(super) fill: bool,
}

const fn default_tab_padding() -> u16 {
    2
}
const fn default_tab_min_width() -> u16 {
    9
}
const fn default_tab_alignment() -> Alignment {
    Alignment::Center
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TabBar {
    pub active_style: Style,
    pub inactive_style: Style,
    pub padding: u16,
    pub min_width: u16,
    pub alignment: ratatui::layout::Alignment,
    pub fill: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolsFile {
    pub(super) song: String,
    pub(super) dir: String,
    #[serde(default = "defaults::playlist_symbol")]
    pub(super) playlist: String,
    pub(super) marker: String,
    pub(super) ellipsis: Option<String>,
    pub(super) song_style: Option<StyleFile>,
    pub(super) dir_style: Option<StyleFile>,
    pub(super) playlist_style: Option<StyleFile>,
}

#[derive(Debug, Default, Clone)]
pub struct SymbolsConfig {
    pub song: String,
    pub dir: String,
    pub playlist: String,
    pub marker: String,
    pub ellipsis: String,
    pub song_style: Option<Style>,
    pub dir_style: Option<Style>,
    pub playlist_style: Option<Style>,
}

impl From<SymbolsFile> for SymbolsConfig {
    fn from(value: SymbolsFile) -> Self {
        Self {
            song: value.song,
            dir: value.dir,
            playlist: value.playlist,
            marker: value.marker,
            ellipsis: value.ellipsis.unwrap_or_else(|| "...".to_string()),
            song_style: symbol_style(value.song_style),
            dir_style: symbol_style(value.dir_style),
            playlist_style: symbol_style(value.playlist_style),
        }
    }
}

fn symbol_style(style: Option<StyleFile>) -> Option<Style> {
    style?
        .to_config_or(None, None)
        .inspect_err(|err| log::warn!("Ignoring the style of a symbol: {err:#}"))
        .ok()
}

#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum TagResolutionStrategy {
    First,
    Last,
    #[default]
    All,
    Nth(usize),
}

impl TagResolutionStrategy {
    pub fn resolve<'a>(self, tag: &'a MetadataTag, separator: &str) -> std::borrow::Cow<'a, str> {
        match self {
            TagResolutionStrategy::First => tag.first().into(),
            TagResolutionStrategy::Last => tag.last().into(),
            TagResolutionStrategy::All => tag.join(separator),
            TagResolutionStrategy::Nth(idx) => tag.nth(idx).into(),
        }
    }
}

/// Converts all components, those that are used by others first.
fn convert_components(
    mut remaining: HashMap<String, PaneOrSplitFile>,
    border_set_lib: &BorderSetLib,
) -> Result<HashMap<String, SizedPaneOrSplit>> {
    let mut result = HashMap::new();

    while !remaining.is_empty() {
        let mut waiting = HashMap::new();
        let before = remaining.len();
        let names = remaining.keys().cloned().collect::<HashSet<_>>();

        for (name, pane) in remaining {
            match pane.convert(&result, border_set_lib) {
                Ok(converted) => {
                    result.insert(name, converted);
                }
                Err(PaneConversionError::MissingComponent(missing)) if names.contains(&missing) => {
                    waiting.insert(name, pane);
                }
                Err(err) => return Err(err.into()),
            }
        }

        if waiting.len() == before {
            bail!(
                "Failed to resolve components. Circular dependency detected. Components: {:?}",
                waiting.keys()
            );
        }
        remaining = waiting;
    }

    log::debug!(result:?; "Converted components");

    Ok(result)
}

fn three_widths(setting: &str, widths: &[u16]) -> Result<[u16; 3]> {
    widths
        .first_chunk()
        .copied()
        .with_context(|| format!("{setting} must contain 3 widths, got {}", widths.len()))
}

impl TryFrom<UiConfigFile> for UiConfig {
    type Error = anyhow::Error;

    #[allow(clippy::similar_names)]
    fn try_from(value: UiConfigFile) -> Result<Self, Self::Error> {
        let bg_color = parse_color(value.background_color.as_deref())?;
        let header_bg_color = parse_color(value.header_background_color.as_deref())?.or(bg_color);
        let fallback_border_fg = Color::White;
        let border_set_lib: BorderSetLib = value.border_symbol_sets.try_into()?;
        let components = convert_components(value.components, &border_set_lib)?;

        Ok(Self {
            layout: value.layout.convert(&components, &border_set_lib)?,
            components,
            cava: value.cava.into_config(bg_color)?,
            background_color: bg_color,
            draw_borders: value.draw_borders,
            join_borders: value.join_borders,
            format_tag_separator: value.format_tag_separator,
            multiple_tag_resolution_strategy: value.multiple_tag_resolution_strategy,
            modal_background_color: parse_color(value.modal_background_color.as_deref())?
                .or(bg_color),
            modal_backdrop: value.modal_backdrop,
            text_color: parse_color(value.text_color.as_deref())?,
            header_background_color: header_bg_color,
            borders_style: value
                .borders_style
                .to_config_or(Some(fallback_border_fg), None)?,
            highlight_border_style: value
                .highlight_border_style
                .to_config_or(Some(Color::Blue), None)?,
            symbols: value.symbols.into(),
            scrollbar: value
                .scrollbar
                .map(|sc| sc.into_config(fallback_border_fg))
                .transpose()?,
            progress_bar: value.progress_bar.into_config()?,
            song_table_format: TryInto::<QueueTableColumns>::try_into(value.song_table_format)?.0,
            song_table_column_spacing: value.song_table_column_spacing,
            song_table_album_separator: value.song_table_album_separator,
            header_column_widths: three_widths(
                "header_column_widths",
                &value.header_column_widths,
            )?,
            header: value.header.try_into()?,
            column_widths: three_widths("browser_column_widths", &value.browser_column_widths)?,
            tab_bar: TabBar {
                fill: value.tab_bar.fill,
                padding: value.tab_bar.padding,
                min_width: value.tab_bar.min_width,
                alignment: value.tab_bar.alignment.into(),
                active_style: value
                    .tab_bar
                    .active_style
                    .to_config_or(Some(Color::Black), Some(Color::Blue))?,
                inactive_style: value
                    .tab_bar
                    .inactive_style
                    .to_config_or(None, header_bg_color)?,
            },
            highlighted_item_style: value.highlighted_item_style.to_config_or(None, None)?,
            current_item_style: value.current_item_style.to_config_or(None, None)?,
            default_album_art: match value.default_album_art_path {
                Some(path) => std::fs::read(tilde_expand(&path).as_ref())
                    .with_context(|| format!("Cannot read default_album_art_path '{path}'"))?
                    .into(),
                None => DEFAULT_ART.into(),
            },
            browser_song_format: TryInto::<SongFormat>::try_into(value.browser_song_format)?,
            preview_label_style: value.preview_label_style.to_config_or(None, None)?,
            preview_metadata_group_style: value
                .preview_metadata_group_style
                .to_config_or(None, None)?,
            level_styles: value.level_styles.try_into()?,
            lyrics: value.lyrics.into(),
            border_symbol_sets: border_set_lib,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn theme(text: &str) -> Result<UiConfig> {
        ron::from_str::<UiConfigFile>(text).unwrap().try_into()
    }

    #[test]
    fn too_few_column_widths_are_a_config_error() {
        for setting in ["header_column_widths", "browser_column_widths"] {
            let error = theme(&format!("({setting}: [50, 50])")).unwrap_err();
            assert!(error.to_string().contains(setting), "{error}");
        }
    }

    #[test]
    fn invalid_colors_in_a_property_pane_are_a_config_error() {
        let error = theme(
            r#"(components: {"a": Pane(Property(
                content: [(kind: Text("x"), style: Some((fg: Some("no such color"))))]
            ))})"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("no such color"), "{error}");
    }

    #[test]
    fn components_can_use_each_other_but_not_in_a_circle() {
        let used = r#"
            "a": Component("b"),
            "b": Component("c"),
            "c": Pane(Queue),
        "#;
        assert_eq!(
            convert_components(
                ron::from_str(&format!("{{{used}}}")).unwrap(),
                &BorderSetLib::default()
            )
            .unwrap()
            .len(),
            3
        );

        let circle = r#"{"a": Component("b"), "b": Component("a")}"#;
        let error = convert_components(ron::from_str(circle).unwrap(), &BorderSetLib::default())
            .unwrap_err();
        assert!(error.to_string().contains("Circular dependency"));
    }
}
