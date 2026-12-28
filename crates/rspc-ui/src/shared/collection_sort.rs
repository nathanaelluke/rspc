use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

use crate::config::sort_mode::SongSort;

type SortEntries = BTreeMap<String, BTreeMap<String, SongSort>>;

#[derive(Debug, Default)]
pub struct CollectionSorts {
    backend: String,
    file: Option<PathBuf>,
    entries: SortEntries,
    revision: u64,
}

impl CollectionSorts {
    pub fn load(backend: String) -> Self {
        match super::paths::state_dir() {
            Ok(dir) => Self::from_file(backend, dir.join("collection-sorts.json")),
            Err(error) => {
                log::warn!(error:?; "Song sort preferences will be kept for this session only");
                Self {
                    backend,
                    ..Self::default()
                }
            }
        }
    }

    fn from_file(backend: String, file: PathBuf) -> Self {
        let entries = Self::read(&file).unwrap_or_else(|error| {
            log::warn!(error:?; "Cannot read song sort preferences");
            SortEntries::new()
        });
        Self {
            backend,
            file: Some(file),
            entries,
            revision: 0,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn read(file: &Path) -> Result<SortEntries> {
        match std::fs::read(file) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SortEntries::new()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn get(&self, context: &str) -> SongSort {
        self.entries
            .get(&self.backend)
            .and_then(|entries| entries.get(context))
            .copied()
            .unwrap_or_default()
    }

    pub fn set(&mut self, context: &str, sort: SongSort) -> Result<()> {
        let mut next = if let Some(file) = &self.file {
            match Self::read(file) {
                Ok(entries) => entries,
                Err(error) if error.is::<serde_json::Error>() => {
                    log::warn!(error:?; "Replacing corrupt song sort preferences file");
                    self.entries.clone()
                }
                Err(error) => return Err(error),
            }
        } else {
            self.entries.clone()
        };
        let entries = next.entry(self.backend.clone()).or_default();
        if sort == SongSort::default() {
            entries.remove(context);
        } else {
            entries.insert(context.to_owned(), sort);
        }
        if entries.is_empty() {
            next.remove(&self.backend);
        }
        if let Some(file) = &self.file {
            let bytes = serde_json::to_vec(&next)?;
            super::paths::write_private_file_atomic(file, &bytes)
                .context("Could not save song sort preferences")?;
        }
        self.entries = next;
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::sort_mode::SongSortKey;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn playlists_keep_independent_sorting_across_restarts() {
        let dir = tempfile::tempdir().expect("state directory");
        let file = dir.path().join("collection-sorts.json");
        let mut sorts = CollectionSorts::from_file("server".into(), file.clone());
        let title = SongSort::new(SongSortKey::Title);
        let recent = SongSort::new(SongSortKey::Recent);
        sorts.set("First", title).expect("save first");
        sorts.set("Second", recent).expect("save second");
        let mut restarted = CollectionSorts::from_file("server".into(), file.clone());
        assert_eq!(restarted.get("First"), title);
        assert_eq!(restarted.get("Second"), recent);
        restarted
            .set("First", SongSort::default())
            .expect("restore original order");
        let restarted = CollectionSorts::from_file("server".into(), file.clone());
        assert_eq!(restarted.get("First"), SongSort::default());
        assert_eq!(restarted.get("Second"), recent);
        assert_eq!(
            file.metadata()
                .expect("state metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("state files").count(),
            1
        );
    }

    #[test]
    fn sort_preferences_are_separate_for_each_server() {
        let dir = tempfile::tempdir().expect("state directory");
        let file = dir.path().join("collection-sorts.json");
        let title = SongSort::new(SongSortKey::Title);
        let recent = SongSort::new(SongSortKey::Recent);
        CollectionSorts::from_file("first-server".into(), file.clone())
            .set("Mix", title)
            .expect("first server");
        CollectionSorts::from_file("second-server".into(), file.clone())
            .set("Mix", recent)
            .expect("second server");
        assert_eq!(
            CollectionSorts::from_file("first-server".into(), file.clone()).get("Mix"),
            title
        );
        assert_eq!(
            CollectionSorts::from_file("second-server".into(), file).get("Mix"),
            recent
        );
    }
    #[test]
    fn ui_sessions_keep_each_others_sort_choices() {
        for (first_server, second_server) in [("server", "server"), ("first", "second")] {
            let dir = tempfile::tempdir().expect("state directory");
            let file = dir.path().join("collection-sorts.json");
            let mut first = CollectionSorts::from_file(first_server.into(), file.clone());
            let mut second = CollectionSorts::from_file(second_server.into(), file.clone());
            let title = SongSort::new(SongSortKey::Title);
            let recent = SongSort::new(SongSortKey::Recent);
            first
                .set("playlist:First", title)
                .expect("save first choice");
            second
                .set("library:liked", recent)
                .expect("save second choice");
            assert_eq!(
                CollectionSorts::from_file(first_server.into(), file.clone()).get("playlist:First"),
                title
            );
            assert_eq!(
                CollectionSorts::from_file(second_server.into(), file).get("library:liked"),
                recent
            );
        }
    }
}
