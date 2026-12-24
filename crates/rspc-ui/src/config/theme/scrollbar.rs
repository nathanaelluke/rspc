use anyhow::Result;
use ratatui::style::{Color, Style};
use serde::{Deserialize, Serialize};

use super::{StyleFile, style::ToConfigOr};

#[derive(Debug, Default, Clone)]
pub struct ScrollbarConfig {
    /// Symbols used for the scrollbar
    /// First symbol is used for the scrollbar track
    /// Second symbol is used for the scrollbar thumb
    /// Third symbol is used for the scrollbar up button
    /// Fourth symbol is used for the scrollbar down button
    pub symbols: [String; 4],
    /// Fall sback to border color for foreground and default color for
    /// background
    pub track_style: Style,
    /// Fall sback to border color for foreground and default color for
    /// background
    pub ends_style: Style,
    // Falls back to blue for foreground and default color for background
    pub thumb_style: Style,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScrollbarConfigFile {
    pub(super) symbols: Vec<String>,
    pub(super) track_style: Option<StyleFile>,
    pub(super) ends_style: Option<StyleFile>,
    pub(super) thumb_style: Option<StyleFile>,
}

impl Default for ScrollbarConfigFile {
    fn default() -> Self {
        Self {
            symbols: vec![
                "│".to_owned(),
                "█".to_owned(),
                "▲".to_owned(),
                "▼".to_owned(),
            ],
            track_style: Some(StyleFile {
                fg: None,
                bg: None,
                modifiers: None,
            }),
            ends_style: Some(StyleFile {
                fg: None,
                bg: None,
                modifiers: None,
            }),
            thumb_style: Some(StyleFile {
                fg: Some("blue".to_string()),
                bg: None,
                modifiers: None,
            }),
        }
    }
}

impl ScrollbarConfigFile {
    pub(super) fn into_config(self, fallback_color: Color) -> Result<ScrollbarConfig> {
        let symbols = <[String; 4]>::try_from(self.symbols)
            .map_err(|_| anyhow::anyhow!("scrollbar.symbols must contain exactly 4 symbols"))?;

        Ok(ScrollbarConfig {
            symbols,
            ends_style: self.ends_style.to_config_or(Some(fallback_color), None)?,
            thumb_style: self.thumb_style.to_config_or(Some(Color::Blue), None)?,
            track_style: self.track_style.to_config_or(Some(fallback_color), None)?,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::needless_pass_by_value)]
mod tests {
    use ratatui::style::{Color, Modifier, Style};
    #[test]
    fn malformed_symbol_lists_return_a_configuration_error() {
        for length in [0, 1, 2, 3, 5] {
            let config = ScrollbarConfigFile {
                symbols: vec!["x".into(); length],
                ..Default::default()
            };
            assert!(config.into_config(Color::White).is_err());
        }
    }

    use crate::config::theme::{
        StyleFile,
        scrollbar::{ScrollbarConfig, ScrollbarConfigFile},
        style::Modifiers,
    };

    #[test]
    fn maps_symbols() {
        let input = ScrollbarConfigFile {
            symbols: vec![
                "a".to_owned(),
                "b".to_owned(),
                "c".to_owned(),
                "d".to_owned(),
            ],
            ..Default::default()
        };

        let result = input.into_config(Color::Red).unwrap().symbols;

        assert_eq!(
            result,
            [
                "a".to_owned(),
                "b".to_owned(),
                "c".to_owned(),
                "d".to_owned()
            ]
        );
    }

    #[test]
    fn styles_keep_what_is_given_and_default_the_foreground() {
        type Input = fn(&mut ScrollbarConfigFile) -> &mut Option<StyleFile>;
        type Output = fn(&ScrollbarConfig) -> Style;
        let fields: [(Input, Output, Color); 3] = [
            (
                |file| &mut file.thumb_style,
                |config| config.thumb_style,
                Color::Blue,
            ),
            (
                |file| &mut file.ends_style,
                |config| config.ends_style,
                Color::DarkGray,
            ),
            (
                |file| &mut file.track_style,
                |config| config.track_style,
                Color::DarkGray,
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
                let mut config = ScrollbarConfigFile::default();
                *input(&mut config) = style;
                assert_eq!(
                    output(&config.into_config(Color::DarkGray).unwrap()),
                    expected
                );
            }
        }
    }
}
