use anyhow::Result;
use ratatui::style::{Color, Style};
use serde::{Deserialize, Serialize};

use super::{StyleFile, style::ToConfigOr};

#[derive(Debug, Default, Clone)]
pub struct ProgressBarConfig {
    /// Symbols for the rogress bar at the bottom of the screen
    /// First symbol is used for the start boundary of the progress bar
    /// Second symbol is used for the elapsed part of the progress bar
    /// Third symbol is used for the thumb
    /// Fourth symbol is used for the remaining part of the progress bar
    /// Fifth symbol is used for the end boundary of the progress bar
    pub symbols: [String; 5],
    /// Fall sback to blue for foreground and black for background
    pub elapsed_style: Style,
    /// Thumb at the end of the elapsed part of the progress bar
    /// Fall sback to blue for foreground and black for background
    pub thumb_style: Style,
    /// Fall sback to black for foreground and default color for background
    /// For transparent track you should set the track symbol to empty string
    pub track_style: Style,
    /// Whether to use only the track symbol and style when the progress is
    /// empty (0%).
    pub use_track_when_empty: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProgressBarConfigFile {
    pub(super) symbols: Vec<String>,
    pub(super) track_style: Option<StyleFile>,
    pub(super) elapsed_style: Option<StyleFile>,
    pub(super) thumb_style: Option<StyleFile>,
    pub(super) use_track_when_empty: bool,
}

impl Default for ProgressBarConfigFile {
    fn default() -> Self {
        Self {
            symbols: vec![
                "█".to_string(),
                "█".to_string(),
                "█".to_string(),
                " ".to_string(),
                "█".to_string(),
            ],
            elapsed_style: Some(StyleFile {
                fg: Some("blue".to_string()),
                bg: None,
                modifiers: None,
            }),
            thumb_style: Some(StyleFile {
                fg: Some("blue".to_string()),
                bg: None,
                modifiers: None,
            }),
            track_style: None,
            use_track_when_empty: true,
        }
    }
}

impl ProgressBarConfigFile {
    pub(super) fn into_config(self) -> Result<ProgressBarConfig> {
        let symbols = match <[String; 5]>::try_from(self.symbols) {
            Ok(symbols) => symbols,
            Err(symbols) => {
                let [elapsed, thumb, track] = <[String; 3]>::try_from(symbols).map_err(|_| {
                    anyhow::anyhow!("progress_bar.symbols must contain 3 or 5 symbols")
                })?;
                [elapsed.clone(), elapsed, thumb, track.clone(), track]
            }
        };
        Ok(ProgressBarConfig {
            symbols,
            elapsed_style: self.elapsed_style.to_config_or(Some(Color::Blue), None)?,
            thumb_style: self.thumb_style.to_config_or(Some(Color::Blue), None)?,
            track_style: self.track_style.to_config_or(Some(Color::Black), None)?,
            use_track_when_empty: self.use_track_when_empty,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::needless_pass_by_value)]
mod tests {
    use ratatui::style::{Color, Modifier, Style};
    #[test]
    fn malformed_symbol_lists_return_a_configuration_error() {
        for length in [0, 1, 2, 4, 6] {
            let config = ProgressBarConfigFile {
                symbols: vec!["x".into(); length],
                ..Default::default()
            };
            assert!(config.into_config().is_err());
        }
    }

    use crate::config::theme::{
        StyleFile,
        progress_bar::{ProgressBarConfig, ProgressBarConfigFile},
        style::Modifiers,
    };

    #[test]
    fn maps_three_symbols() {
        let input = ProgressBarConfigFile {
            symbols: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
            ..Default::default()
        };

        let result = input.into_config().unwrap().symbols;

        assert_eq!(
            result,
            [
                "a".to_owned(),
                "a".to_owned(),
                "b".to_owned(),
                "c".to_owned(),
                "c".to_owned()
            ]
        );
    }

    #[test]
    fn maps_symbols() {
        let input = ProgressBarConfigFile {
            symbols: vec![
                "a".to_owned(),
                "b".to_owned(),
                "c".to_owned(),
                "d".to_owned(),
                "e".to_owned(),
            ],
            ..Default::default()
        };

        let result = input.into_config().unwrap().symbols;

        assert_eq!(
            result,
            [
                "a".to_owned(),
                "b".to_owned(),
                "c".to_owned(),
                "d".to_owned(),
                "e".to_owned()
            ]
        );
    }

    #[test]
    fn styles_keep_what_is_given_and_default_the_foreground() {
        type Input = fn(&mut ProgressBarConfigFile) -> &mut Option<StyleFile>;
        type Output = fn(&ProgressBarConfig) -> Style;
        let fields: [(Input, Output, Color); 3] = [
            (
                |file| &mut file.elapsed_style,
                |config| config.elapsed_style,
                Color::Blue,
            ),
            (
                |file| &mut file.thumb_style,
                |config| config.thumb_style,
                Color::Blue,
            ),
            (
                |file| &mut file.track_style,
                |config| config.track_style,
                Color::Black,
            ),
        ];
        let file = |fg: Option<&str>, bg: Option<&str>, modifiers| {
            Some(StyleFile {
                fg: fg.map(str::to_owned),
                bg: bg.map(str::to_owned),
                modifiers,
            })
        };
        for (input, output, default) in fields {
            for (style, expected) in [
                (None, Style::new().fg(default)),
                (file(None, None, None), Style::new().fg(default)),
                (
                    file(Some("red"), Some("cyan"), None),
                    Style::new().fg(Color::Red).bg(Color::Cyan),
                ),
                (
                    file(None, Some("gray"), Some(Modifiers::Bold)),
                    Style::new()
                        .fg(default)
                        .bg(Color::Gray)
                        .add_modifier(Modifier::BOLD),
                ),
            ] {
                let mut config = ProgressBarConfigFile::default();
                *input(&mut config) = style;
                assert_eq!(output(&config.into_config().unwrap()), expected);
            }
        }
    }
}
