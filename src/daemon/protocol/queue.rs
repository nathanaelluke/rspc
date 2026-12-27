//! The queue.
use super::*;

pub(super) async fn run(
    engine: &Engine,
    command: &str,
    args: &[String],
) -> Result<Option<Vec<u8>>> {
    let text = match command {
        "stats" => {
            let p = engine.player.lock().await;
            format!(
                "artists: 0\nalbums: 0\nsongs: {}\nuptime: 0\ndb_playtime: {}\ndb_update: 0\nplaytime: 0\n",
                p.queue.entries.len(),
                p.queue
                    .entries
                    .iter()
                    .map(|e| e.track.duration_ms / 1000)
                    .sum::<u64>()
            )
        }
        "playlistinfo" | "playlistid" | "plchanges" | "plchangesposid" => {
            let p = engine.player.lock().await;
            let (start, end) = match args.get(1) {
                // Every song is reported as changed, whatever version is given.
                Some(text) if command.starts_with("playlist") => {
                    queue_range(&p.queue, text, command == "playlistid")?
                }
                _ => (0, p.queue.entries.len()),
            };
            let entries = p
                .queue
                .entries
                .iter()
                .enumerate()
                .skip(start)
                .take(end.saturating_sub(start));
            let mut reply = String::with_capacity(entries.len().min(4096) * 256);
            for (i, entry) in entries {
                if command == "plchangesposid" {
                    writeln!(reply, "cpos: {i}\nId: {}", entry.id).unwrap();
                } else {
                    append_song(&mut reply, entry, Some(i));
                }
            }
            reply
        }
        "add" | "addid" => {
            let tracks = engine.catalog.resolve(arg(args, 1)?).await?;
            ensure!(
                command != "addid" || !tracks.is_empty(),
                "no playable tracks"
            );
            let ids = engine
                .edit_queue(|queue| {
                    let position = args
                        .get(2)
                        .map(|v| queue.position(v))
                        .transpose()?
                        .unwrap_or(queue.entries.len());
                    queue.add(tracks, position)
                })
                .await?;
            if command == "addid" {
                format!("Id: {}\n", ids.first().context("no playable tracks")?)
            } else {
                String::new()
            }
        }
        "clear" => {
            engine.clear_queue().await;
            String::new()
        }
        "delete" | "deleteid" => {
            engine
                .edit_queue(|queue| {
                    let (a, b) = queue_range(queue, arg(args, 1)?, command == "deleteid")?;
                    queue.delete(a, b)
                })
                .await?;
            String::new()
        }
        "move" | "moveid" => {
            engine
                .edit_queue(|queue| {
                    let (a, b) = queue_range(queue, arg(args, 1)?, command == "moveid")?;
                    queue.move_range(a, b, arg(args, 2)?)
                })
                .await?;
            String::new()
        }
        "shuffle" => {
            engine
                .edit_queue(|queue| {
                    let (a, b) = args
                        .get(1)
                        .map(|v| range(v, queue.entries.len()))
                        .transpose()?
                        .unwrap_or((0, queue.entries.len()));
                    ensure!(
                        a <= b && b <= queue.entries.len(),
                        InvalidArgument("invalid shuffle range")
                    );
                    use rand::seq::SliceRandom;
                    queue.entries[a..b].shuffle(&mut rand::rng());
                    queue.changed();
                    Ok(())
                })
                .await?;
            String::new()
        }
        "swap" | "swapid" => {
            engine
                .edit_queue(|queue| {
                    let a = queue_index(queue, arg(args, 1)?, command == "swapid")?;
                    let b = queue_index(queue, arg(args, 2)?, command == "swapid")?;
                    ensure!(
                        a < queue.entries.len() && b < queue.entries.len(),
                        InvalidArgument("queue index out of range")
                    );
                    queue.entries.swap(a, b);
                    queue.changed();
                    Ok(())
                })
                .await?;
            String::new()
        }
        _ => return Ok(None),
    };
    Ok(Some(text.into_bytes()))
}
