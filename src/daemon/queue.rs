use super::options::Mode;
use crate::model::TrackInfo;
use anyhow::{Context, Result, ensure};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::Path,
};

const NO_SUCH_POSITION: &str = "there is no such position";

/// The part of a list that a command means, which can be open-ended.
pub fn within(range: Range<usize>, length: usize) -> Result<Range<usize>> {
    let end = if range.end == usize::MAX {
        length
    } else {
        range.end
    };
    ensure!(range.start < end && end <= length, NO_SUCH_POSITION);
    Ok(range.start..end)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub id: u32,
    pub track: TrackInfo,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(from = "QueueFile")]
pub struct Queue {
    pub entries: Vec<Entry>,
    pub next_id: u32,
    pub version: u32,
    pub current: Option<u32>,
    #[serde(flatten, serialize_with = "consume_flags")]
    pub consume: Mode,
}
/// Version 0.2.0 reads and writes `consume` as two fields.
#[derive(Deserialize)]
struct QueueFile {
    entries: Vec<Entry>,
    next_id: u32,
    version: u32,
    current: Option<u32>,
    #[serde(default)]
    consume: bool,
    #[serde(default)]
    consume_oneshot: bool,
}
impl From<QueueFile> for Queue {
    fn from(file: QueueFile) -> Self {
        Self {
            entries: file.entries,
            next_id: file.next_id,
            version: file.version,
            current: file.current,
            consume: match (file.consume, file.consume_oneshot) {
                (true, true) => Mode::Oneshot,
                (consume, _) => consume.into(),
            },
        }
    }
}
fn consume_flags<S: Serializer>(mode: &Mode, serializer: S) -> Result<S::Ok, S::Error> {
    let mut fields = serializer.serialize_map(Some(2))?;
    fields.serialize_entry("consume", &(*mode != Mode::Off))?;
    fields.serialize_entry("consume_oneshot", &(*mode == Mode::Oneshot))?;
    fields.end()
}
impl Queue {
    /// Load the saved queue. Unusable contents are set aside so that one bad
    /// file cannot keep the daemon from starting. Read errors still fail: the
    /// file may be intact, and an empty queue would later overwrite it.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = crate::paths::read_if_exists(path)
            .with_context(|| format!("read queue {}", path.display()))?;
        let Some(bytes) = bytes else {
            return Ok(Self::default());
        };
        match Self::parse(&bytes) {
            Ok(queue) => Ok(queue),
            Err(error) => {
                let backup = path.with_extension(format!(
                    "corrupt-{}.json",
                    chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ")
                ));
                std::fs::rename(path, &backup)
                    .with_context(|| format!("set aside unreadable queue {}", path.display()))?;
                log::warn!(
                    "saved queue is unreadable ({error:#}); starting empty, old file kept at {}",
                    backup.display()
                );
                Ok(Self::default())
            }
        }
    }
    fn parse(bytes: &[u8]) -> Result<Self> {
        let mut queue: Self = serde_json::from_slice(bytes)?;
        let mut ids = std::collections::HashSet::new();
        ensure!(
            queue.entries.iter().all(|e| ids.insert(e.id)),
            "duplicate IDs in persisted queue"
        );
        queue.next_id = queue.next_id.max(ids.iter().copied().max().unwrap_or(0));
        ensure!(
            queue.current.is_none_or(|id| ids.contains(&id)),
            "current queue ID is missing"
        );
        Ok(queue)
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        crate::paths::save_json(path, self)
    }
    pub fn changed(&mut self) {
        self.version = self.version.wrapping_add(1) & 0x7fff_ffff;
    }
    pub fn index(&self, id: u32) -> Result<usize> {
        self.entries
            .iter()
            .position(|e| e.id == id)
            .with_context(|| format!("no song in the queue has the ID {id}"))
    }
    /// Differs whenever there is something to save.
    pub fn state(&self) -> (u32, Option<u32>, Mode) {
        (self.version, self.current, self.consume)
    }
    /// The current song.
    pub fn entry(&self) -> Option<&Entry> {
        self.entries.get(self.cursor()?)
    }
    pub fn cursor(&self) -> Option<usize> {
        self.current.and_then(|id| self.index(id).ok())
    }
    pub fn consume_finished(&mut self, id: Option<u32>) -> bool {
        if self.consume == Mode::Off {
            return false;
        }
        let Some(id) = id else {
            return false;
        };
        let old_len = self.entries.len();
        self.entries.retain(|e| e.id != id);
        if self.current == Some(id) {
            self.current = None;
        }
        if old_len != self.entries.len() {
            if self.consume == Mode::Oneshot {
                self.consume = Mode::Off;
            }
            self.changed();
            return true;
        }
        false
    }
    pub fn add(&mut self, tracks: Vec<TrackInfo>, position: usize) -> Result<Vec<u32>> {
        ensure!(position <= self.entries.len(), NO_SUCH_POSITION);
        ensure!(
            tracks.iter().all(|track| track.uri.is_some()),
            "track has no playable URI"
        );
        let count = u32::try_from(tracks.len()).context("queue ID space exhausted")?;
        let next_id = self
            .next_id
            .checked_add(count)
            .context("queue ID space exhausted")?;
        let ids: Vec<_> = (self.next_id..next_id).map(|id| id + 1).collect();
        let inserted = tracks
            .into_iter()
            .zip(ids.iter().copied())
            .map(|(track, id)| Entry { id, track });
        self.entries.splice(position..position, inserted);
        self.next_id = next_id;
        self.changed();
        Ok(ids)
    }
    pub fn move_range(&mut self, songs: Range<usize>, to: usize) -> Result<()> {
        let songs = within(songs, self.entries.len())?;
        ensure!(to <= self.entries.len() - songs.len(), NO_SUCH_POSITION);
        let moving: Vec<_> = self.entries.drain(songs).collect();
        self.entries.splice(to..to, moving);
        self.changed();
        Ok(())
    }
    pub fn delete(&mut self, songs: Range<usize>) -> Result<()> {
        let songs = within(songs, self.entries.len())?;
        self.entries.drain(songs.clone());
        self.changed();
        // The next row takes over. After the last row there is none, and falling
        // back to an earlier one would replay a track that already finished.
        if self.current.is_some_and(|id| self.index(id).is_err()) {
            self.current = self.entries.get(songs.start).map(|e| e.id);
        }
        Ok(())
    }
    /// Turn the change between these two lists of IDs around. Songs that came or went
    /// for another reason meanwhile are left alone. Returns what it takes out.
    pub fn restore(
        &mut self,
        from: &[u32],
        to: &[u32],
        gone: &HashMap<u32, Entry>,
        current: Option<u32>,
    ) -> Vec<Entry> {
        let ids = |ids: &[u32]| ids.iter().copied().collect::<HashSet<u32>>();
        let (before, after) = (ids(from), ids(to));
        let (known, others): (Vec<_>, Vec<_>) = std::mem::take(&mut self.entries)
            .into_iter()
            .partition(|entry| before.contains(&entry.id) || after.contains(&entry.id));
        let mut known: HashMap<u32, Entry> =
            known.into_iter().map(|entry| (entry.id, entry)).collect();
        for id in to {
            let entry = known.remove(id);
            let removed = || gone.get(id).filter(|_| !before.contains(id)).cloned();
            self.entries.extend(entry.or_else(removed));
        }
        self.entries.extend(others);
        self.current = self
            .current
            .filter(|id| self.index(*id).is_ok())
            .or(current)
            .filter(|id| self.index(*id).is_ok());
        self.changed();
        known.into_values().collect()
    }
    pub fn shuffle(&mut self, songs: Range<usize>) -> Result<()> {
        if !self.entries.is_empty() {
            let songs = within(songs, self.entries.len())?;
            self.entries[songs].shuffle(&mut rand::rng());
            self.changed();
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn track() -> TrackInfo {
        crate::spotify::demo::tracks().remove(0)
    }
    #[test]
    fn rejected_batch_leaves_queue_and_ids_unchanged() {
        let mut queue = Queue::default();
        queue.add(vec![track()], 0).unwrap();
        let before = serde_json::to_vec(&queue).unwrap();
        let mut invalid = track();
        invalid.uri = None;
        assert!(queue.add(vec![track(), invalid], 1).is_err());
        assert_eq!(serde_json::to_vec(&queue).unwrap(), before);

        queue.next_id = u32::MAX - 1;
        let before = serde_json::to_vec(&queue).unwrap();
        assert!(queue.add(vec![track(), track()], 1).is_err());
        assert_eq!(serde_json::to_vec(&queue).unwrap(), before);
    }
    #[test]
    fn duplicate_tracks_keep_distinct_ids_on_move() {
        let mut q = Queue::default();
        let ids = q.add(vec![track(), track(), track()], 0).unwrap();
        q.current = Some(ids[1]);
        q.move_range(1..2, 0).unwrap();
        assert_eq!(q.cursor(), Some(0));
        q.delete(1..2).unwrap();
        assert_eq!(
            q.entries.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![ids[1], ids[2]]
        );
        assert!(q.next_id > 0);
    }
    #[test]
    fn undoing_a_change_leaves_other_changes_alone() {
        let mut q = Queue::default();
        let ids = q.add(vec![track(), track(), track()], 0).unwrap();
        let gone: HashMap<_, _> = q.entries.iter().map(|e| (e.id, e.clone())).collect();
        q.delete(0..1).unwrap();
        let after = [ids[1], ids[2]];
        // Meanwhile one song was consumed and another one was added.
        q.delete(0..1).unwrap();
        let new = q.add(vec![track()], 1).unwrap()[0];
        let now = |q: &Queue| q.entries.iter().map(|e| e.id).collect::<Vec<_>>();
        assert!(q.restore(&after, &ids, &gone, Some(ids[0])).is_empty());
        assert_eq!(now(&q), [ids[0], ids[2], new]);
        assert_eq!(q.current, Some(ids[0]));
        let removed = q.restore(&ids, &after, &gone, None);
        assert_eq!((removed[0].id, q.current), (ids[0], None));
        assert_eq!(now(&q), [ids[2], new]);
    }
    #[test]
    fn delete_current_track_advances_or_clears() {
        let mut q = Queue::default();
        let ids = q.add(vec![track(), track(), track()], 0).unwrap();
        q.current = Some(ids[1]);
        q.delete(1..2).unwrap();
        assert_eq!(q.current, Some(ids[2]));
        q.delete(1..2).unwrap();
        assert_eq!(q.current, None);
        assert_eq!(q.entries.len(), 1);
    }
    #[test]
    fn unusable_queue_files_are_set_aside() {
        let entry = serde_json::to_value(Entry {
            id: 1,
            track: track(),
        })
        .unwrap();
        let duplicate =
            serde_json::json!({"entries":[entry, entry],"next_id":2,"version":1,"current":null});
        for contents in ["", "{\"entries\":[{\"id\":1,\"tra", &duplicate.to_string()] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("queue.json");
            std::fs::write(&path, contents).unwrap();
            assert!(Queue::load(&path).unwrap().entries.is_empty());
            assert!(!path.exists());
            let kept: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|file| file.unwrap().path())
                .collect();
            assert_eq!(kept.len(), 1);
            assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), contents);
        }
    }
    #[test]
    fn a_queue_that_cannot_be_read_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Queue::load(dir.path()).is_err());
        assert!(dir.path().is_dir());
    }
    #[test]
    fn queue_roundtrips_with_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queue.json");
        let mut q = Queue::default();
        q.add(vec![track()], 0).unwrap();
        for mode in [Mode::Off, Mode::On, Mode::Oneshot] {
            q.consume = mode;
            q.save(&path).unwrap();
            let loaded = Queue::load(&path).unwrap();
            assert_eq!(loaded.entries[0].id, q.entries[0].id);
            assert_eq!(loaded.consume, mode);
        }
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
