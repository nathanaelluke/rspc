//! Ranks candidate tracks one by one for a GX batch and formats pick reasons.
use super::{
    ARTIST_GAP, BatchRequest, MIN_BATCH, PREVIOUS_WEIGHT, PickHistory, REST_DAYS, SHARE_PENALTY,
    SIZE_PENALTY, filter::shares, wanted,
};
use crate::daemon::gx::{
    DAY,
    criteria::Criteria,
    galaxy::{Galaxy, Origin, Star},
    history::History,
    links::Direction,
    space::Position,
};
use std::collections::{HashMap, HashSet};

pub(super) struct Candidate<'a> {
    pub(super) star: &'a Star,
    /// Index of the artist.
    pub(super) artist: usize,
    /// Unset if the listener count is unknown.
    pub(super) size: Option<usize>,
    /// Similarity to the start of the batch, to the last songs (a ring buffer), and to
    /// the previous song.
    pub(super) start: f32,
    pub(super) recent: [f32; ARTIST_GAP - 1],
    pub(super) previous: f32,
    /// By an artist named in the Vibe text.
    pub(super) by_named_artist: bool,
    /// Score without the similarity to the batch.
    pub(super) value: f32,
    pub(super) taken: bool,
}

/// How many songs of each kind a batch still needs.
pub(super) struct Quotas {
    pub(super) size: usize,
    heard: usize,
    pub(super) heard_left: usize,
    pub(super) new_left: usize,
    /// New songs by known artists.
    known_left: usize,
}

impl Quotas {
    pub(super) fn new(criteria: &Criteria, memory: &mut PickHistory, size: usize) -> Self {
        let (heard, known) = shares(criteria);
        let heard = quota(&mut memory.heard_due, heard, size);
        Self {
            size,
            heard,
            heard_left: heard,
            new_left: size - heard,
            known_left: quota(&mut memory.known_due, known, size - heard),
        }
    }

    /// Alternate known and new songs in proportion, starting with a known one.
    fn wants_heard(&self) -> bool {
        let new = self.size - self.heard;
        self.new_left == 0
            || self.heard_left > 0
                && self.heard_left * new.max(1) >= self.new_left * self.heard.max(1)
    }

    fn count(&mut self, star: &Star) {
        if star.heard.is_some() {
            self.heard_left = self.heard_left.saturating_sub(1);
        } else {
            self.new_left = self.new_left.saturating_sub(1);
            self.known_left = (self.known_left).saturating_sub(usize::from(star.known_artist));
        }
    }
}

/// The songs of a batch, chosen one after the other.
pub(super) struct Selection<'a> {
    pub(super) criteria: &'a Criteria,
    pub(super) candidates: Vec<Candidate<'a>>,
    /// Where the batch starts.
    pub(super) anchors: Position,
    pub(super) previous: Position,
    pub(super) quotas: Quotas,
    /// The number of songs of each artist, and how many are allowed.
    pub(super) by_artist: Vec<usize>,
    pub(super) artist_limit: usize,
    pub(super) prior_artists: usize,
    pub(super) last_artists: [usize; ARTIST_GAP - 1],
    pub(super) chosen: Vec<&'a Star>,
}

/// A candidate and its score.
#[derive(Clone, Copy)]
struct Ranked {
    score: f32,
    index: usize,
}

/// The best candidate under each set of rules, strictest first.
#[derive(Default)]
struct Ranking {
    /// Follows all rules.
    strict: Option<Ranked>,
    any_size: Option<Ranked>,
    /// Ignores the share of known artists, too.
    any_artist_share: Option<Ranked>,
    /// Allows songs by the same artist close to each other.
    repeated_artist: Option<Ranked>,
    /// Ignores all shares, but not how close the songs of an artist are.
    any_share: Option<Ranked>,
    anything: Option<Ranked>,
}

impl Ranking {
    fn note(best: &mut Option<Ranked>, fits: bool, new: Ranked) {
        if fits && best.is_none_or(|best| new.score >= best.score) {
            *best = Some(new);
        }
    }

    /// The strictest rules that any candidate follows, without the artist size.
    fn relaxed(&self) -> Option<Ranked> {
        self.any_size
            .or(self.any_artist_share)
            .or(self.repeated_artist)
            .or(self.any_share)
            .or(self.anything)
    }
}

impl<'a> Selection<'a> {
    /// Add the best remaining song. Returns false if there is none.
    pub(super) fn add_next(&mut self, memory: &mut PickHistory) -> bool {
        let want_heard = self.quotas.wants_heard();
        let want_size = (!want_heard && !self.criteria.sized()).then(|| memory.most_lacking_size());
        let best = self.rank(want_heard, want_size);
        let Some(index) = self.decide(&best) else {
            return false;
        };
        let pick = &mut self.candidates[index];
        pick.taken = true;
        if let Some(wanted) = want_size {
            memory.count_size(pick.size.unwrap_or(wanted));
        }
        self.quotas.count(pick.star);
        self.by_artist[pick.artist] += 1;
        self.last_artists[(self.prior_artists + self.chosen.len()) % (ARTIST_GAP - 1)] =
            pick.artist;
        self.previous = pick.star.spot.clone();
        self.chosen.push(pick.star);
        true
    }

    fn rank(&mut self, want_heard: bool, want_size: Option<usize>) -> Ranking {
        let turn = self.chosen.len();
        let want_known = self.quotas.known_left > 0;
        // Weight the start of the batch twice and the last few songs once, so
        // that long lists do not drift.
        let recent = self.chosen.iter().rev().take(ARTIST_GAP - 1);
        let around = [&self.anchors, &self.anchors]
            .into_iter()
            .chain(recent.map(|star| &star.spot));
        let length = Direction::length(around.clone().map(|spot| &spot.direction));
        let around = Position::mean_axes(around);
        let mut best = Ranking::default();
        for (index, c) in self.candidates.iter_mut().enumerate() {
            if c.taken {
                continue;
            }
            let spot = &c.star.spot;
            if turn > 0 {
                c.previous = spot.direction.similarity(&self.previous.direction);
                c.recent[(turn - 1) % (ARTIST_GAP - 1)] = c.previous;
            }
            let near = if length > f32::EPSILON {
                (2.0 * c.start + c.recent.iter().sum::<f32>()) / length
            } else {
                0.0
            };
            // The strictest winner qualifies for every fallback. Both distance
            // penalties are nonnegative, so even a perfect fit cannot beat it
            // below this bound. Keep ties for the usual last-wins rule.
            let upper = near + PREVIOUS_WEIGHT * c.previous + c.value;
            if best.strict.is_some_and(|best| upper < best.score) {
                continue;
            }
            let score = near - spot.penalty_from(&around)
                + PREVIOUS_WEIGHT * (c.previous - spot.penalty(&self.previous))
                + c.value;
            let count = self.by_artist[c.artist];
            let seen_turns = self.prior_artists + turn;
            let other = if c.by_named_artist {
                let repeated = seen_turns > 0
                    && self.last_artists[(seen_turns - 1) % (ARTIST_GAP - 1)] == c.artist;
                count < 2 * self.artist_limit && !repeated
            } else {
                count < self.artist_limit && !self.last_artists.contains(&c.artist)
            };
            let fits = c.star.heard.is_some() == want_heard;
            let artist = c.star.heard.is_some() || c.star.known_artist == want_known;
            let sized = want_size.is_none() || c.size.is_none() || c.size == want_size;
            let new = Ranked { score, index };
            Ranking::note(&mut best.strict, fits && artist && other && sized, new);
            Ranking::note(&mut best.any_size, fits && artist && other, new);
            Ranking::note(&mut best.any_artist_share, fits && other, new);
            Ranking::note(&mut best.repeated_artist, fits, new);
            Ranking::note(&mut best.any_share, other, new);
            Ranking::note(&mut best.anything, true, new);
        }
        best
    }

    /// Follow the strictest rules that do not need a much worse match.
    fn decide(&self, best: &Ranking) -> Option<usize> {
        let relaxed = best.relaxed();
        let good_enough =
            |strict: &Ranked| relaxed.is_none_or(|best| best.score - strict.score < SIZE_PENALTY);
        let mut choice = best.strict.filter(good_enough).or(relaxed)?;
        let Criteria { heard, known, .. } = self.criteria;
        // Only shares that the user typed are kept at any price.
        let relaxations = [
            (known.is_none(), best.any_artist_share),
            (heard.is_none() && known.is_none(), best.any_share),
        ];
        for (allowed, other) in relaxations {
            if allowed
                && let Some(other) = other
                && other.score - choice.score > SHARE_PENALTY
            {
                choice = other;
            }
        }
        Some(choice.index)
    }
}

/// The songs to choose from: not picked lately, not played lately and, if they
/// are new, still unplayed.
pub(super) fn free_songs<'a>(
    allowed: &[&'a Star],
    request: &BatchRequest,
    history: &History,
    memory: &PickHistory,
    now: i64,
) -> Vec<&'a Star> {
    let offered: HashSet<&str> = memory.offered.iter().map(String::as_str).collect();
    let usable = |star: &Star| {
        wanted(request.criteria, star) && (star.heard.is_some() || !history.heard(&star.key))
    };
    let rested = |star: &Star| {
        let last = history.songs().get(&star.key).and_then(|heard| heard.last);
        last.is_none_or(|last| now - last > REST_DAYS * DAY)
    };
    let free: Vec<&Star> = (allowed.iter().copied())
        .filter(|star| usable(star) && !offered.contains(star.key.as_str()) && rested(star))
        .collect();
    let least = request.count.min(MIN_BATCH);
    if !request.repeat || free.len() >= least {
        return free;
    }
    // Repeat the songs of a small selection that were picked longest ago.
    let mut free: Vec<&Star> = allowed
        .iter()
        .copied()
        .filter(|star| usable(star))
        .collect();
    let turns: HashMap<&str, usize> = (memory.offered.iter())
        .enumerate()
        .map(|(turn, key)| (key.as_str(), turn + 1))
        .collect();
    free.sort_by_key(|star| turns.get(star.key.as_str()).copied().unwrap_or(0));
    free.truncate((free.len() / 2).max(least));
    free
}

/// How many of the next songs belong to a share. The rounding error is carried
/// over to the next batch.
fn quota(due: &mut f32, share: f32, size: usize) -> usize {
    let wanted = share * size as f32 + *due;
    let count = (wanted.round().max(0.0) as usize).min(size);
    *due = (wanted - count as f32).clamp(-1.0, 1.0);
    count
}

/// Average similarity of the closest candidates. High if a batch can start
/// here.
pub(super) fn density(star: &Star, free: &[&Star], size: usize) -> f32 {
    let mut near: Vec<f32> = free
        .iter()
        .filter(|other| other.artist != star.artist)
        .map(|other| other.spot.similarity(&star.spot))
        .collect();
    let count = size.min(near.len()).max(1);
    if count < near.len() {
        near.select_nth_unstable_by(count, |a, b| b.total_cmp(a));
    }
    near.iter().take(count).sum::<f32>() / count as f32
}

fn date(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .unwrap_or_default()
        .format("%B %Y")
        .to_string()
}

/// A short explanation for the pick.
pub(super) fn reason(star: &Star, galaxy: &Galaxy, now: i64) -> String {
    if let Some(heard) = &star.heard {
        let plays = heard.listening.plays;
        return match (heard.listening.last, heard.added) {
            (Some(last), _) if plays >= 3 && now - last > 180 * DAY => {
                format!("{plays} plays, none since {}", date(last))
            }
            _ if plays >= 5 => format!("played {plays} times"),
            _ if !heard.best.is_empty() => {
                let years: Vec<String> = heard.best.iter().map(i32::to_string).collect();
                format!("one of your top songs of {}", years.join(" and "))
            }
            (_, Some(added)) if heard.liked => format!("liked in {}", date(added)),
            (_, Some(added)) => format!("saved in {}", date(added)),
            _ if heard.liked => "from your liked songs".into(),
            _ => "from your library".into(),
        };
    }
    if galaxy
        .artist_taste
        .get(&star.artist)
        .is_some_and(|f| *f > 0.0)
    {
        return "new, by an artist you know".into();
    }
    match &star.origin {
        Some(Origin::Near { title, steps: 1 }) => format!("new, like {title}"),
        Some(Origin::Near { title, steps }) => format!("new, {steps} steps from {title}"),
        Some(Origin::Related { artist, steps: 1 }) => format!("new, for fans of {artist}"),
        Some(Origin::Related { artist, steps }) => format!("new, {steps} steps from {artist}"),
        Some(Origin::Search { term }) => format!("new, found for {term}"),
        _ => "new to you".into(),
    }
}
