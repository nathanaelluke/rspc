use anyhow::Result;
use ratatui::style::{Color, Style};
use serde::{Deserialize, Serialize};

use super::{StyleFile, style::ToConfigOr};

#[derive(Debug, Default, Clone, Hash, Eq, PartialEq)]
pub struct VolumeSliderConfig {
    /// Symbols for the volume slider
    /// First symbol is used for the start boundary of the volume slider
    /// Second symbol is used for the filled part of the volume slider
    /// Third symbol is used for the thumb
    /// Fourth symbol is used for the empty part of the volume slider
    /// Fifth symbol is used for the end boundary of the volume slider
    pub symbols: Symbols,
    /// Style for the filled part of the volume slider
    /// Falls back to blue for foreground and default color for background
    pub filled_style: Style,
    /// Thumb at the end of the filled part of the volume slider
    /// Falls back to blue for foreground and default color for background
    pub thumb_style: Style,
    /// Style for the empty part of the volume slider
    /// Falls back to gray for foreground and default color for background
    pub track_style: Style,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolumeSliderConfigFile {
    #[serde(default)]
    pub symbols: Symbols,
    pub track_style: Option<StyleFile>,
    pub filled_style: Option<StyleFile>,
    pub thumb_style: Option<StyleFile>,
}
#[derive(Debug, Clone, Hash, Serialize, Deserialize, PartialEq, Eq)]
pub struct Symbols {
    pub start: Option<String>,
    pub filled: String,
    pub thumb: String,
    pub track: String,
    pub end: Option<String>,
}

impl Default for Symbols {
    fn default() -> Symbols {
        Symbols {
            start: Some("♪".to_owned()),
            filled: "─".to_owned(),
            thumb: "●".to_owned(),
            track: "─".to_owned(),
            end: Some("♫".to_owned()),
        }
    }
}

impl Default for VolumeSliderConfigFile {
    fn default() -> Self {
        Self {
            symbols: Symbols::default(),
            filled_style: Some(StyleFile {
                fg: Some("blue".to_string()),
                bg: None,
                modifiers: None,
            }),
            thumb_style: Some(StyleFile {
                fg: Some("blue".to_string()),
                bg: None,
                modifiers: None,
            }),
            track_style: Some(StyleFile {
                fg: Some("dark_gray".to_string()),
                bg: None,
                modifiers: None,
            }),
        }
    }
}

impl VolumeSliderConfigFile {
    pub fn into_config(self) -> Result<VolumeSliderConfig> {
        Ok(VolumeSliderConfig {
            symbols: self.symbols,
            filled_style: self.filled_style.to_config_or(Some(Color::Blue), None)?,
            thumb_style: self.thumb_style.to_config_or(Some(Color::Blue), None)?,
            track_style: self.track_style.to_config_or(Some(Color::DarkGray), None)?,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::needless_pass_by_value)]
mod tests {
    use ratatui::style::{Color, Modifier, Style};

    use crate::config::theme::{
        StyleFile,
        style::Modifiers,
        volume_slider::{VolumeSliderConfig, VolumeSliderConfigFile},
    };

    #[test]
    fn styles_keep_what_is_given_and_default_the_foreground() {
        type Input = fn(&mut VolumeSliderConfigFile) -> &mut Option<StyleFile>;
        type Output = fn(&VolumeSliderConfig) -> Style;
        let fields: [(Input, Output, Color); 3] = [
            (
                |file| &mut file.filled_style,
                |config| config.filled_style,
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
                let mut config = VolumeSliderConfigFile::default();
                *input(&mut config) = style;
                assert_eq!(output(&config.into_config().unwrap()), expected);
            }
        }
    }
}
