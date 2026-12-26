//! What was played, and for how long. Kept in one file on this computer; it
//! decides which songs count as new.
use crate::model::TrackInfo;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Datelike, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

/// Shorter plays do not make a song known.
const HEARD_MS: u64 = 30_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Play {
    /// When it ended, in seconds since 1970.
    pub at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    pub title: String,
    pub artist: String,
    pub ms: u64,
    /// The user moved on early, so this was not a full play. It is no judgement
    /// about the song.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
}
impl Play {
    pub fn new(track: &TrackInfo, ms: u64, skipped: bool) -> Self {
        Self {
            at: Utc::now().timestamp(),
            uri: track.uri.clone(),
            title: track.name.clone(),
            artist: track.artists.first().cloned().unwrap_or_default(),
            ms,
            // Most of a song is as good as all of it.
            skipped: skipped && ms.saturating_mul(5) < track.duration_ms.saturating_mul(2),
        }
    }
    fn key(&self) -> String {
        key(&self.title, &self.artist)
    }
}

/// Everything known about how one song was heard.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Listening {
    pub plays: u32,
    pub first: Option<i64>,
    pub last: Option<i64>,
    /// Plays per month, counted from year 0.
    pub months: BTreeMap<i32, u32>,
    pub uri: Option<String>,
    pub title: String,
    pub artist: String,
}
impl Listening {
    fn add(&mut self, play: Play) {
        if self.uri.is_none() {
            self.uri = play.uri;
        }
        if self.title.is_empty() {
            self.title = play.title;
            self.artist = play.artist;
        }
        if play.skipped || play.ms < HEARD_MS {
            return;
        }
        self.plays += 1;
        self.first = Some(self.first.map_or(play.at, |at| at.min(play.at)));
        self.last = Some(self.last.map_or(play.at, |at| at.max(play.at)));
        *self.months.entry(month(play.at)).or_default() += 1;
    }
}

pub fn month(at: i64) -> i32 {
    let at = DateTime::from_timestamp(at, 0).unwrap_or_default();
    at.year() * 12 + at.month0() as i32
}

/// The same song keeps its key across releases, remasters and live versions.
pub fn key(title: &str, artist: &str) -> String {
    let mut plain = String::with_capacity(title.len());
    let mut depth = 0_u32;
    for c in title.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => plain.push(c),
            _ => {}
        }
    }
    let plain = plain.split(" - ").next().unwrap_or_default();
    let plain = if plain.trim().is_empty() {
        title
    } else {
        plain
    };
    format!("{}|{}", folded(plain), folded(artist))
}
/// Lowercase letters and digits only.
pub fn folded(text: &str) -> String {
    let letters: String = text
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    // Titles made only of symbols still need to differ from each other.
    if letters.is_empty() {
        text.trim().to_owned()
    } else {
        letters
    }
}

#[derive(Clone, Debug, Default)]
pub struct History {
    /// Absent in demo mode, where nothing is stored.
    path: Option<PathBuf>,
    songs: HashMap<String, Listening>,
}
impl History {
    pub fn load(path: Option<PathBuf>) -> Self {
        let mut history = Self {
            path,
            songs: HashMap::new(),
        };
        let Some(path) = &history.path else {
            return history;
        };
        match std::fs::read(path) {
            Ok(bytes) => {
                for play in parse(&bytes) {
                    history.songs.entry(play.key()).or_default().add(play);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => log::warn!("could not read the listening history: {error}"),
        }
        history
    }
    pub fn songs(&self) -> &HashMap<String, Listening> {
        &self.songs
    }
    /// Whether this song was played for long enough to know it.
    pub fn heard(&self, key: &str) -> bool {
        self.songs.get(key).is_some_and(|song| song.plays > 0)
    }
    /// Add a play without reading what is there.
    pub fn write(path: &Path, play: &Play) -> Result<()> {
        append(path, std::slice::from_ref(play))
    }
    pub fn add(&mut self, play: Play) -> Result<()> {
        let written = match &self.path {
            Some(path) => Self::write(path, &play),
            None => Ok(()),
        };
        // It was heard, also when the disk is full.
        self.songs.entry(play.key()).or_default().add(play);
        written
    }
}

/// A line cut short by a crash costs only itself.
fn parse(bytes: &[u8]) -> impl Iterator<Item = Play> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
}

fn append(path: &Path, plays: &[Play]) -> Result<()> {
    if let Some(parent) = path.parent() {
        crate::paths::ensure_private_dir(parent)?;
    }
    let mut text = Vec::new();
    for play in plays {
        serde_json::to_writer(&mut text, play)?;
        text.push(b'\n');
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    // A line that was cut short must not take the next one with it.
    let mut last = *b"\n";
    if file.seek(SeekFrom::End(-1)).is_ok() {
        file.read_exact(&mut last)?;
    }
    if last != *b"\n" {
        text.insert(0, b'\n');
    }
    file.write_all(&text).context("write the listening history")
}

/// One entry of either download that Spotify offers: the full streaming
/// history, or the last year in the account data.
#[derive(Deserialize)]
#[serde(untagged)]
enum Exported {
    Full {
        ts: DateTime<Utc>,
        ms_played: u64,
        master_metadata_track_name: Option<String>,
        master_metadata_album_artist_name: Option<String>,
        spotify_track_uri: Option<String>,
        #[serde(default)]
        reason_end: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Year {
        end_time: String,
        artist_name: String,
        track_name: String,
        ms_played: u64,
    },
}
impl Exported {
    fn play(self) -> Option<Play> {
        match self {
            Self::Full {
                ts,
                ms_played,
                master_metadata_track_name,
                master_metadata_album_artist_name,
                spotify_track_uri,
                reason_end,
            } => Some(Play {
                at: ts.timestamp(),
                uri: spotify_track_uri,
                title: master_metadata_track_name?,
                artist: master_metadata_album_artist_name?,
                ms: ms_played,
                skipped: ms_played < HEARD_MS && reason_end.as_deref() == Some("fwdbtn"),
            }),
            Self::Year {
                end_time,
                artist_name,
                track_name,
                ms_played,
            } => Some(Play {
                at: NaiveDateTime::parse_from_str(&format!("{end_time}:00"), "%Y-%m-%d %H:%M:%S")
                    .ok()?
                    .and_utc()
                    .timestamp(),
                uri: None,
                title: track_name,
                artist: artist_name,
                ms: ms_played,
                skipped: false,
            }),
        }
    }
}

const MAX_EXPORT_BYTES: u64 = 512 * 1024 * 1024;

/// The history files of a download, given as its zip file, folder or one file.
fn export_files(source: &Path, limit: u64) -> Result<Vec<Vec<u8>>> {
    let wanted = |name: &str| {
        let name = name.rsplit('/').next().unwrap_or(name).to_lowercase();
        name.ends_with(".json")
            && (name.starts_with("streaming_history_audio")
                || name.starts_with("streaminghistory")
                || name.starts_with("endsong"))
    };
    if source.is_dir() {
        let mut files = Vec::new();
        let mut remaining = limit;
        let mut folders = vec![(source.to_owned(), 0)];
        while let Some((folder, depth)) = folders.pop() {
            for entry in std::fs::read_dir(folder)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    if depth < 2 {
                        folders.push((entry.path(), depth + 1));
                    }
                } else if kind.is_file() && wanted(&entry.file_name().to_string_lossy()) {
                    let file = read_limited(std::fs::File::open(entry.path())?, remaining)?;
                    remaining -= file.len() as u64;
                    files.push(file);
                }
            }
        }
        return Ok(files);
    }
    let bytes = read_limited(
        std::fs::File::open(source).with_context(|| format!("open {}", source.display()))?,
        limit,
    )?;
    if bytes.starts_with(b"PK") {
        super::zip::files(&bytes, wanted, limit)
    } else {
        Ok(vec![bytes])
    }
}
fn read_limited(file: std::fs::File, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= limit,
        "the history export is too large"
    );
    Ok(bytes)
}

/// Add Spotify's record of past plays. Importing the same file twice adds
/// nothing. Returns the number of new plays.
pub fn import(source: &Path, history: &Path) -> Result<usize> {
    let files = export_files(source, MAX_EXPORT_BYTES)?;
    ensure!(
        !files.is_empty(),
        "no streaming history found in {}",
        source.display()
    );
    let mut known: HashSet<(i64, String)> = HashSet::new();
    match std::fs::read(history) {
        // The yearly download rounds to minutes.
        Ok(bytes) => known.extend(parse(&bytes).map(|play| (play.at / 60, play.key()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read the listening history"),
    }
    let mut plays = Vec::new();
    for file in files {
        let entries: Vec<serde_json::Value> =
            serde_json::from_slice(&file).context("this is not a Spotify streaming history")?;
        plays.extend(
            entries
                .into_iter()
                .filter_map(|entry| serde_json::from_value::<Exported>(entry).ok()?.play())
                .filter(|play| known.insert((play.at / 60, play.key()))),
        );
    }
    plays.sort_by_key(|play| play.at);
    if !plays.is_empty() {
        append(history, &plays)?;
    }
    Ok(plays.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn play(at: i64, title: &str, ms: u64) -> Play {
        Play {
            at,
            uri: Some(format!("spotify:track:{title}")),
            title: title.into(),
            artist: "Fixture".into(),
            ms,
            skipped: false,
        }
    }

    #[test]
    fn versions_of_a_song_share_a_key() {
        let original = key("Long Way Home", "The Fixtures");
        for title in [
            "long way home",
            "Long Way Home (feat. Someone)",
            "Long Way Home - 2011 Remaster",
            "Long Way Home [Live]",
        ] {
            assert_eq!(key(title, "THE FIXTURES"), original, "{title}");
        }
        assert_ne!(key("Long Way Home", "Someone Else"), original);
        assert_ne!(key("(Intro)", "A"), key("(Outro)", "A"));
        assert_ne!(key("???", "A"), key("!!!", "A"));
    }

    #[test]
    fn history_survives_restarts_and_damaged_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rspc/plays.jsonl");
        let mut history = History::load(Some(path.clone()));
        history.add(play(1_700_000_000, "A", 200_000)).unwrap();
        history.add(play(1_710_000_000, "A", 200_000)).unwrap();
        history.add(play(1_710_000_100, "B", 4_000)).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{\"at\":17").unwrap();
        // The line that was cut short does not take the next one with it.
        history.add(play(1_710_000_200, "C", 200_000)).unwrap();
        let loaded = History::load(Some(path));
        assert_eq!(loaded.songs(), history.songs());
        let a = &loaded.songs()[&key("A", "Fixture")];
        assert_eq!((a.plays, a.months.len()), (2, 2));
        assert_eq!(
            (a.first, a.last),
            (Some(1_700_000_000), Some(1_710_000_000))
        );
        // Four seconds are not enough to know a song.
        assert_eq!(loaded.songs()[&key("B", "Fixture")].plays, 0);
    }

    #[test]
    fn a_play_that_cannot_be_written_still_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plays.jsonl");
        std::fs::create_dir(&path).unwrap();
        let mut history = History::load(Some(path));
        assert!(history.add(play(1_700_000_000, "A", 200_000)).is_err());
        assert!(history.heard(&key("A", "Fixture")));
    }

    #[test]
    fn leaving_near_the_end_is_a_full_play() {
        let track = TrackInfo {
            duration_ms: 200_000,
            ..Default::default()
        };
        assert!(Play::new(&track, 20_000, true).skipped);
        assert!(!Play::new(&track, 150_000, true).skipped);
        assert!(!Play::new(&track, 20_000, false).skipped);
    }

    #[test]
    fn directory_imports_share_one_size_limit_and_skip_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("endsong_0.json");
        std::fs::write(&first, "[]").unwrap();
        std::fs::write(dir.path().join("endsong_1.json"), "[]").unwrap();
        std::os::unix::fs::symlink(first, dir.path().join("endsong_2.json")).unwrap();
        assert_eq!(export_files(dir.path(), 4).unwrap().len(), 2);
        assert!(export_files(dir.path(), 3).is_err());
    }

    #[test]
    fn both_spotify_downloads_can_be_imported_once() {
        let dir = tempfile::tempdir().unwrap();
        let export = dir.path().join("export/Spotify Extended Streaming History");
        std::fs::create_dir_all(&export).unwrap();
        std::fs::write(
            export.join("Streaming_History_Audio_2023_1.json"),
            r#"[{"ts":"2023-06-01T10:03:20Z","ms_played":200000,"master_metadata_track_name":"A","master_metadata_album_artist_name":"Fixture","spotify_track_uri":"spotify:track:a","reason_end":"trackdone"},
                {"ts":"2023-06-01T10:03:30Z","ms_played":9000,"master_metadata_track_name":"B","master_metadata_album_artist_name":"Fixture","spotify_track_uri":"spotify:track:b","reason_end":"fwdbtn"},
                {"ts":"2023-06-01T10:03:40Z","ms_played":9000,"master_metadata_track_name":null,"master_metadata_album_artist_name":null,"spotify_track_uri":null,"episode_name":"Talk"}]"#,
        )
        .unwrap();
        std::fs::write(
            export.join("StreamingHistory_music_0.json"),
            r#"[{"endTime":"2023-06-01 10:03","artistName":"Fixture","trackName":"A","msPlayed":200000},
                {"endTime":"2023-07-01 10:03","artistName":"Fixture","trackName":"A","msPlayed":200000}]"#,
        )
        .unwrap();
        std::fs::write(export.join("Userdata.json"), "{}").unwrap();
        let path = dir.path().join("plays.jsonl");
        assert_eq!(import(&dir.path().join("export"), &path).unwrap(), 3);
        assert_eq!(import(&dir.path().join("export"), &path).unwrap(), 0);
        let history = History::load(Some(path));
        assert_eq!(history.songs()[&key("A", "Fixture")].plays, 2);
        assert!(!history.heard(&key("B", "Fixture")));
        let empty = tempfile::tempdir().unwrap();
        assert!(import(empty.path(), &dir.path().join("other")).is_err());
    }
}
