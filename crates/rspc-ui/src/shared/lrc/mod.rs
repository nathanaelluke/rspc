mod index;
mod lyrics;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
pub use index::LrcIndex;
pub use lyrics::{Lrc, LrcMetadata};

#[derive(Debug, Default, Clone, Copy)]
pub struct LrcOffset {
    negative: bool,
    value: Duration,
}

impl LrcOffset {
    pub fn from_millis(value: i64) -> Self {
        Self {
            negative: value < 0,
            value: Duration::from_millis(value.unsigned_abs()),
        }
    }
}

fn parse_length(input: &str) -> Result<Duration> {
    let (minutes, seconds) = input.split_once(':').context("Invalid lrc length format")?;
    let minutes: u64 = minutes
        .parse()
        .context("Invalid minutes format in lrc length")?;
    // Whole seconds are enough to tell songs apart
    let seconds: u64 = seconds
        .split_once('.')
        .map_or(seconds, |(seconds, _)| seconds)
        .parse()
        .context("Invalid seconds format in lrc length")?;
    minutes
        .checked_mul(60)
        .and_then(|m| m.checked_add(seconds))
        .map(Duration::from_secs)
        .context("LRC length is too large")
}

/// Whether the file has lyrics in the LRC format or its enhanced variant.
pub(crate) fn is_lrc_file(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lrc") || ext.eq_ignore_ascii_case("elrc"))
}

pub(crate) fn get_lrc_path(lyrics_dir: &str, song_file: &str) -> Result<PathBuf> {
    let mut path = PathBuf::from(lyrics_dir);
    // The daemon marks local files with `mpd:`, which is not part of their path.
    path.push(song_file.strip_prefix("mpd:").unwrap_or(song_file));
    ensure!(
        path.set_extension("lrc"),
        "No file name in lyrics path: {}",
        path.display()
    );
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_song_has_its_lyrics_at_its_own_path() {
        for song in ["Artist/Song.flac", "mpd:Artist/Song.flac"] {
            let path = get_lrc_path("/lyrics", song).expect("path");
            assert_eq!(path, Path::new("/lyrics/Artist/Song.lrc"));
        }
    }

    #[test]
    fn lrc_files_are_recognised_by_their_extension() {
        for name in ["a.lrc", "a.LRC", "a.elrc", "a.b.Elrc"] {
            assert!(is_lrc_file(Path::new(name)), "{name}");
        }
        for name in ["lrc", "a.txt", "a.xlrc", "a.lrc.bak"] {
            assert!(!is_lrc_file(Path::new(name)), "{name}");
        }
    }
}
