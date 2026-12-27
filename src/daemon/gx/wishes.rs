//! Turns what is typed into the text boxes of GX into limits for the picker.
//! Every box may stay empty.
use super::sentence::Said;
use chrono::{DateTime, Datelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// How many songs to add at once.
pub const MAX_SONGS: usize = 500;
const MAX_TEXT: usize = 200;

/// The text boxes, by the names used in the protocol.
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
    /// Show ranges from 0.2.0-beta.2 the way they are typed now, if that means
    /// the same. See `with_ends`.
    pub fn join_ends(&mut self, now: DateTime<Utc>) {
        let slots: [fn(&mut Self) -> &mut String; 3] = [
            |inputs| &mut inputs.released,
            |inputs| &mut inputs.plays,
            |inputs| &mut inputs.listeners,
        ];
        for slot in slots {
            let old = slot(self).clone();
            let texts = match (old.strip_suffix(" to"), old.strip_prefix("to ")) {
                (Some(least), _) => [least.to_owned(), format!("{least}-")],
                (_, Some(most)) => [most.to_owned(), format!("-{most}")],
                _ => continue,
            };
            let meaning = read(self, now);
            for text in texts {
                *slot(self) = text;
                if read(self, now) == meaning {
                    break;
                }
                slot(self).clone_from(&old);
            }
        }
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

/// Spotify does not say how often a song was played before this many times.
/// Such songs have a count of 0.
const COUNTED_FROM: u64 = 1000;
/// Whether a song was played this often for certain.
pub fn played(range: Range, count: u64) -> bool {
    let (least, most) = range;
    if count == 0 {
        least <= 1 && most >= COUNTED_FROM - 1
    } else {
        (least..=most).contains(&count)
    }
}

/// Whether songs of this kind are wanted at all, by the share of heard ones.
pub fn wants(share: Option<f32>, heard: bool) -> bool {
    share.is_none_or(|share| if heard { share > 0.0 } else { share < 1.0 })
}

/// Which songs fit.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Wishes {
    /// Genres, artists or anything else, lowercase.
    pub vibes: Vec<String>,
    /// The same for what must not come.
    pub without: Vec<String>,
    pub released: Option<(i32, i32)>,
    /// How often a song was played on Spotify.
    pub plays: Option<Range>,
    /// How many people listen to the best known of its artists each month.
    pub listeners: Option<Range>,
    /// The share of songs you have heard before.
    pub heard: Option<f32>,
    /// The share of songs by artists you have heard before.
    pub known: Option<f32>,
}
impl Wishes {
    /// Whether the boxes say how popular the picks should be.
    pub fn sized(&self) -> bool {
        self.plays.is_some() || self.listeners.is_some()
    }
}

/// What the inputs ask for, and why some of them could not be used.
pub fn read(inputs: &Inputs, now: DateTime<Utc>) -> (Wishes, BTreeMap<&'static str, String>) {
    let mut problems = BTreeMap::new();
    let said = Said::read(&inputs.sound);
    let mut wishes = Wishes {
        vibes: said.vibes,
        without: said.without,
        ..Default::default()
    };
    let mut explain = |name, text: &str, help: &str| {
        problems.insert(name, format!("\"{text}\" is not understood. Try {help}"));
    };
    let released = tidy(&inputs.released);
    if !released.is_empty() {
        wishes.released = with_ends(&released, |text| years(text, now.year()));
        if wishes.released.is_none() {
            explain(
                "released",
                inputs.released.trim(),
                "90s, 2015-2020 or before 2000",
            );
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
        let text = tidy(text);
        if !text.is_empty() {
            *slot = with_ends(&text, |text| counts(text, sizes));
            if slot.is_none() {
                explain(name, &text, "niche, hits, under 1m or 10k-200k");
            }
        }
    }
    for (name, text, slot) in [
        ("heard", &inputs.heard, &mut wishes.heard),
        ("known", &inputs.known, &mut wishes.known),
    ] {
        let text = tidy(text);
        if !text.is_empty() {
            *slot = share(&text);
            if slot.is_none() {
                explain(name, &text, "a percentage, all or none");
            }
        }
    }
    if let Some((_, most)) = wishes.plays
        && most < COUNTED_FROM - 1
    {
        problems.insert("plays", "Spotify only counts from 1,000 plays".to_owned());
    }
    // A box of its own says it better.
    if inputs.released.trim().is_empty() {
        wishes.released = said.released;
    }
    if said.obscure && !wishes.sized() {
        wishes.listeners = Some((0, ARTIST_SIZES.0));
    }
    if inputs.heard.trim().is_empty() {
        wishes.heard = said.heard.map(|heard| f32::from(u8::from(heard)));
    }
    (wishes, problems)
}

/// How many songs to add, and why the text in the box could not be used. An
/// empty box stands for the usual number.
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

/// Whole songs: "12" or "12 songs".
fn amount(text: &str) -> Option<usize> {
    let count = count(&tidy(text))?;
    usize::try_from(count).ok()
}

/// One spelling for what means the same.
fn tidy(text: &str) -> String {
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
        // See `with_ends`.
        let most = most.strip_suffix(" to").unwrap_or(most);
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
                    // "70/30" are the shares of both kinds.
                    let both = part + whole;
                    part / if both == 100.0 { both } else { whole } * 100.0
                }
                None => match number(text)? {
                    // "0.7" is a share already.
                    share if share > 0.0 && share < 1.0 && !text.contains('%') => share * 100.0,
                    percent => percent,
                },
            }
        }
    };
    (0.0..=100.0).contains(&percent).then_some(percent / 100.0)
}

/// Ranges had two boxes in 0.2.0-beta.2, which saved "a to" when the second one
/// was empty, even for texts that say everything like "last 3 years".
fn with_ends<T>(text: &str, read: impl Fn(&str) -> Option<T>) -> Option<T> {
    let whole = || {
        text.strip_suffix(" to")
            .or_else(|| text.strip_prefix("to "))
    };
    read(text).or_else(|| read(whole()?.trim()))
}
/// Both sides of "a-b", "a to b" and similar.
fn sides(text: &str) -> Option<(&str, &str)> {
    [" - ", " to ", "-"]
        .iter()
        .find_map(|between| text.split_once(between))
        .map(|(a, b)| (a.trim(), b.trim()))
        // What `with_ends` takes off is not a side.
        .filter(|(a, b)| !a.starts_with("to ") && !b.ends_with(" to"))
}
/// These leave out what is typed.
const PAST: [&str; 3] = ["after ", "newer than ", ">"];
const SHORT_OF: [&str; 4] = ["before ", "older than ", "under ", "<"];
fn starts(text: &str, words: &[&str]) -> bool {
    words.iter().any(|word| text.starts_with(word))
}
fn after(text: &str) -> Option<&str> {
    PAST.iter()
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
    SHORT_OF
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

/// Years have four digits here, or an apostrophe and two.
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
/// One year or a decade.
fn years_of(text: &str) -> Option<(i32, i32)> {
    if let Some(year) = year(text) {
        return Some((year, year));
    }
    // The early and late years of a decade are part of it.
    for (word, first, last) in [("early", 0, 3), ("mid", 3, 6), ("late", 6, 9)] {
        if let Some(decade) = text.strip_prefix(word) {
            let decade = decade.trim_start_matches([' ', '-']);
            let (start, end) = years_of(decade).filter(|(start, end)| start < end)?;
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
/// "80s", "late 90s" or "seventies".
pub fn decade(text: &str) -> Option<(i32, i32)> {
    years_of(text).filter(|(first, last)| first < last)
}
fn years(text: &str, this_year: i32) -> Option<(i32, i32)> {
    // What can be the beginning or the end of something longer.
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
    let since = starts(text, &PAST);
    if let Some(start) = after(text).and_then(moment) {
        return Some((if since { start.1 + 1 } else { start.0 }, i32::MAX));
    }
    if let Some(end) = before(text).and_then(moment) {
        let short = starts(text, &SHORT_OF);
        return Some((i32::MIN, if short { end.0 - 1 } else { end.1 }));
    }
    let (first, last) = sides(text)?;
    let (start, end) = (years(first, this_year)?, years(last, this_year)?);
    if start.0 > end.1 {
        // The wrong way around, unless "2015-03" is a month.
        let month = first.len() == 4 && last.len() == 2;
        return (!month && end.0 <= start.1).then_some((end.0, start.1));
    }
    Some((start.0, end.1))
}

/// "last 5 years", "past year", "a decade" or "5 years ago": how many years, and
/// whether it is one moment.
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
        // "last year" is a year by its name.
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

/// "25000", "25k" or "1.5m".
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
    // "10.000" has a thousands separator, because nothing counts in parts.
    let mut groups = text.split('.');
    if groups
        .next()
        .is_some_and(|first| (1..=3).contains(&first.len()) && first != "0")
        && text.contains('.')
        && groups.all(|group| group.len() == 3 && group.bytes().all(|b| b.is_ascii_digit()))
    {
        text = text.replace('.', "");
    }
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
/// Sizes with a name.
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
    // One number is the limit for how well known it may be.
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
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-12-22T12:00:00Z".parse().unwrap()
    }

    #[test]
    fn empty_boxes_ask_for_nothing() {
        let (wishes, problems) = read(&Inputs::default(), now());
        assert_eq!(wishes, Wishes::default());
        assert!(problems.is_empty());
        assert_eq!(songs(&Inputs::default(), 5), (5, None));
    }

    #[test]
    fn the_number_of_songs_has_limits() {
        let songs = |text: &str| {
            let mut inputs = Inputs::default();
            assert!(inputs.set("songs", text));
            songs(&inputs, 8)
        };
        assert_eq!(songs(""), (8, None));
        assert_eq!(songs("7"), (7, None));
        assert_eq!(songs(" 500 "), (500, None));
        assert_eq!(songs("12 songs"), (12, None));
        for text in ["0", "501", "-1", "many"] {
            let (count, problem) = songs(text);
            assert!(count == 8 && problem.unwrap().contains(text));
        }
    }

    #[test]
    fn ranges_from_two_boxes_are_shown_as_one() {
        for (old, new) in [
            ("1990 to", "1990-"),
            ("to 2005", "-2005"),
            ("90s to", "90s-"),
            ("1990 to 2005", "1990 to 2005"),
            ("last 3 years to", "last 3 years"),
            ("to last year", "-last year"),
            ("nonsense to", "nonsense to"),
        ] {
            let mut inputs = Inputs {
                released: old.into(),
                ..Default::default()
            };
            let before = read(&inputs, now()).0;
            inputs.join_ends(now());
            assert_eq!(inputs.released, new);
            assert_eq!(read(&inputs, now()).0, before, "{old}");
        }
        let mut inputs = Inputs {
            plays: "10k to".into(),
            listeners: "to 1.5m".into(),
            ..Default::default()
        };
        inputs.join_ends(now());
        assert_eq!((&*inputs.plays, &*inputs.listeners), ("10k-", "1.5m"));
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
            ("1990-", (1990, i32::MAX)),
            ("1990 -", (1990, i32::MAX)),
            ("-2005", (i32::MIN, 2005)),
            ("- 2005", (i32::MIN, 2005)),
            ("90s-", (1990, i32::MAX)),
            ("-90s", (i32::MIN, 1999)),
            ("2015–2020", (2015, 2020)),
            ("2015–", (2015, i32::MAX)),
            ("88-", (1988, i32::MAX)),
            // One side is open.
            ("2010 to", (2010, i32::MAX)),
            ("90s to", (1990, i32::MAX)),
            ("to 90s", (i32::MIN, 1999)),
            ("to 2000", (i32::MIN, 2000)),
            ("last 5 years to", (2022, i32::MAX)),
            ("2015-2020 to", (2015, 2020)),
            // Two digits.
            ("88", (1988, 1988)),
            ("'88", (1988, 1988)),
            ("05", (2005, 2005)),
            ("88 to", (1988, i32::MAX)),
            ("to 88", (i32::MIN, 1988)),
            ("88 to 95", (1988, 1995)),
            ("88-95 to", (1988, 1995)),
            ("1988-95", (1988, 1995)),
            ("98-02", (1998, 2002)),
            ("before 88", (i32::MIN, 1987)),
            // Many ways to say it.
            ("1990's", (1990, 1999)),
            ("The 90’s", (1990, 1999)),
            ("nineties", (1990, 1999)),
            ("early 90s to", (1990, i32::MAX)),
            ("mid-90s", (1993, 1996)),
            ("late 80s to early 90s", (1986, 1993)),
            ("1990 to now", (1990, 2026)),
            (">= 2000", (2000, i32::MAX)),
            (">2000", (2001, i32::MAX)),
            ("<=2000", (i32::MIN, 2000)),
            ("2000 or later", (2000, i32::MAX)),
            ("2000 and older", (i32::MIN, 2000)),
            ("between 1990 and 2000 to", (1990, 2000)),
            ("1990..2000", (1990, 2000)),
            ("1990 — 2000", (1990, 2000)),
            ("past 5 years", (2022, i32::MAX)),
            ("5 years to", (2022, i32::MAX)),
            ("last decade", (2017, i32::MAX)),
            ("10 years ago to", (2016, i32::MAX)),
            ("last year to", (2025, i32::MAX)),
            ("to last year", (i32::MIN, 2025)),
            ("2020-2015", (2015, 2020)),
        ] {
            let text = &tidy(text);
            let found = with_ends(text, |text| years(text, 2026));
            assert_eq!(found, Some(expected), "{text}");
        }
        for text in [
            "soon",
            "95s",
            "20155",
            "988",
            "8",
            "2015-03",
            "early",
            "last 0 years",
        ] {
            assert_eq!(years(text, 2026), None, "{text}");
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
            ("70 %", 0.7),
            ("70 percent", 0.7),
            ("0.7", 0.7),
            ("0,7", 0.7),
            ("0.5%", 0.005),
            ("1", 0.01),
            ("50/50", 0.5),
            ("70/30", 0.7),
            ("7 out of 10", 0.7),
            ("lots", 0.75),
        ] {
            assert_eq!(share(text), Some(expected), "{text}");
        }
        for text in ["-5", "101", "1/0", "nan", "plenty"] {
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
            ("10k to", (10_000, u64::MAX)),
            ("to 200k", (0, 200_000)),
            ("niche to", (0, 1_000_000)),
            ("niche to 5m", (0, 5_000_000)),
            ("50k to hits", (50_000, u64::MAX)),
            ("88", (0, 88)),
            ("1K to", (1000, u64::MAX)),
            ("5M", (0, 5_000_000)),
            ("5 M", (0, 5_000_000)),
            ("1.5M to 10m", (1_500_000, 10_000_000)),
            ("500K to 1B", (500_000, 1_000_000_000)),
            ("10k-", (10_000, u64::MAX)),
            ("10k –", (10_000, u64::MAX)),
            ("-200k", (0, 200_000)),
            ("- 1.5m", (0, 1_500_000)),
            ("100-500k", (100_000, 500_000)),
            ("100-500,000", (100, 500_000)),
            ("500-1k", (500, 1000)),
            // "to" means the same as "-".
            ("500 to 1k", (500, 1000)),
            ("500 to 5m", (500, 5_000_000)),
            ("88 to 1k", (88, 1000)),
            ("1 to 5k", (1000, 5000)),
            ("1-5k", (1000, 5000)),
            ("0 to 5k", (0, 5000)),
            ("100 to 500k", (100_000, 500_000)),
            ("between 100 and 500k", (100_000, 500_000)),
            ("5m to 1m", (1_000_000, 5_000_000)),
            // Many ways to say it.
            ("1 million to", (1_000_000, u64::MAX)),
            ("a million", (0, 1_000_000)),
            ("2.5 mil", (0, 2_500_000)),
            ("200 thousand", (0, 200_000)),
            ("10.000 to", (10_000, u64::MAX)),
            ("1.250.000", (0, 1_250_000)),
            ("1'500", (0, 1500)),
            ("0.125m", (0, 125_000)),
            ("1k plays", (0, 1000)),
            ("5k monthly listeners to", (5000, u64::MAX)),
            (">= 1k", (1000, u64::MAX)),
            ("1k or more", (1000, u64::MAX)),
            ("max 5k", (0, 5000)),
            ("5k max to", (0, 5000)),
            ("between 1k and 5k to", (1000, 5000)),
            ("~50k", (0, 50_000)),
        ] {
            let text = &tidy(text);
            let found = with_ends(text, |text| counts(text, SONG_SIZES));
            assert_eq!(found, Some(expected), "{text}");
        }
        assert_eq!(counts("niche", ARTIST_SIZES), Some((0, 100_000)));
        for text in ["plenty", "under", "-", "1e99", "k", "to", "5x"] {
            assert_eq!(counts(text, SONG_SIZES), None, "{text}");
        }
    }

    #[test]
    fn every_box_forgives() {
        let mut inputs = Inputs::default();
        for (name, text) in [
            ("released", " 88-95"),
            ("plays", "500-1K"),
            ("listeners", "-1.5M"),
            ("heard", "70 %"),
            ("known", "50/50"),
            ("songs", "0.1k"),
        ] {
            assert!(inputs.set(name, text));
        }
        let (wishes, problems) = read(&inputs, now());
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(wishes.released, Some((1988, 1995)));
        assert_eq!(wishes.plays, Some((500, 1000)));
        assert_eq!(wishes.listeners, Some((0, 1_500_000)));
        assert_eq!((wishes.heard, wishes.known), (Some(0.7), Some(0.5)));
        assert_eq!(songs(&inputs, 5), (100, None));
    }

    #[test]
    fn boxes_say_it_better_than_the_vibe() {
        let mut inputs = Inputs::default();
        assert!(inputs.set("sound", "obscure 80s jazz i've never heard, no rap"));
        let (wishes, _) = read(&inputs, now());
        assert_eq!(
            (wishes.vibes, wishes.without),
            (vec!["jazz".into()], vec!["rap".into()])
        );
        assert_eq!(wishes.released, Some((1980, 1989)));
        assert_eq!(
            (wishes.listeners, wishes.heard),
            (Some((0, 100_000)), Some(0.0))
        );
        for (name, text) in [("released", "90s"), ("plays", "hits"), ("heard", "half")] {
            assert!(inputs.set(name, text));
        }
        let (wishes, _) = read(&inputs, now());
        assert_eq!(wishes.released, Some((1990, 1999)));
        assert_eq!((wishes.listeners, wishes.heard), (None, Some(0.5)));
    }

    #[test]
    fn no_text_breaks_anything() {
        use rand::{RngExt, SeedableRng, rngs::SmallRng, seq::IndexedRandom};
        let parts = [
            "-",
            "–",
            " to ",
            "to",
            " ",
            "0",
            "9",
            "88",
            "1.5",
            ",",
            ".",
            "k",
            "m",
            "'",
            "’",
            "s",
            "%",
            "/",
            "~",
            "<",
            ">=",
            "+",
            "last ",
            "between ",
            " and ",
            "years",
            " ago",
            "early ",
            "90s",
            "niche",
            "no ",
            "songs like ",
            " by ",
            "but ",
            "without ",
            "é",
            "ß",
            "東京",
            "İ",
            "🎵",
            "\u{0}",
            "\u{202e}",
            "e999",
            "nan",
            "inf",
            "99999999999999999999",
            "\"",
        ];
        let mut rng = SmallRng::seed_from_u64(1);
        for _ in 0..5_000 {
            let count = rng.random_range(0..8);
            let text: String = (0..count)
                .map(|_| *parts.choose(&mut rng).unwrap())
                .collect();
            let mut inputs = Inputs::default();
            for name in [
                "sound",
                "released",
                "plays",
                "listeners",
                "heard",
                "known",
                "songs",
            ] {
                assert!(inputs.set(name, &text));
            }
            let (wishes, _) = read(&inputs, now());
            for range in [wishes.plays, wishes.listeners].into_iter().flatten() {
                assert!(range.0 <= range.1, "{text:?}: {range:?}");
            }
            assert!(
                wishes.released.is_none_or(|(first, last)| first <= last),
                "{text:?}"
            );
            for share in [wishes.heard, wishes.known].into_iter().flatten() {
                assert!((0.0..=1.0).contains(&share), "{text:?}: {share}");
            }
            assert!((1..=MAX_SONGS).contains(&songs(&inputs, 5).0));
        }
    }

    #[test]
    fn unusable_text_is_explained_and_ignored() {
        let mut inputs = Inputs::default();
        assert!(inputs.set("released", " someday "));
        assert!(inputs.set("plays", "plenty"));
        assert!(inputs.set("sound", "Indie  Folk, chill,, RnB"));
        for name in ["volume", "artists", "avoid", "batch", "listened"] {
            assert!(!inputs.set(name, "11"));
        }
        let (wishes, problems) = read(&inputs, now());
        assert_eq!(wishes.released, None);
        assert_eq!(wishes.plays, None);
        assert_eq!(wishes.vibes, ["indie folk", "chill", "r&b"]);
        assert_eq!(
            problems.keys().copied().collect::<Vec<_>>(),
            ["plays", "released"]
        );
        assert!(problems["released"].contains("someday"));
        assert!(inputs.set("sound", &"é".repeat(5000)));
        assert_eq!(inputs.sound.chars().count(), MAX_TEXT);
    }
}
