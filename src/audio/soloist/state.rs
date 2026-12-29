//! Pure playback state machine derived from Soloist's local WebSocket events.
use crate::playback::AudioEvent;
use serde_json::Value;
use std::time::Instant;

/// Playback status reported by Soloist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Status {
    #[default]
    Unknown,
    Loading,
    Playing,
    Buffering,
    Paused,
    Idle,
}

impl Status {
    fn parse(name: &str) -> Self {
        match name {
            "loading" => Self::Loading,
            "playing" => Self::Playing,
            "buffering" => Self::Buffering,
            "paused" => Self::Paused,
            "idle" => Self::Idle,
            _ => Self::Unknown,
        }
    }

    pub(super) fn is_quiet(self) -> bool {
        matches!(self, Self::Paused | Self::Idle)
    }
}

/// Ownership phase of the active `rspc` track request on Soloist.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Phase {
    #[default]
    Idle,
    /// `play` command is in flight; Soloist has not yet confirmed the requested URI.
    Requested,
    /// Soloist confirmed the requested URI is active.
    Confirmed,
    /// Track ended naturally; waiting for the next daemon command.
    Finished,
    /// Stopped explicitly by the daemon.
    Stopped,
}

struct Before {
    position: u64,
    duration: u64,
}

impl Before {
    fn is_near_end(&self, margin: u64) -> bool {
        self.duration > 0 && self.position.saturating_add(margin) >= self.duration
    }
}

#[derive(Default)]
pub(super) struct SoloistState {
    pub(super) received_auth: bool,
    pub(super) logged_in: bool,
    pub(super) active: bool,
    pub(super) uri: String,
    pub(super) status: Status,
    pub(super) position: u64,
    pub(super) at: Option<Instant>,
    pub(super) speed: f64,
    pub(super) duration: u64,
    pub(super) request: u64,
    pub(super) requested: String,
    pub(super) phase: Phase,
    pub(super) manual_pause: bool,
    pub(super) volume: Option<u8>,
    /// Defends the initial volume for a few seconds after Connect activation,
    /// when Spotify briefly pushes its last remembered device volume.
    pub(super) start_volume: Option<(u8, Instant)>,
}

impl SoloistState {
    pub(super) fn position(&self) -> u64 {
        self.position.saturating_add(self.at.map_or(0, |at| {
            (at.elapsed().as_millis() as f64 * self.speed.max(0.0)) as u64
        }))
    }

    pub(super) fn begin_request(&mut self, uri: &str, request: u64) {
        self.request = request;
        self.requested = uri.to_owned();
        self.phase = Phase::Requested;
        self.manual_pause = false;
        self.position = 0;
        self.duration = 0;
        self.at = Some(Instant::now());
        self.speed = 0.0;
        self.status = Status::Loading;
    }

    pub(super) fn mark_stopped(&mut self) {
        self.phase = Phase::Stopped;
        self.manual_pause = true;
        self.speed = 0.0;
    }

    pub(super) fn is_loading(&self) -> bool {
        match self.phase {
            Phase::Requested => true,
            Phase::Confirmed => self.status == Status::Loading,
            _ => false,
        }
    }

    pub(super) fn is_near_end(&self) -> bool {
        self.logged_in
            && self.active
            && self.phase == Phase::Confirmed
            && self.duration > 0
            && self.position().saturating_add(1500) >= self.duration
    }

    /// Returns the desired volume if Spotify just overwrote it right after activation.
    pub(super) fn replaced_volume(&mut self, event: &Value) -> Option<u8> {
        let (wanted, until) = self.start_volume?;
        if Instant::now() >= until {
            self.start_volume = None;
            return None;
        }
        if event["type"] != "volume_changed" || event["volume"] == wanted {
            return None;
        }
        self.start_volume = None;
        Some(wanted)
    }

    pub(super) fn on_event(&mut self, event: &Value) -> Vec<(u64, AudioEvent)> {
        let mut out = Vec::new();
        if let Some(active) = event["is_active"].as_bool() {
            self.active = active;
            if !active && self.phase == Phase::Confirmed {
                self.relinquish(&mut out);
            }
        }
        match event["type"].as_str().unwrap_or("") {
            "auth_state" => {
                self.received_auth = true;
                self.logged_in = event["logged_in"].as_bool().unwrap_or(false);
            }
            "volume_changed" => {
                if let Some(vol) = event["volume"].as_u64() {
                    self.volume = Some(vol.min(100) as u8);
                }
            }
            kind @ ("playback_state" | "playback_changed" | "track_changed"
            | "position_changed" | "device_changed") => {
                self.playback_event(kind, event, &mut out);
            }
            _ => {}
        }
        out
    }

    fn relinquish(&mut self, out: &mut Vec<(u64, AudioEvent)>) {
        self.phase = Phase::Idle;
        self.start_volume = None;
        out.push((
            self.request,
            AudioEvent::State {
                request: self.request,
                position: self.position(),
                playing: false,
            },
        ));
    }

    fn playback_event(&mut self, kind: &str, event: &Value, out: &mut Vec<(u64, AudioEvent)>) {
        let snapshot = kind == "playback_state";
        let was_playing = self.status == Status::Playing;
        if snapshot && let Some(vol) = event["volume"].as_u64() {
            self.volume = Some(vol.min(100) as u8);
        }
        let before = Before {
            position: self.position(),
            duration: self.duration,
        };
        let uri = event["item"]["uri"].as_str().filter(|u| !u.is_empty());
        let mut new_song = false;
        if let Some(uri) = uri {
            // Ignore delayed events from the previous track while a new load is in flight.
            if self.phase == Phase::Requested && uri != self.requested {
                return;
            }
            new_song = uri != self.uri;
            if new_song && self.phase == Phase::Confirmed {
                // Soloist advanced to another track (e.g. Spotify autoplay) at track end.
                let margin = (before.duration / 10).clamp(1500, 10_000);
                if before.is_near_end(margin) {
                    self.phase = Phase::Finished;
                    out.push((
                        self.request,
                        AudioEvent::Ended {
                            request: self.request,
                        },
                    ));
                } else {
                    self.relinquish(out);
                }
            }
            self.uri = uri.to_owned();
            if let Some(dur) = event["item"]["decorations"]["playback"]["duration_ms"].as_u64()
                && dur > 0
            {
                self.duration = dur;
            }
            if uri == self.requested && self.phase == Phase::Requested {
                self.phase = Phase::Confirmed;
            }
            if new_song {
                self.position = 0;
                self.at = Some(Instant::now());
            }
        }
        if event["position"].is_object() {
            self.position_event(&event["position"], out);
        }
        if let Some(status_name) = event["status"].as_str() {
            let status = Status::parse(status_name);
            if self.phase == Phase::Requested
                && uri.is_none()
                && !self.requested.is_empty()
                && self.uri == self.requested
                && status == Status::Playing
            {
                self.phase = Phase::Confirmed;
            }
            self.detect_end(status, &before, out);
            if event.get("position").is_none() {
                if !new_song {
                    self.position = before.position;
                }
                self.at = Some(Instant::now());
                if status == Status::Playing {
                    self.speed = 1.0;
                }
            }
            self.status = status;
            if status != Status::Playing {
                self.speed = 0.0;
            }
        }
        if matches!(
            kind,
            "playback_state" | "playback_changed" | "track_changed"
        ) && self.active
            && self.phase == Phase::Confirmed
            && (was_playing || matches!(self.status, Status::Playing | Status::Paused))
        {
            out.push((
                self.request,
                AudioEvent::State {
                    request: self.request,
                    position: self.position(),
                    playing: self.status == Status::Playing,
                },
            ));
        }
    }

    fn position_event(&mut self, pos: &Value, out: &mut Vec<(u64, AudioEvent)>) {
        self.position = pos["position_ms"].as_u64().unwrap_or(0);
        self.speed = pos["speed"].as_f64().unwrap_or(0.0);
        let measured_at = pos["timestamp_ms"].as_u64().unwrap_or(0);
        let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let age = now_ms.saturating_sub(measured_at);
        if measured_at != 0 && age < 86_400_000 {
            let since = (age as f64 * self.speed.max(0.0)) as u64;
            self.position = self.position.saturating_add(since);
        }
        self.at = Some(Instant::now());
        if self.phase == Phase::Confirmed && self.active {
            out.push((
                self.request,
                AudioEvent::Position {
                    request: self.request,
                    position: self.position,
                },
            ));
        }
    }

    fn detect_end(&mut self, status: Status, before: &Before, out: &mut Vec<(u64, AudioEvent)>) {
        let margin = match status {
            Status::Idle => (before.duration / 10).clamp(250, 10_000),
            Status::Paused if !self.manual_pause => 500,
            _ => return,
        };
        if self.phase == Phase::Confirmed && before.is_near_end(margin) {
            self.phase = Phase::Finished;
            out.push((
                self.request,
                AudioEvent::Ended {
                    request: self.request,
                },
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn connect_takeover_freezes_the_owned_track_and_ignores_external_progress() {
        for takeover in [
            json!({"type":"track_changed", "item":{"uri":"spotify:track:other"}, "position":{"position_ms":77000}}),
            json!({"type":"device_changed", "is_active":false}),
            json!({"type":"auth_state", "is_active":false, "logged_in":true}),
            json!({"type":"playback_state", "is_active":false, "status":"playing"}),
        ] {
            let mut s = SoloistState::default();
            s.begin_request("spotify:track:a", 7);
            s.on_event(&json!({
                "type":"playback_state", "is_active":true, "status":"playing",
                "item":{"uri":"spotify:track:a","decorations":{"playback":{"duration_ms":100000}}},
                "position":{"position_ms":25000, "speed":0}
            }));
            let events = s.on_event(&takeover);
            assert!(matches!(
                events.as_slice(),
                [(
                    7,
                    AudioEvent::State {
                        request: 7,
                        position: 25000,
                        playing: false
                    }
                )]
            ));
            assert_eq!(s.phase, Phase::Idle);
            assert!(
                s.on_event(&json!({
                    "type":"playback_state", "is_active":true, "status":"playing",
                    "item":{"uri":"spotify:track:other"}, "position":{"position_ms":88000}
                }))
                .is_empty()
            );
        }
    }

    #[test]
    fn loading_is_not_a_pause_and_near_end_autoplay_still_advances() {
        let mut s = SoloistState::default();
        s.begin_request("spotify:track:a", 7);
        assert!(
            s.on_event(&json!({
                "type":"playback_state", "is_active":true, "status":"loading",
                "item":{"uri":"spotify:track:a","decorations":{"playback":{"duration_ms":100000}}}
            }))
            .is_empty()
        );
        s.on_event(
            &json!({"type":"playback_changed","status":"playing","position":{"position_ms":99500}}),
        );
        let events = s.on_event(&json!({"type":"track_changed","item":{"uri":"spotify:track:b"}}));
        assert!(matches!(
            events.as_slice(),
            [(7, AudioEvent::Ended { request: 7 })]
        ));
    }

    #[test]
    fn soloist_state_tracks_load_confirm_and_natural_end() {
        let mut s = SoloistState::default();
        s.on_event(&json!({"type": "auth_state", "logged_in": true, "is_active": true}));
        assert!(s.received_auth && s.logged_in && s.active);

        s.begin_request("spotify:track:new", 7);
        // Delayed snapshot for an older track must be ignored while Requested.
        let ignored = s.on_event(&json!({
            "type": "playback_state",
            "is_active": true,
            "status": "playing",
            "item": {"uri": "spotify:track:old", "decorations": {"playback": {"duration_ms": 180_000}}}
        }));
        assert!(ignored.is_empty());
        assert_eq!(s.phase, Phase::Requested);

        // Matching track confirms request 7 and reports State { playing: true }.
        let confirmed = s.on_event(&json!({
            "type": "playback_state",
            "is_active": true,
            "status": "playing",
            "item": {"uri": "spotify:track:new", "decorations": {"playback": {"duration_ms": 100_000}}},
            "position": {"position_ms": 99_500, "speed": 1.0, "timestamp_ms": 0}
        }));
        assert_eq!(s.phase, Phase::Confirmed);
        assert!(s.is_near_end());
        assert!(confirmed.iter().any(|(req, ev)| *req == 7
            && matches!(
                ev,
                AudioEvent::State {
                    request: 7,
                    playing: true,
                    ..
                }
            )));

        // Transition to Idle near end emits Ended { request: 7 }.
        let ended = s.on_event(&json!({
            "type": "playback_changed",
            "status": "idle"
        }));
        assert!(
            ended
                .iter()
                .any(|(req, ev)| *req == 7 && matches!(ev, AudioEvent::Ended { request: 7 }))
        );
        assert_eq!(s.phase, Phase::Finished);
    }

    #[test]
    fn status_without_uri_confirms_only_a_replay_of_the_current_track() {
        let mut s = SoloistState::default();
        s.on_event(&json!({
            "type": "playback_state", "is_active": true,
            "item": {"uri": "spotify:track:a"}, "status": "paused"
        }));
        let playing = json!({"type": "playback_changed", "status": "playing"});
        s.begin_request("spotify:track:a", 2);
        let events = s.on_event(&playing);
        assert!(!s.is_loading());
        assert!(matches!(
            events.as_slice(),
            [(
                2,
                AudioEvent::State {
                    request: 2,
                    playing: true,
                    ..
                }
            )]
        ));

        s.begin_request("spotify:track:b", 3);
        assert!(s.on_event(&playing).is_empty());
        assert!(s.is_loading());
    }

    #[test]
    fn manual_pause_near_end_does_not_emit_false_end() {
        let mut s = SoloistState::default();
        s.on_event(&json!({"type": "auth_state", "logged_in": true, "is_active": true}));
        s.begin_request("spotify:track:a", 3);
        s.on_event(&json!({
            "type": "playback_state",
            "is_active": true,
            "status": "playing",
            "item": {"uri": "spotify:track:a", "decorations": {"playback": {"duration_ms": 60_000}}},
            "position": {"position_ms": 59_800, "speed": 1.0, "timestamp_ms": 0}
        }));
        s.manual_pause = true;
        let events = s.on_event(&json!({
            "type": "playback_changed",
            "status": "paused"
        }));
        assert!(
            !events
                .iter()
                .any(|(_, ev)| matches!(ev, AudioEvent::Ended { .. }))
        );
    }
}
