//! Styles of the theme in the roles that GX gives them.
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config::theme::UiConfig;

pub struct Look {
    pub text: Style,
    /// What plays, and titles.
    pub strong: Style,
    pub selected: Style,
    /// A text box in use.
    pub active: Style,
    pub dim: Style,
    pub line: Style,
    /// Songs you know, new songs, and songs that do not fit what is typed.
    pub heard: Color,
    pub new: Color,
    pub outside: Color,
}

impl Look {
    pub fn new(theme: &UiConfig) -> Self {
        let foreground = |style: Style| Style { bg: None, ..style };
        let color = |style: Style| style.fg.unwrap_or_default();
        Self {
            text: Style::default().fg(theme.text_color.unwrap_or_default()),
            strong: foreground(theme.current_item_style),
            selected: theme.current_item_style,
            active: theme.highlighted_item_style,
            dim: foreground(theme.tab_bar.inactive_style),
            line: foreground(theme.borders_style),
            heard: color(theme.highlighted_item_style),
            new: color(theme.highlight_border_style),
            outside: between(color(theme.borders_style), theme.background_color),
        }
    }
}

/// Halfway to the background, for what should hardly be seen.
fn between(color: Color, background: Option<Color>) -> Color {
    match (color, background) {
        (Color::Rgb(r, g, b), Some(Color::Rgb(red, green, blue))) => Color::Rgb(
            u8::midpoint(r, red),
            u8::midpoint(g, green),
            u8::midpoint(b, blue),
        ),
        _ => color,
    }
}

/// The text in exactly this many columns, cut short with dots if needed.
pub fn fit(text: &str, width: usize) -> String {
    let full = text.width();
    if full <= width {
        return format!("{text}{:1$}", "", width - full);
    }
    let dots = "...".len().min(width);
    let mut used = 0;
    let mut out = String::new();
    for c in text.chars() {
        let next = c.width().unwrap_or(0);
        if used + next + dots > width {
            break;
        }
        used += next;
        out.push(c);
    }
    let kept = out.trim_end().len();
    used -= out[kept..].width();
    out.truncate(kept);
    format!("{out}{:.<dots$}{:2$}", "", "", width - used - dots)
}

pub fn put(buf: &mut Buffer, area: Rect, y: u16, text: &str, style: Style) {
    if y < area.height {
        buf.set_stringn(area.x, area.y + y, text, area.width.into(), style);
    }
}

pub fn rule(buf: &mut Buffer, area: Rect, y: u16, style: Style) {
    put(buf, area, y, &"─".repeat(area.width.into()), style);
}

/// "1.2M"
pub fn short(count: i64) -> String {
    let (value, unit) = if count < 1_000 {
        return count.to_string();
    } else if count < 1_000_000 {
        (count as f64 / 1e3, "K")
    } else if count < 1_000_000_000 {
        (count as f64 / 1e6, "M")
    } else {
        (count as f64 / 1e9, "B")
    };
    if value < 10.0 {
        let text = format!("{value:.1}");
        format!("{}{unit}", text.trim_end_matches(".0"))
    } else {
        format!("{value:.0}{unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_fill_their_columns_exactly() {
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(fit("abcdef", 5), "ab...");
        assert_eq!(fit("ab cdef", 6), "ab... ");
        assert_eq!(fit("音楽音楽", 6), "音... ");
        for width in 0..12 {
            assert_eq!(fit("音楽 and more", width).width(), width);
        }
    }

    #[test]
    fn numbers_are_short() {
        assert_eq!(short(950), "950");
        assert_eq!(short(1_000), "1K");
        assert_eq!(short(1_250_000), "1.2M");
        assert_eq!(short(71_000_000), "71M");
        assert_eq!(short(3_000_000_000), "3B");
    }
}
