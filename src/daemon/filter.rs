//! Parser for the tag predicates emitted by the library browsers and search pane.
use crate::model::TrackInfo;
use anyhow::{Context, Result, bail, ensure};

/// How a tag is compared to the value.
#[derive(Debug, Clone)]
enum Op {
    Is,
    IsNot,
    Contains,
    StartsWith,
    Matches(CaseRegex),
    MatchesNot(CaseRegex),
}

/// A regular expression precompiled for both case-sensitive and case-insensitive matching.
#[derive(Debug, Clone)]
struct CaseRegex {
    sensitive: regex::Regex,
    insensitive: regex::Regex,
}
impl CaseRegex {
    fn new(text: &str) -> Result<Self> {
        let sensitive = regex::Regex::new(text)?;
        let insensitive = regex::RegexBuilder::new(text)
            .case_insensitive(true)
            .build()?;
        Ok(Self {
            sensitive,
            insensitive,
        })
    }
    fn get(&self, insensitive: bool) -> &regex::Regex {
        if insensitive {
            &self.insensitive
        } else {
            &self.sensitive
        }
    }
}
impl Op {
    fn new(name: &str, value: &str) -> Result<Self> {
        Ok(match name {
            "==" => Self::Is,
            "!=" => Self::IsNot,
            "contains" => Self::Contains,
            "starts_with" => Self::StartsWith,
            "=~" => Self::Matches(CaseRegex::new(value)?),
            "!~" => Self::MatchesNot(CaseRegex::new(value)?),
            _ => bail!("unsupported filter operation: {name}"),
        })
    }
}

#[derive(Debug, Clone)]
pub struct Predicate {
    pub tag: String,
    op: Op,
    pub value: String,
    /// Find `Björk` with `bjork`. Like in MPD, not for regular expressions and
    /// only in searches that ignore case.
    pub ignore_diacritics: bool,
}

impl Predicate {
    /// Whether the tag has to be exactly this value.
    pub fn is_exact(&self) -> bool {
        matches!(self.op, Op::Is)
    }
    pub fn is_negated(&self) -> bool {
        matches!(self.op, Op::IsNot | Op::MatchesNot(_))
    }
    fn folded(&self, value: &str) -> String {
        let value = value.to_lowercase();
        if self.ignore_diacritics && !value.is_ascii() {
            crate::text::without_accents(&value)
        } else {
            value
        }
    }
}

pub fn parse_pairs(args: &[String], search: bool) -> Result<Vec<Predicate>> {
    let (pairs, remainder) = args.as_chunks::<2>();
    ensure!(
        !pairs.is_empty() && remainder.is_empty(),
        "expected filter tag and value pairs"
    );
    let op = if search { Op::Contains } else { Op::Is };
    Ok(pairs
        .iter()
        .map(|[tag, value]| Predicate {
            tag: tag.to_ascii_lowercase(),
            op: op.clone(),
            value: value.clone(),
            ignore_diacritics: false,
        })
        .collect())
}

pub fn parse(input: &str) -> Result<Vec<Predicate>> {
    let mut c = input.chars().peekable();
    let mut result = Vec::new();
    let mut depth: usize = 0;
    let mut expect_and = false;
    let mut saw_open = false;
    loop {
        while let Some(&ch) = c.peek() {
            if ch.is_whitespace() {
                c.next();
            } else if ch == '(' {
                depth += 1;
                saw_open = true;
                c.next();
            } else if ch == ')' {
                ensure!(!saw_open, "empty '()' in filter");
                depth = depth.checked_sub(1).context("unmatched ')' in filter")?;
                c.next();
            } else {
                break;
            }
        }
        if c.peek().is_none() {
            ensure!(depth == 0, "unclosed '(' in filter");
            ensure!(result.is_empty() || expect_and, "trailing AND in filter");
            return Ok(result);
        }
        saw_open = false;
        let mut tag = String::new();
        while let Some(ch) = c.next_if(|c| c.is_alphanumeric() || matches!(c, '_' | '-')) {
            tag.push(ch);
        }
        ensure!(!tag.is_empty(), "invalid filter token");
        if tag == "AND" {
            ensure!(expect_and, "unexpected AND in filter");
            expect_and = false;
            continue;
        }
        ensure!(
            tag != "OR" && tag != "NOT",
            "rspc cannot search with OR or NOT"
        );
        ensure!(!expect_and, "expected AND between filter predicates");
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
        result.push(Predicate {
            tag: tag.to_lowercase(),
            op: Op::new(&op, &value)?,
            value,
            ignore_diacritics: false,
        });
        expect_and = true;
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
        "originaldate" => {
            let mut seen = false;
            for value in track.tag(tag) {
                seen = true;
                visit(value);
            }
            if !seen {
                visit(track.release_date.as_deref().unwrap_or_default());
            }
        }
        "date" => visit(track.release_date.as_deref().unwrap_or_default()),
        "disc" => visit_u32(track.disc_number, visit),
        "track" => visit_u32(track.track_number, visit),
        "any" => {
            visit(&track.name);
            visit(&track.album);
            visit(track.uri.as_deref().unwrap_or_default());
            if let Some(date) = &track.release_date {
                visit(date);
            }
            track.artists.iter().for_each(|value| visit(value));
            track.album_artists().iter().for_each(|value| visit(value));
            track.genres.iter().for_each(|value| visit(value));
            for (_, value) in &track.tags {
                visit(value);
            }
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
        let fold = insensitive && !matches!(p.op, Op::Matches(_) | Op::MatchesNot(_));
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
            found = match &p.op {
                Op::Is | Op::IsNot => candidate == value,
                Op::Contains => candidate.contains(value.as_ref()),
                Op::StartsWith => candidate.starts_with(value.as_ref()),
                Op::Matches(regex) | Op::MatchesNot(regex) => {
                    regex.get(insensitive).is_match(&candidate)
                }
            };
        });
        if found == matches!(p.op, Op::IsNot | Op::MatchesNot(_)) {
            return false;
        }
    }
    true
}
fn visit_u32(mut n: u32, mut visit: impl FnMut(&str)) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let text = std::str::from_utf8(&buf[i..]).expect("ASCII digits");
    visit(text);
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
        let mut track = crate::spotify::demo::tracks().remove(0);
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
        let track = crate::spotify::demo::tracks().remove(0);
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
