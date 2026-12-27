//! Playlists.
use super::{Command, arg, library::list_songs, range, reply::fields};
use crate::daemon::{catalog::SaveMode, command_error::CommandError, engine::Engine};
use anyhow::{Result, ensure};

pub async fn names(engine: &Engine) -> Result<String> {
    let catalog = &engine.catalog;
    let (spotify, local) = tokio::join!(catalog.playlist_names(), catalog.local.playlists());
    let local_available = local.is_ok();
    let mut names = local.unwrap_or_default();
    match spotify {
        Ok(playlists) => names.extend(playlists.into_keys()),
        Err(error) if !local_available => return Err(error),
        Err(error) => catalog.report_partial(&error),
    }
    names.sort();
    Ok(fields("playlist: ", names))
}

pub async fn songs(engine: &Engine, args: &[String]) -> Result<String> {
    let mut tracks = engine.catalog.playlist_tracks(arg(args, 1)?).await?;
    if let Some(text) = args.get(2) {
        let (start, end) = range(text, tracks.len())?;
        ensure!(
            start <= end && end <= tracks.len(),
            CommandError::argument("invalid playlist range")
        );
        tracks = tracks[start..end].to_vec();
    }
    Ok(list_songs(engine, tracks).await)
}

/// Add a playlist to the queue, or as much of it as there is in the range.
pub async fn load(engine: &Engine, args: &[String]) -> Result<()> {
    let mut tracks = engine.catalog.playlist_tracks(arg(args, 1)?).await?;
    if let Some(text) = args.get(2) {
        let (start, end) = range(text, usize::MAX)?;
        ensure!(
            start <= end,
            CommandError::argument("invalid playlist range")
        );
        let len = tracks.len();
        tracks = tracks[start.min(len)..end.min(len)].to_vec();
    }
    engine
        .edit_queue(|queue| {
            let position = queue.position_or_end(args.get(3))?;
            queue.add(tracks, position)
        })
        .await?;
    Ok(())
}

pub async fn edit(engine: &Engine, command: Command, args: &[String]) -> Result<()> {
    let catalog = &engine.catalog;
    let name = arg(args, 1)?;
    match command {
        Command::PlaylistAdd => {
            let position = args.get(3).map(|text| text.parse()).transpose()?;
            catalog.playlist_add(name, arg(args, 2)?, position).await?;
        }
        Command::PlaylistDelete => {
            let len = catalog.playlist_tracks(name).await?.len();
            let (start, end) = range(arg(args, 2)?, len)?;
            catalog.playlist_remove(name, start, end).await?;
        }
        Command::PlaylistMove => {
            let len = catalog.playlist_tracks(name).await?.len();
            let (start, end) = range(arg(args, 2)?, len)?;
            let to = arg(args, 3)?.parse()?;
            catalog.playlist_move(name, start, end, to).await?;
        }
        Command::PlaylistClear => catalog.playlist_clear(name).await?,
        Command::Rename => catalog.playlist_rename(name, arg(args, 2)?).await?,
        Command::Save => {
            let mode = match args.get(2) {
                Some(mode) => mode.parse()?,
                None => SaveMode::Create,
            };
            let entries = engine.player.lock().await.queue.entries.clone();
            let tracks = entries.into_iter().map(|entry| entry.track).collect();
            catalog.playlist_save(name, tracks, mode).await?;
        }
        _ => catalog.playlist_delete(name).await?,
    }
    engine.changed(vec!["stored_playlist"]);
    Ok(())
}
