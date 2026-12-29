//! Starting songs, and what happens when they end. Except for `tick` and
//! `audio_event`, the caller holds `control`.
use super::{
    CHECK_OVERLAP, Engine, PlayTarget, START_TIMEOUT,
    player::{LeftSong, Phase, Source},
};
use crate::{
    daemon::{Subsystem, options::Mode},
    playback::{AudioEvent, Backend, Direction},
};
use anyhow::{Context, Result};
use std::{
    sync::{Arc, atomic::Ordering::Relaxed},
    time::Instant,
};

/// How many milliseconds before its end a song learns what follows. The longest
/// overlap is 12 seconds.
const OVERLAP_LEAD: u64 = 25_000;

impl Engine {
    /// Play a song from a position in milliseconds. The last one fades out for some
    /// seconds.
    pub(in crate::daemon) async fn start(
        &self,
        target: PlayTarget,
        position: u64,
        crossfade: u8,
    ) -> Result<()> {
        let entry = {
            let queue = &self.player.lock().await.queue;
            let entry = queue.entries.get(target.index(queue)?);
            entry.context("the queue has no such position")?.clone()
        };
        let uri = entry.track.uri.as_deref();
        let uri = uri.context("this song cannot be played")?;
        let source = Source {
            backend: Backend::for_uri(uri)?,
            request: self.requests.fetch_add(1, Relaxed) + 1,
        };
        let is_demo = self.catalog.account.is_demo();

        self.gx.playback_taken_over();
        let left = {
            let mut player = self.player.lock().await;
            if player.phase == Phase::Stopped {
                player.shuffle = None;
            } else if matches!(target, PlayTarget::Shuffled(_))
                && let Some(shuffle) = &mut player.shuffle
            {
                shuffle.advance_cycle();
            }
            let resumed = position > 0 && player.queue.current == Some(entry.id);
            let left = if resumed { None } else { player.leave_song() };
            player.queue.current = Some(entry.id);
            player.pause_requested = false;
            player.phase = if is_demo {
                Phase::Playing
            } else {
                Phase::loading()
            };
            player.set_position(position);
            player.error.clear();
            player.source = Some(source);
            left
        };
        let started = if is_demo {
            Ok(())
        } else {
            self.start_audio(source, uri, position, crossfade).await
        };
        self.heard(left);
        if let Err(error) = started {
            self.fail(format!("{error:#}")).await;
            return Err(error);
        }
        self.player.lock().await.plan();
        self.changed([Subsystem::Player]);
        Ok(())
    }

    async fn start_audio(
        &self,
        source: Source,
        uri: &str,
        position: u64,
        crossfade: u8,
    ) -> Result<()> {
        let Source { backend, request } = source;
        let settings = self.catalog.settings.lock().player.clone();
        if backend == Backend::Mpd {
            let directory = self.catalog.local.music_directory().await;
            let play = self
                .audio
                .play_local(&settings, directory, uri, request, position, crossfade);
            play.await
        } else {
            self.audio
                .play_soloist(&settings, uri, request, position)
                .await
        }
    }

    fn heard(&self, song: Option<LeftSong>) {
        if let Some(song) = song {
            self.gx.listened(&song.track, song.position, song.skipped);
        }
    }

    pub(super) async fn stop_playing(&self) {
        let left = {
            let mut player = self.player.lock().await;
            let left = player.leave_song();
            player.release(Phase::Stopped);
            player.set_position(0);
            player.pending_ids.clear();
            left
        };
        self.heard(left);
        self.audio.stop().await;
        self.changed([Subsystem::Player]);
    }

    pub(super) async fn fail(&self, error: String) {
        self.stop_playing().await;
        let current = {
            let mut player = self.player.lock().await;
            player.error = error;
            player.queue.current
        };
        self.gx.song_failed(current);
        self.changed([Subsystem::Player]);
    }

    pub(super) async fn change_song(&self, direction: Direction, crossfade: u8) -> Result<()> {
        let (next, old) = {
            let mut player = self.player.lock().await;
            let next = match direction {
                Direction::Next => player.next_target(),
                Direction::Previous => Some(player.previous_target()),
            };
            (next, player.queue.current)
        };
        if let Some(target) = next {
            self.start(target, 0, crossfade).await?;
        } else {
            self.stop_playing().await;
            self.gx.queue_ended();
        }
        if direction == Direction::Next {
            self.consume(old).await;
        }
        Ok(())
    }

    /// Continue after a song that has ended, or will soon.
    pub(super) async fn finish_song(&self, crossfade: u8) -> Result<()> {
        let (single, repeat, index, current) = {
            let player = self.player.lock().await;
            let index = player.queue.cursor().unwrap_or(0);
            (player.single, player.repeat, index, player.queue.current)
        };
        let result = if single == Mode::Off {
            self.change_song(Direction::Next, crossfade).await
        } else if repeat {
            self.start(PlayTarget::Position(index), 0, crossfade).await
        } else {
            self.stop_playing().await;
            if single == Mode::Oneshot {
                self.player.lock().await.single = Mode::Off;
                self.changed([Subsystem::Options]);
            }
            self.consume(current).await;
            Ok(())
        };
        if let Err(error) = &result {
            log::warn!("the next song does not play: {error:#}");
            self.fail(format!("{error:#}")).await;
        }
        result
    }

    /// Remove a song that has been played, if the user wants that.
    async fn consume(&self, played: Option<u32>) {
        let consumed = {
            let mut player = self.player.lock().await;
            let left = player.phase == Phase::Stopped || player.queue.current != played;
            left && player.queue.consume_finished(played)
        };
        if consumed {
            self.queue_changed().await;
            self.changed([Subsystem::Options]);
        }
    }

    /// What happened to a song that plays or loads.
    pub async fn audio_event(&self, request: u64, event: AudioEvent) {
        let _control = match event {
            AudioEvent::Ended | AudioEvent::Error(_) => Some(self.control.lock().await),
            _ => None,
        };
        let mut player = self.player.lock().await;
        let Some(source) = player.source.filter(|source| source.request == request) else {
            return;
        };
        match event {
            AudioEvent::Position(position) => {
                player.set_position(position);
                return;
            }
            // Some players only say once that a song has started, so remember it.
            AudioEvent::State { playing: true, .. } if player.pause_requested => {
                if player.phase.is_loading() {
                    player.phase = Phase::Paused;
                }
            }
            AudioEvent::State { position, playing } => {
                player.set_position(position);
                if playing
                    && player.phase.is_loading()
                    && let Some(entry) = player.queue.entry()
                {
                    let (catalog, song) = (Arc::clone(&self.catalog), entry.track.clone());
                    tokio::task::spawn_blocking(move || catalog.account.record(&song));
                }
                player.phase = if playing {
                    Phase::Playing
                } else {
                    Phase::Paused
                };
            }
            // Resuming loads our song again, and not what the other device plays.
            AudioEvent::TakenOver(position) => {
                player.set_position(position);
                player.release(Phase::Paused);
                self.audio.release();
            }
            AudioEvent::Ended => {
                if player.phase != Phase::Stopped && !player.phase.is_loading() {
                    drop(player);
                    let _ = self.finish_song(0).await;
                }
                return;
            }
            AudioEvent::Error(error) => {
                drop(player);
                let name = match source.backend {
                    Backend::Spotify => "Spotify",
                    Backend::Mpd => "Local audio",
                };
                self.fail(format!("{name}: {error}")).await;
                return;
            }
        }
        drop(player);
        self.changed([Subsystem::Player]);
    }

    /// Look now and then for what nobody announces.
    pub async fn tick(&self) {
        let notice = self.catalog.notice();
        if *self.announced_notice.lock() != notice {
            *self.announced_notice.lock() = notice;
            self.changed([Subsystem::Player]);
        }
        let _control = self.control.lock().await;
        self.reload_settings().await;
        let (ended, failed) = {
            let player = self.player.lock().await;
            let ended = player.phase == Phase::Playing && player.position() >= player.duration();
            let since = player.phase.loading_since();
            let failed = !player.pause_requested
                && since.is_some_and(|since| since.elapsed() > START_TIMEOUT);
            (ended, failed)
        };
        let crossfade = self.catalog.settings.lock().crossfade;
        if failed {
            let seconds = START_TIMEOUT.as_secs();
            let error = format!(
                "The song did not start within {seconds} seconds. Play it again or check rspc doctor."
            );
            self.fail(error).await;
        } else if self.catalog.account.is_demo() {
            if ended {
                let _ = self.finish_song(0).await;
            }
        } else if crossfade > 0 && self.should_crossfade(crossfade).await {
            let _ = self.finish_song(crossfade).await;
        }
    }

    /// The Spotify song that ends soon, and the one that follows it.
    async fn spotify_ending(&self) -> Option<(u64, String)> {
        let player = self.player.lock().await;
        let source = player.source?;
        let ends =
            player.phase == Phase::Playing && player.position() + OVERLAP_LEAD >= player.duration();
        let next = player.next_uri()?;
        let both = source.backend == Backend::Spotify && next.starts_with("spotify:track:");
        (ends && both).then_some((source.request, next))
    }

    /// If songs overlap on the Spotify account, it has to know the next one early.
    /// Otherwise it fades into a suggestion of its own.
    pub async fn prepare_overlap(&self) {
        let Some(ending) = self.spotify_ending().await else {
            return;
        };
        let known = *self.overlap.lock();
        let overlaps = match known.filter(|(_, at)| at.elapsed() < CHECK_OVERLAP) {
            Some((overlaps, _)) => overlaps,
            None => {
                let length = async { self.catalog.account.client().await?.crossfade().await };
                let length = length.await.unwrap_or_else(|error| {
                    log::warn!("could not ask Spotify whether songs overlap: {error:#}");
                    0
                });
                *self.overlap.lock() = Some((length > 0, Instant::now()));
                length > 0
            }
        };
        let _control = self.control.lock().await;
        // The queue may have changed since.
        if overlaps && self.spotify_ending().await.as_ref() == Some(&ending) {
            let (request, next) = ending;
            if let Err(error) = self.audio.queue_next(request, &next).await {
                log::warn!("songs do not overlap: {error:#}");
            }
        }
    }

    /// Only local songs can overlap here, because Soloist has its own output.
    pub(super) async fn should_crossfade(&self, seconds: u8) -> bool {
        let player = self.player.lock().await;
        let (duration, fade) = (player.duration(), u64::from(seconds) * 1000);
        let is_local = |uri: String| matches!(Backend::for_uri(&uri), Ok(Backend::Mpd));
        player.phase == Phase::Playing
            && player.backend() == Some(Backend::Mpd)
            && duration > fade + 2000
            && player.position() >= duration - fade
            && player.next_uri().is_some_and(is_local)
    }
}
