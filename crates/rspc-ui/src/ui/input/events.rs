use crossterm::event::{KeyCode, KeyModifiers};

use crate::config::keys::Key;

#[derive(Debug)]
pub enum InputResultEvent {
    Push,
    Pop,
    Confirm,
    NoChange,
    Cancel,
}

#[derive(Debug, Clone, Copy)]
pub enum InputEvent {
    Push(char),

    // Delete
    PopLeft,
    PopRight,
    PopWordLeft,
    PopWordRight,
    DeleteToStart,
    DeleteToEnd,

    // Movement
    Forward,
    Back,
    Start,
    End,
    ForwardWord,
    BackWord,
}

impl InputEvent {
    pub fn from_key_event(ev: Key) -> Option<Self> {
        let control = ev.modifiers.contains(KeyModifiers::CONTROL);
        let alt = ev.modifiers.contains(KeyModifiers::ALT);

        match ev.key {
            // Movement
            KeyCode::Left if control => Some(InputEvent::BackWord),
            KeyCode::Right if control => Some(InputEvent::ForwardWord),
            KeyCode::Left => Some(InputEvent::Back),
            KeyCode::Right => Some(InputEvent::Forward),
            KeyCode::Char('b') if control => Some(InputEvent::Back),
            KeyCode::Char('f') if control => Some(InputEvent::Forward),
            KeyCode::Char('b') if alt => Some(InputEvent::BackWord),
            KeyCode::Char('f') if alt => Some(InputEvent::ForwardWord),
            KeyCode::Char('a') if control => Some(InputEvent::Start),
            KeyCode::Char('e') if control => Some(InputEvent::End),

            // Delete
            KeyCode::Char('h') if control => Some(InputEvent::PopLeft),
            KeyCode::Char('d') if control => Some(InputEvent::PopRight),
            KeyCode::Char('u') if control => Some(InputEvent::DeleteToStart),
            KeyCode::Char('k') if control => Some(InputEvent::DeleteToEnd),
            KeyCode::Char('w') if control => Some(InputEvent::PopWordLeft),
            KeyCode::Backspace if alt => Some(InputEvent::PopWordLeft),
            KeyCode::Char('d') if alt => Some(InputEvent::PopWordRight),
            KeyCode::Backspace => Some(InputEvent::PopLeft),

            // AltGr is reported as both, a shortcut has only one of them.
            KeyCode::Char(c) if control == alt => Some(InputEvent::Push(c)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(KeyModifiers::NONE, true)]
    #[case(KeyModifiers::SHIFT, true)]
    #[case(KeyModifiers::CONTROL | KeyModifiers::ALT, true)]
    #[case(KeyModifiers::CONTROL, false)]
    #[case(KeyModifiers::ALT, false)]
    fn an_unbound_shortcut_types_nothing(#[case] modifiers: KeyModifiers, #[case] types: bool) {
        let event = InputEvent::from_key_event(Key {
            key: KeyCode::Char('q'),
            modifiers,
        });
        assert_eq!(matches!(event, Some(InputEvent::Push('q'))), types);
    }

    #[test]
    fn alt_does_not_turn_an_editing_shortcut_into_text() {
        let event = |key| {
            let modifiers = KeyModifiers::CONTROL | KeyModifiers::ALT;
            InputEvent::from_key_event(Key { key, modifiers })
        };
        // Some terminals send this for Alt and Backspace.
        assert!(matches!(
            event(KeyCode::Char('h')),
            Some(InputEvent::PopLeft)
        ));
        assert!(matches!(event(KeyCode::Left), Some(InputEvent::BackWord)));
    }
}
