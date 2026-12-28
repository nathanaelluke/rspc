//! MPD queue inspection and mutation commands.
use super::{Command, arg, range, reply::push_song};
use crate::daemon::{
    command_error::CommandError,
    engine::Engine,
    queue::{Entry, Queue},
};
use anyhow::{Context, Result, ensure};
use rand::seq::SliceRandom;
use std::{collections::HashSet, fmt::Write as _};

/// How a command names a song in the queue.
#[derive(Clone, Copy)]
pub enum By {
    Position,
    Id,
}
impl By {
    fn index(self, queue: &Queue, text: &str) -> Result<usize> {
        match self {
            Self::Position => Ok(text.parse()?),
            Self::Id => queue.index(text.parse()?),
        }
    }
    fn range(self, queue: &Queue, text: &str) -> Result<(usize, usize)> {
        match self {
            Self::Position => range(text, queue.entries.len()),
            Self::Id => {
                let index = self.index(queue, text)?;
                Ok((index, index + 1))
            }
        }
    }
}

/// What MPD says about its library. rspc counts the songs in the queue, because
/// Spotify has no end.
pub async fn stats(engine: &Engine) -> String {
    let player = engine.player.lock().await;
    let tracks = || player.queue.entries.iter().map(|entry| &entry.track);
    let artists: HashSet<_> = tracks()
        .flat_map(|track| &track.artists)
        .filter(|artist| !artist.is_empty())
        .collect();
    let albums: HashSet<_> = tracks()
        .filter(|track| !track.album.is_empty())
        .map(|track| (&track.album, track.album_artists()))
        .collect();
    let seconds: u64 = tracks().map(|track| track.duration_ms / 1000).sum();
    format!(
        "artists: {}\nalbums: {}\nsongs: {}\nuptime: {}\ndb_playtime: {seconds}\n",
        artists.len(),
        albums.len(),
        tracks().count(),
        engine.started.elapsed().as_secs(),
    )
}

fn list(entries: &[Entry], start: usize, end: usize) -> String {
    let count = end.saturating_sub(start);
    let mut reply = String::with_capacity(count.min(entries.len()).min(4096) * 256);
    for (i, entry) in entries.iter().enumerate().skip(start).take(count) {
        push_song(&mut reply, entry, Some(i));
    }
    reply
}
pub async fn songs(engine: &Engine, command: Command, args: &[String]) -> Result<String> {
    let Some(text) = args.get(1) else {
        return Ok(all_songs(engine).await);
    };
    let queue = &engine.player.lock().await.queue;
    let by = match command {
        Command::PlaylistId => By::Id,
        _ => By::Position,
    };
    let (start, end) = by.range(queue, text)?;
    ensure!(start <= end, CommandError::argument("invalid queue range"));
    Ok(list(&queue.entries, start, end))
}
/// Reply to `plchanges`: all songs if the client's version differs, empty if current.
pub async fn all_songs(engine: &Engine) -> String {
    let entries = &engine.player.lock().await.queue.entries;
    list(entries, 0, entries.len())
}
pub async fn changes(engine: &Engine, args: &[String]) -> Result<String> {
    let version = args.get(1).map(|v| v.parse::<u32>()).transpose()?;
    let queue = &engine.player.lock().await.queue;
    if version == Some(queue.version) {
        return Ok(String::new());
    }
    Ok(list(&queue.entries, 0, queue.entries.len()))
}
pub async fn change_ids(engine: &Engine, args: &[String]) -> Result<String> {
    let version = args.get(1).map(|v| v.parse::<u32>()).transpose()?;
    let queue = &engine.player.lock().await.queue;
    if version == Some(queue.version) {
        return Ok(String::new());
    }
    let mut reply = String::new();
    for (i, entry) in queue.entries.iter().enumerate() {
        writeln!(reply, "cpos: {i}\nId: {}", entry.id).unwrap();
    }
    Ok(reply)
}

pub async fn add(engine: &Engine, args: &[String]) -> Result<Vec<u32>> {
    let tracks = engine.catalog.resolve(arg(args, 1)?).await?;
    engine
        .edit_queue(|queue| {
            let position = queue.position_or_end(args.get(2))?;
            queue.add(tracks, position)
        })
        .await
}
pub async fn add_id(engine: &Engine, args: &[String]) -> Result<String> {
    let ids = add(engine, args).await?;
    let id = ids.first().context("no playable tracks")?;
    Ok(format!("Id: {id}\n"))
}
pub async fn delete(engine: &Engine, args: &[String], by: By) -> Result<()> {
    engine
        .edit_queue(|queue| {
            let (start, end) = by.range(queue, arg(args, 1)?)?;
            queue.delete(start, end)
        })
        .await
}
pub async fn move_songs(engine: &Engine, args: &[String], by: By) -> Result<()> {
    engine
        .edit_queue(|queue| {
            let (start, end) = by.range(queue, arg(args, 1)?)?;
            queue.move_range(start, end, arg(args, 2)?)
        })
        .await
}
pub async fn swap(engine: &Engine, args: &[String], by: By) -> Result<()> {
    engine
        .edit_queue(|queue| {
            let first = by.index(queue, arg(args, 1)?)?;
            let second = by.index(queue, arg(args, 2)?)?;
            ensure!(
                first.max(second) < queue.entries.len(),
                CommandError::argument("queue index out of range")
            );
            queue.entries.swap(first, second);
            queue.changed();
            Ok(())
        })
        .await
}
pub async fn shuffle(engine: &Engine, args: &[String]) -> Result<()> {
    engine
        .edit_queue(|queue| {
            let len = queue.entries.len();
            let (start, end) = match args.get(1) {
                Some(text) => range(text, len)?,
                None => (0, len),
            };
            ensure!(
                start <= end && end <= len,
                CommandError::argument("invalid shuffle range")
            );
            queue.entries[start..end].shuffle(&mut rand::rng());
            queue.changed();
            Ok(())
        })
        .await
}
