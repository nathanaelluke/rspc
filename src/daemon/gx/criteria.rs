//! Parses the GX input boxes into criteria for the picker. Every box is
//! optional.
use super::vibe_text::VibeText;
use crate::gx::{Inputs, MAX_SONGS};
use chrono::{DateTime, Datelike, Utc};
use serde::Serialize;
use std::collections::BTreeMap;

/// Inclusive minimum and maximum.
pub type Range = (u64, u64);
/// Limits for "niche" and "hits", in plays per song and listeners per artist.
const SONG_SIZES: (u64, u64) = (1_000_000, 100_000_000);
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
pub fn read(inputs: &Inputs, now: DateTime<Utc>) -> (Criteria, BTreeMap<String, String>) {
    let mut problems = BTreeMap::new();
    let text = |name| normalized(inputs.get(name));
    let vibe = VibeText::read(inputs.get("sound"));
    let mut criteria = Criteria {
        vibes: vibe.vibes,
        without: vibe.without,
        released: years(&text("released"), now.year()),
        plays: counts(&text("plays"), SONG_SIZES),
        listeners: counts(&text("listeners"), ARTIST_SIZES),
        heard: share(&text("heard")),
        known: share(&text("known")),
    };
    let years = "90s, 2015-2020 or before 2000";
    let counts = "niche, hits, under 1m or 10k-200k";
    let shares = "a percentage, all or none";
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

/// Lowercase, and with "-" for every way to write a range.
fn normalized(text: &str) -> String {
    let text = text.to_lowercase().replace(['–', '—'], "-");
    let text = format!(" {text} ").replace(" to ", "-");
    let sides: Vec<_> = text.split('-').map(str::trim).collect();
    sides.join("-")
}

fn share(text: &str) -> Option<f32> {
    let percent = match text {
        "all" | "only" => 100.0,
        "most" => 75.0,
        "half" => 50.0,
        "some" | "few" => 25.0,
        "none" => 0.0,
        _ => text.trim_end_matches('%').trim().parse().ok()?,
    };
    (0.0..=100.0).contains(&percent).then_some(percent / 100.0)
}

/// What is typed instead of "a-" or "-b". The first word of each excludes the
/// number itself.
const MINIMUM: [&str; 5] = ["after ", "since ", "from ", "over ", "min "];
const MAXIMUM: [&str; 5] = ["before ", "until ", "under ", "up to ", "max "];

/// The two sides of a range. Either can be empty.
fn sides(text: &str) -> Option<(&str, &str)> {
    let open = |words: [&str; 5]| words.iter().find_map(|word| text.strip_prefix(word));
    if let Some(least) = open(MINIMUM).or(text.strip_suffix('+')) {
        return Some((least.trim(), ""));
    }
    open(MAXIMUM)
        .map(|most| ("", most.trim()))
        .or_else(|| text.split_once('-'))
}

/// The first and last year of "1994", "88", "80s" or "late 90s".
fn period(text: &str) -> Option<(i32, i32)> {
    for (word, first, last) in [("early ", 0, 3), ("mid ", 3, 6), ("late ", 6, 9)] {
        if let Some(decade) = text.strip_prefix(word) {
            let (start, _) = period(decade).filter(|(start, end)| start != end)?;
            return Some((start + first, start + last));
        }
    }
    let decade = text.strip_suffix('s');
    let year = decade.unwrap_or(text);
    let digits = year.bytes().all(|digit| digit.is_ascii_digit());
    let year = match (year.len(), year.parse().ok().filter(|_| digits)?) {
        (2, year @ 0..30) => 2000 + year,
        (2, year) => 1900 + year,
        (4, year @ 1900..=2100) => year,
        _ => return None,
    };
    match decade {
        Some(_) => (year % 10 == 0).then_some((year, year + 9)),
        None => Some((year, year)),
    }
}
fn years(text: &str, this_year: i32) -> Option<(i32, i32)> {
    if matches!(text, "recent" | "new") {
        return Some((this_year - 1, i32::MAX));
    }
    if let Some(count) = text.strip_prefix("last ") {
        let count: i32 = count.strip_suffix(" years")?.parse().ok()?;
        return (1..=this_year)
            .contains(&count)
            .then_some((this_year + 1 - count, i32::MAX));
    }
    if let Some(period) = period(text) {
        return Some(period);
    }
    let (first, last) = sides(text)?;
    if first.is_empty() {
        let (start, end) = period(last)?;
        let end = if text.starts_with(MAXIMUM[0]) {
            start - 1
        } else {
            end
        };
        return Some((i32::MIN, end));
    }
    let (start, end) = period(first)?;
    if last.is_empty() {
        let start = if text.starts_with(MINIMUM[0]) {
            end + 1
        } else {
            start
        };
        return Some((start, i32::MAX));
    }
    let (other_start, other_end) = period(last)?;
    Some((start.min(other_start), end.max(other_end)))
}

/// Parse "25000", "25,000", "25k" or "1.5m".
fn count(text: &str) -> Option<u64> {
    let number = text.trim_end_matches(['k', 'm', 'b']);
    let factor = match &text[number.len()..] {
        "" => 1.0,
        "k" => 1e3,
        "m" => 1e6,
        "b" => 1e9,
        _ => return None,
    };
    let is_grouped = number.split(',').skip(1).all(|group| group.len() == 3);
    let number = number.replace(',', "");
    let value = number.trim().parse::<f64>().ok().filter(|_| is_grouped)? * factor;
    (0.0..=1e12).contains(&value).then_some(value as u64)
}
fn counts(text: &str, (small, large): Range) -> Option<Range> {
    match text {
        "niche" => return Some((0, small)),
        "medium" => return Some((small, large)),
        "hits" => return Some((large, u64::MAX)),
        _ => {}
    }
    // A single number is an upper limit.
    if let Some(most) = count(text) {
        return Some((0, most));
    }
    let (first, last) = sides(text)?;
    let most = if last.is_empty() {
        u64::MAX
    } else {
        count(last)?
    };
    if first.is_empty() {
        return (!last.is_empty()).then_some((0, most));
    }
    // "10-200k" means thousands on both sides, but "500-1k" does not.
    let unit = last.trim_start_matches(|c: char| !c.is_alphabetic());
    let least = match count(&format!("{first}{unit}")) {
        Some(least) if least <= most => least,
        _ => count(first)?,
    };
    Some((least.min(most), least.max(most)))
}

#[cfg(test)]
mod tests;
