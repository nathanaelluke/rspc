use std::{io::BufRead, str::FromStr, time::Duration};

use anyhow::Result;
use serde::Serialize;

use super::{LrcOffset, parse_length};

/// Keep nested brackets in titles such as `[ti:Song [Remix]]`.
fn next_tag(line: &str) -> Option<(&str, &str)> {
    let body = line.strip_prefix('[')?;
    let mut depth = 0;
    for (pos, c) in body.char_indices() {
        match c {
            '[' => depth += 1,
            ']' if depth == 0 => return Some((&body[..pos], &body[pos + 1..])),
            ']' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Editors on Windows like to put a byte order mark before the first tag.
fn trim_line(line: &str) -> &str {
    line.trim_start_matches('\u{feff}').trim()
}

fn is_timestamp_tag(tag: &str) -> bool {
    tag.as_bytes().first().is_some_and(u8::is_ascii_digit) && tag.contains(':')
}

fn parse_timestamp(timestamp: &str, offset: Option<i64>) -> Option<Duration> {
    let (minutes, rest) = timestamp.split_once(':')?;
    let (seconds, fraction) = rest.split_once(['.', ':']).unwrap_or((rest, "0"));
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // LRC fractions have variable precision. Keep at most three digits.
    let fraction = &fraction[..fraction.len().min(3)];
    let scale = match fraction.len() {
        1 => 100,
        2 => 10,
        3 => 1,
        _ => return None,
    };
    let millis = minutes
        .parse::<u64>()
        .ok()?
        .checked_mul(60)?
        .checked_add(seconds.parse().ok()?)?
        .checked_mul(1000)?
        .checked_add(fraction.parse::<u64>().ok()? * scale)?;
    let offset = offset.unwrap_or_default();
    let adjusted = if offset >= 0 {
        millis.saturating_sub(offset.unsigned_abs())
    } else {
        millis.saturating_add(offset.unsigned_abs())
    };
    Some(Duration::from_millis(adjusted))
}

/// A single line of LRC lyrics with its timestamp.
#[derive(Debug, Eq, PartialEq)]
pub struct LrcLine {
    /// The timestamp when this line should be displayed
    time: Duration,
    /// The lyrics content for this line
    pub content: String,
}

impl LrcLine {
    pub fn time(&self, offset: LrcOffset) -> Duration {
        if offset.negative {
            self.time.saturating_add(offset.value)
        } else {
            self.time.saturating_sub(offset.value)
        }
    }
}

/// Parsed LRC file containing metadata and timed lyrics lines.
#[derive(Debug, Eq, PartialEq)]
pub struct Lrc {
    /// The timed lyrics lines, sorted by timestamp
    pub lines: Vec<LrcLine>,
    /// Song title (from [ti:] tag)
    pub title: Option<String>,
    /// Artist name (from [ar:] tag)
    pub artist: Option<String>,
    /// Album name (from [al:] tag)
    pub album: Option<String>,
    /// Author/lyricist name (from [au:] tag)
    pub author: Option<String>,
    /// Song length (from [length:] tag)
    pub length: Option<Duration>,
}

/// Return the header and the line index of the first timestamp.
fn parse_metadata_only(content: &str) -> (LrcMetadata, usize) {
    let mut metadata = LrcMetadata::default();
    let start = content
        .lines()
        .take_while(|line| metadata.read_header_line(line))
        .count();
    (metadata, start)
}

/// Metadata extracted from LRC file header tags.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct LrcMetadata {
    /// Song title (from [ti:] tag)
    pub title: Option<String>,
    /// Artist name (from [ar:] tag)
    pub artist: Option<String>,
    /// Album name (from [al:] tag)
    pub album: Option<String>,
    /// Author/lyricist name (from [au:] tag)
    pub author: Option<String>,
    /// Song length (from [length:] tag)
    pub length: Option<Duration>,
    /// Timing offset in milliseconds (from [offset:] tag)
    pub offset: Option<i64>,
}

impl LrcMetadata {
    /// Returns false at the first timed line.
    fn read_header_line(&mut self, line: &str) -> bool {
        let mut remaining = trim_line(line);
        while let Some((tag, rest)) = next_tag(remaining) {
            if is_timestamp_tag(tag) {
                return false;
            }
            remaining = rest;
            let Some((key, value)) = tag.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "ti" => self.title = Some(value.to_owned()),
                "ar" => self.artist = Some(value.to_owned()),
                "al" => self.album = Some(value.to_owned()),
                "au" => self.author = Some(value.to_owned()),
                "length" => {
                    if let Ok(length) = parse_length(value) {
                        self.length = Some(length);
                    }
                }
                "offset" => {
                    if let Ok(offset) = value.parse() {
                        self.offset = Some(offset);
                    }
                }
                _ => {}
            }
        }
        true
    }

    pub(super) fn read(mut read: impl BufRead) -> Result<Self> {
        let mut metadata = Self::default();
        let mut line = String::new();
        while read.read_line(&mut line)? != 0 && metadata.read_header_line(&line) {
            line.clear();
        }
        Ok(metadata)
    }
}

impl FromStr for Lrc {
    type Err = anyhow::Error;

    /// Parse a complete LRC file from string content.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (metadata, lyrics_start_line) = parse_metadata_only(s);
        let offset = metadata.offset;

        let mut result = Self {
            lines: Vec::new(),
            title: metadata.title,
            artist: metadata.artist,
            album: metadata.album,
            author: metadata.author,
            length: metadata.length,
        };

        let mut timestamps = Vec::new();
        for line in s.lines().skip(lyrics_start_line) {
            let mut remaining = trim_line(line);
            while let Some((tag, rest)) = next_tag(remaining) {
                // A label such as [Intro] after the timestamps belongs to the text.
                if !is_timestamp_tag(tag) {
                    break;
                }
                if let Some(time) = parse_timestamp(tag, offset) {
                    timestamps.push(time);
                }
                remaining = rest;
            }
            result
                .lines
                .extend(timestamps.drain(..).map(|time| LrcLine {
                    time,
                    content: remaining.trim().to_owned(),
                }));
        }
        result.lines.sort_by_key(|line| line.time);
        Ok(result)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use super::parse_metadata_only;
    use crate::shared::lrc::{Lrc, lyrics::LrcLine};

    #[test]
    fn handles_invalid_and_out_of_order_timestamps() {
        let lrc: Lrc = "[length:18446744073709551615:0]\n[00:00.11é]bad\n[18446744073709551615:00.0]bad\n[00:02.0][00:05.0]again\n[00:03.0]middle".parse().unwrap();
        assert_eq!(lrc.length, None);
        assert_eq!(
            lrc.lines
                .iter()
                .map(|l| l.time.as_secs())
                .collect::<Vec<_>>(),
            [2, 3, 5]
        );
        let offset = super::LrcOffset::from_millis(i64::MIN);
        assert_eq!(
            lrc.lines[0].time(offset),
            Duration::from_millis(i64::MIN.unsigned_abs() + 2000)
        );
    }

    #[test]
    fn byte_order_mark_does_not_hide_the_first_tag() {
        let lrc: Lrc = "\u{feff}[ti:song]\n[00:01.00]line".parse().unwrap();
        assert_eq!(lrc.title.as_deref(), Some("song"));

        let lrc: Lrc = "\u{feff}[00:01.00]line".parse().unwrap();
        assert_eq!(lrc.lines.len(), 1);
    }

    #[test]
    fn times_can_have_a_fraction_or_not() {
        let lrc: Lrc = "[length: 3:45.12]\n[00:07]whole\n[00:08.5]tenths"
            .parse()
            .unwrap();
        assert_eq!(lrc.length, Some(Duration::from_secs(225)));
        assert_eq!(
            lrc.lines
                .iter()
                .map(|l| l.time.as_millis())
                .collect::<Vec<_>>(),
            [7000, 8500]
        );
    }

    #[test]
    fn lrc() {
        let input = r"[ti: asdf ]
[ar:123]
[al:333]
[au:444]
[length: 2:23]
[offset: +0]

[00:01.86]line with dot before hundredths
[00:04:73]line with colon before hundredths
[00:11.24]
[11:16.91]line with long time";

        let result: Lrc = input.parse().unwrap();

        assert_eq!(
            result,
            Lrc {
                title: Some("asdf".to_string()),
                artist: Some("123".to_string()),
                album: Some("333".to_string()),
                author: Some("444".to_string()),
                length: Some(Duration::from_secs(143)),
                lines: vec![
                    LrcLine {
                        time: Duration::from_millis(1860),
                        content: "line with dot before hundredths".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(4730),
                        content: "line with colon before hundredths".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(11240),
                        content: String::new()
                    },
                    LrcLine {
                        time: Duration::from_millis(676_910),
                        content: "line with long time".to_string()
                    },
                ],
            }
        );
    }

    #[test]
    fn lrc_offset_earlier() {
        let input = r"
[offset: +1000]

[00:01.86]line1
[00:04.73]line2
";

        let result: Lrc = input.parse().unwrap();

        assert_eq!(
            result,
            Lrc {
                title: None,
                artist: None,
                album: None,
                author: None,
                length: None,
                lines: vec![
                    LrcLine {
                        time: Duration::from_millis(860),
                        content: "line1".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(3730),
                        content: "line2".to_string()
                    },
                ],
            }
        );
    }

    #[test]
    fn lrc_offset_later() {
        let input = r"
[offset: -1000]

[00:01.86]line1
[00:04.73]line2
";

        let result: Lrc = input.parse().unwrap();

        assert_eq!(
            result,
            Lrc {
                title: None,
                artist: None,
                album: None,
                author: None,
                length: None,
                lines: vec![
                    LrcLine {
                        time: Duration::from_millis(2860),
                        content: "line1".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(5730),
                        content: "line2".to_string()
                    },
                ],
            }
        );
    }

    #[test]
    fn repeating_lyrics() {
        let input = r"
[00:01.86]line1
[00:04.73][00:05.73][00:06.73]line2
[00:07.86]line3
";

        let result: Lrc = input.parse().unwrap();

        assert_eq!(
            result,
            Lrc {
                title: None,
                artist: None,
                album: None,
                author: None,
                length: None,
                lines: vec![
                    LrcLine {
                        time: Duration::from_millis(1860),
                        content: "line1".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(4730),
                        content: "line2".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(5730),
                        content: "line2".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(6730),
                        content: "line2".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(7860),
                        content: "line3".to_string()
                    },
                ],
            }
        );
    }

    #[test]
    fn lyrics_different_fractions_of_second() {
        let input = r"
[00:00.8]line1
[00:10.73]line2
[00:20.563]line3
[00:30.2853]line4
";

        let result: Lrc = input.parse().unwrap();

        assert_eq!(
            result,
            Lrc {
                title: None,
                artist: None,
                album: None,
                author: None,
                length: None,
                lines: vec![
                    LrcLine {
                        time: Duration::from_millis(800),
                        content: "line1".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(10730),
                        content: "line2".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(20563),
                        content: "line3".to_string()
                    },
                    LrcLine {
                        time: Duration::from_millis(30285),
                        content: "line4".to_string()
                    },
                ]
            }
        );
    }

    #[test]
    fn brackets_in_lyrics_text() {
        let input = r"
[ti: Song Name [Explicit]]
[00:09.00]
[00:10.00] [Drum Solo]
[00:11.00]Some text [with brackets] in lyrics
";

        let result: Lrc = input.parse().unwrap();

        assert_eq!(
            result,
            Lrc {
                title: Some("Song Name [Explicit]".to_string()),
                artist: None,
                album: None,
                author: None,
                length: None,
                lines: vec![
                    LrcLine {
                        time: Duration::from_millis(9000),
                        content: String::new()
                    },
                    LrcLine {
                        time: Duration::from_millis(10000),
                        content: "[Drum Solo]".to_string()
                    },
                    LrcLine {
                        time: Duration::from_secs(11),
                        content: "Some text [with brackets] in lyrics".to_string()
                    },
                ]
            }
        );
    }

    #[test]
    fn edge_case_empty_tags() {
        let input = r"
[ti:]
[ar:]
[al:]
[00:10.00]lyrics after empty tags
";

        let result: Lrc = input.parse().unwrap();
        assert_eq!(result.title, Some(String::new()));
        assert_eq!(result.artist, Some(String::new()));
        assert_eq!(result.album, Some(String::new()));
        assert_eq!(result.lines.len(), 1);
    }

    #[test]
    fn edge_case_whitespace_handling() {
        let input = r"
[ti:  Title with spaces  ]
[ar:	Artist with tabs	]
[00:10.00]   lyrics with leading/trailing spaces   
";

        let result: Lrc = input.parse().unwrap();
        assert_eq!(result.title, Some("Title with spaces".to_string()));
        assert_eq!(result.artist, Some("Artist with tabs".to_string()));
        assert_eq!(
            result.lines[0].content,
            "lyrics with leading/trailing spaces"
        );
    }

    #[test]
    fn edge_case_complex_brackets_in_lyrics() {
        let input = r"
[ti:Song [Feat. Artist] (Remix)]
[00:10.00][Intro] Welcome to the [Show]
[00:20.00]Lyrics with [multiple] [brackets] here
[00:30.00]Even [nested [brackets] work] fine
[00:40.00]And [some] text [with] [many] [brackets]
";

        let result: Lrc = input.parse().unwrap();
        assert_eq!(
            result.title,
            Some("Song [Feat. Artist] (Remix)".to_string())
        );
        assert_eq!(result.lines[0].content, "[Intro] Welcome to the [Show]");
        assert_eq!(
            result.lines[1].content,
            "Lyrics with [multiple] [brackets] here"
        );
        assert_eq!(
            result.lines[2].content,
            "Even [nested [brackets] work] fine"
        );
        assert_eq!(
            result.lines[3].content,
            "And [some] text [with] [many] [brackets]"
        );
    }

    #[test]
    fn edge_case_unknown_metadata_tags() {
        let input = r"
[ti:Title]
[ar:Artist] 
[custom:unknown tag]
[version:1.0]
[tool:rmpc]
[00:10.00]lyrics
";

        let result: Lrc = input.parse().unwrap();
        assert_eq!(result.title, Some("Title".to_string()));
        assert_eq!(result.artist, Some("Artist".to_string()));
        assert_eq!(result.lines.len(), 1);
        // Unknown tags should be ignored
    }

    #[test]
    fn edge_case_comments_and_invalid_lines() {
        let input = r"
# This is a comment
[ti:Title]
# Another comment
[ar:Artist]
invalid line without brackets
[00:10.00]valid lyrics
# End comment
";

        let result: Lrc = input.parse().unwrap();
        assert_eq!(result.title, Some("Title".to_string()));
        assert_eq!(result.artist, Some("Artist".to_string()));
        assert_eq!(result.lines.len(), 1);
        assert_eq!(result.lines[0].content, "valid lyrics");
    }

    #[test]
    fn edge_case_length_parsing_variations() {
        let input = r"
[length:3:45]
[00:10.00]lyrics
";

        let result: Lrc = input.parse().unwrap();
        assert_eq!(result.length, Some(Duration::from_secs(225)));

        let input2 = r"
[length: 2:30 ]
[00:10.00]lyrics
";

        let result2: Lrc = input2.parse().unwrap();
        assert_eq!(result2.length, Some(Duration::from_secs(150)));
    }

    #[test]
    fn edge_case_malformed_brackets() {
        let input = r"
[ti:Title]
[unclosed bracket
[00:10.00]valid line
]orphaned closing bracket
[00:20.00]another valid line
";

        let result: Lrc = input.parse().unwrap();
        assert_eq!(result.title, Some("Title".to_string()));
        assert_eq!(result.lines.len(), 2);
        // Malformed lines should be ignored
    }

    #[test]
    fn error_handling_invalid_seconds() {
        let input = r"
[ti:Title]
[00:abc.00]invalid seconds
[00:10.00]valid line
";
        let result: Lrc = input.parse().unwrap();
        assert_eq!(result.lines.len(), 1); // Only valid line should be parsed
    }

    #[test]
    fn error_handling_invalid_offset() {
        let input = r"
[offset:invalid]
[00:10.00]should work with invalid offset ignored
";
        let result: Lrc = input.parse().unwrap();
        assert_eq!(result.lines.len(), 1);
        assert_eq!(result.lines[0].time, Duration::from_millis(10000)); // No offset applied
    }

    #[test]
    fn robustness_test_comments_only() {
        let input = r"
# Comment 1
# Comment 2
# Comment 3
";
        let result: Lrc = input.parse().unwrap();
        assert_eq!(result.lines.len(), 0);
    }

    #[test]
    fn parse_metadata_only_basic() {
        let input = r"
[ti:Test Title]
[ar:Test Artist]
[al:Test Album]
[au:Test Author]
[length:3:45]
[offset:+1000]
[00:10.00]This is a lyrics line
[00:20.00]This is another lyrics line
";

        let (metadata, _) = parse_metadata_only(input);

        assert_eq!(metadata.title, Some("Test Title".to_string()));
        assert_eq!(metadata.artist, Some("Test Artist".to_string()));
        assert_eq!(metadata.album, Some("Test Album".to_string()));
        assert_eq!(metadata.author, Some("Test Author".to_string()));
        assert_eq!(metadata.length, Some(Duration::from_secs(225)));
    }

    #[test]
    fn parse_metadata_only_stops_at_timestamp() {
        let input = r"
[ti:Test Title]
[ar:Test Artist]
[00:10.00]This is a lyrics line
[al:Test Album]
[au:Test Author]
[length:3:45]
";

        let (metadata, start_line) = parse_metadata_only(input);

        assert_eq!(metadata.title, Some("Test Title".to_string()));
        assert_eq!(metadata.artist, Some("Test Artist".to_string()));
        assert_eq!(metadata.album, None);
        assert_eq!(metadata.author, None);
        assert_eq!(metadata.length, None);
        assert_eq!(start_line, 3); // Should stop at line with timestamp
    }

    #[test]
    fn parse_metadata_only_with_brackets_in_metadata() {
        let input = r"
[ti:Song [Explicit] (Remix)]
[ar:Artist [Feat. Someone]]
[al:Album [Deluxe Edition]]
[00:10.00]lyrics
";

        let (metadata, _) = parse_metadata_only(input);

        assert_eq!(metadata.title, Some("Song [Explicit] (Remix)".to_string()));
        assert_eq!(metadata.artist, Some("Artist [Feat. Someone]".to_string()));
        assert_eq!(metadata.album, Some("Album [Deluxe Edition]".to_string()));
    }

    #[test]
    fn parse_metadata_only_graceful_error_handling() {
        let input = r"
[ti:Valid Title]
[ar:Valid Artist]
[invalid_tag_without_colon]
[invalid:length:value]
[length:invalid_format]
[00:10.00]lyrics
";

        let (metadata, _) = parse_metadata_only(input);

        assert_eq!(metadata.title, Some("Valid Title".to_string()));
        assert_eq!(metadata.artist, Some("Valid Artist".to_string()));
        assert_eq!(metadata.length, None); // invalid length should be ignored
    }

    #[test]
    fn parse_metadata_only_empty_and_whitespace() {
        let input = r"
[ti:  Title with spaces  ]
[ar:	Artist with tabs	]
[al:]
[au:   ]
[00:10.00]lyrics
";

        let (metadata, _) = parse_metadata_only(input);

        assert_eq!(metadata.title, Some("Title with spaces".to_string()));
        assert_eq!(metadata.artist, Some("Artist with tabs".to_string()));
        assert_eq!(metadata.album, Some(String::new()));
        assert_eq!(metadata.author, Some(String::new()));
    }

    #[test]
    fn edge_case_malformed_tags_between_timestamps() {
        let input1 = r"
[00:10.00][str:rst][00:12.00]repeated with mangled tag in the middle
";
        let result1: Lrc = input1.parse().unwrap();
        assert_eq!(result1.lines.len(), 1);
        assert_eq!(result1.lines[0].time, Duration::from_millis(10000));
        assert_eq!(
            result1.lines[0].content,
            "[str:rst][00:12.00]repeated with mangled tag in the middle"
        );

        let input2 = r"
[00:10.00][str][00:12.00]repeated with mangled tag in the middle
";
        let result2: Lrc = input2.parse().unwrap();
        assert_eq!(result2.lines.len(), 1);
        assert_eq!(result2.lines[0].time, Duration::from_millis(10000));
        assert_eq!(
            result2.lines[0].content,
            "[str][00:12.00]repeated with mangled tag in the middle"
        );

        let input3 = r"
[00:10.00][00:12.00][00:14.00]properly repeated line
";
        let result3: Lrc = input3.parse().unwrap();
        assert_eq!(result3.lines.len(), 3);
        assert_eq!(result3.lines[0].time, Duration::from_millis(10000));
        assert_eq!(result3.lines[0].content, "properly repeated line");
        assert_eq!(result3.lines[1].time, Duration::from_secs(12));
        assert_eq!(result3.lines[1].content, "properly repeated line");
        assert_eq!(result3.lines[2].time, Duration::from_secs(14));
        assert_eq!(result3.lines[2].content, "properly repeated line");
    }
}
