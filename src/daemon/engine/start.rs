//! Track startup through the unified in-process audio engine.
use super::{
    Engine, PlayTarget,
    player::{Phase, Source},
};
use crate::{
    daemon::{Subsystem, queue::POSITION_OUT_OF_RANGE},
    playback::Backend,
};
use anyhow::{Context, Result};
use std::sync::atomic::Ordering;

impl Engine {
    /// Start playback of `target` at `position_ms` with an immediate cut. Caller holds `control`.
    pub(in crate::daemon) async fn start(
        &self,
        target: PlayTarget,
        position_ms: u64,
    ) -> Result<()> {
        self.start_inner(target, position_ms, None).await
    }

    /// Start playback of `target` from 0 ms, crossfading from the outgoing track over `seconds`.
    pub(in crate::daemon) async fn start_crossfade(
        &self,
        target: PlayTarget,
        seconds: u8,
    ) -> Result<()> {
        self.start_inner(target, 0, (seconds > 0).then_some(seconds))
            .await
    }

    async fn start_inner(
        &self,
        target: PlayTarget,
        position_ms: u64,
        crossfade: Option<u8>,
    ) -> Result<()> {
        let entry = {
            let queue = &self.player.lock().await.queue;
            let entry = queue.entries.get(target.index(queue)?);
            entry.context(POSITION_OUT_OF_RANGE)?.clone()
        };
        let uri = entry
            .track
            .uri
            .as_deref()
            .context("this song cannot be played")?;
        let backend = Backend::for_uri(uri)?;
        let silent = self.catalog.account.is_demo();
        let request = (!silent).then(|| self.request.fetch_add(1, Ordering::Relaxed) + 1);

        self.gx.playback_taken_over();
        let (left, volume) = {
            let mut p = self.player.lock().await;
            if p.is_stopped() {
                p.shuffle = None;
            } else if matches!(target, PlayTarget::Shuffled(_))
                && let Some(shuffle) = &mut p.shuffle
            {
                shuffle.advance_cycle();
            }
            let resumed = position_ms > 0 && p.queue.current == Some(entry.id);
            let left = if resumed { None } else { p.leave_song() };
            p.queue.current = Some(entry.id);
            p.pause_requested = false;
            p.phase = if silent {
                Phase::Playing
            } else {
                Phase::loading()
            };
            p.set_position(position_ms);
            p.error.clear();
            p.source = Source::Rspc { backend, request };
            (left, p.volume)
        };
        self.mark_dirty();

        let result = if let Some(req) = request {
            self.start_audio(backend, uri, req, position_ms, crossfade, volume)
                .await
        } else {
            Ok(())
        };

        self.record_listening(left);
        if let Err(error) = result {
            self.fail(format!("{error:#}")).await;
            return Err(error);
        }
        self.sync_pending().await;
        if backend == Backend::Spotify && !silent {
            self.preload_next_spotify().await;
        }
        self.changed([Subsystem::Player]);
        Ok(())
    }

    async fn start_audio(
        &self,
        backend: Backend,
        uri: &str,
        req: u64,
        position_ms: u64,
        crossfade: Option<u8>,
        volume: u8,
    ) -> Result<()> {
        let audio = self.audio(volume)?;
        match backend {
            Backend::Spotify => {
                let settings = self.catalog.settings.lock().player.clone();
                if crate::audio::AudioEngine::use_soloist(&settings) {
                    audio
                        .play_spotify_soloist(&settings, uri, req, position_ms)
                        .await
                } else {
                    let session = crate::spotify::connection::playback_session().await?;
                    audio
                        .play_spotify_librespot(
                            session,
                            &settings,
                            uri,
                            req,
                            position_ms,
                            crossfade,
                        )
                        .await
                }
            }
            Backend::Mpd => {
                let music_dir = self.catalog.local.music_directory().await;
                let normalization = self.catalog.settings.lock().player.normalization;
                audio
                    .play_local(uri, req, position_ms, music_dir, crossfade, normalization)
                    .await
            }
        }
    }

    async fn preload_next_spotify(&self) {
        let next_uri = {
            let p = self.player.lock().await;
            p.queue
                .cursor()
                .and_then(|idx| p.next_song_position(idx))
                .and_then(|idx| p.queue.entries.get(idx))
                .and_then(|entry| entry.track.uri.clone())
                .filter(|uri| uri.starts_with("spotify:track:"))
        };
        if let (Some(uri), Some(audio)) = (next_uri, self.audio.lock().as_ref()) {
            audio.preload_spotify(&uri);
        }
    }
}
