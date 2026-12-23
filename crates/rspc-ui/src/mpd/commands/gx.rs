//! What the rspc player tells about GX, its endless mix of known and new songs.
use std::collections::HashMap;

use serde::Deserialize;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GxSession {
    pub on: bool,
    /// The map is there.
    pub ready: bool,
    /// What is being prepared.
    pub working: Option<String>,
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
    /// The names of regions and their places from -1000 to 1000.
    pub labels: Vec<(String, i32, i32)>,
    /// Place, heard, fits what is typed, and the ranks from 0 to 1000 by
    /// release, song plays, artist listeners, when it was heard, tempo, energy,
    /// mood and texture. A rank of -1 is unknown.
    pub stars: Vec<[i32; 12]>,
    pub scales: GxScales,
}

/// The values at every quarter of the ranks.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct GxScales {
    pub released: Vec<i64>,
    pub plays: Vec<i64>,
    pub listeners: Vec<i64>,
    pub listened: Vec<i64>,
    pub tempo: Vec<i64>,
}
