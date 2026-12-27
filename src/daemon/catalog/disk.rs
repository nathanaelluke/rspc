//! Bound the catalog in memory and its pages on disk. Every page is rewritten
//! when it is refreshed, so its modification time says when it was last useful.
use super::{Catalog, replies::VERSIONS};
use anyhow::Result;
use std::{
    path::Path,
    time::{Duration, SystemTime},
};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MAX_BYTES: u64 = 256 * 1024 * 1024;

impl Catalog {
    /// Drop prepared views that are too old to be shown again, and return the
    /// memory that preparing the library needed for a moment.
    pub async fn trim_memory(&self) {
        self.views
            .artists
            .lock()
            .await
            .retain(|view| view.is_fresh());
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        let _ = tokio::task::spawn_blocking(|| {
            // SAFETY: malloc_trim is thread-safe and takes only a padding size.
            unsafe { libc::malloc_trim(0) }
        })
        .await;
    }

    /// Remove pages nobody has needed for a month, and caches of accounts that
    /// are no longer used.
    pub async fn trim_cache(&self) {
        let Some(root) = self.replies.directory().cloned() else {
            return;
        };
        let _writing = self.replies.writing.lock().await;
        let result = tokio::task::spawn_blocking(move || {
            let now = SystemTime::now();
            trim_pages(&root, now, MAX_BYTES)?;
            trim_accounts(&root, now)?;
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

fn trim_pages(root: &Path, now: SystemTime, max_bytes: u64) -> Result<()> {
    let mut pages = Vec::new();
    for entry in entries(root)? {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let age = age(&metadata, now);
        // A crash can leave the temporary half of an atomic write.
        let abandoned = name.starts_with(".rspc-") && name.ends_with(".tmp") && age > DAY;
        let page = name.ends_with(".json") && name != VERSIONS;
        if abandoned || page && age > MAX_AGE {
            std::fs::remove_file(path)?;
        } else if page {
            pages.push((age, metadata.len(), path));
        }
    }
    let mut bytes: u64 = pages.iter().map(|(_, size, _)| size).sum();
    pages.sort_unstable();
    while bytes > max_bytes
        && let Some((_, size, path)) = pages.pop()
    {
        std::fs::remove_file(path)?;
        bytes -= size;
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
        // `account_directory` names directories after a random ID when no account
        // was known. Only that daemon could ever read them again.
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

/// Versions up to 0.2.0 kept Spotify's replies in another form.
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

    fn file(path: &Path, bytes: usize, days: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0; bytes]).unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - DAY * days - Duration::from_secs(60))
            .unwrap();
    }
    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn old_and_excess_pages_go_while_versions_and_artwork_stay() {
        let dir = tempfile::tempdir().unwrap();
        for (name, days) in [
            ("a.json", 0),
            ("b.json", 5),
            ("c.json", 9),
            ("old.json", 31),
            (VERSIONS, 90),
            (".rspc-1-x.tmp", 2),
            (".rspc-2-y.tmp", 0),
            ("artwork/cover.bin", 90),
        ] {
            file(&dir.path().join(name), 10, days);
        }
        trim_pages(dir.path(), SystemTime::now(), 1000).unwrap();
        assert_eq!(
            names(dir.path()),
            [
                ".rspc-2-y.tmp",
                "a.json",
                "artwork",
                "b.json",
                "c.json",
                VERSIONS
            ]
        );
        trim_pages(dir.path(), SystemTime::now(), 15).unwrap();
        assert!(dir.path().join("a.json").exists());
        assert!(!dir.path().join("b.json").exists());
        assert!(!dir.path().join("c.json").exists());
        assert!(dir.path().join("artwork/cover.bin").exists());
        trim_pages(&dir.path().join("missing"), SystemTime::now(), 0).unwrap();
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
