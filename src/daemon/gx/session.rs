//! Puts what the picker chooses into the ordinary queue: a number of songs, or
//! always more before the queue runs out.
use super::{
    Order, Planned, busy,
    galaxy::Galaxy,
    history::folded,
    now,
    picker::{self, Ask, Batch, Pick},
    read_json, regions,
    wishes::{self, Wishes},
};
use crate::{
    daemon::{
        engine::{Engine, PlayTarget},
        queue::Entry,
    },
    model::TrackInfo,
};
use anyhow::{Context, Result, ensure};
use rand::seq::IteratorRandom;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

/// Played songs of an endless queue that stay visible.
const KEEP_PLAYED: usize = 50;
const MAX_FAILURES: u32 = 3;
/// How often to search for the songs that are still missing.
const ROUNDS: u32 = 5;
/// An endless queue has at least this many songs ahead, unless it adds fewer at
/// once.
const AHEAD: usize = 5;
const NOTHING_FITS: &str = "No songs fit everything you typed. Try to loosen a box.";
const NO_ANSWER: &str = "Spotify did not answer. Please try again in a moment.";

struct Upcoming {
    batch: Batch,
    tracks: Vec<TrackInfo>,
}

impl Engine {
    /// Add this many songs, or as many as the box says. They play at once if
    /// nothing else does.
    pub async fn gx_add(&self, count: Option<usize>) -> Result<()> {
        let most = wishes::MAX_SONGS;
        ensure!(
            count.is_none_or(|count| (1..=most).contains(&count)),
            "GX adds 1 to {most} songs at once"
        );
        let stopped = self.player.lock().await.stopped;
        {
            let mut state = self.gx.state();
            let count = count.unwrap_or_else(|| wishes::songs(&state.saved.inputs).0);
            let waiting: usize = state.orders.iter().map(|order| order.count).sum();
            let count = count.min(most.saturating_sub(waiting));
            if count > 0 {
                let (inputs, asked) = (state.saved.inputs.clone(), state.asked);
                state.orders.push(Order {
                    count,
                    inputs,
                    asked,
                    added: HashSet::new(),
                    artists: Vec::new(),
                    drawn: None,
                    useful: false,
                    center: None,
                    rounds: 0,
                });
            }
            state.dry |= stopped;
            state.failures = 0;
            state.problem = None;
        }
        self.gx_wanted();
        self.gx_changed();
        self.gx.feed.notify_one();
        Ok(())
    }

    /// Play any song from the region with this name in one of the views, or from
    /// anywhere without a name. Of the boxes, only the one for songs heard before
    /// counts. It takes the place of the current song in the queue.
    pub async fn gx_play(&self, view: &str, region: &str) -> Result<()> {
        let (galaxy, heard) = {
            let state = self.gx.state();
            let heard = super::Gx::wishes(&state.saved.inputs).heard;
            (state.galaxy.clone(), heard)
        };
        let galaxy = galaxy.context("the galaxy is not ready yet")?;
        let current = self
            .playback()
            .await
            .entry
            .and_then(|entry| entry.track.uri);
        ensure!(regions::VIEWS.contains(&view), "unknown GX view: {view}");
        let (names, of) = busy(|| regions::divide(&galaxy, view));
        let wanted = names.iter().position(|other| other.name == region);
        let (star, _) = (galaxy.stars.iter().zip(of))
            .filter(|(star, _)| star.track.uri.is_some() && star.track.uri != current)
            .filter(|(star, _)| wishes::wants(heard, star.heard.is_some()))
            .filter(|(_, of)| region.is_empty() || wanted.is_some() && *of == wanted)
            .choose(&mut rand::rng())
            .with_context(|| format!("no songs are in {region}"))?;
        let track = self
            .catalog
            .remember(vec![star.track.as_ref().clone()])
            .await;
        let track = track.into_iter().next().context("missing song")?;
        let title = track.name.clone();
        let artist = track.artists.first().cloned().unwrap_or_default();
        let pick = Pick {
            uri: track.uri.clone().unwrap_or_default(),
            reason: String::new(),
            heard: star.heard.is_some(),
            at: star.at,
        };

        let _control = self.control.lock().await;
        let (id, old) = {
            let mut player = self.player.lock().await;
            let place = player.queue.cursor().map_or(0, |index| index + 1);
            // While nothing plays there is nothing to replace.
            let old = player.queue.current.filter(|_| !player.stopped);
            let id = player.queue.add(vec![track], place)?[0];
            let mut state = self.gx.state();
            state.problem = None;
            state.saved.batch = state.saved.batch.wrapping_add(1);
            let batch = state.saved.batch;
            state.saved.planned.push(Planned {
                id,
                batch,
                endless: false,
                name: region.to_owned(),
                title,
                artist,
                pick,
            });
            (id, old)
        };
        let result = self.play_inner(PlayTarget::Id(id)).await;
        {
            let mut player = self.player.lock().await;
            let queue = &mut player.queue;
            // If it could not even be tried, whatever plays goes on.
            let gone = if queue.current == Some(id) {
                old
            } else {
                Some(id)
            };
            queue.entries.retain(|entry| Some(entry.id) != gone);
            queue.changed();
        }
        self.gx.save();
        self.queue_changed().await;
        self.gx_changed();
        result
    }

    /// Whether to add songs whenever the queue is about to end.
    pub async fn gx_endless(&self, on: bool) {
        let over = {
            let player = self.player.lock().await;
            player.stopped && player.unplayed().next().is_none()
        };
        {
            let mut state = self.gx.state();
            state.saved.endless = on;
            if on {
                state.dry |= over;
                state.failures = 0;
            } else {
                state.replan = false;
                // What is in the queue now belongs to the user.
                for song in &mut state.saved.planned {
                    song.endless = false;
                }
            }
            state.problem = None;
        }
        self.gx.save();
        self.gx_wanted();
        self.gx_changed();
        self.gx.feed.notify_one();
    }

    /// The user cleared the queue to play something else.
    pub(in crate::daemon) fn gx_abandon(&self) {
        {
            let mut state = self.gx.state();
            state.orders.clear();
            state.cleared += 1;
            state.dry = false;
            self.gx.typed.notify_waiters();
            if !state.saved.endless && state.saved.planned.is_empty() {
                return;
            }
            state.saved.endless = false;
            state.saved.planned.clear();
        }
        self.gx.save();
        self.gx_changed();
    }

    /// The queue has ended, or the user decided what happens instead.
    pub(in crate::daemon) fn gx_dry(&self, dry: bool) {
        let mut state = self.gx.state();
        state.dry = dry && state.saved.endless;
    }

    /// The next batch, with everything needed to play.
    fn gx_choose(&self, galaxy: &Galaxy, ask: &Ask) -> Option<Upcoming> {
        // Nothing else changes the memory, and the player needs the rest.
        let (history, mut memory) = {
            let state = self.gx.state();
            (
                state.history.clone().unwrap_or_default(),
                state.saved.memory.clone(),
            )
        };
        let batch = busy(|| {
            picker::next_batch(galaxy, ask, &history, &mut memory, now(), &mut rand::rng())
        });
        self.gx.state().saved.memory = memory;
        let batch = batch?;
        let stars: HashMap<&str, &TrackInfo> = galaxy
            .stars
            .iter()
            .filter_map(|star| Some((star.track.uri.as_deref()?, star.track.as_ref())))
            .collect();
        let track = |pick: &Pick| stars.get(pick.uri.as_str()).map(|track| (*track).clone());
        let (picks, tracks) = batch
            .picks
            .into_iter()
            .filter_map(|pick| track(&pick).map(|track| (pick, track)))
            .unzip();
        let batch = Batch { picks, ..batch };
        Some(Upcoming { batch, tracks })
    }

    pub(super) async fn gx_feed(&self) -> Result<()> {
        self.gx_recover().await?;
        self.gx_forget().await;
        let galaxy = {
            let state = self.gx.state();
            // Without a map, the queue stays as it is until there is one.
            match &state.galaxy {
                Some(galaxy) if state.saved.endless || !state.orders.is_empty() => galaxy.clone(),
                _ => return Ok(()),
            }
        };
        let mut added = Vec::new();
        while let Some((order, most, cleared)) = self.gx_order(&galaxy) {
            added.extend(self.gx_fill(&galaxy, order, most, cleared).await);
        }
        let _control = self.control.lock().await;
        let mut changed = !added.is_empty();
        if self.gx_may_go_on(&galaxy) {
            let replan = std::mem::take(&mut self.gx.state().replan);
            changed |= self.gx_tidy(replan).await;
            let inputs = self.gx.state().saved.inputs.clone();
            let wishes = super::Gx::wishes(&inputs);
            let ask = Ask {
                wishes: &wishes,
                count: wishes::songs(&inputs).0,
                repeat: true,
                without: &HashSet::new(),
                artists: &[],
                center: None,
                flow: true,
            };
            for _ in 0..4 {
                if self.player.lock().await.unplayed().count() >= ask.count.min(AHEAD) {
                    break;
                }
                let Some(next) = self.gx_choose(&galaxy, &ask) else {
                    self.gx_problem(NOTHING_FITS);
                    break;
                };
                match self.gx_append(next, true).await {
                    Ok(ids) => added.extend(ids),
                    Err(error) => {
                        self.gx_problem(&format!("{error:#}"));
                        break;
                    }
                }
                changed = true;
                self.gx_restock(&galaxy, &wishes);
            }
        }
        if changed {
            self.gx.save();
            self.queue_changed().await;
            self.gx_changed();
        }
        // The user may have removed some already.
        let first = {
            let queue = &self.player.lock().await.queue;
            added.into_iter().find(|id| queue.index(*id).is_ok())
        };
        if let Some(id) = first
            && std::mem::take(&mut self.gx.state().dry)
        {
            self.play_inner(PlayTarget::Id(id)).await?;
        }
        Ok(())
    }

    /// Songs that left the queue are not on the map anymore.
    async fn gx_forget(&self) {
        let forgotten = {
            let player = self.player.lock().await;
            let entries = player.queue.entries.iter();
            let queue: Vec<u32> = entries.map(|entry| entry.id).collect();
            // Songs may be added at the same time, so keep both locked.
            let mut state = self.gx.state();
            let count = state.saved.planned.len();
            state.forget(&queue);
            state.saved.planned.len() != count
        };
        if forgotten {
            self.gx.save();
            self.gx_changed();
        }
    }

    fn gx_problem(&self, text: &str) {
        let mut state = self.gx.state();
        if state.problem.as_deref() != Some(text) {
            state.problem = Some(text.to_owned());
            drop(state);
            self.gx_changed();
        }
    }

    /// The next songs to add, how many of them now, and how often the queue was
    /// cleared before. While others are on their way, every map gives a few of
    /// the best that it has.
    fn gx_order(&self, galaxy: &Galaxy) -> Option<(Order, usize, u64)> {
        let (count, asked, hurry) = {
            let state = self.gx.state();
            let order = state.orders.first()?;
            let hurry = order.asked > state.answered || state.searching;
            if hurry && order.drawn == Some(state.maps) {
                return None;
            }
            let hurry = hurry.then(|| super::Gx::wishes(&order.inputs));
            (order.count, order.asked, hurry)
        };
        let most = hurry.map_or(count, |wishes| self.gx.choice(galaxy, &wishes, count));
        let mut state = self.gx.state();
        // The user may have cleared the queue in the meantime.
        let same = |order: &Order| order.asked == asked && order.count == count;
        if most == 0 || !state.orders.first().is_some_and(same) {
            return None;
        }
        let mut order = state.orders.remove(0);
        order.drawn = Some(state.maps);
        Some((order, most, state.cleared))
    }

    /// Whether an endless queue has all it needs to choose well.
    fn gx_may_go_on(&self, galaxy: &Galaxy) -> bool {
        let wishes = {
            let state = self.gx.state();
            // A search may be about to begin.
            let searching = state.searching || state.asked > state.answered;
            if !state.saved.endless || !searching {
                return state.saved.endless;
            }
            super::Gx::wishes(&state.saved.inputs)
        };
        self.gx.choice(galaxy, &wishes, AHEAD) == AHEAD
    }

    /// Add the songs that were asked for, all similar and each only once.
    async fn gx_fill(
        &self,
        galaxy: &Galaxy,
        mut order: Order,
        most: usize,
        cleared: u64,
    ) -> Vec<u32> {
        let wishes = super::Gx::wishes(&order.inputs);
        let mut present: HashSet<String> = {
            let player = self.player.lock().await;
            let entries = player
                .unplayed()
                .filter_map(|entry| entry.track.uri.clone());
            entries.collect()
        };
        present.extend(order.added.iter().cloned());
        let mut batches: Vec<Upcoming> = Vec::new();
        let mut left = most;
        let more_to_come = most < order.count;
        // Songs that were picked before come back only when no search finds
        // others.
        let may_search =
            more_to_come || wishes::wants(wishes.heard, false) && order.rounds < ROUNDS;
        let mut search = false;
        let mut repeat = !may_search;
        while left > 0 {
            let ask = Ask {
                wishes: &wishes,
                count: left,
                repeat,
                without: &present,
                artists: &order.artists,
                center: order.center.as_deref(),
                flow: false,
            };
            let Some(next) = self.gx_choose(galaxy, &ask) else {
                if repeat || more_to_come {
                    break;
                }
                // The last search must have been of use to try another one.
                let answered = self.gx.state().failed_at.is_none();
                search = answered && (order.rounds == 0 || order.useful || !batches.is_empty());
                if search {
                    break;
                }
                repeat = true;
                continue;
            };
            left -= next.tracks.len();
            present.extend(next.batch.picks.iter().map(|pick| pick.uri.clone()));
            let artists = next.tracks.iter().filter_map(|track| track.artists.first());
            order.artists.extend(artists.map(|name| folded(name)));
            order
                .center
                .get_or_insert_with(|| next.batch.center.clone());
            batches.push(next);
            // A long list takes a while to choose.
            tokio::task::yield_now().await;
        }
        let _control = self.control.lock().await;
        let mut ids = Vec::new();
        if self.gx.state().cleared != cleared {
            return ids;
        }
        for batch in batches {
            let uris = batch.batch.picks.iter().map(|pick| pick.uri.clone());
            order.added.extend(uris);
            match self.gx_append(batch, false).await {
                Ok(more) => ids.extend(more),
                Err(error) => {
                    self.gx_problem(&format!("{error:#}"));
                    return ids;
                }
            }
        }
        if more_to_come {
            order.count -= most - left;
            order.useful |= left < most;
            self.gx.state().orders.insert(0, order);
            return ids;
        }
        // The search was for this order, unless the boxes still say the same.
        self.gx.typed.notify_waiters();
        self.gx_restock(galaxy, &wishes);
        if search {
            let mut state = self.gx.state();
            state.asked += 1;
            order.asked = state.asked;
            order.count = left;
            order.useful = false;
            order.rounds += 1;
            state.orders.insert(0, order);
            self.gx.prepare.notify_one();
        } else if order.added.is_empty() {
            let mut state = self.gx.state();
            state.dry &= state.saved.endless;
            let offline = state.failed_at.is_some();
            drop(state);
            self.gx_problem(if offline { NO_ANSWER } else { NOTHING_FITS });
        } else if left > 0 {
            let count = order.added.len();
            let songs = if count == 1 { "song fits" } else { "songs fit" };
            self.gx_problem(&format!("Only {count} more {songs} what you typed."));
        }
        ids
    }

    /// Look for more songs before the last ones are used up.
    fn gx_restock(&self, galaxy: &Galaxy, wishes: &Wishes) {
        if self.gx.fresh(galaxy, wishes) < super::THIN {
            self.gx.prepare.notify_one();
        }
    }

    /// Add a batch. What an endless queue adds stays behind all other songs.
    async fn gx_append(&self, next: Upcoming, endless: bool) -> Result<Vec<u32>> {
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
                endless,
                name: next.batch.name.clone(),
                title,
                artist,
                pick,
            });
        }
        Ok(ids)
    }

    /// Keep an endless queue in order: songs the user added go first, songs the
    /// user removed are forgotten, and old ones make room.
    async fn gx_tidy(&self, replan: bool) -> bool {
        let mut player = self.player.lock().await;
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
        // Stable, so the user's own order stays.
        upcoming.sort_by_key(|entry| endless.contains(&entry.id));
        let mut old = start.saturating_sub(1 + KEEP_PLAYED);
        queue.entries.retain(|entry| {
            let drop = old > 0 && endless.contains(&entry.id);
            old = old.saturating_sub(1);
            !drop
        });
        queue.entries.extend(upcoming);
        let after: Vec<u32> = queue.entries.iter().map(|entry| entry.id).collect();
        state.forget(&after);
        if after != before {
            queue.changed();
        }
        after != before
    }

    /// Go past songs that cannot be played, but not on and on.
    async fn gx_recover(&self) -> Result<()> {
        let _control = self.control.lock().await;
        let (failed, resume) = {
            let mut state = self.gx.state();
            let Some(id) = state.failed.take() else {
                return Ok(());
            };
            let interrupted = state.interrupted.take().filter(|song| song.0 == id);
            if state.failures >= MAX_FAILURES {
                return Ok(());
            }
            state.failures += 1;
            let resume = interrupted.filter(|_| state.resumed != Some(id));
            if resume.is_some() {
                state.resumed = Some(id);
            }
            (id, resume)
        };
        if let Some((id, position)) = resume {
            return self.play_inner_at(PlayTarget::Id(id), position).await;
        }
        let next = {
            let mut player = self.player.lock().await;
            let Ok(index) = player.queue.index(failed) else {
                return Ok(());
            };
            player.queue.delete(index, index + 1)?;
            player.queue.current
        };
        self.queue_changed().await;
        match next {
            Some(id) => self.play_inner(PlayTarget::Id(id)).await,
            None => {
                // An endless queue goes on with what comes next.
                self.gx_dry(true);
                Ok(())
            }
        }
    }

    /// The player died while it played this song.
    pub(in crate::daemon) fn gx_interrupted(&self, id: u32, position_ms: u64) {
        let mut state = self.gx.state();
        if state.has_planned(id) {
            state.interrupted = Some((id, position_ms));
        }
    }

    /// The player gave up on the current song.
    pub(in crate::daemon) fn gx_failed(&self, id: Option<u32>) {
        let mut state = self.gx.state();
        if let Some(id) = id
            && state.has_planned(id)
        {
            state.failed = Some(id);
            drop(state);
            self.gx.feed.notify_one();
        }
    }

    /// The first beta set the queue aside while GX played. Bring it back.
    pub(super) async fn gx_reunite(&self) {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Aside {
            entries: Vec<Entry>,
            current: Option<u32>,
            repeat: bool,
            random: bool,
            single: u8,
            consume: bool,
            consume_oneshot: bool,
        }
        let Some(path) = self.gx.files.as_ref().map(|files| files.queue.clone()) else {
            return;
        };
        if !path.exists() {
            return;
        }
        let _control = self.control.lock().await;
        let mut aside: Aside = read_json(&path);
        {
            let mut player = self.player.lock().await;
            let p = &mut *player;
            let live: HashSet<u32> = p.queue.entries.iter().map(|entry| entry.id).collect();
            aside.entries.retain(|entry| !live.contains(&entry.id));
            p.queue.entries.splice(0..0, aside.entries);
            p.queue.current = p.queue.current.or(aside.current);
            p.repeat = aside.repeat;
            p.random = aside.random;
            p.single = aside.single;
            p.queue.consume = aside.consume;
            p.queue.consume_oneshot = aside.consume_oneshot;
            p.queue.changed();
        }
        self.queue_changed().await;
        self.changed(vec!["options"]);
        // The copy may go only once the queue itself is safe.
        match self.flush().await {
            Ok(()) => {
                let _ = std::fs::remove_file(&path);
            }
            Err(error) => log::warn!("saving the queue: {error:#}"),
        }
    }
}
