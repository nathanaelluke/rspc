use std::{
    collections::BTreeMap,
    io::BufReader,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use serde::Serialize;
use unicase::UniCase;
use walkdir::WalkDir;

use crate::{
    mpd::commands::Song,
    shared::{
        lrc::{is_lrc_file, lyrics::LrcMetadata},
        macros::try_cont,
    },
};

/// Index of LRC files for fast song-to-lyrics matching.
///
/// This structure maintains an in-memory index of all LRC files in a directory,
/// allowing for fast lookup of lyrics based on song metadata (artist, title,
/// album). The index is built using efficient metadata-only parsing to avoid
/// processing the entire content of each LRC file during startup.
#[derive(Debug, Default, Serialize)]
pub struct LrcIndex {
    // Using BTreeMap to have a well-defined iteration order.
    index: BTreeMap<PathBuf, LrcMetadata>,
}

impl LrcIndex {
    pub fn index(lyrics_dir: &Path) -> Self {
        let start = std::time::Instant::now();
        let dir = WalkDir::new(lyrics_dir);
        log::info!(dir:?; "Indexing lyrics");

        let mut index = BTreeMap::new();
        for child in dir {
            let child = try_cont!(child, "skipping child");
            let child = child.path();

            let metadata = try_cont!(Self::index_single(child), "Failed to parse as index entry");

            let Some(metadata) = metadata else {
                continue;
            };

            log::trace!(child:?; "Successfully indexed lyrics file");

            index.insert(child.to_path_buf(), metadata);
        }

        log::info!(found_count = index.len(), elapsed:? = start.elapsed(); "Indexed lrc files");
        Self { index }
    }

    pub fn index_single(path: &Path) -> Result<Option<LrcMetadata>> {
        if !is_lrc_file(path) {
            log::trace!(path:?; "skipping non lrc file");
            return Ok(None);
        }
        let file = std::fs::File::open(path).context("failed to open a lyrics file")?;

        log::trace!(file:?, path:?; "Trying to index lyrics file");

        LrcMetadata::read(BufReader::new(file))
            .context("Failed to read a lyrics file")
            .map(Some)
    }

    pub(crate) fn find_entry(&self, song: &Song) -> Option<(&Path, &LrcMetadata)> {
        let artist = song.metadata.get("artist").map(|v| v.last())?;
        let title = song.metadata.get("title").map(|v| v.last())?;
        let album = song.metadata.get("album").map(|v| v.last());

        self.index
            .iter()
            .filter(|(_, metadata)| {
                metadata
                    .artist
                    .as_ref()
                    .is_some_and(|a| UniCase::new(a) == UniCase::new(artist))
                    && metadata
                        .title
                        .as_ref()
                        .is_some_and(|t| UniCase::new(t) == UniCase::new(title))
                    && metadata
                        .album
                        .as_ref()
                        .zip(album)
                        .is_none_or(|(a, b)| UniCase::new(a) == UniCase::new(b))
            })
            .min_by_key(|(_, metadata)| {
                // Prefer an explicit album match. An unknown length beats a difference of five seconds or more.
                let missing_album = album.is_some() && metadata.album.is_none();
                let distance = song
                    .duration
                    .zip(metadata.length)
                    .map(|(a, b)| a.abs_diff(b));
                let mismatch = distance.is_some_and(|delta| delta >= Duration::from_secs(5));
                (missing_album, mismatch, distance.unwrap_or(Duration::MAX))
            })
            .map(|(path, metadata)| (path.as_path(), metadata))
    }

    pub(crate) fn add(&mut self, path: PathBuf, metadata: LrcMetadata) {
        self.index.insert(path, metadata);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        path::PathBuf,
        time::Duration,
    };

    use bon::builder;
    use chrono::DateTime;

    use super::LrcIndex;
    use crate::{
        mpd::commands::{Song, metadata_tag::MetadataTag},
        shared::lrc::LrcMetadata,
    };

    #[builder]
    fn song(artist: &str, title: &str, album: Option<&str>, duration: Option<Duration>) -> Song {
        let mut metadata = HashMap::new();
        metadata.insert("artist".into(), MetadataTag::from(artist.to_owned()));
        metadata.insert("title".into(), MetadataTag::from(title.to_owned()));
        if let Some(album) = album {
            metadata.insert("album".into(), MetadataTag::from(album.to_owned()));
        }
        Song {
            id: 0,
            file: String::new(),
            duration,
            metadata,
            last_modified: DateTime::default(),
            added: Some(DateTime::default()),
        }
    }

    #[builder]
    fn index_entry(
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
        author: Option<&str>,
        length: Option<Duration>,
        offset: Option<i64>,
        path: Option<&str>,
    ) -> (PathBuf, LrcMetadata) {
        (
            path.map(PathBuf::from).unwrap_or_default(),
            LrcMetadata {
                title: title.map(|v| v.to_owned()),
                artist: artist.map(|v| v.to_owned()),
                album: album.map(|v| v.to_owned()),
                author: author.map(|v| v.to_owned()),
                length,
                offset,
            },
        )
    }

    #[test]
    fn empty_index_matches_nothing() {
        let song = song()
            .artist("123")
            .album("333")
            .title("asdf")
            .duration(Duration::from_secs(147))
            .call();
        let index = LrcIndex {
            index: BTreeMap::new(),
        };

        let result = index.find_entry(&song);

        assert!(result.is_none());
    }

    #[test]
    fn entry_matches_by_album_artist_title_len() {
        let song = song()
            .artist("123")
            .album("333")
            .title("asdf")
            .duration(Duration::from_secs(147))
            .call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .artist("123")
                    .album("333")
                    .title("asdf")
                    .length(Duration::from_secs(143))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert!(result.is_some());
    }

    #[test]
    fn entry_matches_by_album_artist_title_len_case_insensitive() {
        let song = song()
            .artist("AAA")
            .album("BBB")
            .title("CCC")
            .duration(Duration::from_secs(147))
            .call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .artist("aaa")
                    .album("bbb")
                    .title("CCC")
                    .length(Duration::from_secs(143))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert!(result.is_some());
    }

    #[test]
    fn song_without_album_matches_lrc_without_album() {
        let song = song()
            .artist("123")
            .title("asdf")
            .duration(Duration::from_secs(147))
            .call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .artist("123")
                    .title("asdf")
                    .length(Duration::from_secs(143))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert!(result.is_some());
    }

    #[test]
    fn song_without_album_matches_lrc_with_album() {
        let song = song()
            .artist("123")
            .title("asdf")
            .duration(Duration::from_secs(147))
            .call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .artist("123")
                    .title("asdf")
                    .album("song does not have me")
                    .length(Duration::from_secs(143))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert!(result.is_some());
    }

    #[test]
    fn song_with_album_matches_lrc_without_album() {
        let song = song()
            .artist("123")
            .title("asdf")
            .album("lrc does not have me")
            .duration(Duration::from_secs(147))
            .call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .artist("123")
                    .title("asdf")
                    .length(Duration::from_secs(143))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert!(result.is_some());
    }
    #[test]
    fn length_is_ignored_when_single_match_is_found() {
        let song = song()
            .artist("123")
            .title("asdf")
            .duration(Duration::from_secs(999))
            .call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .artist("123")
                    .title("asdf")
                    .album("song does not have me")
                    .length(Duration::from_secs(1))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert!(result.is_some());
    }

    #[test]
    fn song_has_no_duration() {
        let song = song().artist("123").title("asdf").call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .path("1")
                    .artist("123")
                    .title("asdf")
                    .album("song does not have me")
                    .length(Duration::from_secs(1))
                    .call(),
                index_entry()
                    .path("2")
                    .artist("123")
                    .title("asdf")
                    .album("song does not have me")
                    .length(Duration::from_secs(1))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert_eq!(result.unwrap().0.to_string_lossy(), "1");
    }

    #[test]
    fn closest_duration_beats_the_shortest_track() {
        let song = song()
            .artist("artist")
            .title("song")
            .duration(Duration::from_secs(100))
            .call();
        let mut index = LrcIndex::default();
        for length in [96, 101] {
            let (path, metadata) = index_entry()
                .path(&length.to_string())
                .artist("artist")
                .title("song")
                .length(Duration::from_secs(length))
                .call();
            index.add(path, metadata);
        }
        assert_eq!(
            index.find_entry(&song).unwrap().0,
            std::path::Path::new("101")
        );
    }

    #[test]
    fn length_is_considered_with_multiple_matches() {
        let song = song()
            .artist("123")
            .title("asdf")
            .duration(Duration::from_secs(100))
            .call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .path("should not match")
                    .artist("123")
                    .title("asdf")
                    .length(Duration::from_secs(103))
                    .call(),
                index_entry()
                    .path("should match")
                    .artist("123")
                    .title("asdf")
                    .length(Duration::from_secs(99))
                    .call(),
                index_entry()
                    .path("should not match either")
                    .artist("123")
                    .title("asdf")
                    .length(Duration::from_secs(108))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert_eq!(result.unwrap().0.to_string_lossy(), "should match");
    }

    #[test]
    fn multiple_matches_no_lrc_without_len_no_length_match() {
        let song = song()
            .artist("123")
            .title("asdf")
            .duration(Duration::from_secs(100))
            .call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .path("should not match")
                    .artist("123")
                    .title("asdf")
                    .length(Duration::from_secs(200))
                    .call(),
                index_entry()
                    .path("should match")
                    .artist("123")
                    .title("asdf")
                    .length(Duration::from_secs(199))
                    .call(),
                index_entry()
                    .path("should not match either")
                    .artist("123")
                    .title("asdf")
                    .length(Duration::from_secs(1))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert_eq!(result.unwrap().0.to_string_lossy(), "should match");
    }

    #[test]
    fn both_lrc_with_and_without_len_fallback_to_no_length() {
        let song = song()
            .artist("123")
            .title("asdf")
            .duration(Duration::from_secs(999))
            .call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .path("should not match")
                    .artist("123")
                    .title("asdf")
                    .album("song does not have me")
                    .length(Duration::from_secs(103))
                    .call(),
                index_entry()
                    .path("no length")
                    .artist("123")
                    .title("asdf")
                    .album("song does not have me")
                    .call(),
                index_entry()
                    .path("should match")
                    .artist("123")
                    .title("asdf")
                    .album("song does not have me")
                    .length(Duration::from_secs(99))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert_eq!(result.unwrap().0.to_string_lossy(), "no length");
    }

    #[test]
    fn multiple_matches_prioritize_album_match() {
        let song = song()
            .artist("123")
            .album("456")
            .title("asdf")
            .duration(Duration::from_secs(200))
            .call();
        let index = LrcIndex {
            index: BTreeMap::from_iter(vec![
                index_entry()
                    .path("should not match")
                    .artist("123")
                    .title("asdf")
                    .length(Duration::from_secs(200))
                    .call(),
                index_entry()
                    .path("no album")
                    .artist("123")
                    .title("asdf")
                    .album("456")
                    .call(),
                index_entry()
                    .path("should match")
                    .artist("123")
                    .title("asdf")
                    .length(Duration::from_secs(201))
                    .call(),
            ]),
        };

        let result = index.find_entry(&song);

        assert_eq!(result.unwrap().0.to_string_lossy(), "no album");
    }
}
