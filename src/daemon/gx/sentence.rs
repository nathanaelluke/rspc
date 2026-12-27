//! Reads what is typed into the vibe box the way one would say it: "sad but
//! not country", "obscure 80s jazz" or "songs like Slowdive".
use super::{
    vibe::{nearly, words},
    wishes::decade,
};

/// What a text asks for.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Said {
    pub vibes: Vec<String>,
    pub without: Vec<String>,
    pub released: Option<(i32, i32)>,
    /// Only by artists that few people know.
    pub obscure: bool,
    /// Only songs that the user knows, or only others.
    pub heard: Option<bool>,
}

/// Artists whose names have commas. Others need quotes.
const WITH_COMMAS: &[&str] = &[
    "tyler, the creator",
    "earth, wind & fire",
    "earth, wind and fire",
    "crosby, stills, nash & young",
    "crosby, stills, nash and young",
    "crosby, stills & nash",
    "crosby, stills and nash",
    "emerson, lake & palmer",
    "emerson, lake and palmer",
    "peter, paul and mary",
    "peter, paul & mary",
    "blood, sweat & tears",
    "blood, sweat and tears",
    "black country, new road",
];

/// After these, what is not wanted follows.
const CERTAIN: &[&str] = &[
    " but not ",
    " but no ",
    " but without ",
    " except for ",
    " except ",
    " minus ",
];
/// The same if a kind of music follows. "No Doubt" and "Me Without You" are
/// names.
const LIKELY: &[&str] = &["without ", "nothing ", "not ", "no "];
/// Words of genres, moods and versions.
const KINDS: &str = "acapella acid acoustic afrobeat aggressive ambient americana angry angst \
    anime atmospheric ballad ballads banda bass beats bebop bluegrass blues bolero bossa calm ccm \
    cabaret chanson children's chill chillwave christian christmas classical classy club comedy \
    core country covers cozy crunk cumbia dance dark devotional disco downtempo drill drum dub \
    dubstep edm electro electronic electronica electropop emo emotional energetic epic ethereal \
    fast folk funk funny fusion gangster garage gentle gospel goth grime grindcore grunge happy \
    hardcore hardstyle heavy hip hiphop house hyperpop indie industrial instrumental instrumentals jazz \
    kpop latin live lofi loud lounge love lullaby mainstream mellow melancholy metal metalcore moody \
    motown musical musicals nature nostalgia opera orchestral peaceful phonk pop punk quiet r&b \
    rap reggae reggaeton relaxing remix remixes rnb rock rockabilly romantic sad salsa samba \
    screamo sensual shoegaze singer-songwriter ska sleep slow smooth soft soothing soul soulful \
    soundtrack soundtracks spiritual spooky swing symphony synth synthpop synthwave techno trance \
    tranquil trap trip upbeat vaporwave worship";
/// "Jazz without vocals" is instrumental jazz.
const VOICES: &[&str] = &["vocals", "vocal", "lyrics", "words", "singing", "singers"];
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
/// Says nothing about how music sounds.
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

/// Without the words that only make it a sentence.
pub fn gist(term: &str) -> String {
    let gist: Vec<&str> = (term.split_whitespace())
        .filter(|word| !FILLERS.contains(&word.trim_matches(['.', '!', '?'])))
        .collect();
    gist.join(" ")
}

/// Whether two words say the same: "driving" and "drive", "rainy" and "rain".
pub fn alike(a: &str, b: &str) -> bool {
    fn stem(mut word: &str) -> &str {
        let ends = ["ing", "ies", "es", "ed", "er", "e", "s", "y"];
        while let Some(stem) = (ends.iter())
            .filter_map(|end| word.strip_suffix(end))
            .find(|stem| stem.chars().count() > 2)
        {
            word = stem;
            // "running" and "run"
            let mut letters = stem.char_indices().rev();
            if let (Some((at, last)), Some((_, before))) = (letters.next(), letters.next())
                && last == before
                && at > 2
            {
                word = &stem[..at];
            }
        }
        word
    }
    a == b || stem(a) == stem(b)
}

fn is_kind(text: &str) -> bool {
    text.split_whitespace()
        .any(|word| KINDS.split(' ').any(|kind| kind == word) || VOICES.contains(&word))
}
/// Take these words out of a text. True if it had them.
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

/// The parts between commas, and whether each is to be taken literally.
fn split(text: &str) -> Vec<(String, bool)> {
    let mut items = vec![(String::new(), false)];
    let mut quoted = false;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let item = items.last_mut().expect("there is always one");
        let name = WITH_COMMAS.iter().find(|name| rest.starts_with(**name));
        if let Some(name) = name.filter(|_| item.0.trim().is_empty()) {
            item.0.push_str(name);
            item.1 = true;
            rest = &rest[name.len()..];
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

impl Said {
    pub fn read(text: &str) -> Self {
        let mut said = Self::default();
        let mut instrumental = false;
        for (mut item, literal) in split(&text.to_lowercase().replace('’', "'")) {
            if literal {
                said.vibes.push(item);
                continue;
            }
            for unwanted in Self::unwanted(&mut item) {
                if VOICES.contains(&unwanted.as_str()) {
                    instrumental = true;
                } else {
                    said.without.push(spelled(unwanted));
                }
            }
            // "I Know" on its own is a song.
            let title = UNHEARD.iter().chain(FAMILIAR).any(|phrase| *phrase == item);
            if !title || item == "new to me" {
                if take(&mut item, UNHEARD) {
                    said.heard = Some(false);
                } else if take(&mut item, FAMILIAR) {
                    said.heard = Some(true);
                }
            }
            said.obscure |= take(&mut item, OBSCURE);
            said.take_years(&mut item);
            let item = by_name(&item);
            // Nothing is left of "songs from the 80s" but words that say
            // nothing. "Something" alone is a song.
            let changed = said.heard.is_some() || said.obscure || said.released.is_some();
            let changed = changed || !said.without.is_empty() || instrumental;
            if !item.is_empty() && !(changed && gist(&item).is_empty()) {
                said.vibes.push(spelled(item));
            }
        }
        if instrumental {
            for vibe in &mut said.vibes {
                vibe.push_str(" instrumental");
            }
            if said.vibes.is_empty() {
                said.vibes.push("instrumental".into());
            }
        }
        said
    }
    /// Cut what is not wanted from the end of a text.
    fn unwanted(item: &mut String) -> Vec<String> {
        let mut cut = None;
        if let Some(rest) = item.strip_prefix('-')
            && rest.starts_with(char::is_alphanumeric)
        {
            cut = Some((0, rest.to_owned()));
        }
        let padded = format!(" {item}");
        cut = cut.or_else(|| {
            CERTAIN.iter().find_map(|word| {
                let at = padded.find(word)?;
                Some((at, padded[at + word.len()..].to_owned()))
            })
        });
        cut = cut.or_else(|| {
            LIKELY.iter().find_map(|word| {
                let at = padded.find(&format!(" {word}"))?;
                let rest = &padded[at + 1 + word.len()..];
                is_kind(rest).then(|| (at, rest.to_owned()))
            })
        });
        let Some((at, rest)) = cut else {
            return Vec::new();
        };
        *item = item[..at.saturating_sub(1).min(item.len())]
            .trim()
            .to_owned();
        // "with no" leaves its first word behind.
        for end in [" with", " and", " but"] {
            if let Some(start) = item.strip_suffix(end) {
                *item = start.to_owned();
            }
        }
        let parts = rest.split(" or ").flat_map(|part| {
            // "Drum and bass" is one kind, "rap and metal" are two.
            let sides: Vec<&str> = part.split(" and ").collect();
            if part != "drum and bass" && sides.len() > 1 && sides.iter().all(|side| is_kind(side))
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
    /// "80s" is when it was released and not how it sounds.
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

/// "Songs like Slowdive" and "music by Slowdive" are about Slowdive.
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

/// How many of the wanted words a text has, as a share.
pub fn overlap(wanted: &str, text: &[String]) -> f32 {
    let wanted = words(wanted);
    let found = wanted.iter().filter(|word| {
        text.iter()
            .any(|other| alike(word, other) || nearly(word, other))
    });
    found.count() as f32 / wanted.len().max(1) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vibes(text: &str) -> Vec<String> {
        Said::read(text).vibes
    }

    #[test]
    fn some_names_have_commas() {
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
    fn what_is_not_wanted_can_be_said_in_many_ways() {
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
            let said = Said::read(text);
            assert_eq!(said.vibes, wanted, "{text}");
            assert_eq!(said.without, without, "{text}");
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
            let said = Said::read(name);
            assert_eq!((said.vibes, said.without), (vec![name.into()], vec![]));
        }
        assert_eq!(vibes("\"no country\""), ["no country"]);
    }

    #[test]
    fn a_sentence_may_say_what_other_boxes_ask() {
        let said = Said::read("obscure 80s jazz I've never heard");
        assert_eq!(said.vibes, ["jazz"]);
        assert_eq!(said.released, Some((1980, 1989)));
        assert_eq!((said.obscure, said.heard), (true, Some(false)));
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
            let said = Said::read(text);
            assert_eq!(
                (said.vibes.as_slice(), said.released),
                (
                    &wanted.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()[..],
                    years
                ),
                "{text}"
            );
        }
        assert_eq!(Said::read("rap songs i know").heard, Some(true));
        assert_eq!(vibes("Play some songs like Slowdive"), ["slowdive"]);
        assert_eq!(vibes("music by the cure"), ["the cure"]);
        assert_eq!(vibes("like a prayer"), ["like a prayer"]);
    }

    #[test]
    fn the_gist_of_a_sentence_is_compared_by_meaning() {
        assert_eq!(gist("something for driving in the rain"), "driving rain");
        assert_eq!(gist("play some music please"), "");
        for (a, b) in [
            ("driving", "drive"),
            ("rainy", "rain"),
            ("studying", "study"),
            ("running", "run"),
            ("beats", "beat"),
        ] {
            assert!(alike(a, b), "{a} {b}");
        }
        assert!(!alike("rain", "train") && !alike("sad", "say") && !alike("king", "kind"));
        let title = words("Rainy night drives");
        assert!((overlap("driving rain", &title) - 1.0).abs() < 0.01);
        assert!((overlap("driving snow", &title) - 0.5).abs() < 0.01);
        assert!(overlap("xqzwv", &title) < 0.01);
    }
}
