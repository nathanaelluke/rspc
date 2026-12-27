//! Matches songs against a Vibe text, which can be a genre, mood, artist, song,
//! album or playlist title.
use super::{
    galaxy::{Galaxy, Star},
    space::Position,
    vibe_text::{same_stem, without_fillers},
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Minimum number of songs to locate a text on the map.
const MIN_SONGS: usize = 3;
/// Minimum similarity to the center of a text.
const MIN_SIMILARITY: f32 = 0.55;

/// What a search found out about a Vibe text.
#[derive(PartialEq, Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VibeResult {
    /// The artist with this name.
    pub artist: Option<String>,
    /// The shorter text that was searched for instead.
    pub means: Option<String>,
    /// Keys of the matching songs.
    pub songs: HashSet<String>,
}

/// A Vibe text prepared for matching.
pub struct VibeMatcher<'a> {
    term: &'a str,
    /// One set of tags per genre or mood in the text: "sad jazz" needs a tag for "sad"
    /// and one for "jazz".
    kinds: Vec<HashSet<&'a str>>,
    artist: Option<String>,
    songs: Option<&'a HashSet<String>>,
    /// The center of the matching songs and the minimum similarity to it.
    place: Option<(Position, f32)>,
}
impl<'a> VibeMatcher<'a> {
    pub fn new(galaxy: &'a Galaxy, term: &'a str) -> Self {
        let about = galaxy.about.get(term);
        let term = about.and_then(|a| a.means.as_deref()).unwrap_or(term);
        let names = galaxy.words.names();
        let mut artist = None;
        // If the text is both a genre and an artist, use the genre.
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
            vibe.kinds = matching_tags(galaxy, term);
        }
        if vibe.kinds.is_empty() {
            vibe.place = vibe.find(galaxy);
        }
        vibe
    }
    /// The mean position of the songs, and the similarity that most of them reach.
    fn find(&self, galaxy: &Galaxy) -> Option<(Position, f32)> {
        let stars = galaxy.stars.iter();
        let spots = |wanted: &dyn Fn(&Star) -> bool| -> Vec<&'_ Position> {
            (stars.clone())
                .filter(|star| !star.spot.direction.is_empty() && wanted(star))
                .map(|star| &star.spot)
                .collect()
        };
        let own = spots(&|star| self.by_artist(star));
        let all = spots(&|star| self.belongs(star));
        let middle = Position::mean(if own.is_empty() { &all } else { &own }.iter().copied());
        if all.len() < MIN_SONGS {
            return (!own.is_empty()).then_some((middle, f32::INFINITY));
        }
        let mut near: Vec<f32> = all.iter().map(|spot| spot.similarity(&middle)).collect();
        let half = near.len() / 2;
        let (_, least, _) = near.select_nth_unstable_by(half, f32::total_cmp);
        let least = least.max(MIN_SIMILARITY);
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
    /// Whether songs with these tags can be used as seeds. Only genres can be checked
    /// without a map position.
    pub fn can_seed(&self, tags: &[(String, f32)]) -> bool {
        self.kinds.is_empty() || self.tagged(tags)
    }
    /// The center. Genres have none, because they cover several places.
    pub fn place(&self) -> Option<&Position> {
        self.place.as_ref().map(|(middle, _)| middle)
    }
    /// How well a song matches: "jazz" scores higher than "jazz blues".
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

fn matching_tags<'a>(galaxy: &'a Galaxy, term: &str) -> Vec<HashSet<&'a str>> {
    let names = || galaxy.words.names().iter().map(String::as_str);
    let whole: HashSet<&str> = names().filter(|name| contains_words(name, term)).collect();
    if !whole.is_empty() {
        return vec![whole];
    }
    let gist = without_fillers(term);
    let kinds: Vec<HashSet<&str>> = (words(&gist).iter())
        .map(|word| {
            let has = |name: &&str| words(name).iter().any(|other| same_stem(word, other));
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
    // Ignore texts that match almost no song.
    if kinds.is_empty() || galaxy.stars.iter().filter(has).take(MIN_SONGS).count() < MIN_SONGS {
        return Vec::new();
    }
    kinds
}

/// A genre, artist or title word to leave out.
pub struct Exclusion<'a> {
    terms: Vec<&'a str>,
    name: String,
}
impl<'a> Exclusion<'a> {
    pub fn new(term: &'a str) -> Self {
        let terms = match term {
            // "No remixes" leaves out every remix.
            "remixes" => vec!["remix"],
            "covers" => vec!["cover"],
            // Spotify has no tag for "loud", so use related genres.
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
    star.names.iter().any(|artist| artist == name)
}

/// Normalize a name: "Björk" becomes "bjork", "The Beatles" "beatles", and
/// "Earth, Wind & Fire" "earth wind and fire".
pub fn plain(name: &str) -> String {
    let words = words(name);
    let words = match words.as_slice() {
        [first, rest @ ..] if first == "the" && !rest.is_empty() => rest,
        all => all,
    };
    if words.is_empty() {
        // Fall back to the raw text for names without letters or digits.
        return name.trim().to_lowercase();
    }
    // Treat "AC/DC" and "Jay-Z" as single words.
    words.concat()
}
/// Split into lowercase words without accents.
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
            // Drop apostrophes and combining accents: "Guns N' Roses", "Destiny's
            // Child".
            '\'' | '’' | '‘' | '\u{300}'..='\u{36f}' => {}
            c if c.is_alphanumeric() => word.push(c),
            _ => words.push(String::new()),
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

/// Whether the names differ by at most two typing errors.
pub fn is_misspelling(a: &str, b: &str) -> bool {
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

/// Match whole words: "folk" matches "indie folk", but "rap" does not match
/// "trap". Separators are ignored, so "hiphop" matches "hip-hop" and "hip hop".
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
    fn artist_names_match_across_spellings() {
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
        assert!(is_misspelling("Slowdive", "slodive") && is_misspelling("Radiohead", "raidohead"));
        assert!(
            !is_misspelling("ABBA", "aba b a c")
                && !is_misspelling("Jun", "Jan")
                && !is_misspelling("Muse", "Mazes")
        );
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
