//! What Soloist plays, according to the events it sends.
use crate::playback::AudioEvent;
use serde_json::Value;
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Other,
    Loading,
    Playing,
    Paused,
    Idle,
}

impl Status {
    fn parse(name: &str) -> Self {
        match name {
            "loading" => Self::Loading,
            "playing" => Self::Playing,
            "paused" => Self::Paused,
            "idle" => Self::Idle,
            _ => Self::Other,
        }
    }
}

/// Spotify's longest overlap is 12 seconds, and it goes on that much early.
const LONGEST_ENDING: u64 = 14_000;

/// Where our song is on its way through Soloist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// Soloist plays nothing of ours.
    #[default]
    Idle,
    /// We asked for a song, and Soloist has not confirmed it.
    Requested,
    Confirmed,
    Finished,
    Stopped,
}

/// Times are in milliseconds.
#[derive(Default)]
pub struct State {
    /// The process or the connection has ended.
    pub closed: bool,
    /// Soloist has said whether it is logged in.
    pub received_auth: bool,
    pub logged_in: bool,
    /// Soloist is the device that Spotify plays on.
    pub active: bool,
    /// Shuffling and repeating are off.
    pub configured: bool,
    pub request: u64,
    pub requested: String,
    pub phase: Phase,
    pub status: Status,
    pub manual_pause: bool,
    pub volume: Option<u8>,
    /// Spotify restores an old volume when a device becomes active. This is the one
    /// that we want instead, and until when to insist on it.
    pub start_volume: Option<(u8, Instant)>,
    /// The song that waits in Spotify's queue, so that this one can fade into it.
    pub ahead: Option<String>,
    /// Any song waits there, such as one that was added on a phone.
    pub queued: bool,
    /// Soloist went on to that song by itself.
    pub arrived: bool,
    pub uri: String,
    position: u64,
    position_at: Option<Instant>,
    speed: f64,
    duration: u64,
}

fn volume(event: &Value) -> Option<u8> {
    Some(event["volume"].as_u64()?.min(100) as u8)
}

impl State {
    fn position(&self) -> u64 {
        let since = self.position_at.map_or(0, |at| at.elapsed().as_millis());
        self.position + (since as f64 * self.speed) as u64
    }

    fn set_position(&mut self, position: u64) {
        self.position = position;
        self.position_at = Some(Instant::now());
    }

    pub fn begin(&mut self, uri: &str, request: u64) {
        self.request = request;
        uri.clone_into(&mut self.requested);
        self.phase = Phase::Requested;
        self.status = Status::Loading;
        self.manual_pause = false;
        self.arrived = false;
        self.speed = 0.0;
        self.duration = 0;
        self.set_position(0);
    }

    pub fn is_loading(&self) -> bool {
        self.phase == Phase::Requested
            || self.phase == Phase::Confirmed && self.status == Status::Loading
    }

    /// Ask Soloist for its state then, because it may not tell that a song has ended.
    pub fn is_ending(&self) -> bool {
        self.active && self.phase == Phase::Confirmed && self.ends_within(1500)
    }

    fn ends_within(&self, time: u64) -> bool {
        self.duration > 0 && self.position() + time >= self.duration
    }

    /// The volume to set again if Spotify has just replaced it.
    pub fn volume_to_restore(&mut self, event: &Value) -> Option<u8> {
        let (wanted, until) = self.start_volume?;
        if Instant::now() < until
            && (event["type"] != "volume_changed" || volume(event) == Some(wanted))
        {
            return None;
        }
        self.start_volume = None;
        (Instant::now() < until).then_some(wanted)
    }

    /// Update the state, and return what the player should know.
    pub fn receive(&mut self, event: &Value) -> Vec<AudioEvent> {
        let mut out = Vec::new();
        if let Some(active) = event["is_active"].as_bool() {
            self.active = active;
            if !active && self.phase == Phase::Confirmed {
                out.push(self.taken_over());
            }
        }
        let kind = event["type"].as_str().unwrap_or_default();
        match kind {
            "auth_state" => {
                self.received_auth = true;
                self.logged_in = event["logged_in"] == true;
            }
            "queue_changed" => {
                let mut upcoming = event["upcoming"].as_array().into_iter().flatten();
                self.queued = upcoming.any(|next| next["source"] == "queue");
            }
            "volume_changed" => self.volume = volume(event).or(self.volume),
            "playback_state" | "playback_changed" | "track_changed" | "position_changed"
            | "device_changed" => self.playback(kind, event, &mut out),
            _ => {}
        }
        out
    }

    fn taken_over(&mut self) -> AudioEvent {
        self.phase = Phase::Idle;
        self.start_volume = None;
        AudioEvent::TakenOver(self.position())
    }

    fn playback(&mut self, kind: &str, event: &Value, out: &mut Vec<AudioEvent>) {
        if kind == "playback_state" {
            self.volume = volume(event).or(self.volume);
        }
        let was_playing = self.status == Status::Playing;
        let status = event["status"].as_str().map(Status::parse);
        // Soloist leaves a little of a song when it goes to the next or stops.
        let tenth = self.duration / 10;
        let was_ending = match status {
            Some(Status::Idle) => self.ends_within(tenth.clamp(250, 10_000)),
            Some(Status::Paused) => !self.manual_pause && self.ends_within(500),
            _ => false,
        };
        let uri = event["item"]["uri"].as_str().filter(|uri| !uri.is_empty());
        let mut position = self.position();
        if let Some(uri) = uri {
            if self.phase == Phase::Requested && uri != self.requested {
                return; // still about the last song
            }
            if uri != self.uri {
                let expected = self.ahead.as_deref() == Some(uri);
                if expected {
                    self.ahead = None;
                }
                if self.phase == Phase::Confirmed {
                    self.arrived = expected;
                    out.push(if expected || self.ends_within(LONGEST_ENDING) {
                        self.phase = Phase::Finished;
                        AudioEvent::Ended
                    } else {
                        self.taken_over()
                    });
                }
                uri.clone_into(&mut self.uri);
                position = 0;
                self.set_position(0);
            }
            let duration = &event["item"]["decorations"]["playback"]["duration_ms"];
            if let Some(duration) = duration.as_u64().filter(|duration| *duration > 0) {
                self.duration = duration;
            }
        }
        // The same song again may not be named again.
        let confirms = uri.is_some() || status == Some(Status::Playing);
        if self.phase == Phase::Requested && confirms && self.uri == self.requested {
            self.phase = Phase::Confirmed;
        }
        if let Some(time) = event["position"].as_object() {
            self.speed = event["position"]["speed"].as_f64().unwrap_or(0.0).max(0.0);
            let measured = time.get("timestamp_ms").and_then(Value::as_i64);
            let age = measured.map_or(0, |at| chrono::Utc::now().timestamp_millis() - at);
            // Clocks can be wrong, and 0 means that nobody measured it.
            let age = if (0..86_400_000).contains(&age) {
                age
            } else {
                0
            };
            let reported = event["position"]["position_ms"].as_u64().unwrap_or(0);
            self.set_position(reported + (age as f64 * self.speed) as u64);
            if self.phase == Phase::Confirmed && self.active {
                out.push(AudioEvent::Position(self.position));
            }
        }
        if let Some(status) = status {
            if was_ending && self.phase == Phase::Confirmed {
                self.phase = Phase::Finished;
                out.push(AudioEvent::Ended);
            }
            if event["position"].is_null() {
                self.set_position(position);
                self.speed = 1.0;
            }
            if status != Status::Playing {
                self.speed = 0.0;
            }
            self.status = status;
        }
        let playing = self.status == Status::Playing;
        if ["playback_state", "playback_changed", "track_changed"].contains(&kind)
            && self.active
            && self.phase == Phase::Confirmed
            && (was_playing || playing || self.status == Status::Paused)
        {
            let position = self.position();
            out.push(AudioEvent::State { position, playing });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Soloist plays a song of 100 seconds that we asked for.
    fn playing(position: u64) -> State {
        let mut state = State::default();
        state.receive(&json!({"type": "auth_state", "logged_in": true, "is_active": true}));
        state.begin("spotify:track:a", 7);
        let events = state.receive(&json!({
            "type": "playback_state", "status": "playing",
            "item": {"uri": "spotify:track:a", "decorations": {"playback": {"duration_ms": 100_000}}},
            "position": {"position_ms": position, "speed": 0}
        }));
        let playing = true;
        let expected = [
            AudioEvent::Position(position),
            AudioEvent::State { position, playing },
        ];
        assert_eq!(events, expected);
        state
    }

    #[test]
    fn another_device_or_song_takes_over() {
        for event in [
            json!({"type": "track_changed", "item": {"uri": "spotify:track:b"}, "position": {"position_ms": 77_000}}),
            json!({"type": "device_changed", "is_active": false}),
            json!({"type": "auth_state", "is_active": false, "logged_in": true}),
            json!({"type": "playback_state", "is_active": false, "status": "playing"}),
        ] {
            let mut state = playing(25_000);
            assert_eq!(state.receive(&event), [AudioEvent::TakenOver(25_000)]);
            let later = json!({
                "type": "playback_state", "is_active": true, "status": "playing",
                "item": {"uri": "spotify:track:b"}, "position": {"position_ms": 88_000}
            });
            assert!(state.receive(&later).is_empty());
        }
    }

    #[test]
    fn a_song_ends_when_soloist_stops_or_goes_on_by_itself() {
        for event in [
            json!({"type": "playback_changed", "status": "idle"}),
            json!({"type": "playback_changed", "status": "paused"}),
            json!({"type": "track_changed", "item": {"uri": "spotify:track:b"}}),
        ] {
            let mut state = playing(99_800);
            assert!(state.is_ending());
            assert_eq!(state.receive(&event), [AudioEvent::Ended]);
        }
        let mut state = playing(99_800);
        state.manual_pause = true;
        let events = state.receive(&json!({"type": "playback_changed", "status": "paused"}));
        assert!(!events.contains(&AudioEvent::Ended));
    }

    #[test]
    fn the_next_song_arrives_in_an_overlap() {
        let change = json!({"type": "track_changed", "item": {"uri": "spotify:track:b"}});
        for (ahead, arrives) in [("spotify:track:b", true), ("spotify:track:c", false)] {
            let mut state = playing(88_000);
            state.ahead = Some(ahead.into());
            assert_eq!(state.receive(&change), [AudioEvent::Ended]);
            assert_eq!((state.arrived, state.ahead.is_none()), (arrives, arrives));
        }
    }

    #[test]
    fn events_of_the_last_song_do_not_confirm_the_next() {
        let mut state = playing(1000);
        state.begin("spotify:track:b", 8);
        let old = json!({"type": "playback_state", "status": "playing", "item": {"uri": "spotify:track:a"}});
        assert!(state.receive(&old).is_empty());
        let unnamed = json!({"type": "playback_changed", "status": "playing"});
        assert!(state.receive(&unnamed).is_empty());
        assert!(state.is_loading());
        // The same song again needs no name.
        state.begin("spotify:track:a", 9);
        assert_eq!(state.receive(&unnamed).len(), 1);
        assert!(!state.is_loading());
    }

    #[test]
    fn loading_is_not_a_pause() {
        let mut state = State::default();
        state.begin("spotify:track:a", 7);
        let loading = json!({
            "type": "playback_state", "is_active": true, "status": "loading",
            "item": {"uri": "spotify:track:a"}
        });
        assert!(state.receive(&loading).is_empty());
        assert!(state.is_loading());
    }

    #[test]
    fn the_volume_is_restored_once_after_the_start() {
        let mut state = State::default();
        let later = Instant::now() + std::time::Duration::from_secs(3);
        state.start_volume = Some((40, later));
        let event = |volume| json!({"type": "volume_changed", "volume": volume});
        assert_eq!(state.volume_to_restore(&event(40)), None);
        assert_eq!(state.volume_to_restore(&event(90)), Some(40));
        assert_eq!(state.volume_to_restore(&event(90)), None);
    }
}
