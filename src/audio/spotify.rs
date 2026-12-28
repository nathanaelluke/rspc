//! In-process Spotify playback powered by `librespot-playback`.
use super::sink::{SharedMixer, SpotifySink, UnityVolume};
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

        let generation = Arc::new(AtomicU64::new(mixer.generation()));
        let sink_mixer = Arc::clone(&mixer);
        let sink_gen = Arc::clone(&generation);
        let player = Player::new(config, session, Box::new(UnityVolume), move || {
            Box::new(SpotifySink::new(sink_mixer, sink_gen))
        });

        let active_request = Arc::new(AtomicU64::new(0));
        let mut channel = player.get_player_event_channel();
        let req_slot = Arc::clone(&active_request);
        let events = tokio::spawn(async move {
            while let Some(event) = channel.recv().await {
                let request = req_slot.load(Ordering::Acquire);
                if request == 0 {
                    continue;
                }
                let mapped = match event {
                    PlayerEvent::Playing { position_ms, .. } => Some(AudioEvent::State {
                        request,
                        position: u64::from(position_ms),
                        playing: true,
                    }),
                    PlayerEvent::Paused { position_ms, .. } => Some(AudioEvent::State {
                        request,
                        position: u64::from(position_ms),
                        playing: false,
                    }),
                    PlayerEvent::PositionChanged { position_ms, .. }
                    | PlayerEvent::Seeked { position_ms, .. }
                    | PlayerEvent::PositionCorrection { position_ms, .. } => {
                        Some(AudioEvent::Position {
                            request,
                            position: u64::from(position_ms),
                        })
                    }
                    PlayerEvent::EndOfTrack { .. } => Some(AudioEvent::Ended { request }),
                    PlayerEvent::Unavailable { .. } => {
                        Some(AudioEvent::Error("Spotify track is unavailable".into()))
                    }
                    _ => None,
                };
                if let Some(event) = mapped
                    && tx
                        .send(AudioUpdate {
                            backend: Backend::Spotify,
                            epoch: request,
                            event,
                        })
                        .is_err()
                {
                    break;
                }
            }
        });

        Self {
            player,
            generation,
            active_request,
            events,
        }
    }

    pub fn is_invalid(&self) -> bool {
        self.player.is_invalid()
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

    pub fn stop(&self) {
        self.active_request.store(0, Ordering::Release);
        self.player.stop();
    }

    pub fn seek(&self, position_ms: u64) {
        self.player.seek(position_ms.min(u32::MAX as u64) as u32);
    }

    pub fn shutdown(&self) {
        self.stop();
        self.events.abort();
    }
}

impl Drop for SpotifyPlayback {
    fn drop(&mut self) {
        self.events.abort();
    }
}
