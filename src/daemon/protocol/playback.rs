//! Playback, volume and playback modes.
use super::*;

pub(super) async fn run(
    engine: &Engine,
    command: &str,
    args: &[String],
) -> Result<Option<Vec<u8>>> {
    let text = match command {
        "status" => status(engine).await,
        "getvol" => format!("volume: {}\n", engine.playback().await.volume),
        "currentsong" => {
            let p = engine.player.lock().await;
            p.queue
                .cursor()
                .map(|i| song(&p.queue.entries[i], Some(i)))
                .unwrap_or_default()
        }
        "play" | "playid" => {
            if command == "play" && args.len() == 1 {
                engine.pause(Some(false)).await?;
                return Ok(Some(Vec::new()));
            }
            if command == "playid" {
                engine.play_id(arg(args, 1)?.parse()?).await?;
            } else {
                engine.play(arg(args, 1)?.parse()?).await?;
            }
            String::new()
        }
        "pause" => {
            let paused = match args.get(1).map(String::as_str) {
                None => None,
                Some("0") => Some(false),
                Some("1") => Some(true),
                Some(_) => bail!(InvalidArgument("expected 0 or 1")),
            };
            engine.pause(paused).await?;
            String::new()
        }
        "stop" => {
            engine.stop().await;
            String::new()
        }
        "next" | "previous" => {
            engine.next(command == "previous").await?;
            String::new()
        }
        "seekcur" => {
            let value = arg(args, 1)?;
            engine
                .seek(
                    value.parse()?,
                    value.starts_with('+') || value.starts_with('-'),
                )
                .await?;
            String::new()
        }
        "seek" | "seekid" => {
            let seconds = arg(args, 2)?.parse()?;
            if command == "seekid" {
                engine.seek_id(arg(args, 1)?.parse()?, seconds).await?;
            } else {
                engine
                    .seek_position(arg(args, 1)?.parse()?, seconds)
                    .await?;
            }
            String::new()
        }
        "setvol" | "volume" => {
            engine
                .volume(arg(args, 1)?.parse()?, command == "volume")
                .await;
            String::new()
        }
        "repeat" | "random" | "single" | "consume" => {
            let mode = match arg(args, 1)? {
                "0" => 0,
                "1" => 1,
                "oneshot" if matches!(command, "single" | "consume") => 2,
                _ => bail!(InvalidArgument("invalid playback mode")),
            };
            {
                let mut p = engine.player.lock().await;
                match command {
                    "repeat" => p.repeat = mode != 0,
                    "random" => p.random = mode != 0,
                    "single" => p.single = mode,
                    "consume" => {
                        p.queue.consume = mode != 0;
                        p.queue.consume_oneshot = mode == 2;
                    }
                    _ => unreachable!(),
                }
            }
            engine.sync_pending().await;
            engine.mark_dirty();
            engine.changed(vec!["options"]);
            String::new()
        }
        "crossfade" => {
            let seconds: u32 = arg(args, 1)?.parse()?;
            engine.set_crossfade(u8::try_from(seconds).unwrap_or(u8::MAX));
            String::new()
        }
        "clearerror" => {
            engine.clear_error().await;
            String::new()
        }
        _ => return Ok(None),
    };
    Ok(Some(text.into_bytes()))
}

async fn status(engine: &Engine) -> String {
    let format = engine.local_format();
    let p = engine.player.lock().await;
    let state = p.playback();
    let mode = if state.stopped {
        "stop"
    } else if state.playing {
        "play"
    } else {
        "pause"
    };
    let single = if p.single == 2 {
        "oneshot".into()
    } else {
        p.single.to_string()
    };
    let mut s = format!(
        "partition: default\nvolume: {}\nrepeat: {}\nrandom: {}\nsingle: {}\nconsume: {}\nplaylist: {}\nplaylistlength: {}\nstate: {mode}\nelapsed: {:.3}\nduration: {:.3}\n",
        state.volume,
        u8::from(p.repeat),
        u8::from(p.random),
        single,
        if p.queue.consume_oneshot {
            "oneshot".to_owned()
        } else {
            u8::from(p.queue.consume).to_string()
        },
        p.queue.version,
        p.queue.entries.len(),
        state.position_ms as f64 / 1000.0,
        state.entry.as_ref().map_or(0, |e| e.track.duration_ms) as f64 / 1000.0
    );
    if let Some(seconds) = engine.crossfade().filter(|seconds| *seconds > 0) {
        s.push_str(&format!("xfade: {seconds}\n"));
    }
    if let Some(i) = p.queue.cursor() {
        s.push_str(&format!("song: {i}\nsongid: {}\n", p.queue.entries[i].id));
        if let Some(index) = p.next_song_position(i)
            && let Some(next) = p.queue.entries.get(index)
        {
            s.push_str(&format!("nextsong: {index}\nnextsongid: {}\n", next.id));
        }
    }
    if !state.stopped && matches!(p.backend, Some(Backend::Mpd)) {
        s.push_str(&format);
    }
    let error = Some(state.error)
        .filter(|error| !error.is_empty())
        .or_else(|| engine.catalog.notice());
    if let Some(error) = error {
        s.push_str(&format!("error: {}\n", clean(&error)));
    }
    s
}
