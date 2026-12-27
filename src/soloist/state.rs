//! The player's state, derived from the events of Soloist's local API.
use super::{AudioEvent, DROPPED};
use crate::model::{ArtistRef, TrackInfo};
use serde_json::Value;
use std::time::Instant;

/// The status that Soloist reports.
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
    /// Whether the player is neither playing nor about to.
    pub fn is_quiet(self) -> bool {
        matches!(self, Self::Paused | Self::Idle)
    }
}

/// What the player is doing with the requested song.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Phase {
    /// No request. Playback is controlled from another device.
    #[default]
    External,
    /// The song is reserved, but the play command has not been sent.
    Reserved,
    /// The play command was sent, but Soloist has not reported the song.
    Requested,
    /// Soloist has reported the requested song.
    Confirmed,
    /// The song has ended by itself, and the next request is about to follow.
    /// Spotify may start a recommendation in between.
    Finished,
    /// The daemon stopped the song, or it was replaced from another device.
    Stopped,
}

pub(super) struct Ahead {
    pub uri: String,
    /// Soloist has reported the song in its queue.
    pub listed: bool,
}

/// Where the player was when an event arrived.
struct Before {
    position: u64,
    /// 0 if it is not known.
    duration: u64,
}
impl Before {
    fn is_near_end(&self, margin: u64) -> bool {
        self.duration > 0 && self.position.saturating_add(margin) >= self.duration
    }
}

#[derive(Default)]
pub(super) struct State {
    pub logged_in: bool,
    pub active: bool,
    pub uri: String,
    pub track: Option<TrackInfo>,
    pub status: Status,
    pub position: u64,
    pub at: Option<Instant>,
    pub speed: f64,
    pub duration: u64,
    pub request: u64,
    pub requested: String,
    pub phase: Phase,
    /// The daemon asked for the pause.
    pub manual_pause: bool,
    pub volume: Option<u8>,
    /// The volume at activation, and how long to defend it.
    pub start_volume: Option<(u8, Instant)>,
    pub received_auth: bool,
    /// The song was requested a second time.
    pub repeated: bool,
    /// Spotify's recommendations after the current song.
    pub recommended: Vec<String>,
    /// Crossfade length in milliseconds.
    pub fade: u64,
    /// The next song, already in Spotify's queue so that it can crossfade. Soloist
    /// cannot remove it again.
    pub ahead: Option<Ahead>,
    /// Spotify's queue contains other songs, for example added from a phone.
    pub others_queued: bool,
    /// Soloist has moved on to the queued song and is playing it.
    pub arrived: Option<String>,
    /// The player was audible when the current request was made.
    pub audible: bool,
}
impl State {
    /// The volume to restore if Spotify has just replaced it.
    pub fn replaced_volume(&mut self, event: &Value) -> Option<u8> {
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

    pub fn volume_event(&mut self, snapshot: &Value) -> Option<AudioEvent> {
        let value = snapshot["volume"].as_u64()?.min(100) as u8;
        self.volume = Some(value);
        Some(AudioEvent::Volume {
            value,
            observed_at: Instant::now(),
        })
    }

    pub fn position(&self) -> u64 {
        self.position.saturating_add(self.at.map_or(0, |at| {
            (at.elapsed().as_millis() as f64 * self.speed.max(0.0)) as u64
        }))
    }
    pub fn reserve(&mut self, uri: &str, request: u64) {
        self.audible = match self.status {
            Status::Loading => self.audible,
            status => matches!(status, Status::Playing | Status::Buffering),
        };
        self.request = request;
        self.requested = uri.into();
        self.phase = Phase::Requested;
        self.manual_pause = false;
        self.position = 0;
        self.at = Some(Instant::now());
        self.speed = 0.0;
        self.status = Status::Loading;
        self.repeated = false;
        if self.arrived.is_none() {
            self.recommended.clear();
        }
    }
    /// Soloist moved on to another song by itself.
    pub fn hand_over(&mut self, out: &mut Vec<AudioEvent>) {
        self.phase = Phase::Finished;
        out.push(AudioEvent::Ended {
            request: self.request,
        });
    }
    /// Update the state of the queued song.
    pub fn queue_event(&mut self, upcoming: &[Value], out: &mut Vec<AudioEvent>) {
        let uris = |source: &'static str| {
            upcoming
                .iter()
                .filter(move |next| next["source"] == source)
                .filter_map(|next| next["item"]["uri"].as_str())
        };
        self.recommended = uris("autoplay").map(str::to_owned).collect();
        let listed = uris("queue").any(|uri| self.is_ahead(uri));
        self.others_queued = uris("queue").count() > usize::from(listed);
        if listed {
            if let Some(ahead) = &mut self.ahead {
                ahead.listed = true;
            }
        } else if let Some(started) = self.ahead.take_if(|ahead| ahead.listed) {
            // A song that follows itself only changes the queue.
            if self.phase == Phase::Confirmed && started.uri == self.uri {
                self.arrived = Some(started.uri);
                self.hand_over(out);
            }
        }
    }
    /// The player stopped without loading the song. This can happen when the previous
    /// one ends at the same moment.
    pub fn dropped(&self) -> bool {
        self.phase == Phase::Requested
            && !self.manual_pause
            && self.status.is_quiet()
            && self.at.is_some_and(|at| at.elapsed() >= DROPPED)
    }
    pub fn set_active(&mut self, active: bool) {
        self.active = active;
        if !active && self.phase == Phase::Confirmed {
            // The daemon releases this request when Connect moves away. A later
            // snapshot must establish ownership again, even for the same URI.
            self.follow_external();
        }
    }
    pub fn event(&mut self, event: &Value) -> Vec<AudioEvent> {
        let mut out = Vec::new();
        match event["type"].as_str().unwrap_or("") {
            "auth_state" => self.auth_event(event, &mut out),
            "volume_changed" => out.extend(self.volume_event(event)),
            "queue_changed" => {
                let upcoming = event["upcoming"].as_array();
                let upcoming = upcoming.map_or(&[][..], Vec::as_slice);
                self.queue_event(upcoming, &mut out);
            }
            kind => self.playback_event(kind, event, &mut out),
        }
        out
    }
    fn auth_event(&mut self, event: &Value, out: &mut Vec<AudioEvent>) {
        self.received_auth = true;
        self.logged_in = event["logged_in"].as_bool().unwrap_or(false);
        self.set_active(event["is_active"].as_bool().unwrap_or(false));
        if self.logged_in {
            out.push(AudioEvent::Authenticated);
        }
        if !self.active {
            out.push(AudioEvent::Inactive);
        }
    }
    fn playback_event(&mut self, kind: &str, event: &Value, out: &mut Vec<AudioEvent>) {
        let snapshot = kind == "playback_state";
        if (snapshot || kind == "device_changed")
            && let Some(active) = event["is_active"].as_bool()
        {
            self.set_active(active);
            if !active {
                out.push(AudioEvent::Inactive);
            }
        }
        // Configuration/activation can replay the restored Spotify context.
        // Those snapshots do not acknowledge the track the queue selected.
        if self.phase == Phase::Reserved {
            return;
        }
        let uri = event["item"]["uri"].as_str();
        let volume_counts =
            snapshot && (self.phase != Phase::Requested || uri == Some(self.requested.as_str()));
        let before = Before {
            position: self.position(),
            duration: self.duration,
        };
        let mut new_song = false;
        if (snapshot || kind == "track_changed")
            && let Some(uri) = uri.filter(|uri| !uri.is_empty())
        {
            // A delayed snapshot for the old track must not replace a new
            // queue selection while its play command is still loading.
            if self.phase == Phase::Requested && uri != self.requested {
                return;
            }
            new_song = uri != self.uri;
            if new_song {
                self.leave_song(uri, &before, out);
            }
            self.song_event(uri, &event["item"], new_song);
        }
        let has_position = event["position"].is_object();
        if has_position {
            self.position_event(&event["position"], out);
        }
        if let Some(status) = event["status"].as_str() {
            let status = Status::parse(status);
            self.note_the_end(status, &before, out);
            if event.get("position").is_none() {
                if !new_song {
                    self.position = before.position;
                }
                self.at = Some(Instant::now());
                if status == Status::Playing {
                    self.speed = 1.0;
                }
            }
            self.set_status(status);
        }
        if matches!(
            kind,
            "playback_state" | "playback_changed" | "track_changed"
        ) {
            out.extend(self.report());
        }
        if volume_counts && let Some(volume) = self.volume_event(event) {
            // The volume of another device's song belongs to that song.
            if matches!(out.last(), Some(AudioEvent::ExternalState { .. })) {
                out.push(volume);
            } else {
                out.insert(0, volume);
            }
        }
    }
    /// Decide what it means that `next` replaces the current song: that it ended,
    /// or that someone chose another one on another device.
    fn leave_song(&mut self, next: &str, before: &Before, out: &mut Vec<AudioEvent>) {
        let handed_over = self.is_ahead(next);
        self.arrived = None;
        if handed_over {
            self.ahead = None;
        }
        match self.phase {
            Phase::Confirmed => {
                // The position may be out of date, for example after a seek.
                let fade = match self.fade {
                    0 => 0,
                    fade => fade.saturating_add(2000),
                };
                let margin = (before.duration / 10).min(2000).max(fade);
                if handed_over {
                    self.arrived = Some(next.to_owned());
                }
                if handed_over
                    || before.is_near_end(margin)
                    || self.recommended.iter().any(|uri| uri == next)
                {
                    self.hand_over(out);
                } else {
                    self.follow_external();
                }
            }
            Phase::Stopped => self.follow_external(),
            _ => {}
        }
    }
    fn song_event(&mut self, uri: &str, item: &Value, new: bool) {
        self.uri = uri.to_owned();
        self.track = track_from_entity(item);
        let duration = item["decorations"]["playback"]["duration_ms"].as_u64();
        if let Some(duration) = duration.filter(|duration| *duration > 0) {
            self.duration = duration;
        } else if new && uri != self.requested {
            self.duration = 0;
        }
        if uri == self.requested && self.phase == Phase::Requested {
            self.phase = Phase::Confirmed;
        }
        if new {
            self.position = 0;
            self.at = Some(Instant::now());
        }
    }
    fn position_event(&mut self, event: &Value, out: &mut Vec<AudioEvent>) {
        self.position = event["position_ms"].as_u64().unwrap_or(0);
        self.speed = event["speed"].as_f64().unwrap_or(0.0);
        let measured_at = event["timestamp_ms"].as_u64().unwrap_or(0);
        let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let age = now.saturating_sub(measured_at);
        // Without a time, or with one that cannot be right, it counts as new.
        if measured_at != 0 && age < 86_400_000 {
            let since = (age as f64 * self.speed.max(0.0)) as u64;
            self.position = self.position.saturating_add(since);
        }
        self.at = Some(Instant::now());
        if self.phase == Phase::Confirmed || self.phase == Phase::External && self.active {
            out.push(AudioEvent::Position {
                request: self.request,
                position: self.position,
            });
        }
    }
    /// Soloist does not say that a song ended, only that the player stopped.
    fn note_the_end(&mut self, status: Status, before: &Before, out: &mut Vec<AudioEvent>) {
        let margin = match status {
            // The player only becomes idle at the end of a song. That can happen
            // early after a seek.
            Status::Idle => (before.duration / 10).clamp(250, 10_000),
            Status::Paused if !self.manual_pause => 250,
            _ => return,
        };
        if self.phase == Phase::Confirmed && before.is_near_end(margin) {
            self.hand_over(out);
        }
    }
    fn set_status(&mut self, status: Status) {
        let resumed = self.status == Status::Paused && status == Status::Playing;
        if self.phase == Phase::Stopped && resumed {
            // Playback resumed from Spotify after an MPD stop.
            self.follow_external();
        }
        // A natural end may be followed by Spotify recommendation events
        // before the daemon loads its next queue entry or pauses at the end.
        // Only a confirmed pause completes that handoff.
        if self.phase == Phase::Finished && self.manual_pause && status.is_quiet() {
            self.phase = Phase::Stopped;
        }
        self.status = status;
        if status != Status::Playing {
            self.speed = 0.0;
        }
    }
    /// What is playing now, for the queue or as the choice of another device.
    fn report(&self) -> Option<AudioEvent> {
        if !self.active {
            return None;
        }
        let position = self.position();
        let playing = self.status == Status::Playing;
        match self.phase {
            Phase::Confirmed => Some(AudioEvent::State {
                request: self.request,
                position,
                playing,
            }),
            Phase::External => Some(AudioEvent::ExternalState {
                track: self.track.clone()?,
                position,
                playing,
                stopped: self.status == Status::Idle,
            }),
            _ => None,
        }
    }
    pub fn follow_external(&mut self) {
        self.request = 0;
        self.requested.clear();
        self.phase = Phase::External;
        self.manual_pause = false;
        self.arrived = None;
    }
    pub fn is_ahead(&self, uri: &str) -> bool {
        self.ahead.as_ref().is_some_and(|ahead| ahead.uri == uri)
    }
    /// Give up the current request. A song that has just ended stays finished, so
    /// that a recommendation is not mistaken for a choice on another device.
    pub fn stop(&mut self) {
        if self.phase != Phase::Finished {
            self.phase = Phase::Stopped;
        }
        self.arrived = None;
    }
    pub fn is_quiet(&self) -> bool {
        !self.active || self.status.is_quiet()
    }
    pub fn is_loading(&self) -> bool {
        match self.phase {
            Phase::Reserved | Phase::Requested => true,
            Phase::Confirmed => self.status == Status::Loading,
            _ => false,
        }
    }
    pub fn is_near_end(&self) -> bool {
        self.logged_in
            && self.active
            && self.phase == Phase::Confirmed
            && self.duration > 0
            && self.position().saturating_add(1000) >= self.duration
    }
}
fn track_from_entity(entity: &Value) -> Option<TrackInfo> {
    let uri = entity["uri"].as_str()?;
    if !uri.starts_with("spotify:track:") && !uri.starts_with("spotify:episode:") {
        return None;
    }
    let d = &entity["decorations"];
    let parent = &d["parent"]["entity"];
    let artist_refs: Vec<_> = d["creators"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|creator| {
            let creator = &creator["entity"];
            ArtistRef {
                id: creator["uri"]
                    .as_str()
                    .and_then(|u| u.strip_prefix("spotify:artist:"))
                    .map(str::to_owned),
                name: creator["decorations"]["identity"]["name"]
                    .as_str()
                    .unwrap_or("Unknown")
                    .into(),
            }
        })
        .collect();
    Some(TrackInfo {
        uri: Some(uri.into()),
        id: uri.strip_prefix("spotify:track:").map(str::to_owned),
        name: d["identity"]["name"].as_str().unwrap_or(uri).into(),
        artists: artist_refs.iter().map(|a| a.name.clone()).collect(),
        album_artists: parent["decorations"]["creators"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| {
                a["entity"]["decorations"]["identity"]["name"]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect(),
        artist_refs,
        album: parent["decorations"]["identity"]["name"]
            .as_str()
            .unwrap_or_default()
            .into(),
        album_id: parent["uri"]
            .as_str()
            .and_then(|u| u.strip_prefix("spotify:album:"))
            .map(str::to_owned),
        duration_ms: d["playback"]["duration_ms"].as_u64().unwrap_or(0),
        image_url: d["visual_identity"]["cover"]
            .as_array()
            .and_then(|covers| {
                covers
                    .iter()
                    .find(|c| c["size"] == "large")
                    .or_else(|| covers.first())
            })
            .and_then(|cover| cover["url"].as_str())
            .map(str::to_owned),
        explicit: d["playback"]["content_ratings"]
            .as_array()
            .is_some_and(|ratings| ratings.iter().any(|r| r == "explicit")),
        ..TrackInfo::default()
    })
}
