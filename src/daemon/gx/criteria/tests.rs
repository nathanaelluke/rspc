use super::*;

#[test]
fn empty_boxes_set_no_criteria() {
    let (criteria, problems) = read(&Inputs::default());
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
fn ranges_and_shares_are_read() {
    for (text, expected) in [
        ("1994", Some((1994, 1994))),
        ("2015 - 2020", Some((2015, 2020))),
        ("2020-2015", Some((2015, 2020))),
        ("1990-", Some((1990, i32::MAX))),
        ("-2005", Some((i32::MIN, 2005))),
        ("", None),
        ("-", None),
        ("90s", None),
        ("20155", None),
        ("1990-soon", None),
    ] {
        assert_eq!(years(text), expected, "{text}");
    }
    for (text, expected) in [
        ("50k", Some((0, 50_000))),
        ("5 m", Some((0, 5_000_000))),
        ("-1.5m", Some((0, 1_500_000))),
        ("10k-", Some((10_000, u64::MAX))),
        ("500k-1b", Some((500_000, 1_000_000_000))),
        ("5m-1m", Some((1_000_000, 5_000_000))),
        ("", None),
        ("-", None),
        ("niche", None),
        ("1e99", None),
        ("k", None),
        ("5x", None),
    ] {
        assert_eq!(counts(text), expected, "{text}");
    }
    for (text, expected) in [
        ("none", Some(0.0)),
        ("all", Some(1.0)),
        ("70", Some(0.7)),
        ("70 %", Some(0.7)),
        ("0", Some(0.0)),
        ("", None),
        ("-5", None),
        ("101", None),
        ("nan", None),
        ("half", None),
    ] {
        assert_eq!(share(text), expected, "{text}");
    }
}

#[test]
fn vibe_terms_and_other_boxes_compose() {
    let mut inputs = Inputs::default();
    assert!(inputs.set("sound", "jazz, chill, -rap"));
    for (name, text) in [
        ("released", "1990-1999"),
        ("plays", "10K-1M"),
        ("heard", "50%"),
    ] {
        assert!(inputs.set(name, text));
    }
    let (criteria, problems) = read(&inputs);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(
        (criteria.vibes, criteria.without),
        (vec!["jazz".into(), "chill".into()], vec!["rap".into()])
    );
    assert_eq!(criteria.released, Some((1990, 1999)));
    assert_eq!(criteria.plays, Some((10_000, 1_000_000)));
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
    let (criteria, problems) = read(&inputs);
    assert_eq!(criteria.released, None);
    assert_eq!(criteria.plays, None);
    assert_eq!(criteria.vibes, ["indie folk", "chill", "r&b"]);
    assert_eq!(problems.keys().collect::<Vec<_>>(), ["plays", "released"]);
    assert!(problems["released"].contains("someday"));
    assert!(inputs.set("sound", &"é".repeat(5000)));
    assert_eq!(inputs.get("sound").chars().count(), 200);
}
