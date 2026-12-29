//! What the player and the GX tab tell each other, as JSON.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Maximum number of songs per request.
pub const MAX_SONGS: usize = 500;
const MAX_TEXT: usize = 200;

/// How the galaxy is divided into regions.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
pub enum View {
    #[default]
    Genre,
    Released,
    Plays,
    Listeners,
}
impl View {
    pub const ALL: [Self; 4] = [Self::Genre, Self::Released, Self::Plays, Self::Listeners];

    /// The same names as next to the boxes.
    pub fn name(self) -> &'static str {
        ["Genre", "Released", "Song plays", "Artist listeners"][self as usize]
    }
    pub fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }
    pub fn previous(self) -> Self {
        Self::ALL[(self as usize + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// The text of the boxes by name, without empty ones.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inputs(BTreeMap<String, String>);
impl Inputs {
    const NAMES: [&str; 7] = [
        "sound",
        "released",
        "plays",
        "listeners",
        "heard",
        "known",
        "songs",
    ];
    pub fn get(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }
    /// Returns false if there is no such box.
    pub fn set(&mut self, name: &str, value: &str) -> bool {
        let value: String = value.trim().chars().take(MAX_TEXT).collect();
        if value.is_empty() {
            self.0.remove(name);
        } else if Self::NAMES.contains(&name) {
            self.0.insert(name.to_owned(), value);
        }
        Self::NAMES.contains(&name)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Session {
    /// Songs are added whenever the queue is about to end.
    pub endless: bool,
    /// There is a map to load.
    pub ready: bool,
    /// The map or new songs are being prepared.
    pub busy: bool,
    pub problem: Option<String>,
    pub inputs: Inputs,
    /// Why the text in a box cannot be used.
    pub problems: BTreeMap<String, String>,
    /// Changes whenever the map has to be loaded again.
    pub version: u64,
    pub picks: Vec<Pick>,
}

/// A song that GX put into the queue.
#[derive(Debug, Serialize, Deserialize)]
pub struct Pick {
    /// The queue ID.
    pub id: u32,
    pub batch: u32,
    /// Index into the stars of the same map version.
    pub star: Option<usize>,
}

/// Songs that belong together.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub name: String,
    /// The box that selects these songs, and the text to type into it.
    pub input: String,
    pub text: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Map {
    pub version: u64,
    /// The regions of each of `View::ALL`.
    pub regions: [Vec<Region>; View::ALL.len()],
    pub stars: Vec<Star>,
}

/// One song. Similar songs are close to each other.
#[derive(Debug, Serialize, Deserialize)]
pub struct Star {
    /// Coordinates between -1000 and 1000.
    pub x: i32,
    pub y: i32,
    /// The user knows the song.
    pub heard: bool,
    /// The song matches the text boxes.
    pub matches: bool,
    /// The index of its region in every view, if known.
    pub regions: [Option<usize>; View::ALL.len()],
}
