//! The words for moods and genres that GX knows without a search.

/// Spotify's mood tags. They apply to many genres, so they count less and do not
/// name regions.
const MOODS: &[&str] = &[
    "angst",
    "atmospheric",
    "calm",
    "chill",
    "classy",
    "cozy",
    "dark",
    "emotional",
    "energetic",
    "epic",
    "ethereal",
    "fast",
    "gentle",
    "happy",
    "love",
    "melancholy",
    "mellow",
    "moody",
    "motivation",
    "nature",
    "nostalgia",
    "peaceful",
    "pump up",
    "quiet",
    "rain",
    "relaxing",
    "romantic",
    "sad",
    "slow",
    "smooth",
    "soft",
    "soothing",
    "soulful",
    "spiritual",
    "spooky",
    "tranquil",
    "upbeat",
];

/// Words from the names of genres and versions, such as "hip" in "hip hop".
#[rustfmt::skip]
const GENRE_WORDS: &[&str] = &[
    "acapella", "acid", "acoustic", "afrobeat", "aggressive", "ambient", "americana",
    "angry", "anime", "ballad", "ballads", "banda", "bass", "beats", "bebop",
    "bluegrass", "blues", "bolero", "bossa", "cabaret", "ccm", "chanson", "children's",
    "chillwave", "christian", "christmas", "classical", "club", "comedy", "core",
    "country", "covers", "crunk", "cumbia", "dance", "devotional", "disco", "downtempo",
    "drill", "drum", "dub", "dubstep", "edm", "electro", "electronic", "electronica",
    "electropop", "emo", "folk", "funk", "funny", "fusion", "gangster", "garage",
    "gospel", "goth", "grime", "grindcore", "grunge", "hardcore", "hardstyle", "heavy",
    "hip", "hiphop", "house", "hyperpop", "indie", "industrial", "instrumental",
    "instrumentals", "jazz", "kpop", "latin", "live", "lofi", "loud", "lounge",
    "lullaby", "mainstream", "metal", "metalcore", "motown", "musical", "musicals",
    "opera", "orchestral", "phonk", "pop", "punk", "r&b", "rap", "reggae", "reggaeton",
    "remix", "remixes", "rnb", "rock", "rockabilly", "salsa", "samba", "screamo",
    "sensual", "shoegaze", "singer-songwriter", "ska", "sleep", "soul", "soundtrack",
    "soundtracks", "swing", "symphony", "synth", "synthpop", "synthwave", "techno",
    "trance", "trap", "trip", "vaporwave", "worship",
];

pub fn is_mood(tag: &str) -> bool {
    MOODS.binary_search(&tag).is_ok()
}

pub fn is_genre_word(word: &str) -> bool {
    GENRE_WORDS.binary_search(&word).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_sorted_for_the_search() {
        assert!(MOODS.is_sorted() && GENRE_WORDS.is_sorted());
    }
}
