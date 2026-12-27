//! Replies of the rspc player about GX, which finds known and new songs.
use std::collections::HashMap;

use serde::Deserialize;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GxSession {
    /// Songs are added whenever the queue is about to end.
    pub endless: bool,
    /// There is a map to load.
    pub ready: bool,
    /// The map or new songs are being prepared.
    pub busy: bool,
    pub problem: Option<String>,
    /// The text boxes by name.
    pub inputs: HashMap<String, String>,
    /// Why the text in a box cannot be used.
    pub problems: HashMap<String, String>,
    /// Changes whenever the map has to be loaded again.
    pub version: u64,
    pub picks: Vec<GxPick>,
}

/// A song that GX put into the queue.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GxPick {
    /// The queue ID.
    pub id: u32,
    pub batch: u32,
    pub title: String,
    /// Index into the stars of the same map version.
    pub star: Option<usize>,
}

/// The map with all songs.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GxMap {
    pub version: u64,
    /// The regions by view.
    pub regions: HashMap<String, Vec<GxRegion>>,
    pub stars: Vec<GxStar>,
}

/// The number of views, which each divide the map into regions.
pub const VIEWS: usize = 4;

/// One song. Similar songs are close to each other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(from = "[i32; 8]")]
pub struct GxStar {
    /// Coordinates between -1000 and 1000.
    pub x: i32,
    pub y: i32,
    /// The user knows the song.
    pub heard: bool,
    /// The song matches the text boxes.
    pub matches: bool,
    /// Index of the region in every view, if known.
    pub regions: [Option<usize>; VIEWS],
}

/// The player sends the fields of a star in this order, with -1 for unknown.
impl From<[i32; 8]> for GxStar {
    fn from([x, y, heard, matches, regions @ ..]: [i32; 8]) -> Self {
        Self {
            x,
            y,
            heard: heard != 0,
            matches: matches != 0,
            regions: regions.map(|region| usize::try_from(region).ok()),
        }
    }
}

/// Songs that belong together.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GxRegion {
    pub name: String,
    /// The box that selects these songs, and the text to type into it.
    pub input: String,
    pub text: String,
}
