//! Parses the GX input boxes into criteria for the picker. Every box is
//! optional.
use super::vibe_text::VibeText;
use crate::gx::{Inputs, MAX_SONGS};
use serde::Serialize;
use std::collections::BTreeMap;

/// Inclusive minimum and maximum.
pub type Range = (u64, u64);
/// Monthly listeners up to which an artist is niche, and from which one is a hit.
const ARTIST_SIZES: (u64, u64) = (100_000, 5_000_000);

/// Artist size by monthly listeners: 0 is niche, 1 is medium, 2 is a hit
/// artist.
pub fn artist_size(listeners: u64) -> usize {
    usize::from(listeners > ARTIST_SIZES.0) + usize::from(listeners >= ARTIST_SIZES.1)
}
/// Default shares of small, medium and large artists among the new songs.
/// Without them, popular artists would dominate.
pub const SIZE_SHARES: [f32; 3] = [0.4, 0.4, 0.2];

/// Spotify reports 0 plays below this count.
const MIN_REPORTED_PLAYS: u64 = 1000;
/// Whether the play count is known to be within the range.
pub fn played(range: Range, count: u64) -> bool {
    let (least, most) = range;
    if count == 0 {
        least <= 1 && most >= MIN_REPORTED_PLAYS - 1
    } else {
        (least..=most).contains(&count)
    }
}

/// Whether the share allows known songs (`heard`) or new ones at all.
pub fn wants(share: Option<f32>, heard: bool) -> bool {
    share.is_none_or(|share| if heard { share > 0.0 } else { share < 1.0 })
}

/// Parsed criteria.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Criteria {
    /// Vibe texts to match, in lowercase.
    pub vibes: Vec<String>,
    /// Vibe texts to leave out.
    pub without: Vec<String>,
    pub released: Option<(i32, i32)>,
    /// Range of plays on Spotify.
    pub plays: Option<Range>,
    /// Range of monthly listeners of the song's best-known artist.
    pub listeners: Option<Range>,
    /// Share of known songs.
    pub heard: Option<f32>,
    /// Share of songs by known artists.
    pub known: Option<f32>,
}
impl Criteria {
    /// Identifies these criteria in the list of past searches.
    pub fn key(&self) -> String {
        serde_json::to_string(self).expect("criteria are valid JSON")
    }
    /// Whether a popularity limit is set.
    pub fn sized(&self) -> bool {
        self.plays.is_some() || self.listeners.is_some()
    }
}

/// Parse the boxes. The map explains the boxes that could not be read.
pub fn read(inputs: &Inputs) -> (Criteria, BTreeMap<String, String>) {
    let mut problems = BTreeMap::new();
    let text = |name| inputs.get(name).to_lowercase();
    let vibe = VibeText::read(inputs.get("sound"));
    let mut criteria = Criteria {
        vibes: vibe.vibes,
        without: vibe.without,
        released: years(&text("released")),
        plays: counts(&text("plays")),
        listeners: counts(&text("listeners")),
        heard: share(&text("heard")),
        known: share(&text("known")),
    };
    let years = "1994, 1990-1999, 2015- or -2000";
    let counts = "10k-200k, 1m- or -1m";
    let shares = "a percentage from 0 to 100";
    for (name, understood, help) in [
        ("released", criteria.released.is_some(), years),
        ("plays", criteria.plays.is_some(), counts),
        ("listeners", criteria.listeners.is_some(), counts),
        ("heard", criteria.heard.is_some(), shares),
        ("known", criteria.known.is_some(), shares),
    ] {
        let text = inputs.get(name);
        if !understood && !text.is_empty() {
            let problem = format!("\"{text}\" is not understood. Try {help}");
            problems.insert(name.to_owned(), problem);
        }
    }
    if (criteria.plays).is_some_and(|(_, most)| most < MIN_REPORTED_PLAYS - 1) {
        criteria.plays = None;
        let problem = "Spotify only counts from 1,000 plays";
        problems.insert("plays".into(), problem.into());
    }
    (criteria, problems)
}

/// The number of songs, and an error for an invalid text. An empty box means
/// the default.
pub fn songs(inputs: &Inputs, usual: usize) -> (usize, Option<String>) {
    let usual = usual.clamp(1, MAX_SONGS);
    let text = inputs.get("songs");
    match text.parse() {
        Ok(count @ 1..=MAX_SONGS) => (count, None),
        _ if text.is_empty() => (usual, None),
        _ => {
            let help = format!("\"{text}\" is not understood. Try a number up to {MAX_SONGS}");
            (usual, Some(help))
        }
    }
}

fn share(text: &str) -> Option<f32> {
    match text {
        "none" => return Some(0.0),
        "all" => return Some(1.0),
        _ => {}
    }
    let percent: f32 = text.trim_end_matches('%').trim().parse().ok()?;
    (0.0..=100.0).contains(&percent).then_some(percent / 100.0)
}

/// "5-10", "5-" or "-10". An open side gets the lowest or highest number.
fn range<T: Copy + Ord>(
    text: &str,
    (lowest, highest): (T, T),
    read: impl Fn(&str) -> Option<T>,
) -> Option<(T, T)> {
    let (first, last) = text.split_once('-')?;
    let (first, last) = match (first.trim(), last.trim()) {
        ("", "") => return None,
        ("", last) => (lowest, read(last)?),
        (first, "") => (read(first)?, highest),
        (first, last) => (read(first)?, read(last)?),
    };
    Some((first.min(last), first.max(last)))
}

fn years(text: &str) -> Option<(i32, i32)> {
    let year = |text: &str| {
        let year = text.parse().ok();
        year.filter(|year| (1900..=2100).contains(year))
    };
    let single = year(text).map(|year| (year, year));
    single.or_else(|| range(text, (i32::MIN, i32::MAX), year))
}

/// Parse "25000", "25k" or "1.5m".
fn count(text: &str) -> Option<u64> {
    let factors = [('k', 1e3), ('m', 1e6), ('b', 1e9)];
    let unit = factors
        .iter()
        .find_map(|(unit, factor)| Some((text.strip_suffix(*unit)?, *factor)));
    let (number, factor) = unit.unwrap_or((text, 1.0));
    let value = number.trim().parse::<f64>().ok()? * factor;
    (0.0..=1e12).contains(&value).then_some(value as u64)
}
fn counts(text: &str) -> Option<Range> {
    // A single number is an upper limit.
    let single = count(text).map(|most| (0, most));
    single.or_else(|| range(text, (0, u64::MAX), count))
}

#[cfg(test)]
mod tests;
