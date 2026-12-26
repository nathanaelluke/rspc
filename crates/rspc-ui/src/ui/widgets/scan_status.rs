use std::time::Instant;

const DEFAULT_LOADING_CHARS: [&str; 8] = ["⣻", "⣽", "⣾", "⣷", "⣯", "⣟", "⡿", "⢿"];

#[derive(Debug)]
pub struct ScanStatus {
    update_start: Option<Instant>,
}

impl ScanStatus {
    pub fn new(update_start: Option<Instant>) -> Self {
        Self { update_start }
    }

    /// The current frame of the spinner, or nothing when no scan is running.
    pub fn get_str(&self) -> Option<&'static str> {
        let frame = self.update_start?.elapsed().as_millis() as usize / 250;
        Some(DEFAULT_LOADING_CHARS[frame % DEFAULT_LOADING_CHARS.len()])
    }
}
