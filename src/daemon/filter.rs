//! Parser for the tag predicates emitted by the library browsers and search pane.
use crate::model::TrackInfo;
use anyhow::{Context, Result, ensure};
#[derive(Debug, Clone)]
pub struct Predicate {
    pub tag: String,
    pub op: String,
    pub value: String,
    regex: Option<(regex::Regex, regex::Regex)>,
    /// Find `Björk` with `bjork`. Like in MPD, not for regular expressions and
    /// only in searches that ignore case.
    pub ignore_diacritics: bool,
}

impl Predicate {
    fn folded(&self, value: &str) -> String {
        let value = value.to_lowercase();
        if !self.ignore_diacritics || value.is_ascii() {
            return value;
        }
        icu_normalizer::DecomposingNormalizer::new_nfd()
            .normalize(&value)
            .chars()
            .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
            .collect()
    }
}

pub fn parse_pairs(args: &[String], search: bool) -> Result<Vec<Predicate>> {
    let (pairs, remainder) = args.as_chunks::<2>();
    ensure!(
        !pairs.is_empty() && remainder.is_empty(),
        "expected filter tag and value pairs"
    );
    let op = if search { "contains" } else { "==" };
    Ok(pairs
        .iter()
        .map(|[tag, value]| Predicate {
            tag: tag.to_ascii_lowercase(),
            op: op.to_owned(),
            value: value.clone(),
            regex: None,
            ignore_diacritics: false,
        })
        .collect())
}

pub fn parse(input: &str) -> Result<Vec<Predicate>> {
    let mut c = input.chars().peekable();
    let mut result = Vec::new();
    loop {
        while c
            .next_if(|c| c.is_whitespace() || matches!(c, '(' | ')'))
            .is_some()
        {}
        if c.peek().is_none() {
            return Ok(result);
        }
        let mut tag = String::new();
        while let Some(ch) = c.next_if(|c| c.is_alphanumeric() || matches!(c, '_' | '-')) {
            tag.push(ch);
        }
        ensure!(!tag.is_empty(), "invalid filter token");
        if tag == "AND" {
            continue;
        }
        ensure!(
            tag != "OR" && tag != "NOT",
            "OR/NOT query groups are not supported by the Spotify adapter"
        );
        while c.next_if(|c| c.is_whitespace()).is_some() {}
        let mut op = String::new();
        while let Some(ch) = c.next_if(|c| !c.is_whitespace() && !matches!(c, '\'' | '"')) {
            op.push(ch);
        }
        while c.next_if(|c| c.is_whitespace()).is_some() {}
        let quote = c.next().context("missing filter value")?;
        ensure!(
            quote == '\'' || quote == '"',
            "filter values must be quoted"
        );
        let mut value = String::new();
        let mut closed = false;
        while let Some(ch) = c.next() {
            if ch == '\\' {
                value.push(c.next().context("truncated escape")?);
            } else if ch == quote {
                closed = true;
                break;
            } else {
                value.push(ch);
            }
        }
        ensure!(closed, "unterminated filter value");
        ensure!(
            ["==", "!=", "contains", "starts_with", "=~", "!~"].contains(&op.as_str()),
            "unsupported filter operation: {op}"
        );
        let regex = if op == "=~" || op == "!~" {
            Some((
                regex::Regex::new(&value)?,
                regex::RegexBuilder::new(&value)
                    .case_insensitive(true)
                    .build()?,
            ))
        } else {
            None
        };
        result.push(Predicate {
            tag: tag.to_lowercase(),
            op,
            value,
            regex,
            ignore_diacritics: false,
        });
    }
}
/// The tags that songs from Spotify can have.
pub const SPOTIFY_TAGS: [&str; 10] = [
    "artist",
    "albumartist",
    "album",
    "title",
    "file",
    "filename",
    "date",
    "originaldate",
    "track",
    "disc",
];

fn visit_values(track: &TrackInfo, tag: &str, mut visit: impl FnMut(&str)) {
    match tag {
        "artist" => track.artists.iter().for_each(|value| visit(value)),
        "albumartist" => track.album_artists().iter().for_each(|value| visit(value)),
        "album" => visit(&track.album),
        "genre" => track.genres.iter().for_each(|value| visit(value)),
        "title" => visit(&track.name),
        "file" | "filename" => visit(track.uri.as_deref().unwrap_or_default()),
        "originaldate" if track.tag(tag).next().is_some() => track.tag(tag).for_each(visit),
        "date" | "originaldate" => visit(track.release_date.as_deref().unwrap_or_default()),
        "disc" => visit(&track.disc_number.to_string()),
        "track" => visit(&track.track_number.to_string()),
        "any" => {
            visit(&track.name);
            visit(&track.album);
            visit(track.uri.as_deref().unwrap_or_default());
            track.artists.iter().for_each(|value| visit(value));
            track.genres.iter().for_each(|value| visit(value));
        }
        // Spotify songs have no other tags.
        _ => track.tag(tag).for_each(visit),
    }
}

pub fn values(track: &TrackInfo, tag: &str) -> Vec<String> {
    let mut values = Vec::new();
    visit_values(track, &tag.to_ascii_lowercase(), |value| {
        values.push(value.to_owned())
    });
    values
}

pub fn matches(track: &TrackInfo, filters: &[Predicate], insensitive: bool) -> bool {
    use std::borrow::Cow;
    for p in filters {
        let fold = insensitive && !matches!(p.op.as_str(), "=~" | "!~");
        let value = if fold {
            Cow::Owned(p.folded(&p.value))
        } else {
            Cow::Borrowed(p.value.as_str())
        };
        let mut found = false;
        visit_values(track, &p.tag, |candidate| {
            if found {
                return;
            }
            let candidate = if fold {
                Cow::Owned(p.folded(candidate))
            } else {
                Cow::Borrowed(candidate)
            };
            found = match p.op.as_str() {
                "==" | "!=" => candidate == value,
                "contains" => candidate.contains(value.as_ref()),
                "starts_with" => candidate.starts_with(value.as_ref()),
                "=~" | "!~" => {
                    let (sensitive, folded) = p.regex.as_ref().expect("parsed regex predicate");
                    let re = if insensitive { folded } else { sensitive };
                    re.is_match(&candidate)
                }
                _ => false,
            };
        });
        if found == matches!(p.op.as_str(), "!=" | "!~") {
            return false;
        }
    }
    true
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_real_rmpc_escaped_tag_filters() {
        let f = parse("((Artist == 'John\\'s Band') AND (Album contains '第一'))").unwrap();
        assert_eq!(f[0].value, "John's Band");
        assert_eq!(f[1].value, "第一");
        assert!(parse("(Title contains 'broken)").is_err());
        assert!(parse("(Genre == 'x') OR (Title == 'y')").is_err());
    }
    #[test]
    fn diacritics_are_ignored_when_asked_for() {
        let mut track = super::super::catalog::demo_tracks().remove(0);
        track.name = "Jóga".into();
        let found = |query: &str, ignore: bool, insensitive: bool| {
            let mut filters = parse(query).unwrap();
            filters[0].ignore_diacritics = ignore;
            matches(&track, &filters, insensitive)
        };
        for query in ["(Title contains 'joga')", "(Title == 'JOGÂ')"] {
            assert!(!found(query, false, true));
            assert!(found(query, true, true));
            assert!(!found(query, true, false));
        }
        assert!(found("(Title contains 'jóg')", true, true));
    }
    #[test]
    fn search_is_insensitive_and_multiple_filters_are_anded() {
        let track = super::super::catalog::demo_tracks().remove(0);
        assert!(matches(
            &track,
            &parse("(Title contains 'morning')").unwrap(),
            true
        ));
        assert!(!matches(
            &track,
            &parse("(Title contains 'MORNING')").unwrap(),
            false
        ));
        assert!(!matches(
            &track,
            &parse("(Title contains 'morning') AND (Album == 'wrong')").unwrap(),
            true
        ));
        assert!(matches(
            &track,
            &parse(r"(Title =~ '\\p{Lu}orning')").unwrap(),
            true
        ));
    }
}
