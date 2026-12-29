//! Plays Spotify through librespot, for people without Soloist.
use super::{
    mixer::{CHANNELS, Mixer, Outcome},
    resample::Resampler,
};
use crate::{
    config::Normalization,
    playback::{AudioEvent, Updates},
};
use librespot_core::{SpotifyUri, session::Session};
use librespot_playback::{
    SAMPLE_RATE,
    audio_backend::{Sink, SinkError, SinkResult},
    config::{Bitrate, NormalisationType, PlayerConfig},
    convert::Converter,
    decoder::AudioPacket,
    mixer::VolumeGetter,
    player::{Player, PlayerEvent},
};
use parking_lot::Mutex;
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

/// Finds out which song librespot's events are about.
///
/// It starts songs in order and gives each a number of its own. A song that it only
/// loads in advance has the number of the current one.
#[derive(Default)]
struct Requests {
    waiting: VecDeque<(u64, SpotifyUri)>,
    /// librespot's number, then ours.
    current: Option<(u64, u64, SpotifyUri)>,
    /// The latest song, until it stops or fades out.
    wanted: Option<u64>,
}

impl Requests {
    fn add(&mut self, request: u64, song: SpotifyUri) {
        self.waiting.push_back((request, song));
        self.wanted = Some(request);
    }
    fn started(&mut self, number: u64) {
        if let Some((request, song)) = self.waiting.pop_front() {
            self.current = Some((number, request, song));
        }
    }
    fn find(&self, number: u64) -> Option<u64> {
        let (current, request, _) = self.current.as_ref()?;
        (*current == number && self.wanted == Some(*request)).then_some(*request)
    }
    fn is_current(&self, song: &SpotifyUri) -> bool {
        matches!(&self.current, Some((_, _, current)) if current == song)
    }
}

/// Hands librespot's samples to the mixer.
struct Output {
    mixer: Arc<Mixer>,
    generation: Arc<AtomicU64>,
    resampler: Resampler,
}

impl Sink for Output {
    fn write(&mut self, packet: AudioPacket, _: &mut Converter) -> SinkResult<()> {
        let samples = packet
            .samples()
            .map_err(|error| SinkError::InvalidParams(error.to_string()))?;
        let samples: Vec<_> = samples.iter().map(|sample| *sample as f32).collect();
        let generation = self.generation.load(Relaxed);
        let rates = (SAMPLE_RATE, self.mixer.rate());
        let mut out = Vec::new();
        self.resampler
            .process(&samples, CHANNELS, rates, 1.0, &mut out);
        self.mixer.write(generation, &out, || false);
        Ok(())
    }
}

/// The mixer applies the volume.
struct FullVolume;
impl VolumeGetter for FullVolume {
    fn attenuation_factor(&self) -> f64 {
        1.0
    }
}

pub struct SpotifyPlayer {
    player: Arc<Player>,
    mixer: Arc<Mixer>,
    session: String,
    normalization: Option<Normalization>,
    generation: Arc<AtomicU64>,
    requests: Arc<Mutex<Requests>>,
    events: tokio::task::JoinHandle<()>,
}

impl SpotifyPlayer {
    pub fn new(
        session: Session,
        normalization: Option<Normalization>,
        mixer: Arc<Mixer>,
        updates: Updates,
    ) -> Self {
        let pregain = normalization.unwrap_or(Normalization::Normal).pregain();
        let config = PlayerConfig {
            bitrate: Bitrate::Bitrate320,
            position_update_interval: Some(Duration::from_millis(500)),
            normalisation: pregain.is_some(),
            normalisation_type: NormalisationType::Auto,
            normalisation_pregain_db: pregain.unwrap_or(0.0).into(),
            ..PlayerConfig::default()
        };
        let generation = Arc::new(AtomicU64::new(mixer.generation()));
        let output = Output {
            mixer: Arc::clone(&mixer),
            generation: Arc::clone(&generation),
            resampler: Resampler::default(),
        };
        let session_id = session.session_id();
        let player = Player::new(config, session, Box::new(FullVolume), || Box::new(output));
        let requests = Arc::new(Mutex::new(Requests::default()));
        let events = tokio::spawn(forward_events(
            player.get_player_event_channel(),
            Arc::clone(&requests),
            Arc::clone(&mixer),
            Arc::clone(&generation),
            updates,
        ));
        Self {
            player,
            mixer,
            session: session_id,
            normalization,
            generation,
            requests,
            events,
        }
    }

    /// Whether it can play more songs with this login and these settings.
    pub fn fits(&self, session: &Session, normalization: Option<Normalization>) -> bool {
        !self.player.is_invalid()
            && !self.session.is_empty()
            && self.session == session.session_id()
            && self.normalization == normalization
    }

    pub fn load(&self, song: SpotifyUri, request: u64, generation: u64, position: u64) {
        self.generation.store(generation, Relaxed);
        self.requests.lock().add(request, song.clone());
        self.player.load(song, true, position as u32);
    }

    pub fn preload(&self, uri: &str) {
        if let Ok(song) = SpotifyUri::from_uri(uri) {
            self.player.preload(song);
        }
    }

    pub fn set_paused(&self, paused: bool) {
        if paused {
            self.player.pause();
        } else {
            self.player.play();
        }
    }

    /// Report nothing more about the current song.
    pub fn fade_out(&self) {
        self.requests.lock().wanted = None;
    }

    pub fn stop(&self) {
        self.fade_out();
        self.player.stop();
    }

    pub fn seek(&self, position: u64) {
        self.generation.store(self.mixer.cut(), Relaxed);
        self.player.seek(position as u32);
    }
}

impl Drop for SpotifyPlayer {
    fn drop(&mut self) {
        // The player waits for its thread, which may wait for room in the mixer.
        self.mixer.retire(self.generation.load(Relaxed));
        self.stop();
        self.events.abort();
    }
}

async fn forward_events(
    mut events: tokio::sync::mpsc::UnboundedReceiver<PlayerEvent>,
    requests: Arc<Mutex<Requests>>,
    mixer: Arc<Mixer>,
    generation: Arc<AtomicU64>,
    updates: Updates,
) {
    // The player is ahead of what can be heard.
    let heard = |position: u32| u64::from(position).saturating_sub(mixer.delay());
    while let Some(event) = events.recv().await {
        let (number, event) = match event {
            PlayerEvent::PlayRequestIdChanged { play_request_id } => {
                requests.lock().started(play_request_id);
                continue;
            }
            PlayerEvent::Playing {
                play_request_id,
                position_ms,
                ..
            } => {
                let position = heard(position_ms);
                let playing = true;
                (play_request_id, AudioEvent::State { position, playing })
            }
            PlayerEvent::Paused {
                play_request_id,
                position_ms,
                ..
            } => {
                let position = heard(position_ms);
                let playing = false;
                (play_request_id, AudioEvent::State { position, playing })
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
            } => (play_request_id, AudioEvent::Position(heard(position_ms))),
            PlayerEvent::EndOfTrack {
                play_request_id, ..
            } => (play_request_id, AudioEvent::Ended),
            PlayerEvent::Unavailable {
                play_request_id,
                track_id,
            } if requests.lock().is_current(&track_id) => {
                let hint = "this song is unavailable. If your account requires DRM, install \
                            spotify-soloist and run `rspc login`";
                (play_request_id, AudioEvent::Error(hint.into()))
            }
            _ => continue,
        };
        let Some(request) = requests.lock().find(number) else {
            continue;
        };
        if event != AudioEvent::Ended {
            let _ = updates.send((request, event));
            continue;
        }
        let (mixer, generation) = (Arc::clone(&mixer), generation.load(Relaxed));
        let (requests, updates) = (Arc::clone(&requests), updates.clone());
        tokio::task::spawn_blocking(move || {
            if mixer.finish(generation, || false) == Outcome::Done
                && requests.lock().find(number).is_some()
            {
                let _ = updates.send((request, event));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(digit: &str) -> SpotifyUri {
        SpotifyUri::from_uri(&format!("spotify:track:{}", digit.repeat(22))).unwrap()
    }

    #[test]
    fn late_events_belong_to_no_song() {
        let mut requests = Requests::default();
        requests.add(1, song("1"));
        requests.started(10);
        assert_eq!(requests.find(10), Some(1));
        assert!(requests.is_current(&song("1")));
        assert!(!requests.is_current(&song("3")), "only loaded in advance");

        requests.add(2, song("2"));
        assert_eq!(requests.find(10), None);
        requests.started(11);
        assert_eq!(requests.find(10), None);
        assert_eq!(requests.find(11), Some(2));
    }

    #[test]
    fn the_same_song_can_start_again() {
        let mut requests = Requests::default();
        requests.add(1, song("1"));
        requests.wanted = None;
        requests.add(2, song("1"));
        requests.started(0);
        assert_eq!(requests.find(0), None);
        requests.started(1);
        assert_eq!(requests.find(1), Some(2));
    }

    #[tokio::test]
    async fn dropping_a_paused_player_does_not_wait_forever() {
        let mixer = Mixer::new(None, true);
        let generation = mixer.cut();
        let session = Session::new(Default::default(), None);
        let updates = tokio::sync::mpsc::unbounded_channel().0;
        let player = SpotifyPlayer::new(session, None, mixer.clone(), updates);
        mixer.set_paused(true);
        let output = mixer.clone();
        let samples = vec![0.5; 300_000];
        let writer = std::thread::spawn(move || output.write(generation, &samples, || false));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!writer.is_finished());
        drop(player);
        assert_eq!(writer.join().unwrap(), Outcome::Replaced);
    }
}
