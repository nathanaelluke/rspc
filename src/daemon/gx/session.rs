//! Adds picked songs to the normal queue, either a fixed number or continuously
//! in endless mode.
mod orders;

use super::{
    Gx, Order, Planned, busy,
    criteria::{self, Criteria},
    galaxy::{Galaxy, Star},
    history::History,
    now,
    picker::{self, Batch, BatchRequest, Pick},
    regions::View,
    vibe,
};
use crate::{
    daemon::{
        Subsystem,
        engine::{Engine, Phase, PlayTarget},
    },
    model::TrackInfo,
};
use anyhow::{Context, Result, ensure};
use rand::seq::IteratorRandom;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Played songs to keep visible in endless mode.
const KEEP_PLAYED: usize = 50;
pub(super) const MAX_FAILURES: u32 = 3;
/// Maximum number of extra searches per order.
const MAX_EXTRA_SEARCHES: u32 = 5;
/// Target number of upcoming songs in endless mode.
const UPCOMING_SONGS: usize = 5;
/// Batches to try at once until enough songs are upcoming.
const MAX_BATCHES: usize = 4;
const NO_MATCHES: &str = "GX found no more matching songs in this search.";
const NO_ANSWER: &str = "Spotify did not answer. Please try again in a moment.";

/// A batch with the metadata of its songs, in the same order.
struct ChosenBatch {
    batch: Batch,
    tracks: Vec<TrackInfo>,
}

/// Keeps the queue filled. Runs for the life of the daemon.
pub async fn keep_queue_filled(engine: Arc<Engine>) {
    let mut events = engine.events.subscribe();
    let watched = |map: &HashMap<Subsystem, u64>| {
        (
            map.get(&Subsystem::Playlist).copied().unwrap_or(0),
            map.get(&Subsystem::Player).copied().unwrap_or(0),
        )
    };
    let mut seen = watched(&events.borrow_and_update());
    loop {
        if let Err(error) = Session::new(&engine).fill_queue().await {
            log::warn!("GX: {error:#}");
            engine.gx.set_problem(&format!("{error:#}"));
        }
        engine.gx.queue_passes.send_modify(|n| *n += 1);
        loop {
            tokio::select! {
                changed = events.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let next = watched(&events.borrow_and_update());
                    if next != seen {
                        seen = next;
                        break;
                    }
                }
                () = engine.gx.queue_wake.notified() => break,
            }
        }
    }
}

/// GX's access to the queue and the player.
pub struct Session<'a> {
    engine: &'a Engine,
    gx: &'a Gx,
}

impl<'a> Session<'a> {
    pub fn new(engine: &'a Engine) -> Self {
        Self {
            engine,
            gx: &engine.gx,
        }
    }

    /// Queue a batch using the current filters. Start playback if stopped.
    pub async fn add(&self, count: Option<usize>) -> Result<()> {
        let most = criteria::MAX_SONGS;
        ensure!(
            count.is_none_or(|count| (1..=most).contains(&count)),
            "GX adds 1 to {most} songs at once"
        );
        let stopped = self.engine.player.lock().await.phase == Phase::Stopped;
        {
            let mut state = self.gx.state();
            let count = count.unwrap_or_else(|| state.songs(&state.saved.inputs));
            let waiting = state.waiting_count();
            let count = count.min(most.saturating_sub(waiting));
            if count > 0 {
                let (inputs, search, searched) = (
                    state.saved.inputs.clone(),
                    state.search.requested,
                    state.search.requested <= state.search.finished,
                );
                state.orders.push(Order {
                    count,
                    inputs,
                    search,
                    searched,
                    extra_searches: 0,
                    added: HashSet::new(),
                    artists: Vec::new(),
                    picked_from: None,
                    search_helped: false,
                    center: None,
                });
            }
            state.out_of_songs |= stopped;
            state.recovery.failures = 0;
            state.problem = None;
        }
        self.gx.request_map();
        self.gx.notify();
        self.gx.queue_wake.notify_one();
        Ok(())
    }

    /// Replace the current song with a random pick from the selected region.
    /// Only the heard filter applies. An empty region includes the whole map.
    pub async fn play_from(&self, view: &str, region: &str) -> Result<()> {
        let view = (View::ALL.into_iter())
            .find(|other| other.name() == view)
            .with_context(|| format!("unknown GX view: {view}"))?;
        let (galaxy, heard) = {
            let state = self.gx.state();
            let heard = Gx::criteria(&state.saved.inputs).heard;
            (state.map.galaxy.clone(), heard)
        };
        let galaxy = galaxy.context("the galaxy is not ready yet")?;
        let current = {
            let queue = &self.engine.player.lock().await.queue;
            queue.entry().and_then(|entry| entry.track.uri.clone())
        };
        let star = random_star(&galaxy, view, region, |star| {
            star.track.uri.is_some()
                && star.track.uri != current
                && criteria::wants(heard, star.heard.is_some())
        })
        .with_context(|| format!("no songs are in {region}"))?;
        let track = star.track.as_ref().clone();
        let track = self.engine.catalog.remember(vec![track]);
        let track = track.into_iter().next().context("missing song")?;

        let _control = self.engine.control.lock().await;
        let (id, prev_current, old) = {
            let mut player = self.engine.player.lock().await;
            let place = player.queue.cursor().map_or(0, |index| index + 1);
            let prev_current = player.queue.current;
            // Without an active song there is nothing to replace.
            let old = prev_current.filter(|_| player.phase != Phase::Stopped);
            let id = player.queue.add(vec![track.clone()], place)?[0];
            let mut state = self.gx.state();
            state.problem = None;
            state.saved.batch = state.saved.batch.wrapping_add(1);
            let pick = Pick {
                uri: track.uri.clone().unwrap_or_default(),
                reason: String::new(),
                heard: star.heard.is_some(),
                at: star.at,
            };
            let song = Planned::new(id, state.saved.batch, region, &track, pick);
            state.saved.planned.push(song);
            (id, prev_current, old)
        };
        let result = self.engine.start(PlayTarget::Id(id), 0, 0).await;
        let gone = if result.is_ok() { old } else { Some(id) };
        {
            let mut player = self.engine.player.lock().await;
            let queue = &mut player.queue;
            // If the new song could not be started, restore the previous selection.
            if result.is_err() && queue.current == Some(id) {
                queue.current = prev_current;
            }
            if let Some(gone) = gone {
                let before = queue.entries.len();
                queue.entries.retain(|entry| entry.id != gone);
                if queue.entries.len() != before {
                    queue.changed();
                }
            }
        }
        if let Some(gone) = gone {
            let mut state = self.gx.state();
            state.saved.planned.retain(|song| song.id != gone);
            if result.is_err() && state.recovery.failed == Some(id) {
                state.recovery.failed = None;
            }
        }
        self.gx.save();
        self.engine.queue_changed().await;
        self.gx.notify();
        result
    }

    pub async fn set_endless(&self, on: bool) {
        let over = {
            let player = self.engine.player.lock().await;
            player.phase == Phase::Stopped && player.unplayed().next().is_none()
        };
        {
            let mut state = self.gx.state();
            state.saved.endless = on;
            if on {
                state.out_of_songs |= over;
                state.recovery.failures = 0;
            } else {
                state.replan = false;
                // Queued songs are treated like the user's own from here on.
                for song in &mut state.saved.planned {
                    song.endless = false;
                }
            }
            state.problem = None;
        }
        self.gx.save();
        if on {
            // Start the periodic map check.
            self.gx.map_wake.notify_one();
        }
        self.gx.notify();
        self.gx.queue_wake.notify_one();
    }

    pub(super) async fn fill_queue(&self) -> Result<()> {
        self.recover().await?;
        self.forget_removed_songs().await;
        let galaxy = {
            let state = self.gx.state();
            // Wait for the first map before changing the queue.
            match &state.map.galaxy {
                Some(galaxy) if state.saved.endless || !state.orders.is_empty() => galaxy.clone(),
                _ => return Ok(()),
            }
        };
        let mut added = Vec::new();
        while let Some(ready) = self.take_order(&galaxy) {
            added.extend(self.fill_order(&galaxy, ready).await);
        }
        let _control = self.engine.control.lock().await;
        let mut changed = !added.is_empty();
        if let Some((criteria, count, replan)) = self.endless_batch(&galaxy) {
            changed |= self.prune_queue(replan).await;
            let endless = self.add_endless_songs(&galaxy, &criteria, count).await;
            changed |= !endless.is_empty();
            added.extend(endless);
        }
        if changed {
            self.gx.save();
            self.engine.queue_changed().await;
            self.gx.notify();
        }
        // Skip songs that the user removed in the meantime.
        let first = {
            let queue = &self.engine.player.lock().await.queue;
            added.into_iter().find(|id| queue.index(*id).is_ok())
        };
        if let Some(id) = first
            && std::mem::take(&mut self.gx.state().out_of_songs)
        {
            self.engine.start(PlayTarget::Id(id), 0, 0).await?;
        }
        Ok(())
    }

    /// Forget songs that have left the queue.
    async fn forget_removed_songs(&self) {
        let forgotten = {
            let player = self.engine.player.lock().await;
            let entries = player.queue.entries.iter();
            let queue: Vec<u32> = entries.map(|entry| entry.id).collect();
            // Hold both locks, since songs may be added at the same time.
            let mut state = self.gx.state();
            let count = state.saved.planned.len();
            state.keep_planned(&queue);
            state.saved.planned.len() != count
        };
        if forgotten {
            self.gx.save();
            self.gx.notify();
        }
    }

    /// The filters, how many songs to add, and whether to choose the upcoming ones
    /// again. Filters that change later need another pass.
    fn endless_batch(&self, galaxy: &Galaxy) -> Option<(Criteria, usize, bool)> {
        let (criteria, count, pending, replan) = {
            let mut state = self.gx.state();
            if !state.saved.endless {
                return None;
            }
            let replan = std::mem::take(&mut state.replan);
            let inputs = &state.saved.inputs;
            (
                Gx::criteria(inputs),
                state.songs(inputs),
                state.search.pending(),
                replan,
            )
        };
        if (galaxy.partial || pending)
            && self.gx.available_early(galaxy, &criteria, UPCOMING_SONGS) < UPCOMING_SONGS
        {
            self.gx.state().replan |= replan;
            return None;
        }
        Some((criteria, count, replan))
    }

    /// Add batches until enough songs are upcoming.
    async fn add_endless_songs(
        &self,
        galaxy: &Galaxy,
        criteria: &Criteria,
        count: usize,
    ) -> Vec<u32> {
        let request = BatchRequest {
            criteria,
            count,
            repeat: true,
            without: &HashSet::new(),
            artists: &[],
            center: None,
            flow: true,
        };
        let mut added = Vec::new();
        for _ in 0..MAX_BATCHES {
            let upcoming = self.engine.player.lock().await.unplayed().count();
            if upcoming >= count.min(UPCOMING_SONGS) {
                break;
            }
            let Some(next) = self.choose(galaxy, &request) else {
                self.gx.set_problem(NO_MATCHES);
                break;
            };
            match self.append(next, true).await {
                Ok(ids) => added.extend(ids),
                Err(error) => {
                    self.gx.set_problem(&format!("{error:#}"));
                    break;
                }
            }
            self.search_if_few_left(galaxy, criteria);
        }
        added
    }

    fn search_if_few_left(&self, galaxy: &Galaxy, criteria: &Criteria) {
        if self.gx.count_new(galaxy, criteria) < super::MIN_UNPLAYED {
            self.gx.map_wake.notify_one();
        }
    }

    fn choose(&self, galaxy: &Galaxy, request: &BatchRequest) -> Option<ChosenBatch> {
        // Only this task changes the memory. Release the lock while picking.
        let (history, mut memory) = {
            let state = self.gx.state();
            (state.history.clone(), state.saved.memory.clone())
        };
        let batch = busy(|| {
            let mut rng = rand::rng();
            match history {
                Some(history) => {
                    let history = history.read();
                    picker::next_batch(galaxy, request, &history, &mut memory, now(), &mut rng)
                }
                None => picker::next_batch(
                    galaxy,
                    request,
                    &History::default(),
                    &mut memory,
                    now(),
                    &mut rng,
                ),
            }
        });
        self.gx.state().saved.memory = memory;
        let batch = batch?;
        let track = |pick: &Pick| {
            let star = galaxy.stars.get(galaxy.location(&pick.uri)?)?;
            Some(star.track.as_ref().clone())
        };
        let (picks, tracks) = batch
            .picks
            .into_iter()
            .filter_map(|pick| track(&pick).map(|track| (pick, track)))
            .unzip();
        let batch = Batch { picks, ..batch };
        Some(ChosenBatch { batch, tracks })
    }

    /// Add a batch at the end of the queue.
    async fn append(&self, next: ChosenBatch, endless: bool) -> Result<Vec<u32>> {
        let tracks = self.engine.catalog.remember(next.tracks);
        let ids = {
            let mut player = self.engine.player.lock().await;
            let end = player.queue.entries.len();
            player.queue.add(tracks.clone(), end)?
        };
        let mut state = self.gx.state();
        state.problem = None;
        state.saved.batch = state.saved.batch.wrapping_add(1);
        let batch = state.saved.batch;
        for ((pick, id), track) in next.batch.picks.into_iter().zip(&ids).zip(&tracks) {
            state.saved.planned.push(Planned {
                endless,
                ..Planned::new(*id, batch, &next.batch.name, track, pick)
            });
        }
        Ok(ids)
    }

    /// Move the user's own songs before the endless ones and remove old picks.
    async fn prune_queue(&self, replan: bool) -> bool {
        let mut player = self.engine.player.lock().await;
        let queue = &mut player.queue;
        let before: Vec<u32> = queue.entries.iter().map(|entry| entry.id).collect();
        let mut state = self.gx.state();
        let endless: HashSet<u32> = (state.saved.planned.iter())
            .filter(|song| song.endless)
            .map(|song| song.id)
            .collect();
        let start = queue.cursor().map_or(0, |index| index + 1);
        let mut upcoming = queue.entries.split_off(start);
        if replan {
            upcoming.retain(|entry| !endless.contains(&entry.id));
        }
        // A stable sort keeps the order of the user's own songs.
        upcoming.sort_by_key(|entry| endless.contains(&entry.id));
        let mut old = start.saturating_sub(1 + KEEP_PLAYED);
        queue.entries.retain(|entry| {
            let drop = old > 0 && endless.contains(&entry.id);
            old = old.saturating_sub(1);
            !drop
        });
        queue.entries.extend(upcoming);
        let after: Vec<u32> = queue.entries.iter().map(|entry| entry.id).collect();
        state.keep_planned(&after);
        if after != before {
            queue.changed();
        }
        after != before
    }

    /// Continue after a failed song: resume an interrupted one, or else skip it. Stops
    /// after several failures in a row.
    async fn recover(&self) -> Result<()> {
        if self.gx.state().recovery.failed.is_none() {
            return Ok(());
        }
        let _control = self.engine.control.lock().await;
        let (failed, resume_at) = {
            let recovery = &mut self.gx.state().recovery;
            let Some(id) = recovery.failed.take() else {
                return Ok(());
            };
            let interrupted = recovery.interrupted.take().filter(|song| song.0 == id);
            if recovery.failures >= MAX_FAILURES {
                return Ok(());
            }
            recovery.failures += 1;
            let resume = interrupted.filter(|_| recovery.retried != Some(id));
            if resume.is_some() {
                recovery.retried = Some(id);
            }
            (id, resume.map(|(_, position)| position))
        };
        if let Some(position) = resume_at {
            return self.engine.start(PlayTarget::Id(failed), position, 0).await;
        }
        let next = {
            let mut player = self.engine.player.lock().await;
            let Ok(index) = player.queue.index(failed) else {
                return Ok(());
            };
            player.queue.delete(index..index + 1)?;
            player.replacement()
        };
        self.engine.queue_changed().await;
        match next {
            Some(target) => self.engine.start(target, 0, 0).await,
            None => {
                self.gx.queue_ended();
                Ok(())
            }
        }
    }
}

impl Planned {
    fn new(id: u32, batch: u32, name: &str, track: &TrackInfo, pick: Pick) -> Self {
        Self {
            id,
            batch,
            endless: false,
            name: name.to_owned(),
            title: track.name.clone(),
            artist: track.artists.first().cloned().unwrap_or_default(),
            pick,
        }
    }
}

/// A random star from the region, or from the whole map if the region is empty.
fn random_star<'a>(
    galaxy: &'a Galaxy,
    view: View,
    region: &str,
    usable: impl Fn(&Star) -> bool,
) -> Option<&'a Star> {
    let (regions, region_of) = busy(|| galaxy.division(view));
    let wanted = regions.iter().position(|other| other.name == region);
    if wanted.is_none() && !region.is_empty() {
        return None;
    }
    let candidates = || {
        (galaxy.stars.iter().zip(region_of))
            .filter(|(star, of)| usable(star) && (wanted.is_none() || **of == wanted))
            .map(|(star, _)| star)
    };
    // Some stars are in a region only because of their position. Prefer songs
    // that have the clicked genre.
    let has_genre = |star: &&Star| {
        let mut tags = star.tags.iter();
        tags.any(|(tag, _)| vibe::contains_words(tag, region))
    };
    let by_genre = view == View::Genre && !region.is_empty();
    by_genre
        .then(|| candidates().filter(has_genre).choose(&mut rand::rng()))
        .flatten()
        .or_else(|| candidates().choose(&mut rand::rng()))
}
