use serde::{Deserialize, Serialize};

/// What the map of GX shows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GxView {
    #[default]
    Genre,
    Released,
    Plays,
    Listeners,
}

/// The daemon reads more options from the same section.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Gx {
    /// How many songs to add while the box is empty.
    pub songs: usize,
    /// The view to begin with.
    pub view: GxView,
    /// 0 keeps the galaxy still.
    pub rotation_speed: f64,
}

impl Default for Gx {
    fn default() -> Self {
        Self {
            songs: 5,
            view: GxView::default(),
            rotation_speed: 1.0,
        }
    }
}
