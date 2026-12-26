//! The overlap between Spotify songs. Spotify's own player does the mixing. It
//! can only fade into a song that waits in its queue, so rspc hands over the
//! next song shortly before the current one ends.
//!
//! The length belongs to the Spotify account. rspc writes it only if the user
//! chose one here. It then also turns the overlap off for a song that nothing
//! from Spotify follows, as Spotify would fade into a suggestion of its own.
use super::engine::Engine;
use crate::{config::MAX_CROSSFADE, playback::Backend, soloist::Soloist};
use anyhow::Result;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// Time to change the setting and to load the next song before they overlap.
const LEAD: Duration = Duration::from_secs(12);
/// The setting can also change in Spotify's apps.
const CHECK_AGAIN: Duration = Duration::from_secs(15 * 60);
const RETRY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Crossfade {
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    /// Set with MPD's `crossfade` command, along with the config it replaced.
    chosen: Option<(u8, Option<u8>)>,
    /// What the account uses, and when that was last known.
    account: Option<(u8, Instant)>,
    retry_at: Option<Instant>,
}

/// The end of the song that is playing.
#[derive(Debug, PartialEq)]
struct Ending {
    request: u64,
    left: Duration,
    /// The Spotify song after it. Nothing else can overlap.
    next: Option<String>,
}

impl Crossfade {
    /// What the user chose in rspc. A later change of the config wins.
    pub fn chosen(&self, config: Option<u8>) -> Option<u8> {
        match self.state.lock().unwrap().chosen {
            Some((seconds, replaced)) if replaced == config => Some(seconds),
            _ => config,
        }
    }
    fn account(&self) -> Option<u8> {
        let known = self.state.lock().unwrap().account;
        known
            .filter(|(_, at)| at.elapsed() < CHECK_AGAIN)
            .map(|(seconds, _)| seconds)
    }
    fn waiting(&self) -> bool {
        let retry_at = self.state.lock().unwrap().retry_at;
        retry_at.is_some_and(|at| Instant::now() < at)
    }
    /// Read the account's setting, and write it if the user chose another one.
    async fn agree(&self, wanted: Option<u8>) -> Result<u8> {
        let known = self.account();
        let mut current = match known {
            Some(seconds) => seconds,
            None => crate::spotify::crossfade().await?,
        };
        let mut since = known.and_then(|_| self.state.lock().unwrap().account);
        if let Some(wanted) = wanted.filter(|wanted| *wanted != current) {
            // After a failure, only Spotify knows whether it was stored.
            self.state.lock().unwrap().account = None;
            crate::spotify::set_crossfade(wanted).await?;
            log::info!("songs on Spotify now overlap by {wanted} s");
            current = wanted;
            since = None;
        }
        let since = since.map_or_else(Instant::now, |(_, at)| at);
        self.state.lock().unwrap().account = Some((current, since));
        Ok(current)
    }
}

impl Engine {
    /// The overlap that the user chose in rspc, in seconds.
    pub fn crossfade(&self) -> Option<u8> {
        let config = self.catalog.playlist_settings.lock().unwrap().crossfade;
        self.crossfade.chosen(config)
    }
    pub fn set_crossfade(&self, seconds: u8) {
        let config = self.catalog.playlist_settings.lock().unwrap().crossfade;
        self.crossfade.state.lock().unwrap().chosen = Some((seconds.min(MAX_CROSSFADE), config));
        self.changed(vec!["options"]);
    }

    async fn ending(&self) -> Option<Ending> {
        let p = self.player.lock().await;
        if !p.playing
            || p.stopped
            || p.external
            || p.loading.is_some()
            || p.backend != Some(Backend::Spotify)
        {
            return None;
        }
        let state = p.playback();
        let duration = state.entry?.track.duration_ms;
        if duration == 0 {
            return None;
        }
        let next = p.next_song_position(p.queue.cursor()?);
        let next = next.and_then(|index| p.queue.entries[index].track.uri.clone());
        Some(Ending {
            request: p.request?,
            left: Duration::from_millis(duration.saturating_sub(state.position_ms)),
            next: next.filter(|uri| uri.starts_with("spotify:track:")),
        })
    }

    /// Get Spotify ready to fade from the song that is about to end into the
    /// next one. Without it the songs still follow each other as usual.
    pub async fn prepare_crossfade(&self) {
        let wanted = self.crossfade();
        let longest = wanted
            .unwrap_or(0)
            .max(self.crossfade.account().unwrap_or(MAX_CROSSFADE));
        let window = LEAD + Duration::from_secs(longest.into());
        let Some(ending) = self.ending().await.filter(|ending| ending.left <= window) else {
            return;
        };
        let soloist = self.soloist.read().await.clone();
        let Some(soloist) = soloist.filter(|soloist| !soloist.invalid()) else {
            return;
        };
        if self.crossfade.waiting() {
            return;
        }
        if let Err(error) = self.prepare_ending(&soloist, ending, wanted).await {
            if wanted.is_some() {
                log::warn!("songs may not overlap: {error:#}");
            } else {
                log::debug!("could not check for an overlap: {error:#}");
            }
            self.crossfade.state.lock().unwrap().retry_at = Some(Instant::now() + RETRY);
        }
    }

    async fn prepare_ending(
        &self,
        soloist: &Soloist,
        ending: Ending,
        wanted: Option<u8>,
    ) -> Result<()> {
        let next = ending.next.filter(|uri| soloist.can_queue(uri));
        let wanted = wanted.map(|seconds| if next.is_some() { seconds } else { 0 });
        let seconds = self.crossfade.agree(wanted).await?;
        soloist.set_fade(u64::from(seconds) * 1000);
        let Some(next) = next.filter(|_| seconds > 0) else {
            // Queueing without an overlap would only make the gap longer.
            return Ok(());
        };
        // The queue may have changed during the requests to Spotify.
        let _control = self.control.lock().await;
        let latest = self.ending().await;
        if latest.is_some_and(|latest| {
            latest.request == ending.request && latest.next.as_ref() == Some(&next)
        }) {
            soloist.queue_next(ending.request, &next).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
