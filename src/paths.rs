//! Shared XDG paths and private-file persistence for the launcher and daemon.
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use std::{
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
pub fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(std::env::temp_dir);
            home.join(fallback)
        })
}
pub fn cache() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache").join("rspc")
}
pub fn state() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("rspc")
}
pub fn runtime(demo: bool) -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| state().join("run"));
    base.join(if demo { "rspc-demo" } else { "rspc" })
}
pub fn open_private_log(path: &Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    let uid = rustix::process::geteuid().as_raw();
    if !meta.is_file() || meta.uid() != uid {
        return Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "Invalid private log file ownership or type",
        ));
    }
    if meta.mode() & 0o777 != 0o600 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}
pub fn read_private_file(path: &Path, max_bytes: usize) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    use std::io::Read as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    let uid = rustix::process::geteuid().as_raw();
    anyhow::ensure!(
        meta.is_file() && meta.uid() == uid,
        "Invalid private file ownership or type"
    );
    anyhow::ensure!(meta.len() <= max_bytes as u64, "Private file is too large");
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    file.take((max_bytes + 1) as u64).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= max_bytes, "Private file is too large");
    Ok(bytes)
}
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| "rspc's folders must belong to you and not be links")?;
    let metadata = dir.metadata()?;
    let uid = rustix::process::geteuid().as_raw();
    anyhow::ensure!(
        metadata.is_dir() && metadata.uid() == uid,
        "rspc's folders must belong to you and not be links"
    );
    if metadata.mode() & 0o777 != 0o700 {
        dir.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
/// The contents of a file, or `None` if there is no such file.
pub fn read_if_exists(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}
/// What a JSON file contains. An unreadable file counts as missing.
pub fn read_json_or_default<T: DeserializeOwned + Default>(path: &Path) -> T {
    let read = || {
        let Some(bytes) = read_if_exists(path)? else {
            return Ok(T::default());
        };
        Ok::<_, anyhow::Error>(serde_json::from_slice(&bytes)?)
    };
    read().unwrap_or_else(|error| {
        log::warn!("ignoring unreadable {}: {error}", path.display());
        T::default()
    })
}
pub fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    replace_private_file(path, |file| file.write_all(bytes))
}

fn replace_private_file(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<()> {
    let parent = path.parent().context("path has no parent")?;
    ensure_private_dir(parent)?;
    let tmp = parent.join(format!(
        ".rspc-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        write(&mut f)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}
/// Keep a log that other processes append to within bounds. The previous part
/// moves to `<name>.old`; the file itself stays, because it is still open.
pub fn limit_log(path: &Path, max_bytes: u64) -> Result<()> {
    use std::io::Read as _;
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() || metadata.len() <= max_bytes {
        return Ok(());
    }
    let mut old = path.as_os_str().to_os_string();
    old.push(".old");
    let log = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let opened = log.metadata()?;
    let uid = rustix::process::geteuid().as_raw();
    anyhow::ensure!(
        opened.is_file() && opened.uid() == uid,
        "Invalid private log file ownership or type"
    );
    let mut limited = (&log).take(max_bytes.saturating_mul(2));
    // Replace the backup itself, even if the old name is a link.
    replace_private_file(Path::new(&old), |backup| {
        std::io::copy(&mut limited, backup).map(|_| ())
    })?;
    log.set_len(0)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn private_files_are_replaced_atomically_and_restrict_access() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("private/state.json");
        write_private_file_atomic(&path, b"old").unwrap();
        write_private_file_atomic(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            path.parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn large_logs_are_moved_aside_while_writers_keep_their_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("daemon.log");
        limit_log(&path, 4).unwrap();
        let mut writer = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        writer.write_all(b"1234").unwrap();
        limit_log(&path, 4).unwrap();
        assert!(!temp.path().join("daemon.log.old").exists());
        writer.write_all(b"5").unwrap();
        limit_log(&path, 4).unwrap();
        writer.write_all(b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        let old = temp.path().join("daemon.log.old");
        assert_eq!(std::fs::read(&old).unwrap(), b"12345");
        assert_eq!(old.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn log_rotation_replaces_a_linked_backup() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("daemon.log");
        let old = temp.path().join("daemon.log.old");
        let other = temp.path().join("other");
        std::fs::write(&other, b"keep").unwrap();
        std::fs::write(&log, b"rotate").unwrap();
        symlink(&other, &old).unwrap();
        limit_log(&log, 4).unwrap();
        assert_eq!(std::fs::read(other).unwrap(), b"keep");
        assert_eq!(std::fs::read(&old).unwrap(), b"rotate");
        assert_eq!(old.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn private_directories_reject_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("link");
        symlink(temp.path(), &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());
    }
}
