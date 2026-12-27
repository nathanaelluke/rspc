use super::*;

fn now() -> DateTime<Utc> {
    "2026-12-22T12:00:00Z".parse().unwrap()
}

#[test]
fn empty_boxes_set_no_criteria() {
    let (criteria, problems) = read(&Inputs::default(), now());
    assert_eq!(criteria, Criteria::default());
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
        // Two digits.
        ("88", (1988, 1988)),
        ("'88", (1988, 1988)),
        ("05", (2005, 2005)),
        ("88 to", (1988, i32::MAX)),
        ("to 88", (i32::MIN, 1988)),
        ("88 to 95", (1988, 1995)),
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
        ("1990..2000", (1990, 2000)),
        ("1990 — 2000", (1990, 2000)),
        ("past 5 years", (2022, i32::MAX)),
        ("last decade", (2017, i32::MAX)),
        ("to last year", (i32::MIN, 2025)),
        ("2020-2015", (2015, 2020)),
    ] {
        let found = years(&normalize_input(text), 2026);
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
        ("~50k", (0, 50_000)),
    ] {
        let found = counts(&normalize_input(text), SONG_SIZES);
        assert_eq!(found, Some(expected), "{text}");
    }
    assert_eq!(counts("niche", ARTIST_SIZES), Some((0, 100_000)));
    for text in ["plenty", "under", "-", "1e99", "k", "to", "5x"] {
        assert_eq!(counts(text, SONG_SIZES), None, "{text}");
    }
}

#[test]
fn boxes_accept_other_spellings_and_spaces() {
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
    let (criteria, problems) = read(&inputs, now());
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(criteria.released, Some((1988, 1995)));
    assert_eq!(criteria.plays, Some((500, 1000)));
    assert_eq!(criteria.listeners, Some((0, 1_500_000)));
    assert_eq!((criteria.heard, criteria.known), (Some(0.7), Some(0.5)));
    assert_eq!(songs(&inputs, 5), (100, None));
}

#[test]
fn boxes_take_precedence_over_the_vibe() {
    let mut inputs = Inputs::default();
    assert!(inputs.set("sound", "obscure 80s jazz i've never heard, no rap"));
    let (criteria, _) = read(&inputs, now());
    assert_eq!(
        (criteria.vibes, criteria.without),
        (vec!["jazz".into()], vec!["rap".into()])
    );
    assert_eq!(criteria.released, Some((1980, 1989)));
    assert_eq!(
        (criteria.listeners, criteria.heard),
        (Some((0, 100_000)), Some(0.0))
    );
    for (name, text) in [("released", "90s"), ("plays", "hits"), ("heard", "half")] {
        assert!(inputs.set(name, text));
    }
    let (criteria, _) = read(&inputs, now());
    assert_eq!(criteria.released, Some((1990, 1999)));
    assert_eq!((criteria.listeners, criteria.heard), (None, Some(0.5)));
}

#[test]
fn arbitrary_text_does_not_panic() {
    use rand::{Rng, SeedableRng, rngs::SmallRng, seq::IndexedRandom};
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
        let (criteria, _) = read(&inputs, now());
        for range in [criteria.plays, criteria.listeners].into_iter().flatten() {
            assert!(range.0 <= range.1, "{text:?}: {range:?}");
        }
        assert!(
            criteria.released.is_none_or(|(first, last)| first <= last),
            "{text:?}"
        );
        for share in [criteria.heard, criteria.known].into_iter().flatten() {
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
    let (criteria, problems) = read(&inputs, now());
    assert_eq!(criteria.released, None);
    assert_eq!(criteria.plays, None);
    assert_eq!(criteria.vibes, ["indie folk", "chill", "r&b"]);
    assert_eq!(
        problems.keys().copied().collect::<Vec<_>>(),
        ["plays", "released"]
    );
    assert!(problems["released"].contains("someday"));
    assert!(inputs.set("sound", &"é".repeat(5000)));
    assert_eq!(inputs.sound.chars().count(), MAX_TEXT);
}
