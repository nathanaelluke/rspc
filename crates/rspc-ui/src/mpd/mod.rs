use self::errors::MpdError;

pub mod client;
pub mod commands;
pub mod errors;
pub mod mpd_client;
pub mod proto_client;
mod queue_position;
pub(crate) mod rspc;
pub mod version;
pub use queue_position::QueuePosition;

pub(crate) trait FromMpd
where
    Self: std::marker::Sized,
{
    fn next_internal(&mut self, key: &str, value: String) -> Result<LineHandled, MpdError>;

    fn next(&mut self, line: String) -> Result<(), MpdError> {
        let (key, value) = split_line(line)?;
        match self.next_internal(key.to_lowercase().as_str(), value)? {
            LineHandled::Yes => {}
            LineHandled::No { value } => {
                log::warn!(key = key.as_str(), value = value.as_str(); "Encountered unknown key/value pair");
            }
        }
        Ok(())
    }
}

pub fn split_line(mut line: String) -> Result<(String, String), MpdError> {
    let Some(delimiter) = line.find(':') else {
        return Err(MpdError::ValueExpected(line));
    };
    let start = delimiter + 1;
    let value = line.split_off(start + usize::from(line[start..].starts_with(' ')));
    line.truncate(delimiter);
    Ok((line, value))
}

pub(crate) enum LineHandled {
    Yes,
    No { value: String },
}

pub trait ParseErrorExt {
    fn logerr(self, key: &str, value: &str) -> Self;
}

impl<T, E> ParseErrorExt for Result<T, E> {
    fn logerr(self, key: &str, value: &str) -> Self {
        self.inspect_err(|_| log::error!(key, value; "Failed to parse value"))
    }
}

fn parse_duration(key: &str, value: &str) -> Result<std::time::Duration, MpdError> {
    let seconds = value.parse().logerr(key, value)?;
    std::time::Duration::try_from_secs_f64(seconds)
        .map_err(|err| MpdError::Parse(format!("{key}: {err}")))
}

/// One number of an audio format, `samplerate:bits:channels`.
fn audio_field(format: &str, index: usize) -> Option<u32> {
    format.split(':').nth(index)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{
        FromMpd,
        commands::{Song, Status},
        split_line,
    };

    #[test]
    fn invalid_playback_times_return_parse_errors() {
        for seconds in ["NaN", "-1", "inf", "1e30"] {
            assert!(
                Song::default()
                    .next(format!("duration: {seconds}"))
                    .is_err()
            );
            assert!(
                Status::default()
                    .next(format!("duration: {seconds}"))
                    .is_err()
            );
            assert!(
                Status::default()
                    .next(format!("elapsed: {seconds}"))
                    .is_err()
            );
        }
    }

    #[test]
    fn malformed_lines_never_panic() {
        for (line, key, value) in [
            ("Title: a: b", "Title", "a: b"),
            ("Album: ", "Album", ""),
            ("Album:", "Album", ""),
            ("x:\u{fffd}y", "x", "\u{fffd}y"),
        ] {
            let split = split_line(line.to_owned()).expect("a key and a value");
            assert_eq!(split, (key.to_owned(), value.to_owned()));
        }
        assert!(split_line("no delimiter".to_owned()).is_err());
    }
}
