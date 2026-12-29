//! Engine queue mutations, background tick, session persistence, live auth reload, and diagnostics.
use super::{
    Direction, Engine, PlayTarget, START_TIMEOUT,
    player::{LeftSong, Phase},
};
use crate::{
    daemon::{
        Subsystem,
        options::{self, Mode},
        queue::Queue,
    },
    fields::Fields,
    playback::Backend,
};
use anyhow::{Context, Result};
use std::sync::{Arc, atomic::Ordering};

impl Engine {
    pub(super) async fn consume(&self, played: Option<u32>) {
        let (consumed, mode_changed) = {
            let mut p = self.player.lock().await;
            let mode = p.queue.consume;
            let left = p.is_stopped() || p.queue.current != played;
            let consumed = left && p.queue.consume_finished(played);
            (consumed, mode != p.queue.consume)
        };
        if consumed {
            self.queue_changed().await;
        }
        if mode_changed {
            self.modes_changed(consumed);
        }
    }

    pub fn modes_changed(&self, queue_dirty: bool) {
        if queue_dirty {
            self.mark_dirty();
        } else {
            self.saved.options_changed.store(true, Ordering::Relaxed);
        }
        self.changed([Subsystem::Options]);
    }

    pub async fn clear_queue(&self) {
        let _control = self.control.lock().await;
        self.gx.queue_cleared();
        self.stop_playing().await;
        {
            let mut player = self.player.lock().await;
            player.queue.entries.clear();
            player.queue.current = None;
            player.queue.changed();
        }
        self.queue_changed().await;
    }

    pub async fn edit_queue<T>(&self, edit: impl FnOnce(&mut Queue) -> Result<T>) -> Result<T> {
        let _control = self.control.lock().await;
        let (value, replaced, replacement, paused, left) = {
            let mut p = self.player.lock().await;
            let old = p.queue.current;
            let old_playback = p.playback();
            let old_left = (!p.is_stopped() && !p.is_loading()).then(|| {
                old_playback.entry.map(|entry| LeftSong {
                    track: entry.track,
                    position_ms: old_playback.position_ms,
                    skipped: false,
                })
            });
            let value = edit(&mut p.queue)?;
            let selected = old != p.queue.current;
            if selected {
                self.changed([Subsystem::Player]);
            }
            let replaced = selected && !p.is_stopped();
            let paused = p.phase == Phase::Paused || p.pause_requested;
            let (replacement, left) = if replaced {
                let target = p.replacement();
                p.queue.current = target
                    .as_ref()
                    .and_then(|target| target.index(&p.queue).ok())
                    .map(|index| p.queue.entries[index].id);
                p.song_left = true;
                (target, old_left.flatten())
            } else {
                (None, None)
            };
            (value, replaced, replacement, paused, left)
        };
        self.record_listening(left);
        let transition = if replaced {
            match replacement {
                Some(_) if paused => {
                    self.stop_playing().await;
                    self.player.lock().await.phase = Phase::Paused;
                    self.changed([Subsystem::Player]);
                    Ok(())
                }
                Some(target) => self.start(target, 0).await,
                None => {
                    self.stop_playing().await;
                    self.gx.queue_ended();
                    Ok(())
                }
            }
        } else {
            Ok(())
        };
        if let Err(error) = &transition {
            self.fail(format!("{error:#}")).await;
        }
        self.queue_changed().await;
        transition?;
        Ok(value)
    }

    pub async fn queue_changed(&self) {
        self.sync_pending().await;
        self.mark_dirty();
        self.changed([Subsystem::Playlist]);
    }

    pub(super) async fn finish_queue(&self) -> Result<()> {
        self.finish_queue_with(None).await
    }

    pub(super) async fn finish_queue_with(&self, crossfade: Option<u8>) -> Result<()> {
        let (single, repeat, index, current) = {
            let p = self.player.lock().await;
            (
                p.single,
                p.repeat,
                p.queue.cursor().unwrap_or(0),
                p.queue.current,
            )
        };
        if single == Mode::Off {
            return self.change_song_with(Direction::Next, crossfade).await;
        }
        if repeat {
            return match crossfade {
                Some(secs) if secs > 0 => {
                    self.start_crossfade(PlayTarget::Position(index), secs)
                        .await
                }
                _ => self.start(PlayTarget::Position(index), 0).await,
            };
        }
        self.stop_playing().await;
        if single == Mode::Oneshot {
            self.player.lock().await.single = Mode::Off;
            self.modes_changed(false);
        }
        self.consume(current).await;
        Ok(())
    }

    pub async fn flush(&self) -> Result<()> {
        let gx = self.gx.flush().await;
        if self.saved.queue_changed.swap(false, Ordering::Relaxed) {
            let queue = self.player.lock().await.queue.clone();
            let path = self.saved.queue_path.clone();
            let result = tokio::task::spawn_blocking(move || queue.save(&path))
                .await
                .context("the queue could not be saved")
                .and_then(|result| result);
            if result.is_err() {
                self.saved.queue_changed.store(true, Ordering::Relaxed);
            }
            result?;
        }
        if self.saved.options_changed.swap(false, Ordering::Relaxed) {
            let options = self.player.lock().await.options();
            if *self.saved.options.lock() != options {
                let path = options::path(&self.saved.queue_path);
                let latest = options.clone();
                let result = tokio::task::spawn_blocking(move || latest.save(&path))
                    .await
                    .context("the playback settings could not be saved")
                    .and_then(|result| result);
                if result.is_err() {
                    self.saved.options_changed.store(true, Ordering::Relaxed);
                }
                result?;
                *self.saved.options.lock() = options;
            }
        }
        gx
    }

    pub(super) fn record_listening(&self, left: Option<LeftSong>) {
        if let Some(song) = left {
            self.gx
                .listened(&song.track, song.position_ms, song.skipped);
        }
    }

    pub(super) fn record_play(&self, track: crate::model::TrackInfo) {
        let catalog = Arc::clone(&self.catalog);
        tokio::task::spawn_blocking(move || catalog.account.record(&track));
    }

    fn announce_notice(&self) {
        let notice = self.catalog.notice();
        let mut announced = self.announced_notice.lock();
        if *announced != notice {
            *announced = notice;
            self.changed([Subsystem::Player]);
        }
    }

    pub async fn tick(&self) -> Result<()> {
        self.announce_notice();
        let crossfade = self.crossfade();
        let config_crossfade = self.catalog.settings.lock().crossfade;
        match self.catalog.reload_settings().await {
            Ok(changes) => {
                if changes.rules || changes.mpd {
                    self.changed([Subsystem::StoredPlaylist]);
                }
                if changes.player {
                    let player_settings = self.catalog.settings.lock().player.clone();
                    self.catalog
                        .account
                        .set_audio_cache_mb(player_settings.cache_size_mb);
                    let audio = self.audio.lock().clone();
                    if let Some(audio) = audio {
                        let playing = self.playback().await.playing;
                        audio.apply_player_settings(&player_settings, playing).await;
                    }
                    self.changed([Subsystem::Player, Subsystem::Output]);
                }
            }
            Err(error) => log::warn!("{error:#}"),
        }
        if self.catalog.settings.lock().crossfade != config_crossfade {
            self.has_crossfade_override.store(false, Ordering::Relaxed);
        }
        let next_crossfade = self.crossfade();
        if let Some(audio) = self.audio.lock().as_ref() {
            audio.set_crossfade(next_crossfade.unwrap_or(0));
        }
        if next_crossfade != crossfade {
            self.changed([Subsystem::Options]);
        }
        self.gx.configure(self.catalog.settings.lock().gx);
        if self.catalog.account.is_demo() {
            let _control = self.control.lock().await;
            let s = self.playback().await;
            if s.playing
                && s.entry
                    .is_some_and(|e| s.position_ms >= e.track.duration_ms)
                && let Err(error) = self.finish_queue().await
            {
                self.fail(format!("{error:#}")).await;
                return Err(error);
            }
        } else {
            if let Some(seconds) = next_crossfade.filter(|&n| n > 0) {
                // Decide and start under the same control lock. A skip or edit can
                // change both the incoming track and its playback backend.
                let _control = self.control.lock().await;
                if self.crossfade_due(seconds).await {
                    if let Err(error) = self.finish_queue_with(Some(seconds)).await {
                        self.fail(format!("{error:#}")).await;
                        return Err(error);
                    }
                    return Ok(());
                }
            }
            let loading = self.player.lock().await.startup_since();
            if loading.is_none() {
                return Ok(());
            }
            let _control = self.control.lock().await;
            let loading = self.player.lock().await.startup_since();
            if loading.is_some_and(|at| at.elapsed() > START_TIMEOUT) {
                self.fail(format!(
                    "The song did not start within {} seconds. Play it again or check rspc doctor.",
                    START_TIMEOUT.as_secs()
                ))
                .await;
            }
        }
        Ok(())
    }

    pub(super) async fn crossfade_due(&self, seconds: u8) -> bool {
        let next = {
            let p = self.player.lock().await;
            if p.phase != Phase::Playing {
                return false;
            }
            let Some(index) = p.queue.cursor() else {
                return false;
            };
            let duration = p.queue.entries[index].track.duration_ms;
            let fade_ms = u64::from(seconds) * 1000;
            if duration <= fade_ms + 2000 || p.playback().position_ms < duration - fade_ms {
                return false;
            }
            p.next_song_position(index)
                .and_then(|idx| p.queue.entries.get(idx))
                .and_then(|entry| entry.track.uri.as_deref())
                .and_then(|uri| Backend::for_uri(uri).ok())
        };
        // Soloist owns its output. Both ends of a fade must use our mixer.
        if self
            .audio
            .lock()
            .as_ref()
            .is_some_and(|audio| !audio.supports_mixer_crossfade())
        {
            return false;
        }
        match next {
            Some(Backend::Mpd) => true,
            Some(Backend::Spotify) => {
                let settings = self.catalog.settings.lock().player.clone();
                !crate::audio::AudioEngine::use_soloist(&settings)
            }
            None => false,
        }
    }

    pub async fn outputs(&self) -> Vec<crate::audio::sink::OutputDevice> {
        let audio = self.audio.lock().clone();
        if let Some(audio) = audio {
            return audio.outputs().await;
        }
        let active = self.catalog.settings.lock().player.audio_device.clone();
        let force_null = self.catalog.account.is_demo();
        if force_null {
            return crate::audio::sink::enumerate_outputs(active.as_deref(), true);
        }
        tokio::task::spawn_blocking(move || {
            crate::audio::sink::enumerate_outputs(active.as_deref(), false)
        })
        .await
        .unwrap_or_else(|_| crate::audio::sink::enumerate_outputs(None, true))
    }

    pub async fn set_output(&self, id: u32, enable: Option<bool>) -> Result<()> {
        let volume = self.playback().await.volume;
        let audio = self.audio(volume)?;
        let Some(next_device) = audio.select_output(id, enable).await else {
            return Err(crate::daemon::command_error::CommandError::not_found(
                "No such audio output",
            )
            .into());
        };
        let player_settings = {
            let mut settings = self.catalog.settings.lock();
            settings.player.audio_device = next_device;
            settings.player.clone()
        };
        let playing = self.playback().await.playing;
        audio.apply_player_settings(&player_settings, playing).await;
        self.changed([Subsystem::Output]);
        Ok(())
    }

    pub async fn shutdown_audio(&self) {
        let audio = self.audio.lock().take();
        if let Some(audio) = audio {
            audio.shutdown().await;
        }
    }

    /// Apply a live Spotify login or logout without restarting the daemon.
    pub async fn reload_auth(&self) {
        if self.catalog.account.is_demo() {
            return;
        }
        let _control = self.control.lock().await;
        let playing_spotify = self.player.lock().await.backend() == Some(Backend::Spotify);
        if playing_spotify {
            self.stop_playing().await;
        }
        let audio = self.audio.lock().clone();
        if let Some(audio) = audio {
            audio.reset_spotify().await;
        }
        self.catalog.account.reset_session().await;
        let next_dir = crate::daemon::catalog::directory();
        self.catalog.reload_auth(Some(next_dir)).await;
        self.gx.reload();
        self.changed([
            Subsystem::Database,
            Subsystem::StoredPlaylist,
            Subsystem::Player,
        ]);
    }

    pub fn watch_local(&self) {
        self.catalog.local.watch(self.tx.clone());
    }

    pub async fn diagnostics(&self) -> String {
        let mut fields = Fields::default();
        fields.add("engine", "rspc");
        fields.add("catalog_auth", self.catalog.account.auth_description());
        {
            let p = self.player.lock().await;
            let source = match p.backend() {
                Some(Backend::Spotify) => "spotify",
                Some(Backend::Mpd) => "mpd",
                None => "none",
            };
            fields.add("active_source", source);
            fields.add("player_request", p.request().unwrap_or(0));
            fields.add("loading", u8::from(p.is_loading()));
            fields.add("error", &p.error);
        }
        if let Some(audio) = self.audio.lock().as_ref() {
            audio.diagnostics(&mut fields);
        } else {
            fields.add(
                "audio_backend",
                if self.catalog.account.is_demo() {
                    "null"
                } else {
                    "idle"
                },
            );
            fields.add(
                "audio_device",
                self.catalog
                    .settings
                    .lock()
                    .player
                    .audio_device
                    .as_deref()
                    .unwrap_or("default"),
            );
            fields.add("crossfade_secs", self.crossfade().unwrap_or(0));
            let sp_backend =
                if crate::audio::AudioEngine::use_soloist(&self.catalog.settings.lock().player) {
                    "soloist_ready"
                } else {
                    "librespot_ready"
                };
            fields.add("spotify_playback", sp_backend);
        }
        let mpd_configured = !self.catalog.local.settings().address.is_empty();
        fields.add("mpd_configured", u8::from(mpd_configured));
        let mpd_connected = self.catalog.local.is_connected().await;
        fields.add("mpd_connected", u8::from(mpd_connected));
        crate::spotify::client::diagnostics(&mut fields);
        self.gx.diagnostics(&mut fields);
        fields.into_text()
    }
}
