//! How often songs were played.
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use super::client::{Pending, Song, Worker, command};
use crate::model::Plays;

/// The most songs of one request.
const BATCH: usize = 100;
/// How many rows above and below the cursor are loaded in advance.
const AROUND: usize = 50;
/// When to ask again, because a song may have been played meanwhile.
const FRESH_FOR: Duration = Duration::from_secs(60);
/// Wait briefly before retrying after a failed request.
const RETRY_AFTER: Duration = Duration::from_secs(5);
const MAX_KNOWN: usize = 2_000;

type Reply = HashMap<String, Plays>;

#[derive(Default)]
pub struct PlayCounts {
    /// By file.
    known: HashMap<String, (Plays, Instant)>,
    pending: Option<(Vec<String>, Option<Pending<Reply>>)>,
    retry_after: Option<Instant>,
}

/// The items near the cursor, starting with the one under it.
pub fn around<T>(items: &[T], cursor: usize) -> impl Iterator<Item = &T> {
    let start = cursor.saturating_sub(AROUND).min(items.len());
    let end = (cursor + AROUND).min(items.len());
    items.get(cursor).into_iter().chain(&items[start..end])
}

impl PlayCounts {
    pub fn clear(&mut self) {
        self.known.clear();
        self.pending = None;
        self.retry_after = None;
    }

    pub fn forget(&mut self, file: &str) {
        self.known.remove(file);
    }

    fn receive(&mut self) {
        let Some((files, pending)) = &mut self.pending else {
            return;
        };
        let Some(reply) = Pending::take(pending) else {
            return;
        };
        match reply {
            Ok(mut found) => {
                if self.known.len() > MAX_KNOWN {
                    self.known.clear();
                }
                let now = Instant::now();
                for file in std::mem::take(files) {
                    let old = self.known.get(&file).map(|(plays, _)| *plays);
                    let plays = found.remove(&file).or(old).unwrap_or_default();
                    self.known.insert(file, (plays, now));
                }
                self.retry_after = None;
            }
            Err(error) => {
                log::debug!("loading play counts: {error:#}");
                self.retry_after = Some(Instant::now() + RETRY_AFTER);
            }
        }
        self.pending = None;
    }

    /// Load what is missing for these songs, most important first.
    pub fn load<'a>(&mut self, songs: impl IntoIterator<Item = &'a Song>, worker: &Worker) {
        self.receive();
        if self.pending.is_some() || self.retry_after.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let is_fresh = |(_, at): &(Plays, Instant)| at.elapsed() < FRESH_FOR;
        let mut files = Vec::new();
        for song in songs {
            if files.len() < BATCH
                && !self.known.get(&song.file).is_some_and(is_fresh)
                && !files.contains(&song.file)
            {
                files.push(song.file.clone());
            }
        }
        if !files.is_empty() {
            let line = command("rspc_plays", &files);
            let pending = worker.request(None, move |client| client.json(&line));
            self.pending = Some((files, Some(pending)));
        }
    }

    /// Rows for the info about a song. They are there before the counts are, so that
    /// nothing moves.
    pub fn rows(&self, song: &Song) -> Vec<[String; 2]> {
        let known = self.known.get(&song.file).map(|(plays, _)| plays);
        let text = |count: Option<String>| count.unwrap_or_default();
        let mut rows = Vec::new();
        if song.is_spotify() {
            let total = known.map(|plays| match plays.total {
                None => "Unknown".into(),
                Some(0) => "Under 1,000".into(),
                Some(count) => grouped(count),
            });
            rows.push(["Song plays".into(), text(total)]);
        }
        let own = known.map(|plays| grouped(plays.own.into()));
        rows.push(["Your plays".into(), text(own)]);
        rows
    }
}

/// With commas between the thousands.
fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_have_commas() {
        let texts = [0, 999, 1000, 1_234_567].map(grouped);
        assert_eq!(texts, ["0", "999", "1,000", "1,234,567"]);
    }

    #[test]
    fn the_song_under_the_cursor_comes_first() {
        let items: Vec<usize> = (0..200).collect();
        let near: Vec<_> = around(&items, 120).copied().collect();
        assert_eq!((near[0], near[1], near.last()), (120, 70, Some(&169)));
        assert_eq!(around(&items[..0], 0).count(), 0);
        assert_eq!(around(&items[..3], 2).count(), 4);
    }
}
