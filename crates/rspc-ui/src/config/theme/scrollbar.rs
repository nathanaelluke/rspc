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
    /// Falls back to border color for foreground and default color for
    /// background
    pub track_style: Style,
    /// Falls back to border color for foreground and default color for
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
            track_style: Some(StyleFile::default()),
            ends_style: Some(StyleFile::default()),
            thumb_style: Some(StyleFile {
                fg: Some("blue".to_string()),
                ..Default::default()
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
    use ratatui::style::Color;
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

    use crate::config::theme::scrollbar::{ScrollbarConfig, ScrollbarConfigFile};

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
    fn styles_keep_given_and_default_foreground() {
        crate::config::theme::style::assert_default_fg_styles(
            &[
                (
                    |f: &mut ScrollbarConfigFile| &mut f.thumb_style,
                    |c: &ScrollbarConfig| c.thumb_style,
                    Color::Blue,
                ),
                (|f| &mut f.ends_style, |c| c.ends_style, Color::DarkGray),
                (|f| &mut f.track_style, |c| c.track_style, Color::DarkGray),
            ],
            |config| config.into_config(Color::DarkGray).unwrap(),
        );
    }
}
