//! Parses the Vibe box as comma- or semicolon-separated terms and exclusions,
//! for example `jazz, chill, -country` or `"Tyler, The Creator", without vocals`.
use super::{
    tags::{is_genre_word, is_mood},
    vibe::{is_misspelling, words},
};
use rust_stemmers::{Algorithm, Stemmer};
use std::sync::LazyLock;

/// Parsed Vibe box terms and exclusions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VibeText {
    pub vibes: Vec<String>,
    pub without: Vec<String>,
}

/// Words that start an exclusion anywhere in a term.
const EXCLUSIONS: &[&str] = &[
    " but not ",
    " but no ",
    " but without ",
    " except for ",
    " except ",
    " minus ",
];
/// Words that start an exclusion only before a known genre or mood, so titles
/// such as "No Doubt" and "Me Without You" stay intact.
const GENRE_EXCLUSIONS: &[&str] = &["without ", "nothing ", "not ", "no "];
/// "without vocals" is treated as "instrumental".
const VOCAL_WORDS: &[&str] = &["vocals", "vocal", "lyrics", "words", "singing", "singers"];
/// Common filler words ignored when matching freeform keywords against titles.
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

/// Remove filler words from a keyword phrase.
pub fn without_fillers(term: &str) -> String {
    let gist: Vec<&str> = term
        .split_whitespace()
        .filter(|word| !FILLERS.contains(&word.trim_matches(['.', '!', '?'])))
        .collect();
    gist.join(" ")
}

/// Whether two words share an English stem ("driving" / "drive", "rainy" / "rain").
pub fn same_stem(a: &str, b: &str) -> bool {
    static STEMMER: LazyLock<Stemmer> = LazyLock::new(|| Stemmer::create(Algorithm::English));
    a == b || STEMMER.stem(a).trim_end_matches('i') == STEMMER.stem(b).trim_end_matches('i')
}

fn is_genre_or_mood(text: &str) -> bool {
    text.split_whitespace().any(|word| {
        // "No Rain" is a song title.
        is_genre_word(word) || is_mood(word) && word != "rain" || VOCAL_WORDS.contains(&word)
    })
}

/// Split on commas and semicolons. Quoted sections stay literal and keep commas.
fn split(text: &str) -> Vec<(String, bool)> {
    let mut items = vec![(String::new(), false)];
    let mut quoted = false;
    for c in text.chars() {
        let item = items.last_mut().expect("there is always one");
        match c {
            '"' | '“' | '”' => {
                quoted = !quoted;
                item.1 = true;
            }
            ',' | ';' if !quoted => items.push((String::new(), false)),
            c => item.0.push(c),
        }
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

    /// Split off exclusions from a single term (`-rap`, `no metal`, `except Drake`).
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
        for end in [" with", " and", " but"] {
            if let Some(start) = item.strip_suffix(end) {
                *item = start.to_owned();
            }
        }
        let parts = rest.split(" or ").flat_map(|part| {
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
}

fn spelled(item: String) -> String {
    match item.as_str() {
        "rnb" | "r'n'b" | "r n b" | "r and b" => "r&b".to_owned(),
        _ => item,
    }
}

/// Share of the wanted words that a text contains.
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
    fn quoted_names_with_commas_stay_whole() {
        for (text, expected) in [
            ("\"Tyler, The Creator\"", &["tyler, the creator"][..]),
            ("jazz; RnB", &["jazz", "r&b"]),
            ("\"Now, Now\", folk", &["now, now", "folk"]),
            ("“Oh, Sleeper”", &["oh, sleeper"]),
            ("\"open, end", &["open, end"]),
            (" , ;", &[]),
        ] {
            assert_eq!(vibes(text), expected, "{text}");
        }
    }

    #[test]
    fn exclusions_accept_common_forms() {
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
    fn keywords_match_by_stem_and_overlap() {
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
