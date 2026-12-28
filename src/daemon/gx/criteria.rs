//! Parses the GX input boxes into criteria for the picker. Every box is
//! optional.
use super::vibe_text::VibeText;
use chrono::{DateTime, Datelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Maximum number of songs per request.
pub const MAX_SONGS: usize = 500;
const MAX_TEXT: usize = 200;

/// The text of the input boxes. Field names are part of the protocol.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Inputs {
    pub sound: String,
    pub released: String,
    pub plays: String,
    pub listeners: String,
    pub heard: String,
    pub known: String,
    pub songs: String,
}
impl Inputs {
    pub fn set(&mut self, name: &str, value: &str) -> bool {
        let slot = match name {
            "sound" => &mut self.sound,
            "released" => &mut self.released,
            "plays" => &mut self.plays,
            "listeners" => &mut self.listeners,
            "heard" => &mut self.heard,
            "known" => &mut self.known,
            "songs" => &mut self.songs,
            _ => return false,
        };
        *slot = value.trim().chars().take(MAX_TEXT).collect();
        true
    }
}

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
pub fn read(inputs: &Inputs, now: DateTime<Utc>) -> (Criteria, BTreeMap<&'static str, String>) {
    let mut problems = BTreeMap::new();
    let vibe = VibeText::read(&inputs.sound);
    let mut criteria = Criteria {
        vibes: vibe.vibes,
        without: vibe.without,
        ..Default::default()
    };
    let mut explain = |name, text: &str, help: &str| {
        problems.insert(name, format!("\"{text}\" is not understood. Try {help}"));
    };
    let released = normalize_input(&inputs.released);
    if !released.is_empty() {
        criteria.released = years(&released, now.year());
        if criteria.released.is_none() {
            explain(
                "released",
                inputs.released.trim(),
                "90s, 2015-2020 or before 2000",
            );
        }
    }
    for (name, text, sizes, slot) in [
        ("plays", &inputs.plays, SONG_SIZES, &mut criteria.plays),
        (
            "listeners",
            &inputs.listeners,
            ARTIST_SIZES,
            &mut criteria.listeners,
        ),
    ] {
        let text = normalize_input(text);
        if !text.is_empty() {
            *slot = counts(&text, sizes);
            if slot.is_none() {
                explain(name, &text, "niche, hits, under 1m or 10k-200k");
            }
        }
    }
    for (name, text, slot) in [
        ("heard", &inputs.heard, &mut criteria.heard),
        ("known", &inputs.known, &mut criteria.known),
    ] {
        let text = normalize_input(text);
        if !text.is_empty() {
            *slot = share(&text);
            if slot.is_none() {
                explain(name, &text, "a percentage, all or none");
            }
        }
    }
    if let Some((_, most)) = criteria.plays
        && most < MIN_REPORTED_PLAYS - 1
    {
        criteria.plays = None;
        problems.insert("plays", "Spotify only counts from 1,000 plays".to_owned());
    }
    // The Artist listeners box takes precedence over the Vibe text.
    if inputs.released.trim().is_empty() {
        criteria.released = vibe.released;
    }
    if vibe.obscure && !criteria.sized() {
        criteria.listeners = Some((0, ARTIST_SIZES.0));
    }
    if inputs.heard.trim().is_empty() {
        criteria.heard = vibe.heard.map(|heard| f32::from(u8::from(heard)));
    }
    (criteria, problems)
}

/// The number of songs, and an error for an invalid text. An empty box means
/// the default.
pub fn songs(inputs: &Inputs, usual: usize) -> (usize, Option<String>) {
    let usual = usual.clamp(1, MAX_SONGS);
    let text = inputs.songs.trim();
    match amount(text) {
        Some(count @ 1..=MAX_SONGS) => (count, None),
        _ if text.is_empty() => (usual, None),
        _ => {
            let help = format!("\"{text}\" is not understood. Try a number up to {MAX_SONGS}");
            (usual, Some(help))
        }
    }
}

/// Parse "12" or "12 songs".
fn amount(text: &str) -> Option<usize> {
    let count = count(&normalize_input(text))?;
    usize::try_from(count).ok()
}

/// Normalize dashes, spaces and case.
fn normalize_input(text: &str) -> String {
    let mut text = text.to_lowercase();
    for (from, to) in [
        ("’", "'"),
        ("‘", "'"),
        ("—", "-"),
        ("–", "-"),
        ("−", "-"),
        ("..", " to "),
        ("≥", " at least "),
        (">=", " at least "),
        ("≤", " at most "),
        ("<=", " at most "),
    ] {
        text = text.replace(from, to);
    }
    let words: Vec<&str> = text
        .split_whitespace()
        .filter(|word| !matches!(*word, "the" | "about" | "around" | "roughly"))
        .collect();
    let text = words.join(" ");
    let text = text.trim_start_matches('~');
    if let Some((least, most)) = text
        .strip_prefix("between ")
        .and_then(|text| text.split_once(" and "))
    {
        return format!("{least} - {most}");
    }
    text.to_owned()
}

fn share(text: &str) -> Option<f32> {
    let percent = match text {
        "all" | "only" | "always" | "yes" | "everything" => 100.0,
        "most" | "mostly" | "many" | "lots" | "a lot" => 75.0,
        "half" | "a half" => 50.0,
        "third" | "a third" => 100.0 / 3.0,
        "some" | "few" | "a few" | "quarter" | "a quarter" => 25.0,
        "none" | "never" | "no" | "nothing" => 0.0,
        _ => {
            let number = |text: &str| -> Option<f32> {
                let text = text.trim_end_matches("percent").trim_end_matches('%');
                text.trim().replace(',', ".").parse().ok()
            };
            let sides = ["/", " out of ", " of ", " in "]
                .iter()
                .find_map(|between| text.split_once(between));
            match sides {
                Some((part, whole)) => {
                    let (part, whole) = (number(part)?, number(whole)?);
                    if whole <= 0.0 {
                        return None;
                    }
                    // "70/30" is a ratio of known to new songs.
                    let both = part + whole;
                    part / if both == 100.0 { both } else { whole } * 100.0
                }
                None => match number(text)? {
                    // "0.7" is already a fraction.
                    share if share > 0.0 && share < 1.0 && !text.contains('%') => share * 100.0,
                    percent => percent,
                },
            }
        }
    };
    (0.0..=100.0).contains(&percent).then_some(percent / 100.0)
}

/// Split "a-b", "a to b" and similar ranges.
fn sides(text: &str) -> Option<(&str, &str)> {
    [" - ", " to ", "-"]
        .iter()
        .find_map(|between| text.split_once(between))
        .map(|(a, b)| (a.trim(), b.trim()))
}
/// Words for an exclusive limit.
const EXCLUSIVE_MINIMUM: [&str; 3] = ["after ", "newer than ", ">"];
const EXCLUSIVE_MAXIMUM: [&str; 4] = ["before ", "older than ", "under ", "<"];
fn starts(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| text.starts_with(word))
}
fn after(text: &str) -> Option<&str> {
    EXCLUSIVE_MINIMUM
        .iter()
        .chain(&["since ", "from ", "at least ", "min ", "over "])
        .find_map(|word| text.strip_prefix(word))
        .or_else(|| {
            let ends = [
                " or later",
                " or newer",
                " or more",
                " or higher",
                " and later",
                " and newer",
                " and more",
                " and up",
                " and above",
                " onwards",
                " onward",
                " min",
                " to",
                "+",
                "-",
            ];
            ends.iter().find_map(|word| text.strip_suffix(word))
        })
        .map(str::trim)
}
fn before(text: &str) -> Option<&str> {
    EXCLUSIVE_MAXIMUM
        .iter()
        .chain(&["until ", "up to ", "at most ", "max ", "to ", "-"])
        .find_map(|word| text.strip_prefix(word))
        .or_else(|| {
            let ends = [
                " or earlier",
                " or older",
                " or less",
                " or fewer",
                " or lower",
                " and earlier",
                " and older",
                " and less",
                " and below",
                " max",
            ];
            ends.iter().find_map(|word| text.strip_suffix(word))
        })
        .map(str::trim)
}

/// Parse a four-digit year, or two digits after an apostrophe.
fn long_year(text: &str) -> Option<i32> {
    let short = text.strip_prefix('\'').filter(|short| short.len() == 2);
    let year = match short {
        Some(short) => short_year(short)?,
        None => text.parse().ok()?,
    };
    (1900..=2100).contains(&year).then_some(year)
}
/// "88" is 1988 and "05" is 2005.
fn short_year(text: &str) -> Option<i32> {
    let digits = text.len() == 2 && text.bytes().all(|b| b.is_ascii_digit());
    let year: i32 = text.parse().ok().filter(|_| digits)?;
    Some(if year < 30 { 2000 } else { 1900 } + year)
}
fn year(text: &str) -> Option<i32> {
    long_year(text).or_else(|| short_year(text))
}
/// Parse a year or a decade.
fn years_of(text: &str) -> Option<(i32, i32)> {
    if let Some(year) = year(text) {
        return Some((year, year));
    }
    // "early" and "late" select part of a full 10-year decade.
    for (word, first, last) in [("early", 0, 3), ("mid", 3, 6), ("late", 6, 9)] {
        if let Some(decade) = text.strip_prefix(word) {
            let decade = decade.trim_start_matches([' ', '-']);
            let (start, end) = years_of(decade).filter(|(start, end)| end - start == 9)?;
            return Some((start + first, end - 9 + last));
        }
    }
    let names = [
        "twenties",
        "thirties",
        "forties",
        "fifties",
        "sixties",
        "seventies",
        "eighties",
        "nineties",
    ];
    if let Some(index) = names.iter().position(|name| *name == text) {
        let start = if index == 0 {
            2020
        } else {
            1920 + 10 * index as i32
        };
        return Some((start, start + 9));
    }
    let decade: i32 = text
        .strip_suffix('s')?
        .trim_end_matches('\'')
        .trim_start_matches('\'')
        .parse()
        .ok()?;
    let start = match decade {
        0..=29 if decade % 10 == 0 => 2000 + decade,
        30..=99 if decade % 10 == 0 => 1900 + decade,
        1900..=2100 if decade % 10 == 0 => decade,
        _ => return None,
    };
    Some((start, start + 9))
}
/// Parse "80s", "late 90s" or "seventies".
pub fn decade(text: &str) -> Option<(i32, i32)> {
    years_of(text).filter(|(first, last)| first < last)
}
fn years(text: &str, this_year: i32) -> Option<(i32, i32)> {
    // Words that can start or end a longer expression.
    let moment = |text: &str| match text {
        "this year" | "now" | "today" | "present" => Some((this_year, this_year)),
        "last year" => Some((this_year - 1, this_year - 1)),
        _ => match span(text) {
            Some((count, true)) => {
                let year = this_year - i32::try_from(count).ok()?;
                Some((year, year))
            }
            _ => years_of(text),
        },
    };
    if let Some(found) = moment(text) {
        return Some(found);
    }
    match text {
        "new" | "recent" | "new releases" => return Some((this_year - 1, i32::MAX)),
        "old" | "classic" | "classics" => return Some((i32::MIN, 1999)),
        _ => {}
    }
    if let Some((count, false)) = span(text) {
        return Some((this_year + 1 - i32::try_from(count).ok()?, i32::MAX));
    }
    let since = starts(text, &EXCLUSIVE_MINIMUM);
    if let Some(start) = after(text).and_then(moment) {
        return Some((if since { start.1 + 1 } else { start.0 }, i32::MAX));
    }
    if let Some(end) = before(text).and_then(moment) {
        let short = starts(text, &EXCLUSIVE_MAXIMUM);
        return Some((i32::MIN, if short { end.0 - 1 } else { end.1 }));
    }
    let (first, last) = sides(text)?;
    let (start, end) = (years(first, this_year)?, years(last, this_year)?);
    if start.0 > end.1 {
        // Swap a reversed range, unless it is a month such as "2015-03".
        let month = first.len() == 4 && last.len() == 2;
        return (!month && end.0 <= start.1).then_some((end.0, start.1));
    }
    Some((start.0, end.1))
}

/// Parse "last 5 years", "past year", "a decade" or "5 years ago". Returns the
/// years and whether it is a single point in time.
fn span(text: &str) -> Option<(u32, bool)> {
    let rest = ["last ", "past "]
        .iter()
        .find_map(|word| text.strip_prefix(word));
    let ago = text.strip_suffix(" ago").filter(|_| rest.is_none());
    let what = rest.or(ago).unwrap_or(text).trim();
    let digits = what.bytes().take_while(u8::is_ascii_digit).count();
    let (count, unit) = what.split_at(digits);
    let (count, unit) = match (count, unit.split_once(' ')) {
        ("", Some(("a" | "an" | "one", unit))) => (1, unit),
        ("", Some(("two" | "couple" | "few", unit))) if !unit.starts_with("of ") => (2, unit),
        ("", None) if unit == "decade" => (1, unit),
        // "last year" means the previous calendar year.
        ("", _) => (u32::from(text.starts_with("past ")), unit),
        _ => (count.parse().ok()?, unit.trim()),
    };
    let years = match unit {
        "y" | "yr" | "yrs" | "year" | "years" => 1,
        "decade" | "decades" => 10,
        _ => return None,
    };
    let count = count.checked_mul(years)?;
    (1..=1200)
        .contains(&count)
        .then_some((count, ago.is_some()))
}

/// Parse "25000", "25k" or "1.5m".
fn count(text: &str) -> Option<u64> {
    let mut text = text.trim();
    for word in [
        "monthly listeners",
        "listeners",
        "streams",
        "plays",
        "songs",
        "song",
        "tracks",
        "times",
    ] {
        text = text.strip_suffix(word).unwrap_or(text).trim_end();
    }
    let mut text = text.replace(['_', ' ', '\''], "");
    for (word, letter) in [
        ("thousand", "k"),
        ("million", "m"),
        ("mio", "m"),
        ("mn", "m"),
        ("bn", "b"),
        ("mil", "m"),
        ("billion", "b"),
    ] {
        if let Some(number) = text.strip_suffix(word) {
            let number = if matches!(number, "" | "a" | "one") {
                "1"
            } else {
                number
            };
            text = format!("{number}{letter}");
            break;
        }
    }
    // "10.000" uses a thousands separator, since counts are whole numbers.
    let mut groups = text.split('.');
    if groups
        .next()
        .is_some_and(|first| (1..=3).contains(&first.len()) && first != "0")
        && text.contains('.')
        && groups.all(|group| group.len() == 3 && group.bytes().all(|b| b.is_ascii_digit()))
    {
        text = text.replace('.', "");
    }
    // "1,5m" or "0,125m" is a decimal comma; "1,500k" uses a thousands separator.
    if text.contains(',') {
        let suffix_decimal = text.split_once(',').is_some_and(|(first, rest)| {
            let digits = rest.chars().take_while(char::is_ascii_digit).count();
            let suffix = rest[digits..].len() == 1;
            suffix && ((1..=2).contains(&digits) || (first == "0" && digits > 0))
        });
        if suffix_decimal {
            text = text.replacen(',', ".", 1);
        } else {
            let core = text.trim_end_matches(['k', 'm', 'b']);
            let mut groups = core.split(',');
            let valid_thousands = groups.next().is_some_and(|first| {
                (1..=3).contains(&first.len())
                    && first != "0"
                    && first.bytes().all(|b| b.is_ascii_digit())
            }) && groups
                .all(|g| g.len() == 3 && g.bytes().all(|b| b.is_ascii_digit()));
            if !valid_thousands {
                return None;
            }
            text = text.replace(',', "");
        }
    }
    let (number, factor) = match text.strip_suffix(['k', 'm', 'b']) {
        Some(number) => (
            number,
            match text.as_bytes().last() {
                Some(b'k') => 1e3,
                Some(b'm') => 1e6,
                _ => 1e9,
            },
        ),
        None => (text.as_str(), 1.0),
    };
    let value = number.parse::<f64>().ok()? * factor;
    (0.0..=1e12).contains(&value).then_some(value as u64)
}
/// Named sizes.
fn size(text: &str, (small, large): Range) -> Option<Range> {
    match text {
        "niche" | "small" | "obscure" | "unknown" | "underground" | "rare" | "deep cuts"
        | "hidden gems" => Some((0, small)),
        "medium" | "mid" | "middle" => Some((small, large)),
        "hits" | "hit" | "big" | "popular" | "famous" | "mainstream" | "large" => {
            Some((large, u64::MAX))
        }
        _ => None,
    }
}
fn counts(text: &str, sizes: Range) -> Option<Range> {
    if let Some(size) = size(text, sizes) {
        return Some(size);
    }
    for word in ["above ", "more than "] {
        if let Some(least) = text.strip_prefix(word) {
            return Some((count(least)?, u64::MAX));
        }
    }
    for word in ["below ", "less than ", "fewer than "] {
        if let Some(most) = text.strip_prefix(word) {
            return Some((0, count(most)?));
        }
    }
    if let Some(least) = after(text).and_then(count) {
        return Some((least, u64::MAX));
    }
    if let Some(most) = before(text).and_then(count) {
        return Some((0, most));
    }
    // A single number is an upper limit.
    if let Some(most) = count(text) {
        return Some((0, most));
    }
    let (first, last) = sides(text)?;
    let most = count(last).or_else(|| Some(size(last, sizes)?.1))?;
    let least = size(first, sizes)
        .map(|size| size.0)
        .or_else(|| count(first))?;
    // "10-200k" means thousands on both sides, but "500-1k" does not.
    let factor = match last.chars().last() {
        Some('k') => 1000,
        Some('m') => 1_000_000,
        _ => 1,
    };
    let plain = first.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let scaled = least.saturating_mul(factor);
    let least = if plain && least < 1000 && scaled <= most {
        scaled
    } else {
        least
    };
    Some((least.min(most), least.max(most)))
}

#[cfg(test)]
mod tests;
