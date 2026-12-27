//! Playlists on Spotify and in MPD.
use super::{Command, arg, library::list_songs, range, reply::fields};
use crate::daemon::{
    Subsystem,
    catalog::{PlaylistEdit, SaveMode},
    command_error::CommandError,
    engine::Engine,
};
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
    let songs = async || {
        let len = catalog.playlist_tracks(name).await?.len();
        let (start, end) = range(arg(args, 2)?, len)?;
        Ok::<_, anyhow::Error>(start..end)
    };
    let edit = match command {
        Command::PlaylistAdd => PlaylistEdit::Add {
            uri: arg(args, 2)?.to_owned(),
            position: args.get(3).map(|text| text.parse()).transpose()?,
        },
        Command::PlaylistDelete => PlaylistEdit::Remove(songs().await?),
        Command::PlaylistMove => PlaylistEdit::Move {
            songs: songs().await?,
            to: arg(args, 3)?.parse()?,
        },
        Command::PlaylistClear => PlaylistEdit::Clear,
        Command::Rename => PlaylistEdit::Rename(arg(args, 2)?.to_owned()),
        _ => PlaylistEdit::Delete,
    };
    catalog.edit_playlist(name, edit).await?;
    engine.changed([Subsystem::StoredPlaylist]);
    Ok(())
}

/// Save the queue.
pub async fn save(engine: &Engine, args: &[String]) -> Result<()> {
    let mode = match args.get(2) {
        Some(mode) => mode.parse()?,
        None => SaveMode::Create,
    };
    let entries = engine.player.lock().await.queue.entries.clone();
    let tracks = entries.into_iter().map(|entry| entry.track).collect();
    let name = arg(args, 1)?;
    engine.catalog.playlist_save(name, tracks, mode).await?;
    engine.changed([Subsystem::StoredPlaylist]);
    Ok(())
}
