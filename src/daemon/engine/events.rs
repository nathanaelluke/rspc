//! What the players report: progress, the end of a song, errors and changes that
//! were made on another device.
use super::{
    Engine, PlayTarget,
    player::{Phase, Player, Source, StartTime, VolumeSource},
};
use crate::{
    daemon::Subsystem,
    model::TrackInfo,
    playback::{AudioEvent, Backend},
};
use anyhow::Result;
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tokio::sync::MutexGuard;

/// How long to try to reach a restarted MPD before pausing.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// A song that Spotify plays because of a choice on another device.
struct ExternalSong {
    track: TrackInfo,
    position: u64,
    playing: bool,
    stopped: bool,
}

/// Whether the event can start or stop playback, which only one task may do at a
/// time.
fn is_transition(backend: Backend, event: &AudioEvent) -> bool {
    match event {
        AudioEvent::Ended { .. }
        | AudioEvent::Error(_)
        | AudioEvent::ConnectionLost(_)
        | AudioEvent::Inactive => true,
        AudioEvent::ExternalState { .. } => backend == Backend::Spotify,
        _ => false,
    }
}

impl Engine {
    /// Whether the event is from a Soloist process that was replaced.
    fn is_outdated(&self, backend: Backend, epoch: u64) -> bool {
        backend == Backend::Spotify && self.spotify.epoch.load(Ordering::Relaxed) != epoch
    }

    pub async fn audio_event(&self, backend: Backend, epoch: u64, event: AudioEvent) -> Result<()> {
        if let AudioEvent::LibraryChanged { files } = event {
            self.changed([Subsystem::StoredPlaylist]);
            if files {
                self.changed([Subsystem::Database, Subsystem::Update]);
            }
            return Ok(());
        }
        if self.is_outdated(backend, epoch) {
            return Ok(());
        }
        if matches!(event, AudioEvent::Inactive) {
            let player = self.player.lock().await;
            if player.is_stopped() || player.is_loading() || player.backend() == Some(Backend::Mpd)
            {
                return Ok(());
            }
        }
        let _control = if is_transition(backend, &event) {
            Some(self.control.lock().await)
        } else {
            None
        };
        // Check after acquiring control: a replacement player may have started
        // while this event was waiting behind another transition.
        if self.is_outdated(backend, epoch) {
            return Ok(());
        }
        let mut p = self.player.lock().await;
        if backend == Backend::Mpd
            && (p.backend() != Some(Backend::Mpd) || p.request() != Some(epoch))
        {
            return Ok(());
        }
        if backend == Backend::Spotify && p.backend() == Some(Backend::Mpd) {
            // Spotify only takes over from MPD if it really plays.
            if !matches!(event, AudioEvent::ExternalState { playing: true, .. }) {
                return Ok(());
            }
            drop(p);
            let soloist = self.spotify.player.read().await.clone();
            if !soloist.is_some_and(|soloist| soloist.is_playing()) {
                return Ok(());
            }
            let local = self.local.player.read().await.clone();
            if let Some(local) = local {
                local.stop().await?;
            }
            p = self.player.lock().await;
        }
        match event {
            AudioEvent::Metadata { request, track } if p.request() == Some(request) => {
                self.metadata_changed(p, track).await;
            }
            AudioEvent::ExternalState {
                track,
                position,
                playing,
                stopped,
            } if !p.is_loading() => {
                let song = ExternalSong {
                    track,
                    position,
                    playing,
                    stopped,
                };
                self.follow_external(p, song).await?;
            }
            AudioEvent::Authenticated => {
                p.error.clear();
                drop(p);
                self.changed([Subsystem::Player]);
            }
            AudioEvent::State {
                request,
                position,
                playing,
            } if p.request() == Some(request) => {
                self.state_reported(p, backend, position, playing);
            }
            AudioEvent::Position { request, position }
                if p.request() == Some(request)
                    || (request == 0 && p.is_external() && !p.is_stopped()) =>
            {
                p.set_position(position);
            }
            AudioEvent::Ended { request }
                if p.request() == Some(request) && !p.is_stopped() && !p.is_loading() =>
            {
                drop(p);
                if let Err(error) = self.finish_queue().await {
                    self.fail(format!("{error:#}")).await;
                    return Err(error);
                }
            }
            AudioEvent::ConnectionLost(error) if backend == Backend::Mpd => {
                self.reconnect_local(p, _control, error).await;
            }
            AudioEvent::Error(error) => self.player_failed(p, backend, error).await,
            AudioEvent::Inactive if !p.is_loading() => {
                let left = p.leave_song();
                p.release(Phase::Stopped);
                p.position_ms = 0;
                p.pending_ids.clear();
                drop(p);
                self.record_listening(left);
                self.changed([Subsystem::Player]);
            }
            AudioEvent::Volume { value, observed_at } => {
                self.volume_reported(p, backend, value, observed_at);
            }
            _ => {}
        }
        Ok(())
    }

    async fn metadata_changed(&self, mut p: MutexGuard<'_, Player>, track: TrackInfo) {
        let Some(index) = p.queue.cursor() else {
            return;
        };
        let entry = &mut p.queue.entries[index];
        if entry.track.uri != track.uri || entry.track == track {
            return;
        }
        entry.track = track.clone();
        p.queue.changed();
        drop(p);
        self.catalog.remember(vec![track]).await;
        self.mark_dirty();
        self.changed([Subsystem::Playlist, Subsystem::Player]);
    }

    /// Show a song that was started on another device, and add it to the queue if
    /// it is missing there.
    async fn follow_external(
        &self,
        mut p: MutexGuard<'_, Player>,
        song: ExternalSong,
    ) -> Result<()> {
        let ExternalSong {
            track,
            position,
            playing,
            stopped,
        } = song;
        let same = |entry: &crate::daemon::queue::Entry| entry.track.uri == track.uri;
        let index = (p.queue.cursor())
            .filter(|&index| same(&p.queue.entries[index]))
            .or_else(|| p.queue.entries.iter().position(same));
        let (index, added) = match index {
            Some(index) => (index, false),
            // The queue was cleared since.
            None if p.is_stopped() && !playing && p.dismissed == track.uri => return Ok(()),
            None => {
                let end = p.queue.entries.len();
                p.queue.add(vec![track.clone()], end)?;
                (end, true)
            }
        };
        let mut queue_changed = added;
        // Keep richer catalog tags and duplicate entry IDs when possible.
        let entry = &mut p.queue.entries[index];
        if track.duration_ms > 0 && entry.track.duration_ms != track.duration_ms {
            entry.track.duration_ms = track.duration_ms;
            queue_changed = true;
        }
        let entry = entry.clone();
        let selected = p.queue.current != Some(entry.id);
        let first = !p.is_external() || selected;
        let left = if selected { p.leave_song() } else { None };
        p.queue.current = Some(entry.id);
        p.source = Source::External;
        p.pending_ids.clear();
        p.phase = match (stopped, playing) {
            (true, _) => Phase::Stopped,
            (false, true) => Phase::Playing,
            (false, false) => Phase::Paused,
        };
        p.set_position(position);
        p.error.clear();
        if queue_changed && !added {
            p.queue.changed();
        }
        drop(p);
        self.record_listening(left);
        self.catalog.remember(vec![entry.track.clone()]).await;
        if first && playing {
            self.record_play(entry.track);
        }
        if selected || queue_changed {
            self.mark_dirty();
        }
        self.changed([Subsystem::Player]);
        if queue_changed {
            self.changed([Subsystem::Playlist]);
        }
        Ok(())
    }

    /// The player started, paused or resumed the requested song.
    fn state_reported(
        &self,
        mut p: MutexGuard<'_, Player>,
        backend: Backend,
        position: u64,
        playing: bool,
    ) {
        p.set_position(position);
        let mut started = None;
        if let (true, Some(since)) = (playing, p.phase.loading_since()) {
            p.phase = Phase::Playing;
            if backend == Backend::Spotify {
                p.last_spotify_start = Some(StartTime {
                    setup: p.setup_time,
                    load: since.elapsed(),
                });
            }
            let entry = p
                .queue
                .cursor()
                .and_then(|index| p.queue.entries.get(index));
            started = entry.map(|entry| entry.track.clone());
        } else {
            p.set_playing(playing);
        }
        drop(p);
        if let Some(track) = started {
            self.record_play(track);
        }
        self.changed([Subsystem::Player]);
    }

    /// MPD was restarted or its connection broke. This must not look like the end of
    /// a song or lose the position. A paused song stays paused.
    async fn reconnect_local(
        &self,
        mut p: MutexGuard<'_, Player>,
        mut control: Option<MutexGuard<'_, ()>>,
        mut error: String,
    ) {
        let state = p.playback();
        let Some(entry) = state.entry else {
            return;
        };
        p.set_position(state.position_ms);
        p.release(Phase::Paused);
        drop(p);
        if state.playing {
            let deadline = Instant::now() + RECONNECT_TIMEOUT;
            for attempt in 0..4 {
                if Instant::now() >= deadline {
                    break;
                }
                if attempt > 0 {
                    drop(control.take());
                    tokio::time::sleep(Duration::from_millis(250 << (attempt - 1))).await;
                    control = Some(self.control.lock().await);
                    let p = self.player.lock().await;
                    if p.queue.current != Some(entry.id) || p.phase != Phase::Paused {
                        return;
                    }
                }
                match self
                    .start(PlayTarget::Id(entry.id), state.position_ms)
                    .await
                {
                    Ok(()) => return,
                    Err(latest) => {
                        self.gx.clear_failed(entry.id);
                        error = format!("{latest:#}");
                    }
                }
            }
        } else {
            // Release the dead connection, so that switching to Spotify works.
            let _starting = self.local.starting.lock().await;
            let local = self.local.player.write().await.take();
            if let Some(local) = local {
                local.shutdown().await;
            }
        }
        let mut p = self.player.lock().await;
        if p.queue.current != Some(entry.id) {
            return;
        }
        p.queue.current = Some(entry.id);
        p.set_position(state.position_ms);
        p.release(Phase::Paused);
        p.error = if state.playing {
            format!("MPD is gone, so the song is paused where it was. Resume to retry. {error}")
        } else {
            String::new()
        };
        drop(p);
        drop(control);
        self.changed([Subsystem::Player]);
    }

    async fn player_failed(&self, p: MutexGuard<'_, Player>, backend: Backend, error: String) {
        let playback = p.playback();
        drop(p);
        let died = backend == Backend::Spotify && playback.playing && {
            let soloist = self.spotify.player.read().await;
            soloist.as_ref().is_some_and(|soloist| soloist.invalid())
        };
        if let Some(entry) = playback.entry.filter(|_| died) {
            // That is not the fault of the song.
            self.gx.song_interrupted(entry.id, playback.position_ms);
        }
        let name = match backend {
            Backend::Spotify => "Soloist",
            Backend::Mpd => "MPD",
        };
        self.fail(format!("{name}: {error}")).await;
        if backend == Backend::Spotify {
            // A new player may be starting without the control lock.
            let _setup = self.spotify.starting.lock().await;
            let dead = (self.spotify.player.write().await).take_if(|soloist| soloist.invalid());
            if let Some(dead) = dead {
                dead.shutdown().await;
            }
        }
    }

    fn volume_reported(
        &self,
        mut p: MutexGuard<'_, Player>,
        backend: Backend,
        value: u8,
        observed_at: Instant,
    ) {
        let changed = p.volume != value;
        match p.volume_source {
            VolumeSource::Current { at, .. } if observed_at < at => return,
            _ if p.backend() == Some(backend) => p.set_volume(value, observed_at),
            // Soloist reports its own level as soon as it connects.
            VolumeSource::Unknown | VolumeSource::Idle => {
                p.volume = value;
                p.volume_source = VolumeSource::Idle;
            }
            _ => return,
        }
        drop(p);
        if changed {
            self.changed([Subsystem::Mixer]);
        }
    }
}
