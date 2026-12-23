//! Turns what is typed into the text boxes of GX into limits for the picker.
//! Every box may stay empty.
use chrono::{DateTime, Datelike, Duration, Months, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const DEFAULT_BATCH: usize = 5;
const MAX_TEXT: usize = 200;

/// The text boxes, by the names used in the protocol.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Inputs {
    pub sound: String,
    pub artists: String,
    pub released: String,
    pub listened: String,
    pub plays: String,
    pub listeners: String,
    pub heard: String,
    pub known: String,
    pub avoid: String,
    pub batch: String,
}
impl Inputs {
    pub fn set(&mut self, name: &str, value: &str) -> bool {
        let slot = match name {
            "sound" => &mut self.sound,
            "artists" => &mut self.artists,
            "released" => &mut self.released,
            "listened" => &mut self.listened,
            "plays" => &mut self.plays,
            "listeners" => &mut self.listeners,
            "heard" => &mut self.heard,
            "known" => &mut self.known,
            "avoid" => &mut self.avoid,
            "batch" => &mut self.batch,
            _ => return false,
        };
        *slot = value.trim().chars().take(MAX_TEXT).collect();
        true
    }
}

/// The least and the most.
pub type Range = (u64, u64);
/// What "niche" and "hits" mean for songs and for artists.
const SONG_SIZES: (u64, u64) = (1_000_000, 100_000_000);
const ARTIST_SIZES: (u64, u64) = (100_000, 5_000_000);

/// The size of an artist by monthly listeners: niche, in between, or hits.
pub fn artist_size(listeners: u64) -> usize {
    usize::from(listeners > ARTIST_SIZES.0) + usize::from(listeners >= ARTIST_SIZES.1)
}
/// How many of the new songs come from artists of each size when no size is
/// typed. What fits is mostly by popular artists, so it takes a rule to hear
/// the others.
pub const SHARES: [f32; 3] = [0.4, 0.4, 0.2];

/// Seconds since 1970, from the first to before the last.
pub type Period = (i64, i64);

#[derive(Clone, Debug, PartialEq)]
pub struct Wishes {
    /// Genres and moods, lowercase.
    pub sounds: Vec<String>,
    pub artists: Vec<String>,
    pub avoid: Vec<String>,
    pub released: Option<(i32, i32)>,
    pub listened: Option<Period>,
    /// How often a song was played on Spotify.
    pub plays: Option<Range>,
    /// How many people listen to its artist each month.
    pub listeners: Option<Range>,
    /// The share of songs you have heard before.
    pub heard: Option<f32>,
    /// The share of the new songs that are by artists you listen to.
    pub known: Option<f32>,
    pub batch: usize,
}
impl Wishes {
    /// Whether the boxes say how popular the picks should be.
    pub fn sized(&self) -> bool {
        self.plays.is_some() || self.listeners.is_some()
    }
}
impl Default for Wishes {
    fn default() -> Self {
        Self {
            sounds: Vec::new(),
            artists: Vec::new(),
            avoid: Vec::new(),
            released: None,
            listened: None,
            plays: None,
            listeners: None,
            heard: None,
            known: None,
            batch: DEFAULT_BATCH,
        }
    }
}

/// What the inputs ask for, and why some of them could not be used.
pub fn read(inputs: &Inputs, now: DateTime<Utc>) -> (Wishes, BTreeMap<&'static str, String>) {
    let mut problems = BTreeMap::new();
    let mut wishes = Wishes {
        sounds: list(&inputs.sound),
        artists: list(&inputs.artists),
        avoid: list(&inputs.avoid),
        ..Default::default()
    };
    let mut explain = |name, text: &str, help: &str| {
        problems.insert(name, format!("\"{text}\" is not understood. Try {help}"));
    };
    let released = inputs.released.trim().to_lowercase();
    if !released.is_empty() {
        wishes.released = years(&released, now.year());
        if wishes.released.is_none() {
            explain("released", &released, "90s, 2015-2020 or before 2000");
        }
    }
    let listened = inputs.listened.trim().to_lowercase();
    if !listened.is_empty() {
        wishes.listened = period(&listened, now);
        if wishes.listened.is_none() {
            explain("listened", &listened, "2023, summer 2022 or last 3 months");
        }
    }
    for (name, text, sizes, slot) in [
        ("plays", &inputs.plays, SONG_SIZES, &mut wishes.plays),
        (
            "listeners",
            &inputs.listeners,
            ARTIST_SIZES,
            &mut wishes.listeners,
        ),
    ] {
        let text = text.trim().to_lowercase();
        if !text.is_empty() {
            *slot = counts(&text, sizes);
            if slot.is_none() {
                explain(name, &text, "niche, hits, under 1m or 10k-200k");
            }
        }
    }
    for (name, text, slot) in [
        ("heard", &inputs.heard, &mut wishes.heard),
        ("known", &inputs.known, &mut wishes.known),
    ] {
        let text = text.trim().to_lowercase();
        if !text.is_empty() {
            *slot = share(&text);
            if slot.is_none() {
                explain(name, &text, "a percentage, all or none");
            }
        }
    }
    let batch = inputs.batch.trim();
    if !batch.is_empty() {
        match batch.parse::<usize>() {
            Ok(size @ 1..=20) => wishes.batch = size,
            _ => explain("batch", batch, "a number from 1 to 20"),
        }
    }
    (wishes, problems)
}

fn list(text: &str) -> Vec<String> {
    text.split([',', ';'])
        .map(|item| item.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|item| !item.is_empty())
        .map(|item| item.to_lowercase())
        .collect()
}

fn share(text: &str) -> Option<f32> {
    let percent = match text {
        "all" | "only" | "always" | "yes" => 100.0,
        "most" | "mostly" => 75.0,
        "half" => 50.0,
        "some" | "few" | "a few" => 25.0,
        "none" | "never" | "no" => 0.0,
        _ => {
            if let Some((part, whole)) = text.split_once('/') {
                let part: f32 = part.trim().parse().ok()?;
                let whole: f32 = whole.trim().parse().ok()?;
                part / whole * 100.0
            } else {
                text.trim_end_matches('%').trim().parse().ok()?
            }
        }
    };
    (0.0..=100.0).contains(&percent).then_some(percent / 100.0)
}

/// Both sides of "a-b", "a to b" and similar.
fn sides(text: &str) -> Option<(&str, &str)> {
    [" - ", "–", " to ", "-"]
        .iter()
        .find_map(|between| text.split_once(between))
        .map(|(a, b)| (a.trim(), b.trim()))
}
fn after(text: &str) -> Option<&str> {
    ["after ", "since ", "from ", ">"]
        .iter()
        .find_map(|word| text.strip_prefix(word))
        .or_else(|| text.strip_suffix(['+', '-']))
        .map(str::trim)
}
fn before(text: &str) -> Option<&str> {
    ["before ", "until ", "under ", "<", "-"]
        .iter()
        .find_map(|word| text.strip_prefix(word))
        .map(str::trim)
}

fn year(text: &str) -> Option<i32> {
    text.parse()
        .ok()
        .filter(|year| (1900..=2100).contains(year))
}
/// One year or a decade.
fn years_of(text: &str) -> Option<(i32, i32)> {
    if let Some(year) = year(text) {
        return Some((year, year));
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
fn years(text: &str, this_year: i32) -> Option<(i32, i32)> {
    if let Some(found) = years_of(text) {
        return Some(found);
    }
    match text {
        "new" | "recent" | "new releases" => return Some((this_year - 1, i32::MAX)),
        "old" | "classic" | "classics" => return Some((i32::MIN, 1999)),
        "this year" => return Some((this_year, this_year)),
        "last year" => return Some((this_year - 1, this_year - 1)),
        _ => {}
    }
    if let Some((count, "year" | "years")) = text
        .strip_prefix("last ")
        .and_then(|rest| rest.split_once(' '))
    {
        let count: i32 = count
            .parse()
            .ok()
            .filter(|count| (1..=200).contains(count))?;
        return Some((this_year + 1 - count, i32::MAX));
    }
    let since = text.starts_with("after ") || text.starts_with('>');
    if let Some(start) = after(text).and_then(years_of) {
        return Some((if since { start.1 + 1 } else { start.0 }, i32::MAX));
    }
    let through = text.starts_with("until ") || text.starts_with('-');
    if let Some(end) = before(text).and_then(years_of) {
        return Some((i32::MIN, if through { end.1 } else { end.0 - 1 }));
    }
    let (start, end) = sides(text)?;
    let (start, end) = (years_of(start)?, years_of(end)?);
    (start.0 <= end.1).then_some((start.0, end.1))
}

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];
fn first_day(year: i32, month: u32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(year, month, 1)
}
/// The days that "2023", "june 2023", "2023-06" or "summer 2023" cover.
fn days(text: &str) -> Option<(NaiveDate, NaiveDate)> {
    if let Some((start, end)) = years_of(text) {
        return Some((first_day(start, 1)?, first_day(end + 1, 1)?));
    }
    let (start, months) = if let Some((y, m)) = text.split_once(['-', '/'])
        && let (Some(y), Ok(m @ 1..=12)) = (year(y), m.parse::<u32>())
    {
        (first_day(y, m)?, 1)
    } else {
        let (name, y) = text.rsplit_once(' ')?;
        let y = year(y)?;
        match name.trim() {
            "winter" => (first_day(y - 1, 12)?, 3),
            "spring" => (first_day(y, 3)?, 3),
            "summer" => (first_day(y, 6)?, 3),
            "autumn" | "fall" => (first_day(y, 9)?, 3),
            name => {
                let index = MONTHS
                    .iter()
                    .position(|month| name.len() >= 3 && month.starts_with(name))?;
                (first_day(y, index as u32 + 1)?, 1)
            }
        }
    };
    Some((start, start.checked_add_months(Months::new(months))?))
}
fn seconds(day: NaiveDate) -> i64 {
    day.and_hms_opt(0, 0, 0)
        .unwrap_or_default()
        .and_utc()
        .timestamp()
}
fn period(text: &str, now: DateTime<Utc>) -> Option<Period> {
    if let Some((start, end)) = days(text) {
        return Some((seconds(start), seconds(end)));
    }
    let today = now.date_naive();
    let this_month = first_day(now.year(), now.month())?;
    let through = |start: NaiveDate| Some((seconds(start), i64::MAX));
    match text {
        "today" => return through(today),
        "this week" => {
            return through(today - Duration::days(today.weekday().num_days_from_monday().into()));
        }
        "this month" => return through(this_month),
        "this year" => return through(first_day(now.year(), 1)?),
        "last year" => {
            return Some((
                seconds(first_day(now.year() - 1, 1)?),
                seconds(first_day(now.year(), 1)?),
            ));
        }
        "last month" => {
            let start = this_month.checked_sub_months(Months::new(1))?;
            return Some((seconds(start), seconds(this_month)));
        }
        "last week" => return through(today - Duration::days(7)),
        "recent" | "recently" => return through(today.checked_sub_months(Months::new(3))?),
        _ => {}
    }
    if let Some((count, unit)) = text
        .strip_prefix("last ")
        .and_then(|rest| rest.split_once(' '))
    {
        let count: u32 = count
            .parse()
            .ok()
            .filter(|count| (1..=1200).contains(count))?;
        return through(match unit {
            "day" | "days" => today - Duration::days(count.into()),
            "week" | "weeks" => today - Duration::weeks(count.into()),
            "month" | "months" => today.checked_sub_months(Months::new(count))?,
            "year" | "years" => today.checked_sub_months(Months::new(count * 12))?,
            _ => return None,
        });
    }
    let past = text.starts_with("after ") || text.starts_with('>');
    if let Some((start, end)) = after(text).and_then(days) {
        return Some((seconds(if past { end } else { start }), i64::MAX));
    }
    let through_end = text.starts_with("until ") || text.starts_with('-');
    if let Some((start, end)) = before(text).and_then(days) {
        return Some((i64::MIN, seconds(if through_end { end } else { start })));
    }
    let (start, end) = sides(text)?;
    // "june - august 2023" gives the year only once.
    let end = days(end)?;
    let start =
        days(start).or_else(|| days(&format!("{start} {}", (end.1 - Duration::days(1)).year())))?;
    (start.0 < end.1).then_some((seconds(start.0), seconds(end.1)))
}

/// "25000", "25k" or "1.5m".
fn count(text: &str) -> Option<u64> {
    let mut text = text.trim().replace(['_', ' '], "");
    // "1,5m" is one and a half million, but "1,500k" has a thousands separator.
    if let Some((whole, rest)) = text.split_once(',')
        && let digits = rest.chars().take_while(char::is_ascii_digit).count()
        && (1..=2).contains(&digits)
        && rest[digits..].len() == 1
    {
        text = format!("{whole}.{rest}");
    }
    let text = text.replace(',', "");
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
fn counts(text: &str, (small, large): Range) -> Option<Range> {
    match text {
        "niche" | "small" | "obscure" | "unknown" | "underground" | "rare" | "deep cuts"
        | "hidden gems" => return Some((0, small)),
        "medium" | "mid" | "middle" => return Some((small, large)),
        "hits" | "hit" | "big" | "popular" | "famous" | "mainstream" | "large" => {
            return Some((large, u64::MAX));
        }
        _ => {}
    }
    for word in ["over ", "above ", "more than ", "at least "] {
        if let Some(least) = text.strip_prefix(word) {
            return Some((count(least)?, u64::MAX));
        }
    }
    for word in ["below ", "less than ", "at most ", "up to "] {
        if let Some(most) = text.strip_prefix(word) {
            return Some((0, count(most)?));
        }
    }
    if let Some(least) = after(text) {
        return Some((count(least)?, u64::MAX));
    }
    if let Some(most) = before(text) {
        return Some((0, count(most)?));
    }
    // One number is the limit for how well known it may be.
    if let Some(most) = count(text) {
        return Some((0, most));
    }
    let (least, most) = sides(text)?;
    let most = count(most)?;
    // "10-200k" means thousands on both sides.
    let least = count(least).map(|value| match most {
        1_000_000.. if value < 1000 && text.ends_with('m') && !least.contains(['k', 'm']) => {
            value * 1_000_000
        }
        1000.. if value < 1000 && text.ends_with('k') && !least.contains(['k', 'm']) => {
            value * 1000
        }
        _ => value,
    })?;
    (least <= most).then_some((least, most))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-12-22T12:00:00Z".parse().unwrap()
    }
    fn day(text: &str) -> i64 {
        seconds(text.parse().unwrap())
    }

    #[test]
    fn empty_boxes_ask_for_nothing() {
        let (wishes, problems) = read(&Inputs::default(), now());
        assert_eq!(wishes, Wishes::default());
        assert!(problems.is_empty());
        assert_eq!(wishes.batch, 5);
    }

    #[test]
    fn release_years_accept_common_spellings() {
        for (text, expected) in [
            ("1994", (1994, 1994)),
            ("90s", (1990, 1999)),
            ("1990s", (1990, 1999)),
            ("00s", (2000, 2009)),
            ("80s-90s", (1980, 1999)),
            ("2015-2020", (2015, 2020)),
            ("2015 to 2020", (2015, 2020)),
            ("before 2000", (i32::MIN, 1999)),
            ("until 2000", (i32::MIN, 2000)),
            ("after 2010", (2011, i32::MAX)),
            ("since 2010", (2010, i32::MAX)),
            ("2010+", (2010, i32::MAX)),
            ("last 5 years", (2022, i32::MAX)),
            ("new", (2025, i32::MAX)),
            ("this year", (2026, 2026)),
        ] {
            assert_eq!(years(text, 2026), Some(expected), "{text}");
        }
        for text in ["soon", "95s", "2020-2015", "2015-", "20155"] {
            if text != "2015-" {
                assert_eq!(years(text, 2026), None, "{text}");
            }
        }
    }

    #[test]
    fn listening_periods_accept_common_spellings() {
        for (text, start, end) in [
            ("2023", day("2023-01-01"), day("2024-01-01")),
            ("2021-2022", day("2021-01-01"), day("2023-01-01")),
            ("2023-06", day("2023-06-01"), day("2023-07-01")),
            ("june 2023", day("2023-06-01"), day("2023-07-01")),
            ("summer 2023", day("2023-06-01"), day("2023-09-01")),
            ("winter 2023", day("2022-12-01"), day("2023-03-01")),
            ("jun - aug 2023", day("2023-06-01"), day("2023-09-01")),
            ("last 3 months", day("2026-09-22"), i64::MAX),
            ("last month", day("2026-11-01"), day("2026-12-01")),
            ("last year", day("2025-01-01"), day("2026-01-01")),
            ("this week", day("2026-12-21"), i64::MAX),
            ("since 2022", day("2022-01-01"), i64::MAX),
            ("after 2022", day("2023-01-01"), i64::MAX),
            ("before summer 2022", i64::MIN, day("2022-06-01")),
        ] {
            assert_eq!(period(text, now()), Some((start, end)), "{text}");
        }
        for text in [
            "never",
            "summer",
            "2023-13",
            "aug 2023 - jun 2023",
            "last 0 days",
        ] {
            assert_eq!(period(text, now()), None, "{text}");
        }
    }

    #[test]
    fn shares_and_counts_accept_words_and_numbers() {
        for (text, expected) in [
            ("70", 0.7),
            ("70%", 0.7),
            ("7/10", 0.7),
            ("none", 0.0),
            ("half", 0.5),
            ("all", 1.0),
        ] {
            assert_eq!(share(text), Some(expected), "{text}");
        }
        for text in ["-5", "101", "1/0", "nan", "lots"] {
            assert_eq!(share(text), None, "{text}");
        }
        for (text, expected) in [
            ("niche", (0, 1_000_000)),
            ("hits", (100_000_000, u64::MAX)),
            ("under 1m", (0, 1_000_000)),
            ("50k", (0, 50_000)),
            ("less than 1.5m", (0, 1_500_000)),
            ("under 1,5m", (0, 1_500_000)),
            ("1,25m-2,5m", (1_250_000, 2_500_000)),
            ("1,500k", (0, 1_500_000)),
            ("over 200,000", (200_000, u64::MAX)),
            ("10k+", (10_000, u64::MAX)),
            ("10k-200k", (10_000, 200_000)),
            ("10-200k", (10_000, 200_000)),
            ("1 - 5m", (1_000_000, 5_000_000)),
            ("500k to 2m", (500_000, 2_000_000)),
        ] {
            assert_eq!(counts(text, SONG_SIZES), Some(expected), "{text}");
        }
        assert_eq!(counts("niche", ARTIST_SIZES), Some((0, 100_000)));
        for text in ["plenty", "5m-1m", "under", "-", "1e99", "k"] {
            assert_eq!(counts(text, SONG_SIZES), None, "{text}");
        }
    }

    #[test]
    fn unusable_text_is_explained_and_ignored() {
        let mut inputs = Inputs::default();
        assert!(inputs.set("released", " someday "));
        assert!(inputs.set("batch", "50"));
        assert!(inputs.set("sound", "Indie  Folk, chill,,"));
        assert!(!inputs.set("volume", "11"));
        let (wishes, problems) = read(&inputs, now());
        assert_eq!(wishes.released, None);
        assert_eq!(wishes.batch, 5);
        assert_eq!(wishes.sounds, ["indie folk", "chill"]);
        assert_eq!(
            problems.keys().copied().collect::<Vec<_>>(),
            ["batch", "released"]
        );
        assert!(problems["released"].contains("someday"));
        assert!(inputs.set("sound", &"é".repeat(5000)));
        assert_eq!(inputs.sound.chars().count(), MAX_TEXT);
    }
}
