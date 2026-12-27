use anyhow::{Context, Result, bail};
use bitflags::bitflags;
use bon::Builder;
use ratatui::style::Color as RColor;
use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

pub trait ToConfigOr {
    fn to_config_or(
        &self,
        default_fg: Option<RColor>,
        default_bg: Option<RColor>,
    ) -> Result<ratatui::style::Style>;
}

pub(crate) fn parse_color(color: Option<&str>) -> Result<Option<RColor>> {
    color
        .map(|color| ConfigColor::try_from(color.as_bytes()).map(RColor::from))
        .transpose()
}

#[skip_serializing_none]
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq, Builder)]
pub struct StyleFile {
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub modifiers: Option<Modifiers>,
}

#[allow(clippy::similar_names)]
impl ToConfigOr for StyleFile {
    fn to_config_or(
        &self,
        default_fg: Option<RColor>,
        default_bg: Option<RColor>,
    ) -> Result<ratatui::style::Style> {
        Ok(ratatui::style::Style {
            fg: parse_color(self.fg.as_deref())?.or(default_fg),
            bg: parse_color(self.bg.as_deref())?.or(default_bg),
            add_modifier: self
                .modifiers
                .map_or(ratatui::style::Modifier::empty(), Into::into),
            ..Default::default()
        })
    }
}

#[allow(clippy::similar_names)]
impl ToConfigOr for Option<StyleFile> {
    fn to_config_or(
        &self,
        default_fg: Option<RColor>,
        default_bg: Option<RColor>,
    ) -> Result<ratatui::style::Style> {
        match self {
            Some(style) => style.to_config_or(default_fg, default_bg),
            None => StyleFile::default().to_config_or(default_fg, default_bg),
        }
    }
}

impl TryFrom<&[u8]> for crate::config::ConfigColor {
    type Error = anyhow::Error;

    fn try_from(input: &[u8]) -> Result<Self, Self::Error> {
        match input {
            b"reset" => Ok(Self::Reset),
            b"default" => Ok(Self::Reset),
            b"black" => Ok(Self::Black),
            b"red" => Ok(Self::Red),
            b"green" => Ok(Self::Green),
            b"yellow" => Ok(Self::Yellow),
            b"blue" => Ok(Self::Blue),
            b"magenta" => Ok(Self::Magenta),
            b"cyan" => Ok(Self::Cyan),
            b"gray" => Ok(Self::Gray),
            b"dark_gray" => Ok(Self::DarkGray),
            b"light_red" => Ok(Self::LightRed),
            b"light_green" => Ok(Self::LightGreen),
            b"light_yellow" => Ok(Self::LightYellow),
            b"light_blue" => Ok(Self::LightBlue),
            b"light_magenta" => Ok(Self::LightMagenta),
            b"light_cyan" => Ok(Self::LightCyan),
            b"white" => Ok(Self::White),
            s if s.len() == 7 && s.starts_with(b"#") => {
                let hex = std::str::from_utf8(&s[1..])?;
                let color = u32::from_str_radix(hex, 16)
                    .with_context(|| format!("Invalid hex color '#{hex}'"))?;
                Ok(Self::Hex(color))
            }
            s if s.starts_with(b"rgb(") => {
                let s = std::str::from_utf8(s)?;
                let [r, g, b] = s
                    .strip_prefix("rgb(")
                    .and_then(|s| s.strip_suffix(')'))
                    .and_then(|s| {
                        s.split(',')
                            .map(|component| component.trim().parse::<u8>().ok())
                            .collect::<Option<Vec<_>>>()
                    })
                    .and_then(|components| <[u8; 3]>::try_from(components).ok())
                    .with_context(|| format!("Failed to parse RGB color: {s}"))?;
                Ok(Self::Rgb(r, g, b))
            }
            s => {
                if let Ok(s) = std::str::from_utf8(s) {
                    if let Ok(v) = s.parse::<u8>() {
                        Ok(Self::Indexed(v))
                    } else {
                        bail!("Invalid color format '{s}'")
                    }
                } else {
                    bail!("Invalid color format '{s:?}'")
                }
            }
        }
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
    pub struct Modifiers: u16 {
        const Bold       = 0b0000_0000_0001;
        const Dim        = 0b0000_0000_0010;
        const Italic     = 0b0000_0000_0100;
        const Underlined = 0b0000_0000_1000;
        const Reversed   = 0b0000_0100_0000;
        const CrossedOut = 0b0001_0000_0000;
    }
}

impl From<Modifiers> for ratatui::style::Modifier {
    fn from(value: Modifiers) -> Self {
        Self::from_bits_retain(value.bits())
    }
}

#[derive(Debug, Serialize, Deserialize, Eq, PartialEq)]
pub enum ConfigColor {
    Reset,
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    Gray,
    DarkGray,
    LightRed,
    LightGreen,
    LightYellow,
    LightBlue,
    LightMagenta,
    LightCyan,
    White,
    Hex(u32),
    Rgb(u8, u8, u8),
    Indexed(u8),
}

impl From<crate::config::ConfigColor> for RColor {
    fn from(value: crate::config::ConfigColor) -> Self {
        use crate::config::ConfigColor as CColor;
        match value {
            CColor::Reset => RColor::Reset,
            CColor::Black => RColor::Black,
            CColor::Red => RColor::Red,
            CColor::Green => RColor::Green,
            CColor::Yellow => RColor::Yellow,
            CColor::Blue => RColor::Blue,
            CColor::Magenta => RColor::Magenta,
            CColor::Cyan => RColor::Cyan,
            CColor::Gray => RColor::Gray,
            CColor::DarkGray => RColor::DarkGray,
            CColor::LightRed => RColor::LightRed,
            CColor::LightGreen => RColor::LightGreen,
            CColor::LightYellow => RColor::LightYellow,
            CColor::LightBlue => RColor::LightBlue,
            CColor::LightMagenta => RColor::LightMagenta,
            CColor::LightCyan => RColor::LightCyan,
            CColor::White => RColor::White,
            CColor::Rgb(r, g, b) => RColor::Rgb(r, g, b),
            CColor::Hex(v) => RColor::from_u32(v),
            CColor::Indexed(v) => RColor::Indexed(v),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) fn assert_default_fg_styles<F, C>(
    fields: &[(
        fn(&mut F) -> &mut Option<StyleFile>,
        fn(&C) -> ratatui::style::Style,
        RColor,
    )],
    build: impl Fn(F) -> C,
) where
    F: Default,
{
    use ratatui::style::{Modifier, Style};

    let file = |fg: Option<&str>, bg: Option<&str>, modifiers| {
        Some(StyleFile {
            fg: fg.map(str::to_owned),
            bg: bg.map(str::to_owned),
            modifiers,
        })
    };
    for &(input, output, default) in fields {
        for (style, expected) in [
            (None, Style::new().fg(default)),
            (file(None, None, None), Style::new().fg(default)),
            (
                file(Some("red"), Some("cyan"), None),
                Style::new().fg(RColor::Red).bg(RColor::Cyan),
            ),
            (
                file(None, Some("gray"), Some(Modifiers::Bold)),
                Style::new()
                    .fg(default)
                    .bg(RColor::Gray)
                    .add_modifier(Modifier::BOLD),
            ),
        ] {
            let mut config = F::default();
            *input(&mut config) = style;
            assert_eq!(output(&build(config)), expected);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use ratatui::style::Modifier as RM;
    use test_case::test_case;

    use crate::config::{ConfigColor, theme::style::Modifiers};

    #[test]
    #[rustfmt::skip]
    fn string_values() {
        assert_eq!(ConfigColor::try_from("reset".as_bytes()).unwrap(), ConfigColor::Reset);
        assert_eq!(ConfigColor::try_from("default".as_bytes()).unwrap(), ConfigColor::Reset);
        assert_eq!(ConfigColor::try_from("black".as_bytes()).unwrap(), ConfigColor::Black);
        assert_eq!(ConfigColor::try_from("red".as_bytes()).unwrap(), ConfigColor::Red);
        assert_eq!(ConfigColor::try_from("green".as_bytes()).unwrap(), ConfigColor::Green);
        assert_eq!(ConfigColor::try_from("yellow".as_bytes()).unwrap(), ConfigColor::Yellow);
        assert_eq!(ConfigColor::try_from("blue".as_bytes()).unwrap(), ConfigColor::Blue);
        assert_eq!(ConfigColor::try_from("magenta".as_bytes()).unwrap(), ConfigColor::Magenta);
        assert_eq!(ConfigColor::try_from("cyan".as_bytes()).unwrap(), ConfigColor::Cyan);
        assert_eq!(ConfigColor::try_from("gray".as_bytes()).unwrap(), ConfigColor::Gray);
        assert_eq!(ConfigColor::try_from("dark_gray".as_bytes()).unwrap(), ConfigColor::DarkGray);
        assert_eq!(ConfigColor::try_from("light_red".as_bytes()).unwrap(), ConfigColor::LightRed);
        assert_eq!(ConfigColor::try_from("light_green".as_bytes()).unwrap(), ConfigColor::LightGreen);
        assert_eq!(ConfigColor::try_from("light_yellow".as_bytes()).unwrap(), ConfigColor::LightYellow);
        assert_eq!(ConfigColor::try_from("light_blue".as_bytes()).unwrap(), ConfigColor::LightBlue);
        assert_eq!(ConfigColor::try_from("light_magenta".as_bytes()).unwrap(), ConfigColor::LightMagenta);
        assert_eq!(ConfigColor::try_from("light_cyan".as_bytes()).unwrap(), ConfigColor::LightCyan);
        assert_eq!(ConfigColor::try_from("white".as_bytes()).unwrap(), ConfigColor::White);
    }

    #[test]
    fn hex_value() {
        let input: &[u8] = b"#ff00ff";
        let result = ConfigColor::try_from(input).unwrap();
        assert_eq!(result, ConfigColor::Hex(16_711_935));
    }

    #[test]
    fn invalid_hex_value() {
        let input: &[u8] = b"#ff00f";
        let result = ConfigColor::try_from(input);
        assert!(result.is_err());
    }

    #[test]
    fn rgb_value() {
        let input: &[u8] = b"rgb(255,0,255)";
        let result = ConfigColor::try_from(input).unwrap();
        assert_eq!(result, ConfigColor::Rgb(255, 0, 255));
    }

    #[test]
    fn invalid_rgb_value() {
        let input: &[u8] = b"rgb(255,0,256)";
        let result = ConfigColor::try_from(input);
        assert!(result.is_err());
    }

    #[test]
    fn indexed_value() {
        let input: &[u8] = b"255";
        let result = ConfigColor::try_from(input).unwrap();
        assert_eq!(result, ConfigColor::Indexed(255));
    }

    #[test]
    fn invalid_indexed_value() {
        let input: &[u8] = b"256";
        let result = ConfigColor::try_from(input);
        assert!(result.is_err());
    }

    #[test_case(Modifiers::Bold,       RM::BOLD; "bold")]
    #[test_case(Modifiers::Dim,        RM::DIM; "dim")]
    #[test_case(Modifiers::Italic,     RM::ITALIC; "italic")]
    #[test_case(Modifiers::Underlined, RM::UNDERLINED; "underlined")]
    #[test_case(Modifiers::Reversed,   RM::REVERSED; "reversed")]
    #[test_case(Modifiers::CrossedOut, RM::CROSSED_OUT; "crossed out")]
    fn single_modifiers(input: Modifiers, expected: RM) {
        let result: RM = input.into();

        assert_eq!(result, expected);
    }

    #[test]
    fn modifiers_group1() {
        let result: RM = (Modifiers::Bold | Modifiers::Dim | Modifiers::Italic).into();

        assert_eq!(result, RM::BOLD | RM::DIM | RM::ITALIC);
    }

    #[test]
    fn modifiers_group2() {
        let result: RM =
            (Modifiers::Underlined | Modifiers::Reversed | Modifiers::CrossedOut).into();

        assert_eq!(result, RM::UNDERLINED | RM::REVERSED | RM::CROSSED_OUT);
    }
}
