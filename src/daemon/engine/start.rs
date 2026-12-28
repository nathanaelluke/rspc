//! Track startup and backend handoff.
use super::{
    Engine, PlayTarget,
    player::{Phase, Source, VolumeSource},
};
use crate::{
    daemon::{
        Subsystem, local,
        queue::{Entry, POSITION_OUT_OF_RANGE},
    },
    playback::Backend,
    soloist::Soloist,
};
use anyhow::{Context, Result};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Instant,
};

/// The player that is about to get a song, and the number of the request.
enum Output {
    /// The demo plays nothing.
    Silent,
    Spotify(Arc<Soloist>, u64),
    Mpd(Arc<local::Player>, u64),
}
impl Output {
    fn request(&self) -> Option<u64> {
        match self {
            Self::Silent => None,
            Self::Spotify(_, request) | Self::Mpd(_, request) => Some(*request),
        }
    }
    async fn load(&self, uri: &str, volume: Option<u8>, position_ms: u64) -> Result<()> {
        match self {
            Self::Silent => Ok(()),
            Self::Spotify(player, _) => {
                player.load(uri, volume).await?;
                if position_ms == 0 {
                    return Ok(());
                }
                player.seek(position_ms.min(u32::MAX.into()) as u32).await
            }
            Self::Mpd(player, request) => player.load(uri, *request, volume, position_ms).await,
        }
    }
}

impl Engine {
    // Playback and queue mutations share the control lock. State reads only
    // need the short-lived player lock, even while a backend is connecting.
    // The caller holds the control lock.
    pub(in crate::daemon) async fn start(
        &self,
        target: PlayTarget,
        position_ms: u64,
    ) -> Result<()> {
        let started = Instant::now();
        let entry = {
            let queue = &self.player.lock().await.queue;
            let entry = queue.entries.get(target.index(queue)?);
            entry.context(POSITION_OUT_OF_RANGE)?.clone()
        };
        let uri = entry.track.uri.as_deref();
        let uri = uri.context("this song cannot be played")?;
        let backend = Backend::for_uri(uri)?;
        let mut volume = self.player.lock().await.start_volume();
        let output = if self.catalog.account.is_demo() {
            Output::Silent
        } else {
            match backend {
                Backend::Spotify => self.reserve_spotify(&entry, uri, &mut volume).await?,
                Backend::Mpd => self.reserve_mpd(&mut volume).await?,
            }
        };
        self.gx.playback_taken_over();
        let left = {
            let mut p = self.player.lock().await;
            if p.is_stopped() || p.is_external() {
                p.shuffle = None;
            } else if matches!(target, PlayTarget::Shuffled(_))
                && let Some(shuffle) = &mut p.shuffle
            {
                shuffle.advance_cycle();
            }
            // Resuming at a position continues the same play.
            let resumed = position_ms > 0 && p.queue.current == Some(entry.id);
            let left = if resumed { None } else { p.leave_song() };
            p.queue.current = Some(entry.id);
            p.phase = match output {
                Output::Silent => Phase::Playing,
                _ => Phase::loading(),
            };
            p.set_position(position_ms);
            p.setup_time = started.elapsed();
            p.error.clear();
            p.source = Source::Rspc {
                backend,
                request: output.request(),
            };
            if let Some(volume) = volume {
                p.set_volume(volume, Instant::now());
            }
            left
        };
        // The selection has changed even if its player fails from here on.
        self.mark_dirty();
        let result = output.load(uri, volume, position_ms).await;
        // Writing the history to disk must not delay the song.
        self.record_listening(left);
        if let Err(error) = result {
            self.fail(error.to_string()).await;
            return Err(error);
        }
        self.sync_pending().await;
        self.changed([Subsystem::Player]);
        Ok(())
    }

    /// Prepare Soloist for a song and stop MPD, which may know a newer volume.
    async fn reserve_spotify(
        &self,
        entry: &Entry,
        uri: &str,
        volume: &mut Option<u8>,
    ) -> Result<Output> {
        let soloist = self.soloist().await?;
        let local = self.local.player.read().await.clone();
        if let Some(local) = local {
            if self.player.lock().await.backend() == Some(Backend::Mpd)
                && let Some(latest) = local.mixer_volume().await
            {
                *volume = Some(latest);
            }
            if let Err(error) = local.stop().await {
                self.stop_playing().await;
                return Err(error);
            }
        }
        let request = soloist.reserve(uri, entry.track.duration_ms)?;
        Ok(Output::Spotify(soloist, request))
    }

    /// Connect to MPD and make Spotify quiet. A volume from the last session is
    /// not used if MPD is quieter by now.
    async fn reserve_mpd(&self, volume: &mut Option<u8>) -> Result<Output> {
        let local = self.local().await?;
        let source = self.player.lock().await.volume_source;
        if matches!(source, VolumeSource::Restored { .. })
            && let Some(latest) = self.catalog.local.volume().await
        {
            *volume = volume.map(|level| level.min(latest));
        }
        let _setup = self.spotify.starting.lock().await;
        let soloist = self.spotify.player.read().await.clone();
        if let Some(soloist) = soloist
            && let Err(error) = soloist.suspend().await
        {
            // It ignores the song that it still plays by now, so nothing would
            // notice the end of that song.
            self.stop_playing().await;
            return Err(error);
        }
        let request = self.local.request.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Output::Mpd(local, request))
    }
}
