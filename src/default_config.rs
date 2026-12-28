//! Writes the default config and theme on first launch without ever
//! overwriting existing user files or symlinks.
use anyhow::Result;
use std::{fs, path::Path};

const CONFIG: &str = include_str!("../config/config.ron");
const THEME: &str = include_str!("../config/themes/default.ron");

pub fn install(config: &Path, themes: &Path) -> Result<()> {
    write_if_absent(&themes.join("default.ron"), THEME)?;
    write_if_absent(config, CONFIG)?;
    Ok(())
}

/// Write a default file atomically only if no file or symlink already exists
/// at `path`.
fn write_if_absent(path: &Path, content: &str) -> Result<bool> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    match fs::symlink_metadata(path) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    rspc::paths::ensure_private_dir(parent)?;
    let tmp = parent.join(format!(
        ".rspc-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<bool> {
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&tmp, path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.into()),
        }
    })();
    let _ = fs::remove_file(&tmp);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn install_writes_defaults_once_without_overwriting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.ron");
        write_if_absent(&path, "default").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "default");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        write_if_absent(&path, "other").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "default");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        // Symlinks (even dangling ones) are left untouched.
        let link = directory.path().join("link.ron");
        symlink("missing.ron", &link).unwrap();
        write_if_absent(&link, "default").unwrap();
        assert!(link.is_symlink());
    }
}
