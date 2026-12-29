//! Fulfils explicit GX Add orders, retrying searches when matches run short.
use super::{ChosenBatch, MAX_EXTRA_SEARCHES, NO_ANSWER, NO_MATCHES, Session};
use crate::daemon::gx::{
    Gx, Order,
    criteria::{self, Criteria},
    galaxy::Galaxy,
    history::folded,
    picker::BatchRequest,
};
use std::collections::HashSet;

impl Session<'_> {
    /// The oldest order and how many of its songs can be picked now, if any.
    /// While a search is active, use each map at most once per order.
    pub(super) fn next_order(&self, galaxy: &Galaxy) -> Option<(Order, usize)> {
        let (order, early) = {
            let state = self.gx.state();
            let order = state.orders.first()?;
            let early = galaxy.partial || !order.searched || state.search.running;
            if early && order.picked_from == Some(state.map.built) {
                return None;
            }
            (order.clone(), early)
        };
        let available = if early {
            let criteria = Gx::criteria(&order.inputs);
            self.gx.available_early(galaxy, &criteria, order.count)
        } else {
            order.count
        };
        let mut state = self.gx.state();
        let built = state.map.built;
        // The user may have cleared the queue in the meantime.
        let waiting = state.order(order.id).filter(|_| available > 0)?;
        waiting.picked_from = Some(built);
        Some((order, available))
    }

    /// Add as many songs as are available, and keep the order if some are missing.
    pub(super) async fn fill_order(
        &self,
        galaxy: &Galaxy,
        mut order: Order,
        available: usize,
    ) -> Vec<u32> {
        let criteria = Gx::criteria(&order.inputs);
        let (batches, may_search) = self
            .choose_for_order(galaxy, &criteria, &mut order, available)
            .await;
        let chosen: usize = batches.iter().map(|batch| batch.tracks.len()).sum();
        let missing = available - chosen;

        let _control = self.engine.control.lock().await;
        let mut ids = Vec::new();
        if self.gx.state().order(order.id).is_none() {
            return ids;
        }
        for batch in batches {
            let uris = batch.batch.picks.iter().map(|pick| pick.uri.clone());
            order.added.extend(uris);
            match self.append(batch, false).await {
                Ok(more) => ids.extend(more),
                Err(error) => {
                    self.gx.state().orders.retain(|other| other.id != order.id);
                    self.gx.set_problem(&format!("{error:#}"));
                    return ids;
                }
            }
        }
        if available < order.count {
            order.count -= chosen;
            order.search_helped |= chosen > 0;
            if let Some(waiting) = self.gx.state().order(order.id) {
                // The search may have ended in the meantime.
                order.searched = waiting.searched;
                order.picked_from = waiting.picked_from;
                *waiting = order;
            }
            return ids;
        }
        self.gx.state().orders.retain(|other| other.id != order.id);
        // Ignore searches for other criteria.
        self.gx.search_changed.notify_waiters();
        self.search_if_few_left(galaxy, &criteria);
        if missing > 0 && may_search {
            self.search_again(order, missing);
        } else {
            self.explain_missing(&order, missing);
        }
        ids
    }

    /// Choose up to `available` songs. Also returns whether another search may
    /// find the missing ones.
    async fn choose_for_order(
        &self,
        galaxy: &Galaxy,
        criteria: &Criteria,
        order: &mut Order,
        available: usize,
    ) -> (Vec<ChosenBatch>, bool) {
        let mut present: HashSet<String> = {
            let player = self.engine.player.lock().await;
            let entries = player
                .unplayed()
                .filter_map(|entry| entry.track.uri.clone());
            entries.collect()
        };
        present.extend(order.added.iter().cloned());
        let more_to_come = available < order.count;
        let wants_new = criteria::wants(criteria.heard, false);
        // Repeat earlier songs only after a search found no new ones.
        let mut repeat = !(more_to_come || wants_new && order.extra_searches < MAX_EXTRA_SEARCHES);
        let mut batches: Vec<ChosenBatch> = Vec::new();
        let mut left = available;
        while left > 0 {
            let request = BatchRequest {
                criteria,
                count: left,
                repeat,
                without: &present,
                artists: &order.artists,
                center: order.center.as_deref(),
                flow: false,
            };
            let Some(next) = self.choose(galaxy, &request) else {
                if repeat || more_to_come {
                    break;
                }
                // Search again only if the last search found something.
                let answered = self.gx.state().search.failed_at.is_none();
                let helped =
                    order.extra_searches == 0 || order.search_helped || !batches.is_empty();
                if answered && helped {
                    return (batches, true);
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
            // Choosing many songs is slow, so let other tasks run in between.
            tokio::task::yield_now().await;
        }
        (batches, false)
    }

    /// Put the order back and start a search for the missing songs.
    fn search_again(&self, mut order: Order, missing: usize) {
        let mut state = self.gx.state();
        state.search.requested += 1;
        order.search = state.search.requested;
        order.searched = false;
        order.count = missing;
        order.search_helped = false;
        order.extra_searches += 1;
        state.orders.insert(0, order);
        self.gx.map_wake.notify_one();
    }

    fn explain_missing(&self, order: &Order, missing: usize) {
        let count = order.added.len();
        if count == 0 {
            let offline = {
                let mut state = self.gx.state();
                state.out_of_songs &= state.saved.endless;
                state.search.failed_at.is_some()
            };
            self.gx
                .set_problem(if offline { NO_ANSWER } else { NO_MATCHES });
        } else if missing > 0 {
            let songs = if count == 1 { "song fits" } else { "songs fit" };
            self.gx
                .set_problem(&format!("Only {count} more {songs} what you typed."));
        }
    }
}
