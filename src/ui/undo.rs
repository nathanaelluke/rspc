//! Undo and redo for the forms.

const MAX_STEPS: usize = 200;

/// The current state with those before it, and those that were undone.
#[derive(Default)]
pub struct History<T> {
    now: T,
    past: Vec<T>,
    future: Vec<T>,
}

impl<T: Clone + PartialEq> History<T> {
    pub fn new(now: T) -> Self {
        Self {
            now,
            past: Vec::new(),
            future: Vec::new(),
        }
    }

    /// Something else than the user changed the state.
    pub fn follow(&mut self, state: T) {
        self.now = state;
    }

    /// Remember the last state if the user changed something.
    pub fn record(&mut self, state: T) {
        if state != self.now {
            self.past.push(std::mem::replace(&mut self.now, state));
            if self.past.len() > MAX_STEPS {
                self.past.remove(0);
            }
            self.future.clear();
        }
    }

    /// Go one step back or forward. Returns the state to restore.
    pub fn step(&mut self, back: bool) -> Option<T> {
        let (from, to) = if back {
            (&mut self.past, &mut self.future)
        } else {
            (&mut self.future, &mut self.past)
        };
        let state = from.pop()?;
        to.push(std::mem::replace(&mut self.now, state.clone()));
        Some(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_go_back_and_forward() {
        let mut history = History::new(0);
        for state in [0, 1, 1, 2] {
            history.record(state);
        }
        assert_eq!(history.step(false), None);
        assert_eq!(history.step(true), Some(1));
        assert_eq!(history.step(true), Some(0));
        assert_eq!(history.step(true), None);
        assert_eq!(history.step(false), Some(1));
        history.record(3);
        assert_eq!(history.step(false), None);
        assert_eq!(history.step(true), Some(1));
    }
}
