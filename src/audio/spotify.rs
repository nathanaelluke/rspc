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
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::mpsc;

/// Correlates `librespot` async `PlayerEvent`s to the active `rspc` load request.
///
/// `librespot` processes `PlayerCommand::Load` in FIFO order and emits
/// `PlayerEvent::PlayRequestIdChanged` before any events for that load. Tracking
/// the FIFO queue of loads prevents:
/// - stale events from a previous track masquerading as a newly loaded track, and
/// - `Unavailable` events from a failed background `preload()` killing the active track.
#[derive(Default)]
struct EventTracker {
    pending: VecDeque<(u64, SpotifyUri)>,
    current: Option<(u64, u64, SpotifyUri)>,
    active_request: u64,
}

impl EventTracker {
    fn queue_load(&mut self, request: u64, track_id: SpotifyUri) {
        self.pending.push_back((request, track_id));
        self.active_request = request;
    }

    fn deactivate(&mut self) {
        self.active_request = 0;
    }

    fn on_play_request_id(&mut self, play_request_id: u64) {
        if let Some((request, track_id)) = self.pending.pop_front() {
            self.current = Some((play_request_id, request, track_id));
        }
    }

    /// Returns the active `rspc` request ID only if `play_request_id` belongs to
    /// the latest load and playback has not been stopped or detached for crossfade.
    fn match_event(&self, play_request_id: u64) -> Option<u64> {
        let (cur_pid, request, _) = self.current.as_ref()?;
        (*cur_pid == play_request_id && self.active_request == *request && *request != 0)
            .then_some(*request)
    }

    /// Like [`match_event`], but also verifies `track_id` so a failed background
    /// `preload()` (which librespot tags with the active `play_request_id`) never
    /// terminates the currently playing track.
    fn match_unavailable(&mut self, play_request_id: u64, track_id: &SpotifyUri) -> Option<u64> {
        let (cur_pid, request, expected) = self.current.as_ref()?;
        if *cur_pid == play_request_id
            && self.active_request == *request
            && *request != 0
            && expected == track_id
        {
            let matched = *request;
            self.active_request = 0;
            Some(matched)
        } else {
            None
        }
    }
}

pub struct SpotifyPlayback {
    player: Arc<Player>,
    mixer: Arc<SharedMixer>,
    session_id: String,
    normalization: Option<Normalization>,
    generation: Arc<AtomicU64>,
    tracker: Arc<Mutex<EventTracker>>,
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

        let tracker = Arc::new(Mutex::new(EventTracker::default()));
        let mut channel = player.get_player_event_channel();
        let tracker_slot = Arc::clone(&tracker);
        let gen_slot = Arc::clone(&generation);
        let output = Arc::clone(&mixer);
        let events = tokio::spawn(async move {
            while let Some(event) = channel.recv().await {
                match event {
                    PlayerEvent::PlayRequestIdChanged { play_request_id } => {
                        tracker_slot.lock().on_play_request_id(play_request_id);
                    }
                    PlayerEvent::Playing {
                        play_request_id,
                        position_ms,
                        ..
                    } => {
                        let Some(request) = tracker_slot.lock().match_event(play_request_id) else {
                            continue;
                        };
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
                    PlayerEvent::Paused {
                        play_request_id,
                        position_ms,
                        ..
                    } => {
                        let Some(request) = tracker_slot.lock().match_event(play_request_id) else {
                            continue;
                        };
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
                    PlayerEvent::PositionChanged {
                        play_request_id,
                        position_ms,
                        ..
                    }
                    | PlayerEvent::Seeked {
                        play_request_id,
                        position_ms,
                        ..
                    }
                    | PlayerEvent::PositionCorrection {
                        play_request_id,
                        position_ms,
                        ..
                    } => {
                        let Some(request) = tracker_slot.lock().match_event(play_request_id) else {
                            continue;
                        };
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
                    PlayerEvent::EndOfTrack {
                        play_request_id, ..
                    } => {
                        let Some(request) = tracker_slot.lock().match_event(play_request_id) else {
                            continue;
                        };
                        let end_gen = gen_slot.load(Ordering::Acquire);
                        let drain_mixer = Arc::clone(&mixer);
                        let drain_tx = tx.clone();
                        let drain_tracker = Arc::clone(&tracker_slot);
                        tokio::spawn(async move {
                            let outcome = tokio::task::spawn_blocking(move || {
                                drain_mixer.wait_drained_until(end_gen, || false)
                            })
                            .await;
                            if matches!(outcome, Ok(DrainOutcome::Drained))
                                && drain_tracker.lock().match_event(play_request_id)
                                    == Some(request)
                            {
                                let _ = drain_tx.send(AudioUpdate {
                                    backend: Backend::Spotify,
                                    epoch: request,
                                    event: AudioEvent::Ended { request },
                                });
                            }
                        });
                    }
                    PlayerEvent::Unavailable {
                        play_request_id,
                        track_id,
                    } => {
                        let Some(request) = tracker_slot
                            .lock()
                            .match_unavailable(play_request_id, &track_id)
                        else {
                            continue;
                        };
                        if tx
                            .send(AudioUpdate {
                                backend: Backend::Spotify,
                                epoch: request,
                                event: AudioEvent::Error(
                                    "Spotify track is unavailable (if your account requires Spotify DRM, install spotify-soloist and run rspc login)".into(),
                                ),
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
            mixer: output,
            session_id,
            normalization: settings.normalization,
            generation,
            tracker,
            events,
        }
    }

    pub fn is_invalid(&self) -> bool {
        self.player.is_invalid()
    }

    pub fn same_session(&self, session: &Session) -> bool {
        !self.session_id.is_empty() && self.session_id == session.session_id()
    }

    pub fn normalization(&self) -> Option<Normalization> {
        self.normalization
    }

    pub fn load(&self, uri: &str, request: u64, generation: u64, position_ms: u64) -> Result<()> {
        let track_id =
            SpotifyUri::from_uri(uri).with_context(|| format!("invalid Spotify URI: {uri}"))?;
        self.generation.store(generation, Ordering::Release);
        self.tracker.lock().queue_load(request, track_id.clone());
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

    pub fn detach_for_fade(&self) {
        self.tracker.lock().deactivate();
    }

    pub fn stop(&self) {
        self.tracker.lock().deactivate();
        self.player.stop();
    }

    pub fn seek(&self, generation: u64, position_ms: u64) {
        self.generation.store(generation, Ordering::Release);
        self.player.seek(position_ms.min(u32::MAX as u64) as u32);
    }
}

impl Drop for SpotifyPlayback {
    fn drop(&mut self) {
        // Player::drop joins the sink thread. A full paused ring cannot drain
        // on its own, so invalidate this writer before the join, even on unwind.
        self.mixer.retire(self.generation.load(Ordering::Acquire));
        self.stop();
        self.events.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dropping_paused_player_supersedes_blocked_main_and_fading_writers() {
        use crate::audio::sink::{PushOutcome, SAMPLE_RATE};
        use std::{sync::mpsc as sync, time::Duration};

        for fading in [false, true] {
            let mixer = SharedMixer::new_manual();
            let generation = mixer.begin_hard_cut();
            let player = SpotifyPlayback::new(
                Session::new(Default::default(), None),
                &PlayerSettings::default(),
                mixer.clone(),
                mpsc::unbounded_channel().0,
            );
            mixer.set_paused(true);
            assert!(mixer.push_f32(generation, &vec![0.5; SAMPLE_RATE as usize * 3]));
            let current = fading.then(|| mixer.begin_crossfade(1));
            let (entered, waiting) = sync::channel();
            let (done, result) = sync::channel();
            let output = mixer.clone();
            let writer = std::thread::spawn(move || {
                // The callback runs under the ring lock before the full-ring wait.
                let outcome = output.push_f32_until(generation, &[0.2; 2], || {
                    let _ = entered.send(());
                    false
                });
                let _ = done.send(outcome);
            });
            waiting.recv_timeout(Duration::from_secs(2)).unwrap();
            drop(player);
            let outcome = result.recv_timeout(Duration::from_secs(2));
            if let Some(current) = current {
                assert_eq!(mixer.generation(), current);
            }
            mixer.shutdown();
            writer.join().unwrap();
            assert_eq!(outcome.unwrap(), PushOutcome::Superseded);
        }
    }

    fn uri(id: &str) -> SpotifyUri {
        SpotifyUri::from_uri(&format!("spotify:track:{id}")).unwrap()
    }

    #[test]
    fn tracker_ignores_stale_events_and_preload_unavailable() {
        let mut tracker = EventTracker::default();
        let a = uri("1111111111111111111111");
        let b = uri("2222222222222222222222");
        let bad_preload = uri("3333333333333333333333");

        tracker.queue_load(1, a.clone());
        tracker.on_play_request_id(10);
        assert_eq!(tracker.match_event(10), Some(1));

        // Preloading an unavailable next track tags it with active play_request_id 10
        // but a different track_id — must NOT fail the active track!
        assert_eq!(tracker.match_unavailable(10, &bad_preload), None);
        assert_eq!(tracker.match_event(10), Some(1));

        // Switching to track B queues request 2; stale events for pid 10 are ignored
        // immediately, even before librespot emits PlayRequestIdChanged(11).
        tracker.queue_load(2, b.clone());
        assert_eq!(tracker.match_event(10), None);
        assert_eq!(tracker.match_event(11), None);

        // Once librespot acknowledges track B with pid 11, events route to request 2.
        tracker.on_play_request_id(11);
        assert_eq!(tracker.match_event(10), None);
        assert_eq!(tracker.match_event(11), Some(2));

        // An Unavailable event matching BOTH pid 11 and track B fails request 2 and deactivates.
        assert_eq!(tracker.match_unavailable(11, &b), Some(2));
        assert_eq!(tracker.match_event(11), None);
    }

    #[test]
    fn tracker_handles_same_track_repeated_and_stop_in_between() {
        let mut tracker = EventTracker::default();
        let a = uri("1111111111111111111111");

        tracker.queue_load(1, a.clone());
        tracker.deactivate();
        tracker.queue_load(2, a.clone());

        // First load's PlayRequestIdChanged arrives for stopped request 1: ignored.
        tracker.on_play_request_id(0);
        assert_eq!(tracker.match_event(0), None);

        // Second load's PlayRequestIdChanged arrives for active request 2: accepted.
        tracker.on_play_request_id(1);
        assert_eq!(tracker.match_event(0), None);
        assert_eq!(tracker.match_event(1), Some(2));
    }
}
