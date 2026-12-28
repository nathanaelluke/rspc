//! Plaintext account identity from Soloist's saved session envelope.
//! Never decrypts Soloist's private payload or reuses its refresh token.
use super::protocol::soloist_session::Storage;
use anyhow::{Result, ensure};
use protobuf::Message;
use std::path::Path;

const MAX_STORE_BYTES: usize = 64 * 1024;

/// Whether Soloist has a saved account. An unreadable store counts so the error
/// reaches the user instead of looking like a missing login.
pub(crate) fn available() -> bool {
    !matches!(cached_username(), Ok(None))
}

pub(super) async fn paired_username() -> Result<Option<String>> {
    tokio::task::spawn_blocking(cached_username).await?
}

pub(super) fn cached_username() -> Result<Option<String>> {
    read_username(&crate::paths::state().join("soloist"))
}

fn read_username(data: &Path) -> Result<Option<String>> {
    let bytes = match crate::paths::read_private_file(&data.join("cache/dbrts"), MAX_STORE_BYTES) {
        // Soloist creates an empty store at startup, before anyone signs in.
        Ok(bytes) if bytes.is_empty() => return Ok(None),
        Ok(bytes) => bytes,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.context("Cannot read Soloist's saved pairing")),
    };
    let store = Storage::parse_from_bytes(&bytes)
        .map_err(|_| anyhow::anyhow!("Invalid Soloist session envelope"))?;
    ensure!(
        store.items.len() == 1,
        "Soloist session must contain exactly one account"
    );
    let username = &store.items[0].username;
    ensure!(!username.is_empty(), "Soloist session has no account");
    Ok(Some(username.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spotify::protocol::soloist_session::Item;

    #[test]
    fn reads_plaintext_username_and_rejects_ambiguous_stores() {
        let temp = tempfile::tempdir().unwrap();
        assert!(read_username(temp.path()).unwrap().is_none());
        let path = temp.path().join("cache/dbrts");
        crate::paths::write_private_file_atomic(&path, b"").unwrap();
        assert!(read_username(temp.path()).unwrap().is_none());

        let mut store = Storage {
            items: vec![Item {
                username: "test-user".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        crate::paths::write_private_file_atomic(&path, &store.write_to_bytes().unwrap()).unwrap();
        assert_eq!(
            read_username(temp.path()).unwrap().as_deref(),
            Some("test-user")
        );

        store.items.push(Item {
            username: "other-user".into(),
            ..Default::default()
        });
        crate::paths::write_private_file_atomic(&path, &store.write_to_bytes().unwrap()).unwrap();
        assert!(read_username(temp.path()).is_err());
    }

    #[test]
    fn rejects_symlinked_session_store() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file");
        std::fs::write(&file, "private").unwrap();
        std::fs::create_dir_all(temp.path().join("cache")).unwrap();
        std::os::unix::fs::symlink(file, temp.path().join("cache/dbrts")).unwrap();
        assert!(read_username(temp.path()).is_err());
    }
}
