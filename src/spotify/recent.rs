//! The songs that rspc played last, in a file of its own.
use crate::model::TrackInfo;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const MAX_SONGS: usize = 50;

pub struct Recent {
    file: Option<PathBuf>,
    state: parking_lot::Mutex<Option<Vec<Played>>>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Played {
    track: TrackInfo,
    played_at: chrono::DateTime<chrono::Utc>,
}

fn read(file: &Path) -> Vec<Played> {
    crate::paths::read_json_or_default(file)
}

impl Recent {
    pub(super) fn new(file: Option<PathBuf>) -> Self {
        Self {
            file,
            state: parking_lot::Mutex::new(None),
        }
    }
    pub(super) fn load(&self) -> Vec<TrackInfo> {
        let Some(file) = &self.file else {
            return Vec::new();
        };
        let mut cache = self.state.lock();
        let played = cache.get_or_insert_with(|| read(file));
        played.iter().map(|played| played.track.clone()).collect()
    }
    pub(super) fn record(&self, track: &TrackInfo) {
        let Some(file) = &self.file else {
            return;
        };
        // Songs can change quickly, and each one is recorded on its own thread.
        let mut cache = self.state.lock();
        let recent = cache.get_or_insert_with(|| read(file));
        recent.retain(|played| played.track.uri != track.uri);
        recent.insert(
            0,
            Played {
                track: track.clone(),
                played_at: chrono::Utc::now(),
            },
        );
        recent.truncate(MAX_SONGS);
        if let Err(error) = save(file, recent) {
            log::warn!("saving recently played songs: {error:#}");
        }
    }
}
fn save(file: &Path, recent: &[Played]) -> Result<()> {
    crate::paths::write_private_file_atomic(file, &serde_json::to_vec(recent)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_songs_move_to_the_front() {
        let dir = tempfile::tempdir().unwrap();
        let recent = Recent::new(Some(dir.path().join("recent.json")));
        let song = |number: usize| TrackInfo {
            uri: Some(format!("spotify:track:{number}")),
            ..TrackInfo::default()
        };
        for number in (0..MAX_SONGS + 5).chain([10]) {
            recent.record(&song(number));
        }
        let songs = recent.load();
        assert_eq!(songs.len(), MAX_SONGS);
        assert_eq!(songs[0], song(10));
        assert_eq!(songs[1], song(MAX_SONGS + 4));
        assert_eq!(songs.iter().filter(|track| **track == song(10)).count(), 1);
    }
}
