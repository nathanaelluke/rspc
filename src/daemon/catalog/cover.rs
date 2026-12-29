//! Covers of songs, which are kept in files.
use super::Catalog;
use crate::paths::write_private_file_atomic;
use anyhow::{Context, Result, ensure};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

const MAX_COVER_BYTES: usize = 16 * 1024 * 1024;
const MAX_BYTES: u64 = 128 * 1024 * 1024;

impl Catalog {
    pub async fn cover(self: &Arc<Self>, uri: &str) -> Result<Vec<u8>> {
        if let Some(file) = uri.strip_prefix("mpd:") {
            return self.local.cover(file).await;
        }
        let song = self.resolve(uri).await?.into_iter().next();
        let url = song.context("track not found")?.image_url;
        self.artwork(&url.context("this song has no cover")?).await
    }

    pub(super) fn artwork_file(&self, url: &str) -> Option<PathBuf> {
        let name = url.rsplit('/').next()?;
        super::check_id(name).ok()?;
        Some(self.store.directory()?.join("covers").join(name))
    }
    /// The image at this address, which never changes.
    pub(super) async fn artwork(&self, url: &str) -> Result<Vec<u8>> {
        let file = self.artwork_file(url);
        if let Some(file) = &file
            && let Ok(cover) = std::fs::read(file)
        {
            let used = std::fs::File::open(file);
            let _ = used.and_then(|file| file.set_modified(SystemTime::now()));
            return Ok(cover);
        }
        let cover = self.download(url).await?;
        if let Some(file) = file
            && let Err(error) = write_private_file_atomic(&file, &cover)
        {
            log::debug!("could not save a cover: {error}");
        }
        Ok(cover)
    }
    async fn download(&self, url: &str) -> Result<Vec<u8>> {
        ensure!(url.starts_with("https://"), "artwork must use HTTPS");
        let _permit = self.pace.permit().await?;
        let response = crate::spotify::http().get(url).send().await?;
        let mut response = response.error_for_status()?;
        let mut cover = Vec::new();
        while let Some(part) = response.chunk().await? {
            cover.extend_from_slice(&part);
            ensure!(cover.len() <= MAX_COVER_BYTES, "album artwork is too large");
        }
        Ok(cover)
    }
}

/// Remove the covers that were not used for the longest time.
pub(super) fn trim(directory: &Path) -> Result<()> {
    let Some(files) = std::fs::read_dir(directory).ok() else {
        return Ok(());
    };
    let mut covers = Vec::new();
    for file in files {
        let file = file?;
        let metadata = file.metadata()?;
        covers.push((metadata.modified()?, metadata.len(), file.path()));
    }
    covers.sort_unstable();
    let mut total = 0;
    for (_, size, path) in covers.into_iter().rev() {
        total += size;
        if total > MAX_BYTES {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}
