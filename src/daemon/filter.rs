//! What the search and the library ask for, such as
//! `((Artist == 'Björk') AND (Title contains 'jóga'))`.
use crate::model::TrackInfo;
use anyhow::{Context, Result, bail};
use regex::{Regex, RegexBuilder};
use std::sync::LazyLock;

#[derive(Debug, Clone)]
pub struct Predicate {
    pub tag: String,
    pub value: String,
    pub is_exact: bool,
    pub is_negated: bool,
    pattern: Regex,
}

impl Predicate {
    fn new(tag: &str, operation: &str, value: String, ignore_case: bool) -> Result<Self> {
        let text = regex::escape(&value);
        let pattern = match operation {
            "==" | "!=" => format!(r"\A{text}\z"),
            "contains" => text,
            "starts_with" => format!(r"\A{text}"),
            "=~" | "!~" => value.clone(),
            _ => bail!("rspc cannot search with {operation}"),
        };
        let pattern = RegexBuilder::new(&pattern)
            .case_insensitive(ignore_case)
            .build()?;
        Ok(Self {
            tag: tag.to_lowercase(),
            value,
            is_exact: operation == "==",
            is_negated: operation.starts_with('!'),
            pattern,
        })
    }
    pub fn exact(tag: &str, value: &str) -> Self {
        Self::new(tag, "==", value.to_owned(), false).expect("the value is escaped")
    }
    fn matches(&self, song: &TrackInfo) -> bool {
        let title = std::slice::from_ref(&song.name);
        let album = std::slice::from_ref(&song.album);
        let file = song.uri.as_slice();
        let (artists, album_artists) = (&*song.artists, song.album_artists());
        let values: &[&[String]] = match self.tag.as_str() {
            "any" => &[title, album, file, artists, album_artists, &song.genres],
            "title" => &[title],
            "album" => &[album],
            "file" => &[file],
            "artist" => &[artists],
            "albumartist" => &[album_artists],
            "genre" => &[&song.genres],
            _ => &[],
        };
        values
            .iter()
            .copied()
            .flatten()
            .any(|value| self.pattern.is_match(value))
            != self.is_negated
    }
}

pub fn parse(query: &str, ignore_case: bool) -> Result<Vec<Predicate>> {
    static PART: LazyLock<Regex> = LazyLock::new(|| {
        let quoted = r#"(?:'((?:\\.|[^'\\])*)'|"((?:\\.|[^"\\])*)")"#;
        Regex::new(&format!(
            r"\A[\s(]*(\w+)\s+(\S+)\s+{quoted}[\s)]*(AND\b|\z)"
        ))
        .unwrap()
    });
    static ESCAPED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\(.)").unwrap());
    let mut filters = Vec::new();
    let mut rest = query;
    loop {
        let part = PART
            .captures(rest)
            .context("rspc cannot read this filter")?;
        let value = part
            .get(3)
            .or(part.get(4))
            .map_or("", |value| value.as_str());
        let value = ESCAPED.replace_all(value, "$1").into_owned();
        filters.push(Predicate::new(&part[1], &part[2], value, ignore_case)?);
        if part[5].is_empty() {
            return Ok(filters);
        }
        rest = &rest[part[0].len()..];
    }
}

pub fn matches(song: &TrackInfo, filters: &[Predicate]) -> bool {
    filters.iter().all(|filter| filter.matches(song))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_are_read_with_their_escapes() {
        let filters = parse(
            r"((Artist == 'John\'s Band') AND (Album contains '第一'))",
            false,
        );
        let filters = filters.unwrap();
        assert_eq!(
            (&*filters[0].tag, &*filters[0].value),
            ("artist", "John's Band")
        );
        assert_eq!(filters[1].value, "第一");
        for broken in [
            "",
            "()",
            "(Title contains 'broken)",
            "(Title contains 'x') AND ",
            "(Genre == 'x') OR (Title == 'y')",
            "(Title like 'x')",
            "(Title =~ '(')",
        ] {
            assert!(parse(broken, false).is_err(), "{broken}");
        }
    }
    #[test]
    fn songs_have_to_match_every_filter() {
        let song = crate::spotify::demo::tracks().remove(0);
        let found = |query, ignore_case| matches(&song, &parse(query, ignore_case).unwrap());
        assert!(found("(Title contains 'morning')", true));
        assert!(!found("(Title contains 'MORNING')", false));
        assert!(!found(
            "(Title contains 'morning') AND (Album == 'wrong')",
            true
        ));
        assert!(found(r"(Title =~ '^\\p{Lu}orning')", true));
        assert!(found("(any starts_with 'example')", true));
        assert!(!found("(any == 'example')", true));
        assert!(found("(Genre != 'jazz') AND (Title !~ '^x')", true));
    }
}
