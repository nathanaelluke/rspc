//! What the rspc player tells about GX, which finds known and new songs.
use std::collections::HashMap;

use serde::Deserialize;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GxSession {
    /// Songs are added whenever the queue is about to end.
    pub endless: bool,
    /// The map is there.
    pub ready: bool,
    /// The map or new songs are being prepared.
    pub busy: bool,
    pub problem: Option<String>,
    /// The text boxes by name.
    pub inputs: HashMap<String, String>,
    /// Why the text in a box cannot be used.
    pub problems: HashMap<String, String>,
    /// Changes when the map does.
    pub version: u64,
    pub picks: Vec<GxPick>,
}

/// A song that GX put into the queue.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GxPick {
    /// Its queue ID.
    pub id: u32,
    pub batch: u32,
    pub title: String,
    /// Its place among the stars of the same version of the map.
    pub star: Option<usize>,
}

/// All songs in small numbers.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GxStars {
    pub version: u64,
    /// The regions by view.
    pub regions: HashMap<String, Vec<GxRegion>>,
    /// Place, heard, fits what is typed, and its region in each view. What is
    /// unknown is -1. Similar songs are next to each other.
    pub stars: Vec<[i32; 8]>,
}

/// Songs that belong together.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GxRegion {
    pub name: String,
    /// The box that asks for these songs, and what to type into it.
    pub input: String,
    pub text: String,
}
