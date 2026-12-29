//! Songs from YouTube and other websites, which yt-dlp downloads.
use super::engine::Engine;
use crate::model::TrackInfo;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{path::PathBuf, process::Stdio, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, Command},
};

/// Codecs that rspc can play. The best audio of YouTube can be in another one.
const FORMAT: &str =
    "bestaudio[acodec^=opus]/bestaudio[acodec^=mp4a]/bestaudio[acodec^=mp3]/bestaudio/best";
const FIELDS: &str =
    "after_move:%(.{title,track,artists,artist,album,uploader,duration,filepath})j";

/// What yt-dlp says about a finished download.
#[derive(Deserialize)]
struct Download {
    title: Option<String>,
    track: Option<String>,
    artists: Option<Vec<String>>,
    artist: Option<String>,
    album: Option<String>,
    uploader: Option<String>,
    duration: Option<f64>,
    filepath: PathBuf,
}

impl From<Download> for TrackInfo {
    fn from(song: Download) -> Self {
        // YouTube adds this to the channels that it makes for artists.
        let uploader = song.uploader.unwrap_or_default();
        let uploader = uploader.trim_end_matches(" - Topic").to_owned();
        let artist = song.artist.unwrap_or(uploader);
        Self {
            uri: Some(format!("mpd:{}", song.filepath.display())),
            name: song.track.or(song.title).unwrap_or_default(),
            artists: song.artists.unwrap_or_else(|| vec![artist]),
            album: song.album.unwrap_or_default(),
            duration_ms: (song.duration.unwrap_or_default() * 1000.0) as u64,
            is_local: true,
            ..Self::default()
        }
    }
}

/// Download an address, or the first result of a search, and add it to the queue.
pub fn add(engine: &Arc<Engine>, query: &str) -> Result<()> {
    ensure!(!query.is_empty(), "expected an address or a search");
    let demo = engine.catalog.account.is_demo();
    ensure!(!demo, "the demo cannot download songs");
    let folder = crate::paths::cache().join("yt-dlp");
    crate::paths::create_folder(&folder)?;
    let download = Command::new("yt-dlp")
        .args(["--no-playlist", "--default-search", "ytsearch"])
        // A live stream never ends.
        .args(["--match-filters", "!is_live", "--format", FORMAT])
        .args(["--write-thumbnail", "--output", "pl_thumbnail:"])
        .args(["--output", "%(extractor)s-%(id)s.%(ext)s", "--paths"])
        .arg(folder)
        .args(["--print", FIELDS, "--", query])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("yt-dlp does not start, so check that it is installed")?;
    let engine = Arc::clone(engine);
    tokio::spawn(async move {
        let added = add_songs(&engine, download).await;
        let _ = engine.show_error(added.context("yt-dlp")).await;
    });
    Ok(())
}

/// Add each song as soon as it is there.
async fn add_songs(engine: &Engine, mut download: Child) -> Result<()> {
    let output = download.stdout.take().context("it has no output")?;
    let mut problems = download.stderr.take().context("it has no output")?;
    let read_problems = tokio::spawn(async move {
        let mut text = String::new();
        let _ = problems.read_to_string(&mut text).await;
        text
    });
    let mut lines = BufReader::new(output).lines();
    let mut found = false;
    while let Some(line) = lines.next_line().await? {
        let Ok(song) = serde_json::from_str::<Download>(&line) else {
            continue;
        };
        found = true;
        let songs = engine.catalog.remember(vec![song.into()]);
        let add = |queue: &mut super::queue::Queue| queue.add(songs, queue.entries.len());
        engine.edit_queue(add).await?;
    }
    let problems = read_problems.await?;
    let mut problems = problems.lines().rev();
    if let Some(problem) = problems.find_map(|line| line.strip_prefix("ERROR: ")) {
        bail!("{problem}");
    }
    ensure!(found, "there is nothing to download");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_have_the_name_of_the_song_if_there_is_one() {
        let read = |json: &str| TrackInfo::from(serde_json::from_str::<Download>(json).unwrap());
        let video = read(
            r#"{"title": "Trailer", "uploader": "Blender", "duration": 33.5, "filepath": "/a b.webm"}"#,
        );
        assert_eq!(video.uri.as_deref(), Some("mpd:/a b.webm"));
        assert_eq!((&*video.name, video.duration_ms), ("Trailer", 33_500));
        assert_eq!(video.artists, ["Blender"]);
        let song = read(
            r#"{"title": "x", "track": "Alison", "uploader": "Slowdive - Topic", "filepath": "/x"}"#,
        );
        assert_eq!((&*song.name, &*song.artists[0]), ("Alison", "Slowdive"));
    }
}
