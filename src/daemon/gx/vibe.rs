//! What is typed into the vibe box can be anything: a genre, a mood, an artist,
//! a song, an album or what someone called a playlist.
use super::{
    galaxy::{Galaxy, Star},
    sentence::{alike, gist},
    space::Spot,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Fewer songs than this do not say where a vibe is.
const FEW: usize = 3;
/// Songs must be at least this similar to a vibe to belong to it.
const LEAST: f32 = 0.55;

/// What Spotify knows about a typed text.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct About {
    /// The artist with this name.
    pub artist: Option<String>,
    /// What was searched for instead, when a whole sentence was typed.
    pub means: Option<String>,
    /// The songs that belong to it, by key.
    pub songs: HashSet<String>,
}

/// A typed text and which songs it stands for.
pub struct Vibe<'a> {
    term: &'a str,
    /// The genres or moods that it is made of, each with all of its names:
    /// "sad jazz" is something sad and some kind of jazz.
    kinds: Vec<HashSet<&'a str>>,
    artist: Option<String>,
    songs: Option<&'a HashSet<String>>,
    /// Where it is, and how similar other songs there are at least.
    place: Option<(Spot, f32)>,
}
impl<'a> Vibe<'a> {
    pub fn new(galaxy: &'a Galaxy, term: &'a str) -> Self {
        let about = galaxy.about.get(term);
        let term = about.and_then(|a| a.means.as_deref()).unwrap_or(term);
        let names = galaxy.words.names();
        let mut artist = None;
        // An artist may have the name of a genre, which is meant more often.
        if !names.iter().any(|name| name == term) {
            let name = about.and_then(|about| about.artist.as_deref());
            let name = plain(name.unwrap_or(term));
            let known = about.is_some_and(|about| about.artist.is_some());
            artist = (known || galaxy.stars.iter().any(|star| by(star, &name))).then_some(name);
        }
        let mut vibe = Self {
            term,
            kinds: Vec::new(),
            artist,
            songs: about.map(|about| &about.songs),
            place: None,
        };
        if vibe.artist.is_none() {
            vibe.kinds = kinds(galaxy, term);
        }
        if vibe.kinds.is_empty() {
            vibe.place = vibe.find(galaxy);
        }
        vibe
    }
    /// The middle of its songs, and how far most of them are from there.
    fn find(&self, galaxy: &Galaxy) -> Option<(Spot, f32)> {
        let stars = galaxy.stars.iter();
        let spots = |wanted: &dyn Fn(&Star) -> bool| -> Vec<&'_ Spot> {
            (stars.clone())
                .filter(|star| !star.spot.direction.is_empty() && wanted(star))
                .map(|star| &star.spot)
                .collect()
        };
        let own = spots(&|star| self.by_artist(star));
        let all = spots(&|star| self.belongs(star));
        let middle = Spot::mean(if own.is_empty() { &all } else { &own }.iter().copied());
        if all.len() < FEW {
            return (!own.is_empty()).then_some((middle, f32::INFINITY));
        }
        let mut near: Vec<f32> = all.iter().map(|spot| spot.similarity(&middle)).collect();
        let half = near.len() / 2;
        let (_, least, _) = near.select_nth_unstable_by(half, f32::total_cmp);
        let least = least.max(LEAST);
        Some((middle, least))
    }
    fn belongs(&self, star: &Star) -> bool {
        self.by_artist(star) || self.songs.is_some_and(|songs| songs.contains(&star.key))
    }
    pub fn by_artist(&self, star: &Star) -> bool {
        (self.artist.as_ref()).is_some_and(|name| by(star, name))
    }
    pub fn fits(&self, star: &Star) -> bool {
        self.belongs(star)
            || !self.kinds.is_empty() && self.tagged(&star.tags)
            || (self.place.as_ref())
                .is_some_and(|(middle, least)| star.spot.similarity(middle) >= *least)
    }
    fn tagged(&self, tags: &[(String, f32)]) -> bool {
        (self.kinds.iter()).all(|names| tags.iter().any(|(tag, _)| names.contains(tag.as_str())))
    }
    /// Whether a song with these genres may lead to others that fit. Only a
    /// genre can be told without the place of the song.
    pub fn leads_on(&self, tags: &[(String, f32)]) -> bool {
        self.kinds.is_empty() || self.tagged(tags)
    }
    /// The middle, unless it is a genre, which is in many places.
    pub fn place(&self) -> Option<&Spot> {
        self.place.as_ref().map(|(middle, _)| middle)
    }
    /// How much a song is what was typed: "jazz" more than "jazz blues".
    pub fn strength(&self, star: &Star) -> f32 {
        if self.by_artist(star) {
            return 1.0;
        }
        if let Some((middle, _)) = &self.place {
            return 0.6 * star.spot.similarity(middle).max(0.0);
        }
        let strength = |names: &HashSet<&str>| {
            (star.tags.iter())
                .filter(|(tag, _)| names.contains(tag.as_str()))
                .map(|(tag, weight)| {
                    let same = tag == self.term || self.kinds.len() > 1;
                    if same { *weight } else { weight * 0.6 }
                })
                .fold(0.0, f32::max)
        };
        self.kinds.iter().map(strength).sum::<f32>() / self.kinds.len().max(1) as f32
    }
}

fn kinds<'a>(galaxy: &'a Galaxy, term: &str) -> Vec<HashSet<&'a str>> {
    let names = || galaxy.words.names().iter().map(String::as_str);
    let whole: HashSet<&str> = names().filter(|name| contains_words(name, term)).collect();
    if !whole.is_empty() {
        return vec![whole];
    }
    let gist = gist(term);
    let kinds: Vec<HashSet<&str>> = (words(&gist).iter())
        .map(|word| {
            let has = |name: &&str| words(name).iter().any(|other| alike(word, other));
            names().filter(has).collect()
        })
        .collect();
    let has = |star: &&Star| {
        let tagged = |names: &HashSet<&str>| {
            star.tags
                .iter()
                .any(|(tag, _)| names.contains(tag.as_str()))
        };
        kinds.iter().all(tagged)
    };
    // What hardly any song is says nothing.
    if kinds.is_empty() || galaxy.stars.iter().filter(has).take(FEW).count() < FEW {
        return Vec::new();
    }
    kinds
}

/// A genre, an artist or a word in the title that must not come.
pub struct Unwanted<'a> {
    terms: Vec<&'a str>,
    name: String,
}
impl<'a> Unwanted<'a> {
    pub fn new(term: &'a str) -> Self {
        let terms = match term {
            // "No remixes" is about every remix.
            "remixes" => vec!["remix"],
            "covers" => vec!["cover"],
            // No song is called loud by its genres.
            "loud" | "heavy" => vec!["metal", "hard rock", "punk", "aggressive", "pump up"],
            term => vec![term],
        };
        let name = plain(term);
        Self { terms, name }
    }
    fn in_text(&self, text: &str) -> bool {
        self.terms.iter().any(|term| contains_words(text, term))
    }
    pub fn tagged(&self, tags: &[(String, f32)]) -> bool {
        tags.iter().any(|(tag, _)| self.in_text(tag))
    }
    pub fn is(&self, star: &Star) -> bool {
        self.tagged(&star.tags)
            || by(star, &self.name)
            || self.in_text(&star.track.name.to_lowercase())
    }
}

fn by(star: &Star, name: &str) -> bool {
    star.track
        .artists
        .iter()
        .any(|artist| plain(artist) == name)
}

/// One spelling for a name: "Björk" is "bjork", "The Beatles" are "beatles"
/// and "Earth, Wind & Fire" is "earth wind and fire".
pub fn plain(name: &str) -> String {
    let words = words(name);
    let words = match words.as_slice() {
        [first, rest @ ..] if first == "the" && !rest.is_empty() => rest,
        all => all,
    };
    if words.is_empty() {
        // Names made only of symbols still need to differ from each other.
        return name.trim().to_lowercase();
    }
    // "AC/DC" and "Jay-Z" may be written as one word.
    words.concat()
}
/// The words of a text in lowercase and without accents.
pub fn words(text: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    for c in text.chars().flat_map(char::to_lowercase) {
        let word = words.last_mut().expect("there is always one");
        match c {
            'à'..='å' | 'ā' | 'ă' | 'ą' => word.push('a'),
            'æ' => word.push_str("ae"),
            'ç' | 'ć' | 'č' => word.push('c'),
            'ď' | 'đ' | 'ð' => word.push('d'),
            'è'..='ë' | 'ē' | 'ę' | 'ě' => word.push('e'),
            'ğ' => word.push('g'),
            'ì'..='ï' | 'ī' | 'ı' => word.push('i'),
            'ł' => word.push('l'),
            'ñ' | 'ń' | 'ň' => word.push('n'),
            'ò'..='ö' | 'ø' | 'ō' | 'ő' => word.push('o'),
            'œ' => word.push_str("oe"),
            'ř' => word.push('r'),
            'ß' => word.push_str("ss"),
            // "A$AP Rocky"
            'ś' | 'š' | 'ş' | 'ș' | '$' => word.push('s'),
            'ť' | 'ț' => word.push('t'),
            'ù'..='ü' | 'ū' | 'ů' | 'ű' => word.push('u'),
            'ý' | 'ÿ' => word.push('y'),
            'ź' | 'ż' | 'ž' => word.push('z'),
            '&' | '+' => words.extend(["and".to_owned(), String::new()]),
            // "Guns N' Roses", "Destiny's Child" and accents on their own.
            '\'' | '’' | '‘' | '\u{300}'..='\u{36f}' => {}
            c if c.is_alphanumeric() => word.push(c),
            _ => words.push(String::new()),
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

/// The same name with a slip or two in it.
pub fn nearly(a: &str, b: &str) -> bool {
    let (a, b) = (plain(a), plain(b));
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let slips = match a.len().max(b.len()) {
        0..4 => 0,
        4..9 => 1,
        _ => 2,
    };
    if a.len().abs_diff(b.len()) > slips {
        return false;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, from) in a.iter().enumerate() {
        let mut corner = std::mem::replace(&mut row[0], i + 1);
        for (j, to) in b.iter().enumerate() {
            let cost = (corner + usize::from(from != to)).min(row[j].min(row[j + 1]) + 1);
            corner = std::mem::replace(&mut row[j + 1], cost);
        }
    }
    row[b.len()] <= slips
}

/// "folk" is part of "indie folk", but "rap" is not part of "trap". What is
/// between the letters does not matter: "hiphop" is "hip-hop" and "hip hop".
pub fn contains_words(tag: &str, term: &str) -> bool {
    let mut letters = term.chars().filter(|c| c.is_alphanumeric());
    let Some(first) = letters.next() else {
        return tag.contains(term);
    };
    let mut before = ' ';
    tag.char_indices().any(|(at, c)| {
        let begins = c == first && !before.is_alphanumeric();
        before = c;
        begins && {
            let mut rest = tag[at + c.len_utf8()..].chars();
            letters
                .clone()
                .all(|letter| rest.by_ref().find(|c| c.is_alphanumeric()) == Some(letter))
                && !rest.next().is_some_and(char::is_alphanumeric)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_have_many_spellings() {
        for (a, b) in [
            ("The Beatles", "beatles"),
            ("Björk", "bjork"),
            ("Beyonce\u{301}", "Beyoncé"),
            ("Earth, Wind & Fire", "earth wind and fire"),
            ("AC/DC", "acdc"),
            ("A$AP Rocky", "asap rocky"),
            ("Guns N' Roses", "guns n roses"),
            ("Sigur Rós", "sigur ros"),
        ] {
            assert_eq!(plain(a), plain(b));
        }
        for (a, b) in [("The The", "the who"), ("+/-", "!!!"), ("米津玄師", "米津")] {
            assert_ne!(plain(a), plain(b));
        }
        assert_eq!(plain("!!!"), "!!!");
        assert!(nearly("Slowdive", "slodive") && nearly("Radiohead", "raidohead"));
        assert!(!nearly("ABBA", "aba b a c") && !nearly("Jun", "Jan") && !nearly("Muse", "Mazes"));
    }

    #[test]
    fn genres_match_whole_words() {
        assert!(contains_words("indie folk", "folk"));
        assert!(contains_words("folk", "folk"));
        assert!(!contains_words("trap", "rap"));
        assert!(!contains_words("folktronica", "folk"));
        assert!(contains_words("pop rap", "rap"));
        // However they are spelled.
        for term in ["hip hop", "hip-hop", "hiphop"] {
            assert!(contains_words("hip hop", term));
            assert!(contains_words("jazz hip-hop", term));
        }
        assert!(contains_words("lo-fi beats", "lofi"));
        assert!(contains_words("r&b", "r&b"));
        assert!(!contains_words("hip hop", "hip ho"));
        assert!(!contains_words("pop", "&"));
    }
}
