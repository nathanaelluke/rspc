//! What is known of a saved collection. New items appear at the top, so a
//! look at the newest ones tells whether the rest still stands.
use serde_json::Value;
use std::{
    ops::Range,
    time::{Duration, Instant},
};

const RECENT: Duration = Duration::from_secs(30);
/// Songs can become unavailable without any change to the collection.
const LIFETIME: Duration = Duration::from_secs(24 * 3600);

/// An item of the collection. Text takes much less memory than a JSON tree.
#[derive(Clone)]
pub(super) struct Row {
    /// When it was saved, and its URI.
    pub key: (String, String),
    pub record: Box<str>,
}
impl Row {
    pub fn new(key: (String, String), record: &Value) -> Self {
        Self {
            key,
            record: record.to_string().into(),
        }
    }
    /// `None` for an item that Spotify no longer describes.
    pub fn value(&self) -> Option<Value> {
        serde_json::from_str(&self.record)
            .ok()
            .filter(Value::is_object)
    }
}

#[derive(Default)]
pub(super) struct Shelf {
    rows: Vec<Option<Row>>,
    checked: Option<Instant>,
    started: Option<Instant>,
    /// Changes whenever positions get a new meaning.
    pub epoch: u64,
}

impl Shelf {
    pub fn is_recent(&self) -> bool {
        self.checked.is_some_and(|at| at.elapsed() < RECENT)
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    /// How many items at the top are new, given the keys of the newest ones.
    /// `None` if something else changed as well.
    fn added(&self, newest: &[(String, String)], total: usize) -> Option<usize> {
        if self.started.is_none_or(|at| at.elapsed() > LIFETIME) {
            return None;
        }
        let added = total.checked_sub(self.rows.len())?;
        let rest = newest.get(added..)?;
        // With nothing to compare, the older rows could be anything.
        if rest.is_empty() && !self.rows.is_empty() {
            return None;
        }
        rest.iter()
            .zip(&self.rows)
            .all(|(key, row)| row.as_ref().is_some_and(|row| row.key == *key))
            .then_some(added)
    }
    /// Take in the newest items. Returns the positions that need a record.
    pub fn update(&mut self, newest: &[(String, String)], total: usize) -> Range<usize> {
        self.checked = Some(Instant::now());
        if let Some(added) = self.added(newest, total) {
            if added > 0 {
                self.epoch += 1;
                self.rows
                    .splice(0..0, std::iter::repeat_with(|| None).take(added));
            }
            return 0..added;
        }
        self.started = Some(Instant::now());
        self.epoch += 1;
        self.rows.clear();
        self.rows.resize_with(total, || None);
        0..newest.len().min(total)
    }
    pub fn fill(&mut self, offset: usize, rows: impl IntoIterator<Item = Row>) {
        for (place, row) in self.rows.iter_mut().skip(offset).zip(rows) {
            *place = Some(row);
        }
    }
    /// The smallest part of `window` that has to be requested.
    pub fn missing(&self, window: Range<usize>) -> Range<usize> {
        let window = window.start.min(self.len())..window.end.min(self.len());
        let mut unknown = window.clone().filter(|&row| self.rows[row].is_none());
        let first = unknown.next();
        let last = unknown.next_back().or(first);
        match (first, last) {
            (Some(first), Some(last)) => first..last + 1,
            _ => window.end..window.end,
        }
    }
    pub fn known(&self, window: Range<usize>) -> impl Iterator<Item = &Row> {
        let window = window.start.min(self.len())..window.end.min(self.len());
        self.rows[window].iter().flatten()
    }
    /// The user removed these here, which leaves the other rows as they were.
    pub fn remove(&mut self, uris: &[&str]) {
        let count = self.rows.len();
        self.rows.retain(|row| {
            row.as_ref()
                .is_none_or(|row| !uris.contains(&row.key.1.as_str()))
        });
        if self.rows.len() != count {
            self.epoch += 1;
        }
    }
    /// Look at the newest items again before the next answer.
    pub fn recheck(&mut self) {
        self.checked = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(names: &str) -> Vec<(String, String)> {
        names
            .chars()
            .map(|name| ("2026".into(), name.to_string()))
            .collect()
    }
    fn shelf(names: &str) -> Shelf {
        let mut shelf = Shelf::default();
        let keys = keys(names);
        let missing = shelf.update(&keys[..keys.len().min(3)], keys.len());
        assert_eq!(missing, 0..keys.len().min(3));
        shelf.fill(0, keys.into_iter().map(|key| Row::new(key, &Value::Null)));
        shelf
    }
    fn names(shelf: &Shelf) -> String {
        shelf
            .rows
            .iter()
            .map(|row| row.as_ref().map_or("_", |row| row.key.1.as_str()))
            .collect()
    }

    #[test]
    fn additions_and_own_removals_keep_everything_else() {
        let mut shelf = shelf("abcdef");
        assert_eq!(shelf.update(&keys("abc"), 6), 0..0);
        assert_eq!(shelf.update(&keys("xab"), 7), 0..1);
        assert_eq!(names(&shelf), "_abcdef");
        shelf.fill(0, [Row::new(keys("x")[0].clone(), &Value::Null)]);
        shelf.remove(&["c", "x"]);
        assert_eq!(names(&shelf), "abdef");
        assert_eq!(shelf.update(&keys("abd"), 5), 0..0);
    }

    #[test]
    fn any_other_change_starts_over() {
        for (newest, total) in [
            ("abc", 5), // an old one is gone
            ("xab", 6), // one is new and an old one is gone
            ("bcd", 5), // the newest is gone
            ("xyz", 9), // more are new than were looked at
            ("acb", 6), // the order changed
            ("", 0),
        ] {
            let mut shelf = shelf("abcdef");
            let before = shelf.epoch;
            let missing = shelf.update(&keys(newest), total);
            assert_eq!(missing, 0..newest.len(), "{newest}");
            assert_eq!(names(&shelf), "_".repeat(total));
            assert_ne!(shelf.epoch, before);
        }
    }

    #[test]
    fn only_unknown_rows_are_requested() {
        let mut shelf = Shelf::default();
        shelf.update(&keys("abc"), 10);
        shelf.fill(
            0,
            keys("abc")
                .into_iter()
                .map(|key| Row::new(key, &Value::Null)),
        );
        assert_eq!(shelf.missing(0..3), 3..3);
        assert_eq!(shelf.missing(0..8), 3..8);
        assert_eq!(shelf.missing(8..99), 8..10);
        assert!(shelf.missing(50..99).is_empty());
        assert_eq!(shelf.known(1..99).count(), 2);
    }
}
