//! Parses the Vibe box, for example "sad but not country", "obscure 80s jazz"
//! or "songs like Slowdive".
use super::{
    criteria::decade,
    tags::{is_genre_word, is_mood},
    vibe::{is_misspelling, words},
};
use rust_stemmers::{Algorithm, Stemmer};
use std::sync::LazyLock;

/// The parts of a Vibe text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VibeText {
    pub vibes: Vec<String>,
    pub without: Vec<String>,
    pub released: Option<(i32, i32)>,
    /// Only artists with few listeners.
    pub obscure: bool,
    /// Only known songs, or only new ones.
    pub heard: Option<bool>,
}

/// Artists with a comma in their name. Other such names need quotes.
const NAMES_WITH_COMMAS: &[&str] = &[
    "black country, new road",
    "blood, sweat and tears",
    "blood, sweat & tears",
    "crosby, stills and nash",
    "crosby, stills & nash",
    "crosby, stills, nash and young",
    "crosby, stills, nash & young",
    "earth, wind and fire",
    "earth, wind & fire",
    "emerson, lake and palmer",
    "emerson, lake & palmer",
    "peter, paul and mary",
    "peter, paul & mary",
    "tyler, the creator",
];

/// Words that start an exclusion anywhere in the text.
const EXCLUSIONS: &[&str] = &[
    " but not ",
    " but no ",
    " but without ",
    " except for ",
    " except ",
    " minus ",
];
/// Words that start an exclusion only before a known genre or mood, because of
/// names such as "No Doubt" and "Me Without You".
const GENRE_EXCLUSIONS: &[&str] = &["without ", "nothing ", "not ", "no "];
/// "without vocals" is read as "instrumental".
const VOCAL_WORDS: &[&str] = &["vocals", "vocal", "lyrics", "words", "singing", "singers"];
const OBSCURE: &[&str] = &[
    "obscure",
    "niche",
    "underrated",
    "lesser known",
    "lesser-known",
    "little known",
    "little-known",
    "hidden gems",
    "hidden gem",
];
const UNHEARD: &[&str] = &[
    "that i haven't heard",
    "that i have never heard",
    "that i've never heard",
    "that i don't know",
    "i haven't heard",
    "i have never heard",
    "i've never heard",
    "i don't know",
    "new to me",
];
const FAMILIAR: &[&str] = &[
    "that i already know",
    "that i know",
    "that i like",
    "i already know",
    "i know",
    "i like",
    "from my library",
];
/// Words that carry no musical meaning.
const FILLERS: &[&str] = &[
    "a",
    "about",
    "an",
    "and",
    "any",
    "anything",
    "are",
    "at",
    "be",
    "can",
    "feel",
    "feeling",
    "feels",
    "for",
    "from",
    "give",
    "good",
    "i",
    "i'd",
    "i'm",
    "in",
    "is",
    "it",
    "just",
    "kind",
    "kinda",
    "like",
    "listen",
    "listening",
    "love",
    "me",
    "mix",
    "mood",
    "more",
    "music",
    "my",
    "of",
    "on",
    "or",
    "play",
    "playlist",
    "please",
    "put",
    "really",
    "so",
    "some",
    "something",
    "song",
    "songs",
    "sound",
    "sounds",
    "stuff",
    "that",
    "the",
    "this",
    "to",
    "track",
    "tracks",
    "tunes",
    "very",
    "vibe",
    "vibes",
    "want",
    "when",
    "while",
    "with",
    "you",
];

/// Remove filler words.
pub fn without_fillers(term: &str) -> String {
    let gist: Vec<&str> = (term.split_whitespace())
        .filter(|word| !FILLERS.contains(&word.trim_matches(['.', '!', '?'])))
        .collect();
    gist.join(" ")
}

/// Whether two words share a stem: "driving" and "drive", "rainy" and "rain".
pub fn same_stem(a: &str, b: &str) -> bool {
    static STEMMER: LazyLock<Stemmer> = LazyLock::new(|| Stemmer::create(Algorithm::English));
    // The stem of "rainy" is "raini".
    a == b || STEMMER.stem(a).trim_end_matches('i') == STEMMER.stem(b).trim_end_matches('i')
}

fn is_genre_or_mood(text: &str) -> bool {
    text.split_whitespace().any(|word| {
        // "No Rain" is a song.
        is_genre_word(word) || is_mood(word) && word != "rain" || VOCAL_WORDS.contains(&word)
    })
}
/// Remove these phrases from the text. Returns whether any was found.
fn take(text: &mut String, phrases: &[&str]) -> bool {
    let padded = format!(" {text} ");
    let found = (phrases.iter()).find(|phrase| padded.contains(&format!(" {phrase} ")));
    let Some(phrase) = found else { return false };
    *text = padded
        .replace(&format!(" {phrase} "), " ")
        .trim()
        .to_owned();
    true
}

/// The length of the name with a comma that the text starts with.
fn name_with_commas(text: &str) -> Option<usize> {
    NAMES_WITH_COMMAS
        .iter()
        .find(|&&name| text.starts_with(name))
        .map(|name| name.len())
}

/// Split at commas. The flag marks quoted parts, which are taken literally.
fn split(text: &str) -> Vec<(String, bool)> {
    let mut items = vec![(String::new(), false)];
    let mut quoted = false;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let item = items.last_mut().expect("there is always one");
        if item.0.trim().is_empty()
            && let Some(length) = name_with_commas(rest)
        {
            item.0.push_str(&rest[..length]);
            rest = &rest[length..];
            if rest.trim_start().is_empty() || rest.trim_start().starts_with([',', ';']) {
                item.1 = true;
            }
            continue;
        }
        match c {
            '"' | '“' | '”' => {
                quoted = !quoted;
                item.1 = true;
            }
            ',' | ';' if !quoted => items.push((String::new(), false)),
            c => item.0.push(c),
        }
        rest = &rest[c.len_utf8()..];
    }
    items
        .into_iter()
        .map(|(item, literal)| {
            let item = item.split_whitespace().collect::<Vec<_>>().join(" ");
            (item, literal)
        })
        .filter(|(item, _)| !item.is_empty())
        .collect()
}

impl VibeText {
    pub fn read(text: &str) -> Self {
        let mut parsed = Self::default();
        let mut instrumental = false;
        for (mut item, literal) in split(&text.to_lowercase().replace('’', "'")) {
            if literal {
                parsed.vibes.push(item);
                continue;
            }
            let mut item_changed = false;
            for unwanted in Self::unwanted(&mut item) {
                item_changed = true;
                if VOCAL_WORDS.contains(&unwanted.as_str()) {
                    instrumental = true;
                } else {
                    parsed.without.push(spelled(unwanted));
                }
            }
            // Keep a text such as "I Know", which is also a song title.
            let title = UNHEARD.iter().chain(FAMILIAR).any(|phrase| *phrase == item);
            if !title || item == "new to me" {
                if take(&mut item, UNHEARD) {
                    parsed.heard = Some(false);
                    item_changed = true;
                } else if take(&mut item, FAMILIAR) {
                    parsed.heard = Some(true);
                    item_changed = true;
                }
            }
            if take(&mut item, OBSCURE) {
                parsed.obscure = true;
                item_changed = true;
            }
            let before_years = parsed.released;
            parsed.take_years(&mut item);
            item_changed |= parsed.released != before_years;
            let item = by_name(&item);
            // Drop a text that has only filler words left, unless it was typed that
            // way.
            if !item.is_empty() && !(item_changed && without_fillers(&item).is_empty()) {
                parsed.vibes.push(spelled(item));
            }
        }
        if instrumental {
            for vibe in &mut parsed.vibes {
                vibe.push_str(" instrumental");
            }
            if parsed.vibes.is_empty() {
                parsed.vibes.push("instrumental".into());
            }
        }
        parsed
    }
    /// Split off the exclusions at the end of the text.
    fn unwanted(item: &mut String) -> Vec<String> {
        let mut cut = None;
        if let Some(rest) = item.strip_prefix('-')
            && rest.starts_with(char::is_alphanumeric)
        {
            cut = Some((0, rest.to_owned()));
        }
        let padded = format!(" {item}");
        cut = cut.or_else(|| {
            EXCLUSIONS.iter().find_map(|word| {
                let at = padded.find(word)?;
                Some((at, padded[at + word.len()..].to_owned()))
            })
        });
        cut = cut.or_else(|| {
            GENRE_EXCLUSIONS.iter().find_map(|word| {
                let needle = format!(" {word}");
                padded.rmatch_indices(&needle).find_map(|(at, _)| {
                    let rest = &padded[at + needle.len()..];
                    is_genre_or_mood(rest).then(|| (at, rest.to_owned()))
                })
            })
        });
        let Some((at, rest)) = cut else {
            return Vec::new();
        };
        *item = item[..at.saturating_sub(1).min(item.len())]
            .trim()
            .to_owned();
        // "with no" leaves "with" behind.
        for end in [" with", " and", " but"] {
            if let Some(start) = item.strip_suffix(end) {
                *item = start.to_owned();
            }
        }
        let parts = rest.split(" or ").flat_map(|part| {
            // Split "rap and metal", but keep "drum and bass".
            let sides: Vec<&str> = part.split(" and ").collect();
            if part != "drum and bass"
                && sides.len() > 1
                && sides.iter().all(|side| is_genre_or_mood(side))
            {
                sides
            } else {
                vec![part]
            }
        });
        parts
            .map(|part| {
                let part = ["any ", "too much ", "too ", "no ", "not "]
                    .iter()
                    .fold(part.trim(), |part, word| {
                        part.strip_prefix(word).unwrap_or(part)
                    });
                let part = [" music", " songs", " stuff"]
                    .iter()
                    .fold(part, |part, word| part.strip_suffix(word).unwrap_or(part));
                part.to_owned()
            })
            .filter(|part| !part.is_empty())
            .collect()
    }
    /// Read "80s" as a release period.
    fn take_years(&mut self, item: &mut String) {
        let mut words: Vec<&str> = item.split_whitespace().collect();
        while let Some((at, count, years)) = (0..words.len()).find_map(|at| {
            let two = words.get(at..at + 2).map(|two| two.join(" "));
            let two = two.and_then(|two| decade(&two)).map(|years| (at, 2, years));
            two.or_else(|| decade(words[at]).map(|years| (at, 1, years)))
        }) {
            let mut start = at;
            while start > 0 && ["the", "from", "in", "of"].contains(&words[start - 1]) {
                start -= 1;
            }
            words.drain(start..at + count);
            self.released = Some(self.released.map_or(years, |(first, last)| {
                (first.min(years.0), last.max(years.1))
            }));
        }
        *item = words.join(" ");
    }
}

fn spelled(item: String) -> String {
    match item.as_str() {
        "rnb" | "r'n'b" | "r n b" | "r and b" => "r&b".to_owned(),
        _ => item,
    }
}

/// Strip phrases such as "songs like" and "music by".
fn by_name(item: &str) -> String {
    let mut rest = item;
    for word in ["play ", "give me ", "some ", "more "] {
        rest = rest.strip_prefix(word).unwrap_or(rest);
    }
    let what = ["songs ", "music ", "tracks ", "artists ", "bands "];
    let named = what.iter().find_map(|what| rest.strip_prefix(what));
    let ways = ["by ", "like ", "similar to ", "in the style of "];
    let name = named
        .and_then(|rest| ways.iter().find_map(|way| rest.strip_prefix(way)))
        .or_else(|| rest.strip_prefix("similar to "))
        .or_else(|| rest.strip_prefix("in the style of "));
    name.unwrap_or(item).trim().to_owned()
}

/// The share of the wanted words that a text contains.
pub fn overlap(wanted: &str, text: &[String]) -> f32 {
    let wanted = words(wanted);
    let found = wanted.iter().filter(|word| {
        text.iter()
            .any(|other| same_stem(word, other) || is_misspelling(word, other))
    });
    found.count() as f32 / wanted.len().max(1) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vibes(text: &str) -> Vec<String> {
        VibeText::read(text).vibes
    }

    #[test]
    fn artist_names_with_commas_stay_whole() {
        for (text, expected) in [
            ("Tyler,  the creator", &["tyler", "the creator"][..]),
            ("Tyler, The Creator", &["tyler, the creator"]),
            (
                "jazz, Earth, Wind & Fire;RnB",
                &["jazz", "earth, wind & fire", "r&b"],
            ),
            ("\"Now, Now\", folk", &["now, now", "folk"]),
            ("“Oh, Sleeper”", &["oh, sleeper"]),
            ("\"open, end", &["open, end"]),
            (" , ;", &[]),
        ] {
            assert_eq!(vibes(text), expected, "{text}");
        }
    }

    #[test]
    fn exclusions_accept_many_phrasings() {
        for (text, wanted, without) in [
            ("sad but not country", &["sad"][..], &["country"][..]),
            ("rock, no metal", &["rock"], &["metal"]),
            ("rock, not too heavy metal", &["rock"], &["heavy metal"]),
            ("no country", &[], &["country"]),
            ("-rap, -Drake", &[], &["rap", "drake"]),
            ("hip hop except Drake", &["hip hop"], &["drake"]),
            ("pop without rap and trap music", &["pop"], &["rap", "trap"]),
            ("chill but no drum and bass", &["chill"], &["drum and bass"]),
            ("indie but not sad or slow", &["indie"], &["sad", "slow"]),
            ("jazz without vocals", &["jazz instrumental"], &[]),
            ("folk with no singing", &["folk instrumental"], &[]),
            ("no lyrics", &["instrumental"], &[]),
            (
                "dinner party, nothing too loud",
                &["dinner party"],
                &["loud"],
            ),
        ] {
            let parsed = VibeText::read(text);
            assert_eq!(parsed.vibes, wanted, "{text}");
            assert_eq!(parsed.without, without, "{text}");
        }
        for name in [
            "no doubt",
            "me without you",
            "no surprises",
            "not like us",
            "without me",
            "with or without you",
            "everything but the girl",
            "ain't no sunshine",
            "-",
        ] {
            let parsed = VibeText::read(name);
            assert_eq!((parsed.vibes, parsed.without), (vec![name.into()], vec![]));
        }
        assert_eq!(vibes("\"no country\""), ["no country"]);
    }

    #[test]
    fn vibe_sentences_can_set_other_criteria() {
        let parsed = VibeText::read("obscure 80s jazz I've never heard");
        assert_eq!(parsed.vibes, ["jazz"]);
        assert_eq!(parsed.released, Some((1980, 1989)));
        assert_eq!((parsed.obscure, parsed.heard), (true, Some(false)));
        for (text, wanted, years) in [
            ("songs from the 90s", &[][..], Some((1990, 1999))),
            ("late 90's rap", &["rap"], Some((1996, 1999))),
            ("80s, 90s rock", &["rock"], Some((1980, 1999))),
            ("seventies soul", &["soul"], Some((1970, 1979))),
            ("1989", &["1989"], None),
            ("the 1975", &["the 1975"], None),
            ("something", &["something"], None),
            ("i know", &["i know"], None),
        ] {
            let parsed = VibeText::read(text);
            assert_eq!(
                (parsed.vibes.as_slice(), parsed.released),
                (
                    &wanted.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()[..],
                    years
                ),
                "{text}"
            );
        }
        assert_eq!(VibeText::read("rap songs i know").heard, Some(true));
        assert_eq!(vibes("Play some songs like Slowdive"), ["slowdive"]);
        assert_eq!(vibes("music by the cure"), ["the cure"]);
        assert_eq!(vibes("like a prayer"), ["like a prayer"]);
    }

    #[test]
    fn the_gist_of_a_sentence_is_compared_by_meaning() {
        assert_eq!(
            without_fillers("something for driving in the rain"),
            "driving rain"
        );
        assert_eq!(without_fillers("play some music please"), "");
        for (a, b) in [
            ("driving", "drive"),
            ("rainy", "rain"),
            ("studying", "study"),
            ("running", "run"),
            ("beats", "beat"),
        ] {
            assert!(same_stem(a, b), "{a} {b}");
        }
        assert!(
            !same_stem("rain", "train") && !same_stem("sad", "say") && !same_stem("king", "kind")
        );
        let title = words("Rainy night drives");
        assert!((overlap("driving rain", &title) - 1.0).abs() < 0.01);
        assert!((overlap("driving snow", &title) - 0.5).abs() < 0.01);
        assert!(overlap("xqzwv", &title) < 0.01);
    }
}
