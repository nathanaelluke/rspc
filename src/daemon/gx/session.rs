//! Plays what the picker chooses through the ordinary queue. The previous
//! queue is set aside and comes back when GX stops.
use super::{
    Planned,
    galaxy::Galaxy,
    now,
    picker::{self, Batch},
    read_json,
    space::Spot,
};
use crate::{
    daemon::{
        engine::{Engine, PlayTarget, Player},
        queue::{Entry, Queue},
    },
    model::TrackInfo,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc};

/// Played songs that stay visible in the queue.
const KEEP_PLAYED: usize = 10;
/// Leaving a batch after this many skips in it.
const SKIPS: usize = 2;
const MAX_FAILURES: u32 = 3;

/// The queue and modes from before GX started.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Aside {
    entries: Vec<Entry>,
    current: Option<u32>,
    repeat: bool,
    random: bool,
    single: u8,
    consume: bool,
    consume_oneshot: bool,
}

struct Upcoming {
    batch: Batch,
    tracks: Vec<TrackInfo>,
}

impl Engine {
    pub async fn gx_start(&self) {
        {
            let mut state = self.gx.state();
            if !state.saved.on {
                state.saved.on = true;
                state.saved.begun = false;
                state.saved.planned.clear();
                state.failures = 0;
            }
            state.failed = None;
            state.problem = None;
        }
        self.gx.save();
        self.gx_wanted();
        self.gx_changed();
        self.gx.feed.notify_one();
    }

    /// Leave this batch and play another one now.
    pub fn gx_next(&self) {
        {
            let mut state = self.gx.state();
            if !state.saved.on {
                return;
            }
            state.replan = true;
            state.jump = true;
        }
        self.gx.feed.notify_one();
    }

    /// Stop choosing. The current song goes on, then the previous queue does.
    pub async fn gx_stop(&self) -> Result<()> {
        let _control = self.control.lock().await;
        let begun = {
            let mut state = self.gx.state();
            state.saved.on = false;
            (state.replan, state.jump) = (false, false);
            std::mem::take(&mut state.saved.begun)
        };
        if begun {
            let aside = self.gx_aside();
            let planned: HashSet<u32> = {
                let mut state = self.gx.state();
                state.saved.planned.drain(..).map(|song| song.id).collect()
            };
            let leftover = {
                let mut player = self.player.lock().await;
                let p = &mut *player;
                let leftover = restore(p, aside, &planned);
                p.queue.changed();
                leftover
            };
            self.gx.state().saved.leftover = leftover;
            if let Some(files) = &self.gx.files {
                let _ = std::fs::remove_file(&files.queue);
            }
            self.queue_changed().await;
            self.changed(vec!["options", "player"]);
        }
        self.gx.save();
        self.gx_changed();
        Ok(())
    }

    /// The user cleared the queue to play something else.
    pub(in crate::daemon) fn gx_abandon(&self) {
        {
            let mut state = self.gx.state();
            if !state.saved.begun {
                return;
            }
            state.saved.on = false;
            state.saved.begun = false;
            state.saved.planned.clear();
            state.saved.leftover = None;
            state.aside = None;
        }
        if let Some(files) = &self.gx.files {
            let _ = std::fs::remove_file(&files.queue);
        }
        self.gx.save();
        self.gx_changed();
    }

    fn gx_aside(&self) -> Aside {
        self.gx.state().aside.take().unwrap_or_else(|| {
            self.gx
                .files
                .as_ref()
                .map(|files| read_json(&files.queue))
                .unwrap_or_default()
        })
    }

    /// The next batch for the current wishes, with everything needed to play.
    fn gx_choose(&self, galaxy: &Galaxy) -> Option<Upcoming> {
        let mut state = self.gx.state();
        let wishes = super::Gx::wishes(&state.saved.inputs);
        let mut memory = std::mem::take(&mut state.saved.memory);
        let empty = Default::default();
        let history = state.history.as_ref().unwrap_or(&empty);
        let batch = picker::next_batch(
            galaxy,
            &wishes,
            history,
            &mut memory,
            now(),
            &mut rand::rng(),
        );
        state.saved.memory = memory;
        drop(state);
        let mut batch = batch?;
        let mut tracks = Vec::new();
        batch.picks.retain(|pick| {
            let star = galaxy
                .stars
                .iter()
                .find(|star| star.track.uri.as_deref() == Some(&pick.uri));
            tracks.extend(star.map(|star| star.track.clone()));
            star.is_some()
        });
        Some(Upcoming { batch, tracks })
    }

    pub(super) async fn gx_feed(&self) -> Result<()> {
        self.gx_clean_up().await;
        let galaxy = {
            let state = self.gx.state();
            if !state.saved.on {
                return Ok(());
            }
            // Without a map, the queue stays as it is until there is one.
            let Some(galaxy) = state.galaxy.clone() else {
                return Ok(());
            };
            galaxy
        };
        let _control = self.control.lock().await;
        if !self.gx.state().saved.on {
            return Ok(());
        }
        if !self.gx.state().saved.begun {
            return self.gx_begin(&galaxy).await;
        }
        self.gx_recover().await?;
        let (replan, jump) = {
            let mut state = self.gx.state();
            (
                std::mem::take(&mut state.replan),
                std::mem::take(&mut state.jump),
            )
        };
        let mut changed = self.gx_tidy(replan).await;
        let batch_size = super::Gx::wishes(&self.gx.state().saved.inputs).batch;
        let mut first = None;
        // The rest of this batch and the whole next one are always visible.
        for _ in 0..4 {
            if self.gx_upcoming().await >= batch_size {
                break;
            }
            let Some(next) = self.gx_choose(&galaxy) else {
                self.gx.state().problem =
                    Some("No songs fit everything you typed. Try to loosen a box.".into());
                self.gx_changed();
                break;
            };
            let ids = self.gx_append(next).await?;
            first = first.or(ids.first().copied());
            changed = true;
        }
        if jump && let Some(id) = first {
            self.play_inner(PlayTarget::Id(id)).await?;
        }
        if changed {
            self.gx.save();
            self.queue_changed().await;
            self.gx_changed();
        }
        Ok(())
    }

    /// Set the queue aside and play the first batch.
    async fn gx_begin(&self, galaxy: &Arc<Galaxy>) -> Result<()> {
        let Some(first) = self.gx_choose(galaxy) else {
            let mut state = self.gx.state();
            let news = "No songs fit everything you typed. Try to loosen a box.";
            if state.problem.as_deref() != Some(news) {
                state.problem = Some(news.into());
                drop(state);
                self.gx_changed();
            }
            return Ok(());
        };
        let aside = {
            let mut player = self.player.lock().await;
            let p = &mut *player;
            let aside = Aside {
                entries: std::mem::take(&mut p.queue.entries),
                current: p.queue.current.take(),
                repeat: std::mem::take(&mut p.repeat),
                random: std::mem::take(&mut p.random),
                single: std::mem::take(&mut p.single),
                consume: std::mem::take(&mut p.queue.consume),
                consume_oneshot: std::mem::take(&mut p.queue.consume_oneshot),
            };
            p.queue.changed();
            aside
        };
        if let Some(files) = &self.gx.files {
            let saved = serde_json::to_vec(&aside)
                .map_err(Into::into)
                .and_then(|bytes| crate::paths::write_private_file_atomic(&files.queue, &bytes));
            if let Err(error) = saved {
                let mut player = self.player.lock().await;
                restore(&mut player, aside, &HashSet::new());
                self.gx.state().saved.on = false;
                return Err(error).context("GX could not set the queue aside");
            }
        }
        {
            let mut state = self.gx.state();
            state.aside = Some(aside);
            state.saved.begun = true;
            state.saved.planned.clear();
            state.saved.leftover = None;
            (state.replan, state.jump) = (false, false);
        }
        let ids = self.gx_append(first).await?;
        self.gx.save();
        self.queue_changed().await;
        self.changed(vec!["options"]);
        self.gx_changed();
        if let Some(id) = ids.first() {
            self.play_inner(PlayTarget::Id(*id)).await?;
        }
        self.gx.feed.notify_one();
        Ok(())
    }

    async fn gx_append(&self, next: Upcoming) -> Result<Vec<u32>> {
        let tracks = self.catalog.remember(next.tracks).await;
        let titles: Vec<_> = tracks
            .iter()
            .map(|track| {
                let artist = track.artists.first().cloned().unwrap_or_default();
                (track.name.clone(), artist)
            })
            .collect();
        let ids = {
            let mut player = self.player.lock().await;
            let end = player.queue.entries.len();
            player.queue.add(tracks, end)?
        };
        let mut state = self.gx.state();
        state.problem = None;
        state.saved.batch = state.saved.batch.wrapping_add(1);
        let batch = state.saved.batch;
        for ((pick, id), (title, artist)) in next.batch.picks.into_iter().zip(&ids).zip(titles) {
            state.saved.planned.push(Planned {
                id: *id,
                batch,
                name: next.batch.name.clone(),
                title,
                artist,
                pick,
                skipped: false,
            });
        }
        Ok(ids)
    }

    async fn gx_upcoming(&self) -> usize {
        let player = self.player.lock().await;
        let start = player.queue.cursor().map_or(0, |index| index + 1);
        let state = self.gx.state();
        player.queue.entries[start..]
            .iter()
            .filter(|entry| state.saved.planned.iter().any(|song| song.id == entry.id))
            .count()
    }

    /// Follow what happened to the queue: songs the user added go first, songs
    /// the user removed are forgotten, and old ones make room.
    async fn gx_tidy(&self, replan: bool) -> bool {
        let mut player = self.player.lock().await;
        let queue = &mut player.queue;
        let before: Vec<u32> = queue.entries.iter().map(|entry| entry.id).collect();
        let mut state = self.gx.state();
        let planned: HashSet<u32> = state.saved.planned.iter().map(|song| song.id).collect();
        let start = queue.cursor().map_or(0, |index| index + 1);
        let mut upcoming = queue.entries.split_off(start);
        if replan {
            upcoming.retain(|entry| !planned.contains(&entry.id));
        }
        // Stable, so the user's own order stays.
        upcoming.sort_by_key(|entry| planned.contains(&entry.id));
        let mut old = start.saturating_sub(1 + KEEP_PLAYED);
        queue.entries.retain(|entry| {
            let drop = old > 0 && planned.contains(&entry.id);
            old = old.saturating_sub(1);
            !drop
        });
        queue.entries.extend(upcoming);
        let after: Vec<u32> = queue.entries.iter().map(|entry| entry.id).collect();
        let live: HashSet<u32> = after.iter().copied().collect();
        let count = state.saved.planned.len();
        state.saved.planned.retain(|song| live.contains(&song.id));
        if after != before {
            queue.changed();
        }
        after != before || count != state.saved.planned.len()
    }

    /// Remove the last song of a finished session once it is over.
    async fn gx_clean_up(&self) {
        let Some(id) = self.gx.state().saved.leftover else {
            return;
        };
        {
            let mut player = self.player.lock().await;
            if player.queue.current == Some(id) && !player.stopped {
                return;
            }
            let queue = &mut player.queue;
            if let Ok(index) = queue.index(id) {
                // A stopped player goes on with the song after it.
                let _ = queue.delete(index, index + 1);
            }
        }
        self.gx.state().saved.leftover = None;
        self.gx.save();
        self.queue_changed().await;
    }

    /// Go past songs that cannot be played, but not on and on.
    async fn gx_recover(&self) -> Result<()> {
        let failed = {
            let mut state = self.gx.state();
            let Some(id) = state.failed.take() else {
                return Ok(());
            };
            if !state.saved.planned.iter().any(|song| song.id == id)
                || state.failures >= MAX_FAILURES
            {
                return Ok(());
            }
            state.failures += 1;
            id
        };
        let next = {
            let mut player = self.player.lock().await;
            let index = player.queue.index(failed)?;
            player.queue.delete(index, index + 1)?;
            player.queue.current
        };
        self.queue_changed().await;
        match next {
            Some(id) => self.play_inner(PlayTarget::Id(id)).await,
            None => Ok(()),
        }
    }

    /// The player gave up on the current song.
    pub(in crate::daemon) fn gx_failed(&self, id: Option<u32>) {
        let mut state = self.gx.state();
        if state.saved.begun {
            state.failed = id;
            drop(state);
            self.gx.feed.notify_one();
        }
    }

    /// Called before the user moves on to the next song. Skipping twice in a
    /// batch means that its sound is not wanted now.
    pub(in crate::daemon) async fn gx_skipping(&self) {
        let mut player = self.player.lock().await;
        let playback = player.playback();
        let Some(entry) = playback.entry else { return };
        let early =
            playback.position_ms.saturating_mul(5) < entry.track.duration_ms.saturating_mul(2);
        let mut state = self.gx.state();
        if !state.saved.begun || !early {
            return;
        }
        let Some(song) = state
            .saved
            .planned
            .iter_mut()
            .find(|song| song.id == entry.id)
        else {
            return;
        };
        song.skipped = true;
        let batch = song.batch;
        let songs = || {
            state
                .saved
                .planned
                .iter()
                .filter(|song| song.batch == batch)
        };
        if songs().filter(|song| song.skipped).count() < SKIPS {
            return;
        }
        let spots: Vec<Spot> = songs()
            .filter(|song| song.skipped)
            .filter_map(|song| {
                let galaxy = state.galaxy.as_ref()?;
                galaxy
                    .stars
                    .iter()
                    .find(|star| star.track.uri.as_deref() == Some(&song.pick.uri))
                    .map(|star| star.spot.clone())
            })
            .collect();
        let rest: HashSet<u32> = songs()
            .map(|song| song.id)
            .filter(|id| *id != entry.id)
            .collect();
        // Only when something else is ready to play.
        let start = player.queue.cursor().map_or(0, |index| index + 1);
        let other = player.queue.entries[start..]
            .iter()
            .any(|entry| !rest.contains(&entry.id));
        if other {
            let mut index = 0;
            player.queue.entries.retain(|entry| {
                index += 1;
                index <= start || !rest.contains(&entry.id)
            });
            player.queue.changed();
        }
        if !spots.is_empty() {
            state.saved.memory.dislike(Spot::mean(&spots));
        }
    }
}

/// Bring the old queue back around the song that is playing. Returns that
/// song's ID; it leaves the queue when it is over.
fn restore(p: &mut Player, aside: Aside, planned: &HashSet<u32>) -> Option<u32> {
    let Queue {
        entries, current, ..
    } = &mut p.queue;
    let playing = current.filter(|_| !p.stopped);
    let start = entries
        .iter()
        .position(|entry| Some(entry.id) == *current)
        .map_or(0, |index| index + 1);
    // Songs the user queued during the session still come next.
    let mut own: Vec<Entry> = Vec::new();
    let mut now = None;
    for (index, entry) in std::mem::take(entries).into_iter().enumerate() {
        if Some(entry.id) == playing {
            now = Some(entry);
        } else if index >= start && !planned.contains(&entry.id) {
            own.push(entry);
        }
    }
    let position = aside
        .entries
        .iter()
        .position(|entry| Some(entry.id) == aside.current)
        .map_or(0, |index| index + 1);
    let mut restored = aside.entries;
    let rest = restored.split_off(position);
    let leftover = now
        .as_ref()
        .map(|entry| entry.id)
        .filter(|id| planned.contains(id));
    *current = now.as_ref().map(|entry| entry.id).or(aside.current);
    restored.extend(now);
    restored.extend(own);
    restored.extend(rest);
    *entries = restored;
    p.repeat = aside.repeat;
    p.random = aside.random;
    p.single = aside.single;
    p.queue.consume = aside.consume;
    p.queue.consume_oneshot = aside.consume_oneshot;
    p.queue.changed();
    leftover
}
