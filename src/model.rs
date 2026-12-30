//! rspc's persisted queue records and lazy artist release index.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ArtistAlbumPage {
    pub albums: Vec<ArtistAlbum>,
    pub next: Option<usize>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArtistAlbum {
    pub uri: String,
    pub name: String,
    pub date: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArtistRef {
    pub id: Option<String>,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LibraryItem {
    pub uri: String,
    pub name: String,
    pub saved: bool,
}

/// Field names are the queue-file format; defaults keep older queues readable.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackInfo {
    pub uri: Option<String>,
    pub id: Option<String>,
    pub name: String,
    pub duration_ms: u64,
    pub artists: Vec<String>,
    pub artist_refs: Vec<ArtistRef>,
    pub album: String,
    pub album_id: Option<String>,
    pub album_artists: Vec<String>,
    pub genres: Vec<String>,
    pub release_date: Option<String>,
    pub added_at: Option<chrono::DateTime<chrono::Utc>>,
    pub track_number: u32,
    pub disc_number: u32,
    pub image_url: Option<String>,
    pub is_local: bool,
    /// Everything else that MPD knows about a file, by MPD's names.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<(String, String)>,
}
impl TrackInfo {
    pub fn album_artists(&self) -> &[String] {
        if self.album_artists.is_empty() {
            &self.artists
        } else {
            &self.album_artists
        }
    }
}

/// How often a song was played.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plays {
    /// By everyone on Spotify, or 0 if there were fewer than 1,000.
    pub total: Option<u64>,
    /// By the user in rspc.
    pub own: u32,
}

#[cfg(test)]
mod tests {
    #[test]
    fn legacy_queue_records_keep_defaults() {
        let old = r#"{"uri":"spotify:track:fixture","name":"Fixture","artists":["An artist"],"album":"A release","duration_ms":1000}"#;
        let track: super::TrackInfo = serde_json::from_str(old).unwrap();
        assert!(track.artist_refs.is_empty());
        assert_eq!(track.disc_number, 0);
        let encoded = serde_json::to_value(&track).unwrap();
        let decoded: super::TrackInfo = serde_json::from_value(encoded).unwrap();
        assert_eq!(track, decoded);
    }
}
