//! Where rspc keeps its files. Nobody else can read them.
use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{DirBuilder, File, OpenOptions, Permissions},
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

fn variable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os(name).map(PathBuf::from);
    path.filter(|path| path.is_absolute())
}
pub fn xdg(name: &str, fallback: &str) -> PathBuf {
    let home = || variable("HOME").unwrap_or_else(std::env::temp_dir);
    variable(name).unwrap_or_else(|| home().join(fallback))
}
pub fn cache() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache").join("rspc")
}
pub fn state() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("rspc")
}
pub fn runtime(demo: bool) -> PathBuf {
    let base = variable("XDG_RUNTIME_DIR").unwrap_or_else(|| state().join("run"));
    base.join(if demo { "rspc-demo" } else { "rspc" })
}

pub fn create_folder(path: &Path) -> Result<()> {
    let create = || {
        DirBuilder::new().recursive(true).mode(0o700).create(path)?;
        // Another program can have created it.
        std::fs::set_permissions(path, Permissions::from_mode(0o700))
    };
    create().with_context(|| format!("cannot use the folder {}", path.display()))
}

pub fn open_log(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true).mode(0o600).open(path)
}
/// Move the text of a log that is too long to `<name>.old`. The file itself stays,
/// because other processes have it open.
pub fn limit_log(path: &Path, max_bytes: u64) -> std::io::Result<()> {
    if path.metadata().is_ok_and(|file| file.len() > max_bytes) {
        std::fs::copy(path, path.with_added_extension("old"))?;
        OpenOptions::new().write(true).open(path)?.set_len(0)?;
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
pub fn load_json<T: DeserializeOwned + Default>(path: &Path) -> T {
    let read = || match read_if_exists(path)? {
        Some(bytes) => Ok::<_, anyhow::Error>(serde_json::from_slice(&bytes)?),
        None => Ok(T::default()),
    };
    read().unwrap_or_else(|error| {
        log::warn!("ignoring unreadable {}: {error}", path.display());
        T::default()
    })
}
pub fn save_json(path: &Path, value: &impl Serialize) -> Result<()> {
    save(path, &serde_json::to_vec(value)?)
}
/// Replace a file at once, so that a crash leaves either the old or the new one.
pub fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    create_folder(path.parent().context("path has no parent")?)?;
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let new = path.with_added_extension(format!("{}-{count}.tmp", std::process::id()));
    let write = || {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut file = options.open(&new)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&new, path)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&new);
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(path: &Path) -> u32 {
        path.metadata().unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn files_are_private_and_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("private/state.json");
        save(&path, b"old").unwrap();
        save(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        let folder = path.parent().unwrap();
        assert_eq!((mode(&path), mode(folder)), (0o600, 0o700));
        assert_eq!(folder.read_dir().unwrap().count(), 1);
    }

    #[test]
    fn a_long_log_moves_while_it_is_open() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("daemon.log");
        let old = temp.path().join("daemon.log.old");
        limit_log(&path, 4).unwrap();
        let mut writer = open_log(&path).unwrap();
        writer.write_all(b"1234").unwrap();
        limit_log(&path, 4).unwrap();
        assert!(!old.exists());
        writer.write_all(b"5").unwrap();
        limit_log(&path, 4).unwrap();
        writer.write_all(b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::read(&old).unwrap(), b"12345");
        assert_eq!(mode(&old), 0o600);
    }
}
