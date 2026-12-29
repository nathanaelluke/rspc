//! Filters GX stars against user criteria and counts matching candidates.
use super::{CANDIDATES_PER_PICK, MIN_CANDIDATES, PickHistory};
use crate::daemon::gx::{
    criteria::{Criteria, artist_size, played, wants},
    galaxy::{Galaxy, Metadata, Star},
    history::History,
    vibe::{Exclusion, VibeMatcher},
};
use std::collections::HashSet;

/// Shares of 0 and 100 percent are strict limits.
pub fn wanted(criteria: &Criteria, star: &Star) -> bool {
    wants(criteria.heard, star.heard.is_some()) && wants(criteria.known, star.known_artist)
}

/// The target share of known songs, and of known artists among the new songs.
pub(super) fn shares(criteria: &Criteria) -> (f32, f32) {
    let Some(known) = criteria.known else {
        return (criteria.heard.unwrap_or(0.5), 0.5);
    };
    // Known songs are by known artists. By default they make up two thirds of
    // the known-artist share.
    let heard = (criteria.heard).unwrap_or_else(|| (known * 2.0 / 3.0).min(0.5));
    let new = (known - heard) / (1.0 - heard).max(f32::EPSILON);
    (heard, new.clamp(0.0, 1.0))
}

/// Number of new, unpicked songs that match with at least this strength.
pub fn count_new(
    galaxy: &Galaxy,
    criteria: &Criteria,
    history: &History,
    memory: &PickHistory,
    min_strength: f32,
) -> usize {
    let filter = Filter::new(galaxy, criteria);
    let offered: HashSet<&str> = memory.offered.iter().map(String::as_str).collect();
    (galaxy.stars.iter())
        .filter(|star| star.heard.is_none() && filter.allows(star))
        .filter(|star| min_strength == 0.0 || filter.strength(star) >= min_strength)
        .filter(|star| wanted(criteria, star))
        .filter(|star| !offered.contains(star.key.as_str()) && !history.heard(&star.key))
        .count()
}

/// Number of new songs that match, picked or not.
pub fn count_matching(galaxy: &Galaxy, criteria: &Criteria) -> usize {
    let filter = Filter::new(galaxy, criteria);
    let new = galaxy.stars.iter().filter(|star| star.heard.is_none());
    new.filter(|star| filter.allows(star) && wanted(criteria, star))
        .count()
}

/// Songs that can be picked while a search is still running.
pub fn usable_during_search(new: usize) -> usize {
    new / CANDIDATES_PER_PICK
}

/// Whether there are enough songs without another search.
pub fn has_enough(new: usize, count: usize) -> bool {
    new >= MIN_CANDIDATES.max(2 * count)
}

/// Checks songs against the criteria.
pub struct Filter<'a> {
    criteria: &'a Criteria,
    pub(super) vibes: Vec<VibeMatcher<'a>>,
    without: Vec<Exclusion<'a>>,
}

impl<'a> Filter<'a> {
    pub fn new(galaxy: &'a Galaxy, criteria: &'a Criteria) -> Self {
        let vibes = criteria.vibes.iter();
        Self {
            criteria,
            vibes: vibes.map(|term| VibeMatcher::new(galaxy, term)).collect(),
            without: (criteria.without.iter())
                .map(|term| Exclusion::new(term))
                .collect(),
        }
    }
    /// Whether the song matches the Vibe text, ignoring all other limits.
    pub fn matches_vibe(&self, star: &Star) -> bool {
        (self.vibes.is_empty() || self.vibes.iter().any(|vibe| vibe.fits(star)))
            && !self.without.iter().any(|unwanted| unwanted.is(star))
    }
    /// A Vibe text that matches no song.
    pub fn unknown(&self, galaxy: &Galaxy) -> Option<&'a str> {
        let mut vibes = self.criteria.vibes.iter().zip(&self.vibes);
        vibes
            .find(|(_, vibe)| !galaxy.stars.iter().any(|star| vibe.fits(star)))
            .map(|(term, _)| term.as_str())
    }
    pub(super) fn names_artist(&self, star: &Star) -> bool {
        self.vibes.iter().any(|vibe| vibe.by_artist(star))
    }
    /// Whether to use this song as a seed: if its popularity matches, or, without
    /// popularity limits, if its artist is not well known.
    pub fn can_seed(&self, song: &Metadata, listeners: Option<u64>) -> bool {
        (self.vibes.is_empty() || self.vibes.iter().any(|vibe| vibe.can_seed(&song.tags)))
            && !self
                .without
                .iter()
                .any(|unwanted| unwanted.tagged(&song.tags))
            && often_enough(self.criteria, song.plays)
            && self.artist_can_seed(listeners)
    }
    pub fn artist_can_seed(&self, listeners: Option<u64>) -> bool {
        if self.criteria.sized() {
            within(self.criteria.listeners, listeners)
        } else {
            listeners.is_none_or(|count| artist_size(count) == 0)
        }
    }
    pub fn sized(&self) -> bool {
        self.criteria.sized()
    }
    pub fn limits_artist_size(&self) -> bool {
        self.criteria.listeners.is_some()
    }
    pub(super) fn strength(&self, star: &Star) -> f32 {
        let strengths = self.vibes.iter().map(|vibe| vibe.strength(star));
        strengths.fold(0.0, f32::max)
    }
    /// Whether the song meets every limit.
    pub fn allows(&self, star: &Star) -> bool {
        let criteria = self.criteria;
        self.matches_vibe(star)
            && criteria.released.is_none_or(|(first, last)| {
                star.year.is_some_and(|year| (first..=last).contains(&year))
            })
            && often_enough(criteria, star.plays)
            && within(criteria.listeners, star.listeners)
    }
}

fn often_enough(criteria: &Criteria, plays: Option<u64>) -> bool {
    (criteria.plays).is_none_or(|range| plays.is_some_and(|count| played(range, count)))
}

fn within(range: Option<(u64, u64)>, value: Option<u64>) -> bool {
    range.is_none_or(|(least, most)| value.is_some_and(|value| (least..=most).contains(&value)))
}
