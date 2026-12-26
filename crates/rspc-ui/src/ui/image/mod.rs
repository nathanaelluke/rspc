use std::io::Write;

use anyhow::Result;
use crossterm::{
    cursor::{RestorePosition, SavePosition},
    queue,
    style::{Colors, ResetColor, SetColors},
};
use ratatui::{
    buffer::{Buffer, CellDiffOption},
    layout::Rect,
};

use crate::shared::{macros::csi_move, tmux};

pub mod block;
pub mod facade;
pub mod iterm2;
pub mod kitty;
pub mod sixel;
pub mod ueberzug;

/// Restore cells changed by an image protocol without clearing other panes.
pub fn invalidate_area(buffer: &mut Buffer, area: Rect) {
    for position in area.intersection(*buffer.area()).positions() {
        buffer[position].set_diff_option(CellDiffOption::AlwaysUpdate);
    }
}

/// The 1-based terminal position of the area's corner, for sequences that tmux
/// passes on without knowing about its panes.
fn terminal_position(area: Rect) -> (u16, u16) {
    let (pane_x, pane_y) = if tmux::is_inside_tmux() {
        tmux::pane_position().unwrap_or_else(|err| {
            log::error!(err:?; "Failed to get tmux pane position, using the unadjusted one");
            (0, 0)
        })
    } else {
        (0, 0)
    };
    (area.x + 1 + pane_x, area.y + 1 + pane_y)
}

pub fn clear_area(
    w: &mut impl Write,
    bg_color: Option<crossterm::style::Color>,
    area: Rect,
) -> Result<()> {
    let colors = Colors {
        background: bg_color,
        foreground: None,
    };
    queue!(w, SetColors(colors))?;
    queue!(w, SavePosition)?;
    let blank = " ".repeat(area.width.into());
    for y in area.top()..area.bottom() {
        csi_move!(w, area.x, y)?;
        w.write_all(blank.as_bytes())?;
    }
    queue!(w, RestorePosition, ResetColor)?;
    w.flush()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use ratatui::{
        Terminal,
        backend::{Backend, TestBackend},
        buffer::Cell,
        style::{Color, Style},
        widgets::Block,
    };

    use super::*;

    #[test]
    fn image_cleanup_restores_unchanged_modal_cells_without_clearing_other_panes() {
        let mut terminal = Terminal::new(TestBackend::new(12, 5)).expect("terminal");
        let render = |frame: &mut ratatui::Frame| {
            frame.render_widget(
                Block::default().style(Style::default().bg(Color::DarkGray)),
                frame.area(),
            );
        };
        terminal.draw(render).expect("initial frame");

        // Simulate an image backend changing cells outside Ratatui's frame.
        let image = Rect::new(2, 1, 4, 2);
        let external = Cell::new("#");
        terminal
            .backend_mut()
            .draw(image.positions().map(|p| (p.x, p.y, &external)))
            .expect("image overlay");
        terminal
            .backend_mut()
            .draw(std::iter::once((0, 0, &external)))
            .expect("unrelated overlay");

        terminal
            .draw(|frame| {
                render(frame);
                invalidate_area(frame.buffer_mut(), image);
            })
            .expect("repaint image area");

        let buffer = terminal.backend().buffer();
        for position in image.positions() {
            assert_eq!(buffer[position].symbol(), " ");
            assert_eq!(buffer[position].bg, Color::DarkGray);
        }
        assert_eq!(buffer[(0, 0)].symbol(), "#");
    }

    #[test]
    fn image_cleanup_is_clipped_to_the_current_viewport() {
        let previous = Buffer::empty(Rect::new(0, 0, 12, 5));
        let mut next = previous.clone();
        invalidate_area(&mut next, Rect::new(10, 3, 20, 20));
        let cells = previous
            .diff(&next)
            .into_iter()
            .map(|(x, y, _)| (x, y))
            .collect::<Vec<_>>();
        assert_eq!(cells, [(10, 3), (11, 3), (10, 4), (11, 4)]);
    }
}
