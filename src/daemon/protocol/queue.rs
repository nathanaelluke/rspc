//! The queue.
use super::{Command, arg, queue_index, queue_range, range, reply::push_song};
use crate::daemon::{command_error::CommandError, engine::Engine, queue::Entry};
use anyhow::{Context, Result, ensure};
use rand::seq::SliceRandom;
use std::fmt::Write as _;

pub async fn stats(engine: &Engine) -> String {
    let player = engine.player.lock().await;
    let entries = &player.queue.entries;
    let seconds = entries.iter().map(|entry| entry.track.duration_ms / 1000);
    format!(
        "artists: 0\nalbums: 0\nsongs: {}\nuptime: 0\ndb_playtime: {}\ndb_update: 0\nplaytime: 0\n",
        entries.len(),
        seconds.sum::<u64>()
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
    let (start, end) = queue_range(queue, text, command == Command::PlaylistId)?;
    Ok(list(&queue.entries, start, end))
}
/// Also the reply to what changed since some version: every song is reported.
pub async fn all_songs(engine: &Engine) -> String {
    let entries = &engine.player.lock().await.queue.entries;
    list(entries, 0, entries.len())
}
pub async fn all_ids(engine: &Engine) -> String {
    let mut reply = String::new();
    for (i, entry) in engine.player.lock().await.queue.entries.iter().enumerate() {
        writeln!(reply, "cpos: {i}\nId: {}", entry.id).unwrap();
    }
    reply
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
pub async fn delete(engine: &Engine, args: &[String], by_id: bool) -> Result<()> {
    engine
        .edit_queue(|queue| {
            let (start, end) = queue_range(queue, arg(args, 1)?, by_id)?;
            queue.delete(start, end)
        })
        .await
}
pub async fn move_songs(engine: &Engine, args: &[String], by_id: bool) -> Result<()> {
    engine
        .edit_queue(|queue| {
            let (start, end) = queue_range(queue, arg(args, 1)?, by_id)?;
            queue.move_range(start, end, arg(args, 2)?)
        })
        .await
}
pub async fn swap(engine: &Engine, args: &[String], by_id: bool) -> Result<()> {
    engine
        .edit_queue(|queue| {
            let first = queue_index(queue, arg(args, 1)?, by_id)?;
            let second = queue_index(queue, arg(args, 2)?, by_id)?;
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
