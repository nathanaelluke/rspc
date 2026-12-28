//! Bound the catalog in memory and prune stale SQLite cache rows and accounts.
use super::{Catalog, now};
use anyhow::Result;
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MAX_BYTES: u64 = 256 * 1024 * 1024;

impl Catalog {
    /// Drop prepared views that are too old to be shown again.
    pub async fn trim_memory(&self) {
        self.views.artists.drop_outdated().await;
        self.views.songs.drop_outdated().await;
        self.views.artist_pages.drop_outdated().await;
        self.views.tags.drop_outdated().await;
        self.tracks.lock().await.trim();
    }

    /// Prune expired SQLite cache entries, legacy flat files, artwork, and
    /// abandoned account cache directories.
    pub async fn trim_cache(&self) {
        let Some(root) = self.replies.directory().cloned() else {
            return;
        };
        let replies = Arc::clone(&self.replies);
        let _writing = self.replies.writing.lock().await;
        let result = tokio::task::spawn_blocking(move || {
            replies.trim_db(now(), MAX_AGE.as_secs(), MAX_BYTES)?;
            remove_legacy_json_pages(&root)?;
            trim_accounts(&root, SystemTime::now())?;
            super::artwork::trim_cache(&root)?;
            remove_old_format(&root)
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => log::debug!("trimming the catalog cache: {error}"),
            Err(error) => log::debug!("trimming the catalog cache: {error}"),
        }
    }
}

fn age(metadata: &std::fs::Metadata, now: SystemTime) -> Duration {
    metadata
        .modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .unwrap_or_default()
}

fn entries(directory: &Path) -> Result<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(directory) {
        Ok(entries) => Ok(entries.flatten().collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

/// Remove flat `.json` reply files left behind by pre-SQLite versions.
fn remove_legacy_json_pages(root: &Path) -> Result<()> {
    for entry in entries(root)? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.ends_with(".json") || (name.starts_with(".rspc-") && name.ends_with(".tmp")))
            && entry.metadata().is_ok_and(|meta| meta.is_file())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

fn trim_accounts(root: &Path, now: SystemTime) -> Result<()> {
    let Some(parent) = root.parent() else {
        return Ok(());
    };
    for entry in entries(parent)? {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let limit = if uuid::Uuid::parse_str(&name).is_ok() {
            DAY
        } else if name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            MAX_AGE
        } else {
            continue;
        };
        if path != root
            && let Ok(metadata) = entry.metadata()
            && metadata.is_dir()
            && age(&metadata, now) > limit
        {
            std::fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

/// Versions up to 0.2.0 kept Spotify's replies in `catalog-v2`.
fn remove_old_format(root: &Path) -> Result<()> {
    let caches = root.parent().and_then(Path::parent);
    let Some(old) = caches.map(|caches| caches.join("catalog-v2")) else {
        return Ok(());
    };
    match std::fs::remove_dir_all(old) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn only_abandoned_account_caches_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let account = |byte: char| dir.path().join(byte.to_string().repeat(64));
        let random = uuid::Uuid::new_v4().to_string();
        for path in [
            account('a'),
            account('b'),
            dir.path().join(&random),
            dir.path().join("mine"),
        ] {
            std::fs::create_dir(path).unwrap();
        }
        let after = |days: u32| SystemTime::now() + DAY * days + Duration::from_secs(60);
        trim_accounts(&account('a'), SystemTime::now()).unwrap();
        assert_eq!(names(dir.path()).len(), 4);
        trim_accounts(&account('a'), after(2)).unwrap();
        assert!(!dir.path().join(&random).exists());
        assert!(account('b').exists());
        trim_accounts(&account('a'), after(31)).unwrap();
        assert!(account('a').exists() && !account('b').exists());
        assert!(dir.path().join("mine").exists());
    }
}
