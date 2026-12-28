//! Audio backend event handling.
use super::{
    Engine,
    player::{Phase, Player},
};
use crate::{
    daemon::Subsystem,
    playback::{AudioEvent, Backend},
};
use anyhow::Result;
use tokio::sync::MutexGuard;

fn is_transition(event: &AudioEvent) -> bool {
    matches!(event, AudioEvent::Ended { .. } | AudioEvent::Error(_))
}

impl Engine {
    pub async fn audio_event(
        &self,
        backend: Backend,
        _epoch: u64,
        event: AudioEvent,
    ) -> Result<()> {
        if let AudioEvent::LibraryChanged { files } = event {
            self.changed([Subsystem::StoredPlaylist]);
            if files {
                self.changed([Subsystem::Database, Subsystem::Update]);
            }
            return Ok(());
        }
        let _control = if is_transition(&event) {
            Some(self.control.lock().await)
        } else {
            None
        };
        let mut p = self.player.lock().await;
        if p.backend() != Some(backend) {
            return Ok(());
        }
        match event {
            AudioEvent::State {
                request,
                position,
                playing,
            } if p.request() == Some(request) => {
                self.state_reported(p, position, playing);
            }
            AudioEvent::Position { request, position } if p.request() == Some(request) => {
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
            AudioEvent::Error(error) => {
                drop(p);
                let name = match backend {
                    Backend::Spotify => "Spotify",
                    Backend::Mpd => "Local audio",
                };
                self.fail(format!("{name}: {error}")).await;
            }
            _ => {}
        }
        Ok(())
    }

    fn state_reported(&self, mut p: MutexGuard<'_, Player>, position: u64, playing: bool) {
        p.set_position(position);
        let mut started = None;
        if playing && p.phase.loading_since().is_some() {
            p.phase = Phase::Playing;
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
}
