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
    assert_eq!(songs(" 500 "), (500, None));
    for text in ["0", "501", "-1", "many"] {
        let (count, problem) = songs(text);
        assert!(count == 8 && problem.unwrap().contains(text));
    }
}

#[test]
fn release_years_are_read() {
    for (text, expected) in [
        ("1994", (1994, 1994)),
        ("88", (1988, 1988)),
        ("05", (2005, 2005)),
        ("90s", (1990, 1999)),
        ("1990s", (1990, 1999)),
        ("00s", (2000, 2009)),
        ("Early 90s", (1990, 1993)),
        ("late 80s to early 90s", (1986, 1993)),
        ("80s-90s", (1980, 1999)),
        ("2015-2020", (2015, 2020)),
        ("2015 – 2020", (2015, 2020)),
        ("2015 to 2020", (2015, 2020)),
        ("2020-2015", (2015, 2020)),
        ("98-02", (1998, 2002)),
        ("1990-", (1990, i32::MAX)),
        ("2010+", (2010, i32::MAX)),
        ("since 2010", (2010, i32::MAX)),
        ("after 2010", (2011, i32::MAX)),
        ("-2005", (i32::MIN, 2005)),
        ("-90s", (i32::MIN, 1999)),
        ("until 2000", (i32::MIN, 2000)),
        ("before 2000", (i32::MIN, 1999)),
        ("before 90s", (i32::MIN, 1989)),
        ("last 5 years", (2022, i32::MAX)),
        ("recent", (2025, i32::MAX)),
    ] {
        assert_eq!(years(&normalized(text), 2026), Some(expected), "{text}");
    }
    for text in [
        "",
        "-",
        "soon",
        "95s",
        "20155",
        "8",
        "early",
        "early 1994",
        "last 0 years",
    ] {
        assert_eq!(years(&normalized(text), 2026), None, "{text}");
    }
}

#[test]
fn shares_and_counts_are_read() {
    for (text, expected) in [
        ("70", 0.7),
        ("70 %", 0.7),
        ("none", 0.0),
        ("half", 0.5),
        ("all", 1.0),
    ] {
        assert_eq!(share(text), Some(expected), "{text}");
    }
    for text in ["", "-5", "101", "nan", "plenty"] {
        assert_eq!(share(text), None, "{text}");
    }
    for (text, expected) in [
        ("niche", (0, 1_000_000)),
        ("hits", (100_000_000, u64::MAX)),
        ("50k", (0, 50_000)),
        ("5 M", (0, 5_000_000)),
        ("200,000", (0, 200_000)),
        ("under 1.5m", (0, 1_500_000)),
        ("-200k", (0, 200_000)),
        ("over 200,000", (200_000, u64::MAX)),
        ("10k+", (10_000, u64::MAX)),
        ("10k –", (10_000, u64::MAX)),
        ("10k-200k", (10_000, 200_000)),
        ("500K to 1B", (500_000, 1_000_000_000)),
        ("5m-1m", (1_000_000, 5_000_000)),
        ("10-200k", (10_000, 200_000)),
        ("500-1k", (500, 1000)),
    ] {
        assert_eq!(
            counts(&normalized(text), SONG_SIZES),
            Some(expected),
            "{text}"
        );
    }
    assert_eq!(counts("niche", ARTIST_SIZES), Some((0, 100_000)));
    for text in ["", "plenty", "under", "-", "1e99", "k", "5x", "1,5m"] {
        assert_eq!(counts(&normalized(text), SONG_SIZES), None, "{text}");
    }
}

#[test]
fn vibe_terms_and_other_boxes_compose() {
    let mut inputs = Inputs::default();
    assert!(inputs.set("sound", "jazz, chill, -rap"));
    for (name, text) in [("released", "90s"), ("plays", "hits"), ("heard", "half")] {
        assert!(inputs.set(name, text));
    }
    let (criteria, problems) = read(&inputs, now());
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(
        (criteria.vibes, criteria.without),
        (vec!["jazz".into(), "chill".into()], vec!["rap".into()])
    );
    assert_eq!(criteria.released, Some((1990, 1999)));
    assert_eq!(criteria.plays, Some((100_000_000, u64::MAX)));
    assert_eq!(criteria.heard, Some(0.5));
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
