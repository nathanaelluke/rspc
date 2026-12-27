//! Playlists.
use super::*;

pub(super) async fn run(
    engine: &Engine,
    command: &str,
    args: &[String],
) -> Result<Option<Vec<u8>>> {
    let text = match command {
        "listplaylists" => {
            let (spotify, local) = tokio::join!(engine.catalog.playlist_names(), async {
                if engine.catalog.demo {
                    Ok(Vec::new())
                } else {
                    engine.catalog.local.playlists().await
                }
            });
            let local_available = local.is_ok();
            let mut names = local.unwrap_or_default();
            match spotify {
                Ok(p) => names.extend(p.into_keys()),
                Err(e) if !local_available => return Err(e),
                Err(e) => engine.catalog.report_partial(&e),
            }
            names.sort();
            fields("playlist: ", names)
        }
        "playlistadd" | "playlistdelete" | "playlistmove" | "playlistclear" | "save" | "rename"
        | "rm" => {
            let name = arg(args, 1)?;
            match command {
                "playlistadd" => {
                    engine
                        .catalog
                        .playlist_add(
                            name,
                            arg(args, 2)?,
                            args.get(3).map(|s| s.parse()).transpose()?,
                        )
                        .await?
                }
                "playlistdelete" => {
                    let len = engine.catalog.playlist_tracks(name).await?.len();
                    let (start, end) = range(arg(args, 2)?, len)?;
                    engine.catalog.playlist_remove(name, start, end).await?;
                }
                "playlistmove" => {
                    let len = engine.catalog.playlist_tracks(name).await?.len();
                    let (start, end) = range(arg(args, 2)?, len)?;
                    engine
                        .catalog
                        .playlist_move(name, start, end, arg(args, 3)?.parse()?)
                        .await?
                }
                "playlistclear" => engine.catalog.playlist_clear(name).await?,
                "rename" => engine.catalog.playlist_rename(name, arg(args, 2)?).await?,
                "rm" => engine.catalog.playlist_delete(name).await?,
                "save" => {
                    let tracks = engine
                        .player
                        .lock()
                        .await
                        .queue
                        .entries
                        .iter()
                        .map(|e| e.track.clone())
                        .collect();
                    if let Some(mode) = args.get(2) {
                        engine
                            .catalog
                            .playlist_save_with_mode(name, tracks, mode)
                            .await?;
                    } else {
                        engine.catalog.playlist_save(name, tracks).await?;
                    }
                }
                _ => unreachable!(),
            }
            engine.changed(vec!["stored_playlist"]);
            String::new()
        }
        "listplaylist" | "listplaylistinfo" | "load" => {
            let mut tracks = engine.catalog.playlist_tracks(arg(args, 1)?).await?;
            if matches!(command, "listplaylistinfo" | "load")
                && let Some(r) = args.get(2)
            {
                let len = tracks.len();
                let (a, b) = range(r, if command == "load" { usize::MAX } else { len })?;
                ensure!(
                    a <= b && (command == "load" || b <= len),
                    InvalidArgument("invalid playlist range")
                );
                tracks = tracks[a.min(len)..b.min(len)].to_vec();
            }
            if command == "load" {
                engine
                    .edit_queue(|queue| {
                        let position = args
                            .get(3)
                            .map(|value| queue.position(value))
                            .transpose()?
                            .unwrap_or(queue.entries.len());
                        queue.add(tracks, position)
                    })
                    .await?;
                String::new()
            } else if command == "listplaylist" {
                fields(
                    "file: ",
                    tracks.iter().map(|t| t.uri.as_deref().unwrap_or("")),
                )
            } else {
                return Ok(Some(list_songs(engine, tracks).await));
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(text.into_bytes()))
}
