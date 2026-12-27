use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq)]
pub struct DurationFormat {
    parts: Vec<FormatPart>,
}

#[derive(Debug, Clone, PartialEq)]
enum FormatPart {
    Literal(String),
    Days,
    DaysPadded,
    Hours,
    HoursPadded,
    Minutes,
    MinutesPadded,
    Seconds,
    SecondsPadded,
    TotalSeconds,
}

impl DurationFormat {
    pub fn parse(template: &str) -> Result<Self> {
        let mut parts = Vec::new();
        let mut literal = String::new();
        let mut chars = template.chars();

        while let Some(c) = chars.next() {
            if c != '%' {
                literal.push(c);
                continue;
            }
            let part = match chars.next() {
                Some('%') => {
                    literal.push('%');
                    continue;
                }
                Some('d') => FormatPart::Days,
                Some('D') => FormatPart::DaysPadded,
                Some('h') => FormatPart::Hours,
                Some('H') => FormatPart::HoursPadded,
                Some('m') => FormatPart::Minutes,
                Some('M') => FormatPart::MinutesPadded,
                Some('s') => FormatPart::Seconds,
                Some('S') => FormatPart::SecondsPadded,
                Some('t') => FormatPart::TotalSeconds,
                Some(ch) => bail!(
                    "Invalid format token '%{ch}' in duration_format template. Valid tokens are: %d, %D, %h, %H, %m, %M, %s, %S, %t, %%"
                ),
                None => bail!("Trailing '%' at end of duration_format template"),
            };
            if !literal.is_empty() {
                parts.push(FormatPart::Literal(std::mem::take(&mut literal)));
            }
            parts.push(part);
        }

        if !literal.is_empty() {
            parts.push(FormatPart::Literal(literal));
        }

        Ok(Self { parts })
    }

    pub fn format(&self, total_seconds: u64) -> String {
        use std::fmt::Write;

        let mut result = String::with_capacity(16);
        let days = total_seconds / 86400;
        // The biggest unit in the template also counts what is above it, so an
        // hour is 60:00 and not 00:00 without a place for hours.
        let has = |units: &[FormatPart]| self.parts.iter().any(|part| units.contains(part));
        let with_days = has(&[FormatPart::Days, FormatPart::DaysPadded]);
        let with_hours = has(&[FormatPart::Hours, FormatPart::HoursPadded]);
        let with_minutes = has(&[FormatPart::Minutes, FormatPart::MinutesPadded]);
        let below_days = if with_days {
            total_seconds % 86400
        } else {
            total_seconds
        };
        let below_hours = if with_hours {
            total_seconds % 3600
        } else {
            below_days
        };
        let hours = below_days / 3600;
        let minutes = below_hours / 60;
        let seconds = if with_minutes {
            total_seconds % 60
        } else {
            below_hours
        };

        for part in &self.parts {
            // Writing to a string cannot fail
            let _ = match part {
                FormatPart::Literal(s) => result.write_str(s),
                FormatPart::Days => write!(result, "{days}"),
                FormatPart::DaysPadded => write!(result, "{days:02}"),
                FormatPart::Hours => write!(result, "{hours}"),
                FormatPart::HoursPadded => write!(result, "{hours:02}"),
                FormatPart::Minutes => write!(result, "{minutes}"),
                FormatPart::MinutesPadded => write!(result, "{minutes:02}"),
                FormatPart::Seconds => write!(result, "{seconds}"),
                FormatPart::SecondsPadded => write!(result, "{seconds:02}"),
                FormatPart::TotalSeconds => write!(result, "{total_seconds}"),
            };
        }

        result
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_custom_format_tokens() {
        let classic = DurationFormat::parse("%M:%S").unwrap();
        assert_eq!(classic.format(45), "00:45");
        assert_eq!(classic.format(85), "01:25");

        let mixed = DurationFormat::parse("%h hours, %M mins").unwrap();
        assert_eq!(mixed.format(3665), "1 hours, 01 mins");

        let unpadded = DurationFormat::parse("%m:%s").unwrap();
        assert_eq!(unpadded.format(85), "1:25");
    }

    #[test]
    fn the_biggest_unit_counts_everything_above_it() {
        let format = |template| DurationFormat::parse(template).unwrap().format(93_784);
        assert_eq!(format("%m:%S"), "1563:04");
        assert_eq!(format("%h:%M:%S"), "26:03:04");
        assert_eq!(format("%d %H:%M:%S"), "1 02:03:04");
        assert_eq!(format("%s"), "93784");
    }

    #[test]
    fn test_total_seconds_token() {
        let total = DurationFormat::parse("%t seconds").unwrap();
        assert_eq!(total.format(90), "90 seconds");
        assert_eq!(total.format(3600), "3600 seconds");
    }

    #[test]
    fn test_literal_percent() {
        let fmt = DurationFormat::parse("Usage: 100%%").unwrap();
        assert_eq!(fmt.format(60), "Usage: 100%");

        let fmt2 = DurationFormat::parse("%M%%").unwrap();
        assert_eq!(fmt2.format(60), "01%");
    }

    #[test]
    fn test_zero_duration() {
        let fmt2 = DurationFormat::parse("%M:%S").unwrap();
        assert_eq!(fmt2.format(0), "00:00");
    }

    #[test]
    fn test_invalid_format_token() {
        assert!(DurationFormat::parse("%z").is_err());
        assert!(DurationFormat::parse("%M:%S%").is_err());
        assert!(DurationFormat::parse("test %x test").is_err());
    }
}
