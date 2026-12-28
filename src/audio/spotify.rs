//! In-process Spotify playback powered by `librespot-playback`.
use super::sink::{DrainOutcome, SharedMixer, SpotifySink, UnityVolume};
use crate::{
    config::{Normalization, PlayerSettings},
    playback::{AudioEvent, AudioUpdate, Backend},
};
use anyhow::{Context, Result};
use librespot_core::{SpotifyUri, session::Session};
use librespot_playback::{
    config::{Bitrate, NormalisationType, PlayerConfig},
    player::{Player, PlayerEvent},
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::mpsc;

pub struct SpotifyPlayback {
    player: Arc<Player>,
    session_id: String,
    generation: Arc<AtomicU64>,
    active_request: Arc<AtomicU64>,
    events: tokio::task::JoinHandle<()>,
}

impl SpotifyPlayback {
    pub fn new(
        session: Session,
        settings: &PlayerSettings,
        mixer: Arc<SharedMixer>,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Self {
        let mut config = PlayerConfig {
            bitrate: Bitrate::Bitrate320,
            gapless: true,
            position_update_interval: Some(std::time::Duration::from_millis(500)),
            ..PlayerConfig::default()
        };
        match settings.normalization {
            Some(Normalization::Off) => config.normalisation = false,
            Some(Normalization::Quiet) => {
                config.normalisation = true;
                config.normalisation_type = NormalisationType::Auto;
                config.normalisation_pregain_db = -3.0;
            }
            Some(Normalization::Normal) | None => {
                config.normalisation = true;
                config.normalisation_type = NormalisationType::Auto;
                config.normalisation_pregain_db = 0.0;
            }
            Some(Normalization::Loud) => {
                config.normalisation = true;
                config.normalisation_type = NormalisationType::Auto;
                config.normalisation_pregain_db = 3.0;
            }
        }

        let session_id = session.session_id();
        let generation = Arc::new(AtomicU64::new(mixer.generation()));
        let sink_mixer = Arc::clone(&mixer);
        let sink_gen = Arc::clone(&generation);
        let player = Player::new(config, session, Box::new(UnityVolume), move || {
            Box::new(SpotifySink::new(sink_mixer, sink_gen))
        });

        let active_request = Arc::new(AtomicU64::new(0));
        let mut channel = player.get_player_event_channel();
        let req_slot = Arc::clone(&active_request);
        let gen_slot = Arc::clone(&generation);
        let events = tokio::spawn(async move {
            while let Some(event) = channel.recv().await {
                let request = req_slot.load(Ordering::Acquire);
                if request == 0 {
                    continue;
                }
                match event {
                    PlayerEvent::Playing { position_ms, .. } => {
                        let pos = u64::from(position_ms).saturating_sub(mixer.buffered_ms());
                        if tx
                            .send(AudioUpdate {
                                backend: Backend::Spotify,
                                epoch: request,
                                event: AudioEvent::State {
                                    request,
                                    position: pos,
                                    playing: true,
                                },
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    PlayerEvent::Paused { position_ms, .. } => {
                        let pos = u64::from(position_ms).saturating_sub(mixer.buffered_ms());
                        if tx
                            .send(AudioUpdate {
                                backend: Backend::Spotify,
                                epoch: request,
                                event: AudioEvent::State {
                                    request,
                                    position: pos,
                                    playing: false,
                                },
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    PlayerEvent::PositionChanged { position_ms, .. }
                    | PlayerEvent::Seeked { position_ms, .. }
                    | PlayerEvent::PositionCorrection { position_ms, .. } => {
                        let pos = u64::from(position_ms).saturating_sub(mixer.buffered_ms());
                        if tx
                            .send(AudioUpdate {
                                backend: Backend::Spotify,
                                epoch: request,
                                event: AudioEvent::Position {
                                    request,
                                    position: pos,
                                },
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    PlayerEvent::EndOfTrack { .. } => {
                        // Wait for SharedMixer's buffered tail to finish playing
                        // before signaling Ended, so the last ~1.5s is not cut off.
                        let end_gen = gen_slot.load(Ordering::Acquire);
                        let drain_mixer = Arc::clone(&mixer);
                        let drain_tx = tx.clone();
                        let drain_req = Arc::clone(&req_slot);
                        tokio::spawn(async move {
                            let outcome = tokio::task::spawn_blocking(move || {
                                drain_mixer.wait_drained_until(end_gen, || false)
                            })
                            .await;
                            if matches!(outcome, Ok(DrainOutcome::Drained))
                                && drain_req.load(Ordering::Acquire) == request
                            {
                                let _ = drain_tx.send(AudioUpdate {
                                    backend: Backend::Spotify,
                                    epoch: request,
                                    event: AudioEvent::Ended { request },
                                });
                            }
                        });
                    }
                    PlayerEvent::Unavailable { .. } => {
                        req_slot.store(0, Ordering::Release);
                        if tx
                            .send(AudioUpdate {
                                backend: Backend::Spotify,
                                epoch: request,
                                event: AudioEvent::Error("Spotify track is unavailable".into()),
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });

        Self {
            player,
            session_id,
            generation,
            active_request,
            events,
        }
    }

    pub fn is_invalid(&self) -> bool {
        self.player.is_invalid()
    }

    pub fn same_session(&self, session: &Session) -> bool {
        !self.session_id.is_empty() && self.session_id == session.session_id()
    }

    pub fn load(&self, uri: &str, request: u64, generation: u64, position_ms: u64) -> Result<()> {
        let track_id =
            SpotifyUri::from_uri(uri).with_context(|| format!("invalid Spotify URI: {uri}"))?;
        self.generation.store(generation, Ordering::Release);
        self.active_request.store(request, Ordering::Release);
        self.player
            .load(track_id, true, position_ms.min(u32::MAX as u64) as u32);
        Ok(())
    }

    pub fn preload(&self, uri: &str) {
        if let Ok(track_id) = SpotifyUri::from_uri(uri) {
            self.player.preload(track_id);
        }
    }

    pub fn play(&self) {
        self.player.play();
    }

    pub fn pause(&self) {
        self.player.pause();
    }

    /// Stop emitting events while allowing remaining PCM to fade out smoothly.
    pub fn detach_for_fade(&self) {
        self.active_request.store(0, Ordering::Release);
    }

    pub fn stop(&self) {
        self.active_request.store(0, Ordering::Release);
        self.player.stop();
    }

    /// Update the mixer generation BEFORE seeking so post-seek audio packets
    /// are accepted by [`SharedMixer`].
    pub fn seek(&self, generation: u64, position_ms: u64) {
        self.generation.store(generation, Ordering::Release);
        self.player.seek(position_ms.min(u32::MAX as u64) as u32);
    }

    pub fn shutdown(&self) {
        self.stop();
        self.events.abort();
    }
}

impl Drop for SpotifyPlayback {
    fn drop(&mut self) {
        self.shutdown();
    }
}
