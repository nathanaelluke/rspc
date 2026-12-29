//! Playback and its modes.
use super::{Command, TagTypes, reply::push_song};
use crate::{
    daemon::{command_error::CommandError, engine::Engine, options::Mode},
    fields::Fields,
};
use anyhow::{Result, bail};

pub async fn current_song(engine: &Engine, tags: TagTypes) -> String {
    let player = engine.player.lock().await;
    let queue = &player.queue;
    let mut reply = String::new();
    if let Some(i) = queue.cursor() {
        push_song(&mut reply, &queue.entries[i], Some(i), tags);
    }
    reply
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
        "0" => Mode::Off,
        "1" => Mode::On,
        "oneshot" if matches!(command, Command::Single | Command::Consume) => Mode::Oneshot,
        _ => bail!(CommandError::argument("invalid playback mode")),
    };
    let _control = engine.control.lock().await;
    let (changed, consume_changed) = {
        let mut player = engine.player.lock().await;
        match command {
            Command::Repeat => {
                let next = mode == Mode::On;
                let changed = player.repeat != next;
                player.repeat = next;
                (changed, false)
            }
            Command::Random => {
                let next = mode == Mode::On;
                let changed = player.random != next;
                player.random = next;
                (changed, false)
            }
            Command::Single => {
                let changed = player.single != mode;
                player.single = mode;
                (changed, false)
            }
            _ => {
                let changed = player.queue.consume != mode;
                player.queue.consume = mode;
                (changed, changed)
            }
        }
    };
    if changed {
        engine.sync_pending().await;
        engine.modes_changed(consume_changed);
    }
    Ok(())
}

pub async fn status(engine: &Engine) -> String {
    let format = engine.audio_format();
    let player = engine.player.lock().await;
    let queue = &player.queue;
    let playback = player.playback();
    let state = match (playback.stopped, playback.playing) {
        (true, _) => "stop",
        (false, true) => "play",
        (false, false) => "pause",
    };
    let seconds = |ms: u64| format!("{:.3}", ms as f64 / 1000.0);
    let song = playback.entry.as_ref().map(|entry| &entry.track);

    let mut reply = Fields::default();
    reply.add("partition", "default");
    reply.add("volume", playback.volume);
    reply.add("repeat", u8::from(player.repeat));
    reply.add("random", u8::from(player.random));
    reply.add("single", player.single);
    reply.add("consume", queue.consume);
    reply.add("playlist", queue.version);
    reply.add("playlistlength", queue.entries.len());
    reply.add("state", state);
    reply.add("elapsed", seconds(playback.position_ms));
    reply.add("duration", seconds(song.map_or(0, |song| song.duration_ms)));
    if let Some(overlap) = engine.crossfade().filter(|seconds| *seconds > 0) {
        reply.add("xfade", overlap);
    }
    if let Some(job) = engine.catalog.local.updating_db() {
        reply.add("updating_db", job);
    }
    if let Some(index) = queue.cursor() {
        reply.add("song", index);
        reply.add("songid", queue.entries[index].id);
        let next = player.next_song_position(index);
        if let Some((index, next)) = next.and_then(|index| Some((index, queue.entries.get(index)?)))
        {
            reply.add("nextsong", index);
            reply.add("nextsongid", next.id);
        }
    }
    if !playback.stopped && !format.is_empty() {
        reply.extend(&format);
    }
    let error = Some(playback.error).filter(|error| !error.is_empty());
    if let Some(error) = error.or_else(|| engine.catalog.notice()) {
        reply.add("error", error);
    }
    reply.into_text()
}
