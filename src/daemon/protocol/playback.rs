//! Playback and its modes.
use super::{Command, on_one_line, song};
use crate::{
    daemon::{command_error::CommandError, engine::Engine},
    playback::Backend,
};
use anyhow::{Result, bail};

pub async fn current_song(engine: &Engine) -> String {
    let player = engine.player.lock().await;
    let queue = &player.queue;
    let index = queue.cursor();
    index.map_or_else(String::new, |i| song(&queue.entries[i], Some(i)))
}

/// Without an argument, playing and paused take turns.
pub async fn pause(engine: &Engine, args: &[String]) -> Result<()> {
    let paused = match args.get(1).map(String::as_str) {
        None => None,
        Some("0") => Some(false),
        Some("1") => Some(true),
        Some(_) => bail!(CommandError::argument("expected 0 or 1")),
    };
    engine.pause(paused).await
}

pub async fn set_mode(engine: &Engine, command: Command, value: &str) -> Result<()> {
    let mode = match value {
        "0" => 0,
        "1" => 1,
        "oneshot" if matches!(command, Command::Single | Command::Consume) => 2,
        _ => bail!(CommandError::argument("invalid playback mode")),
    };
    let mut player = engine.player.lock().await;
    match command {
        Command::Repeat => player.repeat = mode != 0,
        Command::Random => player.random = mode != 0,
        Command::Single => player.single = mode,
        _ => {
            player.queue.consume = mode != 0;
            player.queue.consume_oneshot = mode == 2;
        }
    }
    drop(player);
    engine.sync_pending().await;
    engine.mark_dirty();
    engine.changed(vec!["options"]);
    Ok(())
}

pub async fn status(engine: &Engine) -> String {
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
        s.push_str(&format!("error: {}\n", on_one_line(&error)));
    }
    s
}
