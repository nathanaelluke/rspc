//! Colors, and small things to draw.
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Rect},
    style::{Color, Style},
    text::Line,
    widgets::{Block, BorderType, Clear, Widget},
};
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const BACKGROUND: Color = Color::from_u32(0x0010_1010);
pub const BAR: Color = Color::from_u32(0x0019_1919);
pub const LINE: Color = Color::from_u32(0x003a_3a3a);
pub const DIM: Color = Color::from_u32(0x0070_7070);
pub const SOFT: Color = Color::from_u32(0x00a0_a0a0);
pub const TEXT: Color = Color::from_u32(0x00d4_d4d4);
pub const WHITE: Color = Color::from_u32(0x00ff_ffff);

/// The item under the cursor.
pub const SELECTED: Style = Style::new().fg(WHITE).bg(LINE).bold();
/// The other selected items.
pub const PICKED: Style = Style::new().bg(Color::from_u32(0x0026_2626));
/// Items that stand out for another reason.
pub const HIGHLIGHTED: Style = Style::new().fg(SOFT).bold();
pub const STRONG: Style = Style::new().fg(WHITE).bold();

pub fn draw_text(buf: &mut Buffer, area: Rect, y: u16, text: &str, style: Style) {
    if y < area.height {
        buf.set_stringn(area.x, area.y + y, text, area.width.into(), style);
    }
}

pub fn draw_rule(buf: &mut Buffer, area: Rect, y: u16) {
    let rule = "─".repeat(area.width.into());
    draw_text(buf, area, y, &rule, Style::new().fg(LINE));
}

/// Draw a vertical line next to an area.
pub fn draw_column_line(buf: &mut Buffer, x: u16, area: Rect) {
    for y in area.rows().map(|row| row.y) {
        buf.set_string(x, y, "│", Style::new().fg(LINE));
    }
}

pub fn draw_centered(buf: &mut Buffer, area: Rect, line: &Line<'_>) {
    let start = (area.width / 2).saturating_sub(line.width() as u16 / 2);
    buf.set_line(area.x + start, area.y, line, area.width - start);
}

/// Clear the area of a popup and draw its frame. Returns the area inside.
pub fn popup(buf: &mut Buffer, area: Rect, title: &str) -> Rect {
    Clear.render(area, buf);
    let block = Block::bordered()
        .border_type(BorderType::Plain)
        .border_style(Style::new().fg(LINE))
        .style(Style::new().fg(TEXT).bg(BAR))
        .title_alignment(Alignment::Center)
        .title(title);
    let inner = block.inner(area);
    block.render(area, buf);
    inner
}

/// The text in at most this many columns, with dots at the end if it is longer.
pub fn shorten(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let dots = width.min(3);
    let mut used = 0;
    let fitting = text.graphemes(true).take_while(|grapheme| {
        used += grapheme.width();
        used + dots <= width
    });
    let text: String = fitting.collect();
    format!("{}{}", text.trim_end(), ".".repeat(dots))
}

/// The text in exactly this many columns.
pub fn fit_width(text: &str, width: usize) -> String {
    let text = shorten(text, width);
    let missing = width - text.width();
    text + &" ".repeat(missing)
}

pub fn clock(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

pub fn count(number: usize, name: &str) -> String {
    let plural = if number == 1 { "" } else { "s" };
    format!("{number} {name}{plural}")
}

/// Draw a line that moves to the left if it is too long.
pub fn draw_moving_line(buf: &mut Buffer, area: Rect, line: &Line<'_>, elapsed: Duration) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    if line.width() <= area.width.into() {
        draw_centered(buf, area, line);
        return;
    }
    let mut round = line.clone();
    round.push_span(" | ");
    let offset = (elapsed.as_secs_f64().round() as usize) % round.width();
    let twice = Line::from([round.spans.clone(), round.spans].concat());
    let mut skipped = 0;
    let mut x = area.x;
    for grapheme in twice.styled_graphemes(Style::new()) {
        let width = grapheme.symbol.width();
        if skipped < offset {
            skipped += width;
            if skipped > offset {
                x += (skipped - offset) as u16;
            }
        } else if x + width as u16 > area.right() {
            break;
        } else if width > 0 {
            buf.set_stringn(x, area.y, grapheme.symbol, width, grapheme.style);
            x += width as u16;
        }
    }
}

pub fn draw_progress(buf: &mut Buffer, area: Rect, part: f64) {
    let part = if part.is_finite() { part } else { 0.0 };
    let filled = (f64::from(area.width) * part).round() as u16;
    for x in 0..area.width {
        let last = x + 1 == area.width;
        let (symbol, color) = match x {
            _ if x < filled || last && filled == x => ("━", SOFT),
            _ if x == filled && filled > 0 => ("╸", SOFT),
            _ => ("─", LINE),
        };
        buf.set_string(area.x + x, area.y, symbol, Style::new().fg(color));
    }
}

/// Connect lines that meet, all over the screen.
pub fn join_lines(buf: &mut Buffer) {
    let area = buf.area;
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if buf[(x, y)].symbol() != "─" {
                continue;
            }
            let above = y > area.top() && buf[(x, y - 1)].symbol() == "│";
            let below = y + 1 < area.bottom() && buf[(x, y + 1)].symbol() == "│";
            let symbol = match (above, below) {
                (true, true) => "┼",
                (true, false) => "┴",
                (false, true) => "┬",
                (false, false) => continue,
            };
            buf[(x, y)].set_symbol(symbol);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_fill_their_columns_exactly() {
        assert_eq!(fit_width("abc", 5), "abc  ");
        assert_eq!(fit_width("abcdef", 5), "ab...");
        assert_eq!(fit_width("ab cdef", 6), "ab... ");
        assert_eq!(fit_width("音楽音楽", 6), "音... ");
        for width in 0..12 {
            assert_eq!(fit_width("音楽 and more", width).width(), width);
        }
    }

    #[test]
    fn progress_and_moving_lines() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 5, 3));
        let area = |y| Rect::new(0, y, 5, 1);
        draw_progress(&mut buf, area(0), 0.0);
        draw_progress(&mut buf, area(1), 0.4);
        draw_moving_line(
            &mut buf,
            area(2),
            &"abcdefgh".into(),
            Duration::from_secs(6),
        );
        let rows = buf
            .content
            .chunks(5)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>());
        assert_eq!(rows.collect::<Vec<_>>(), ["─────", "━━╸──", "gh | "]);
        // Wide characters and empty areas render without garbling or panicking.
        let mut wide = Buffer::empty(Rect::new(0, 0, 6, 1));
        draw_moving_line(
            &mut wide,
            Rect::new(0, 0, 6, 1),
            &"音楽音楽音楽".into(),
            Duration::from_secs(0),
        );
        assert_eq!(wide[(0, 0)].symbol(), "音");
        assert_eq!(wide[(2, 0)].symbol(), "楽");
        draw_moving_line(
            &mut wide,
            Rect::new(0, 0, 0, 0),
            &"音楽".into(),
            Duration::from_secs(0),
        );
        assert_eq!(clock(Duration::from_secs(3725)), "1:02:05");
    }
}
