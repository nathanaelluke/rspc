use std::time::{Duration, Instant};

use crossterm::event::{
    MouseButton, MouseEvent as CTMouseEvent, MouseEventKind as CTMouseEventKind,
};
use ratatui::layout::{Position, Rect};

const DOUBLE_CLICK_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Default, Clone, Copy)]
pub struct MouseEventTracker {
    last_left_click: Option<TimedMouseEvent>,
    drag_start_position: Option<Position>,
}

impl MouseEventTracker {
    pub fn track_and_get(&mut self, event: CTMouseEvent) -> Option<MouseEvent> {
        self.crossterm_ev_to_mouse_event(event)
            .inspect(|ev| match ev.kind {
                MouseEventKind::LeftClick => {
                    self.last_left_click = Some(TimedMouseEvent {
                        x: ev.x,
                        y: ev.y,
                        time: Instant::now(),
                    });
                    self.drag_start_position = Some((*ev).into());
                }
                MouseEventKind::DoubleClick => {
                    self.last_left_click = None;
                    self.drag_start_position = None;
                }
                MouseEventKind::Drag { .. } => {
                    // keep the drag start position until drag ends
                }
                _ => {
                    self.drag_start_position = None;
                }
            })
    }

    fn crossterm_ev_to_mouse_event(&self, value: CTMouseEvent) -> Option<MouseEvent> {
        let x = value.column;
        let y = value.row;

        let kind = match value.kind {
            CTMouseEventKind::Down(MouseButton::Left)
                if self.last_left_click.is_some_and(|c| c.is_doubled(x, y)) =>
            {
                MouseEventKind::DoubleClick
            }
            CTMouseEventKind::Down(MouseButton::Left) => MouseEventKind::LeftClick,
            CTMouseEventKind::Down(MouseButton::Right) => MouseEventKind::RightClick,
            CTMouseEventKind::Down(MouseButton::Middle) => MouseEventKind::MiddleClick,
            CTMouseEventKind::ScrollDown => MouseEventKind::ScrollDown,
            CTMouseEventKind::ScrollUp => MouseEventKind::ScrollUp,
            CTMouseEventKind::Drag(MouseButton::Left) => MouseEventKind::Drag {
                drag_start_position: self.drag_start_position.unwrap_or(Position { x, y }),
            },
            CTMouseEventKind::Up(_)
            | CTMouseEventKind::Drag(_)
            | CTMouseEventKind::Moved
            | CTMouseEventKind::ScrollLeft
            | CTMouseEventKind::ScrollRight => return None,
        };

        Some(MouseEvent { x, y, kind })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MouseEvent {
    pub x: u16,
    pub y: u16,
    pub kind: MouseEventKind,
}

#[derive(Debug, Clone, Copy)]
pub enum MouseEventKind {
    LeftClick,
    DoubleClick,
    MiddleClick,
    RightClick,
    ScrollDown,
    ScrollUp,
    Drag { drag_start_position: Position },
}

#[derive(Debug, Clone, Copy)]
struct TimedMouseEvent {
    x: u16,
    y: u16,
    time: Instant,
}

impl TimedMouseEvent {
    fn is_doubled(&self, x: u16, y: u16) -> bool {
        if self.x != x || self.y != y {
            return false;
        }

        self.time.elapsed() < DOUBLE_CLICK_TIMEOUT
    }
}

impl From<MouseEvent> for Position {
    fn from(value: MouseEvent) -> Self {
        Self {
            x: value.x,
            y: value.y,
        }
    }
}

/// Calculates how far down the viewport is scrolled, from 0.0 to 1.0. Returns
/// `None` if the event is not considered a scrollbar interaction.
pub fn calculate_scrollbar_position(event: MouseEvent, scrollbar_area: Rect) -> Option<f64> {
    if !is_scrollbar_interaction(event, scrollbar_area) {
        return None;
    }

    let clicked_y = event.y.saturating_sub(scrollbar_area.y);
    let scrollbar_height = scrollbar_area.height;

    let target_idx = if clicked_y >= scrollbar_height.saturating_sub(1) {
        // clicking at the bottom selects the last item
        1.0
    } else {
        f64::from(clicked_y) / f64::from(scrollbar_height.saturating_sub(1))
    };

    Some(target_idx)
}

/// check if a mouse event should interact with the scrollbar, considering drag
/// start position
fn is_scrollbar_interaction(event: MouseEvent, scrollbar_area: Rect) -> bool {
    if scrollbar_area.height == 0 {
        return false;
    }

    let scrollbar_x = scrollbar_area.right().saturating_sub(1);

    match event.kind {
        MouseEventKind::LeftClick => {
            // For clicks, require exact x position on scrollbar
            event.x == scrollbar_x && scrollbar_area.contains(event.into())
        }
        MouseEventKind::Drag {
            drag_start_position,
        } => {
            // For drags, check if drag started on scrollbar or current position is on
            // scrollbar
            (drag_start_position.x == scrollbar_x && scrollbar_area.contains(drag_start_position))
                || (event.x == scrollbar_x && scrollbar_area.contains(event.into()))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_calculate_scrollbar_index_basic() {
        let scrollbar_area = Rect::new(10, 5, 1, 10);

        let event = MouseEvent {
            x: 10,
            y: 5,
            kind: MouseEventKind::LeftClick,
        };
        assert_eq!(
            calculate_scrollbar_position(event, scrollbar_area,),
            Some(0.0)
        );

        let event = MouseEvent {
            x: 10,
            y: 14,
            kind: MouseEventKind::LeftClick,
        };
        assert_eq!(
            calculate_scrollbar_position(event, scrollbar_area,),
            Some(1.0)
        );

        let event = MouseEvent {
            x: 10,
            y: 9,
            kind: MouseEventKind::LeftClick,
        };
        assert_eq!(
            calculate_scrollbar_position(event, scrollbar_area,),
            Some(4.0 / 9.0) // 0.4444...
        );
    }

    #[test]
    fn test_calculate_scrollbar_index_edge_cases() {
        let scrollbar_area = Rect::new(10, 5, 1, 10);

        let event = MouseEvent {
            x: 10,
            y: 20,
            kind: MouseEventKind::LeftClick,
        };
        assert_eq!(calculate_scrollbar_position(event, scrollbar_area,), None);

        let zero_height_area = Rect::new(10, 5, 1, 0);
        let event = MouseEvent {
            x: 10,
            y: 5,
            kind: MouseEventKind::LeftClick,
        };
        assert_eq!(calculate_scrollbar_position(event, zero_height_area,), None);
    }

    #[test]
    fn test_scrollbar_interaction_detection() {
        let scrollbar_area = Rect::new(10, 5, 1, 10);
        let scrollbar_x = scrollbar_area.right().saturating_sub(1); // x = 10

        let click_event = MouseEvent {
            x: scrollbar_x,
            y: 7,
            kind: MouseEventKind::LeftClick,
        };
        assert!(is_scrollbar_interaction(click_event, scrollbar_area,));

        let click_event = MouseEvent {
            x: scrollbar_x + 1,
            y: 7,
            kind: MouseEventKind::LeftClick,
        };
        assert!(!is_scrollbar_interaction(click_event, scrollbar_area,));

        let drag_start = Position {
            x: scrollbar_x,
            y: 7,
        };
        let drag_event = MouseEvent {
            x: scrollbar_x + 1,
            y: 9,
            kind: MouseEventKind::Drag {
                drag_start_position: drag_start,
            },
        };
        assert!(is_scrollbar_interaction(drag_event, scrollbar_area));

        let drag_start_off = Position {
            x: scrollbar_x + 1,
            y: 7,
        };
        let drag_event = MouseEvent {
            x: scrollbar_x + 1,
            y: 9,
            kind: MouseEventKind::Drag {
                drag_start_position: drag_start_off,
            },
        };
        assert!(!is_scrollbar_interaction(drag_event, scrollbar_area));

        let drag_event = MouseEvent {
            x: scrollbar_x,
            y: 9,
            kind: MouseEventKind::Drag {
                drag_start_position: drag_start,
            },
        };
        assert!(is_scrollbar_interaction(drag_event, scrollbar_area));
    }

    #[test]
    fn test_calculate_scrollbar_index_drag_behavior() {
        let scrollbar_area = Rect::new(10, 5, 1, 10);

        let drag_event = MouseEvent {
            x: 10,
            y: 9,
            kind: MouseEventKind::Drag {
                drag_start_position: Position { x: 10, y: 9 },
            },
        };
        let result = calculate_scrollbar_position(drag_event, scrollbar_area);
        assert!(result.is_some());
        let index = result.expect("result should be Some as confirmed by assertion");
        assert!(index > 0.0 && index < 1.0);
    }
}
