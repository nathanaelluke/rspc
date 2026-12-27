//! Cover images survive navigation and daemon restarts without growing the cache indefinitely.
use super::{Catalog, bounded::Bounded, views::Gate};
use crate::{hash::sha256, paths::write_private_file_atomic};
use anyhow::{Result, ensure};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_MEMORY_BYTES: usize = 32 * 1024 * 1024;
const MAX_MEMORY_IMAGES: usize = 64;
const MAX_DISK_BYTES: u64 = 128 * 1024 * 1024;
const MAX_DISK_FILES: usize = 512;

pub(super) type Covers = Bounded<String, Arc<Vec<u8>>>;
pub(super) fn covers() -> Covers {
    Bounded::new(MAX_MEMORY_IMAGES, MAX_MEMORY_BYTES)
}

impl Catalog {
    pub(super) fn artwork_file(&self, uri: &str) -> Option<PathBuf> {
        let name = format!("{}.bin", sha256(uri.as_bytes()));
        Some(self.replies.directory()?.join("artwork").join(name))
    }
    async fn cover_in_memory(&self, uri: &str) -> Option<Arc<Vec<u8>>> {
        let mut covers = self.artwork.lock().await;
        covers.get(&uri.to_owned()).map(|cover| Arc::clone(cover))
    }

    pub async fn artwork(self: &Arc<Self>, uri: &str) -> Result<Arc<Vec<u8>>> {
        let url = url::Url::parse(uri)?;
        ensure!(url.scheme() == "https", "artwork must use HTTPS");
        if let Some(cover) = self.cover_in_memory(uri).await {
            return Ok(cover);
        }
        let gate = self.gates.get(Gate::Artwork(uri.to_owned())).await;
        let _guard = gate.lock().await;
        if let Some(cover) = self.cover_in_memory(uri).await {
            return Ok(cover);
        }
        let file = self.artwork_file(uri);
        let cached = {
            let file = file.clone();
            tokio::task::spawn_blocking(move || read_cached(&file?)).await?
        };
        let cover = match cached {
            Some(cover) => Arc::new(cover),
            None => {
                let cover = Arc::new(self.download(url).await?);
                if let Some(file) = file {
                    self.save_cover(file, Arc::clone(&cover)).await?;
                }
                cover
            }
        };
        let mut covers = self.artwork.lock().await;
        covers.insert(uri.to_owned(), Arc::clone(&cover), cover.len());
        Ok(cover)
    }
    async fn download(&self, url: url::Url) -> Result<Vec<u8>> {
        let _foreground = self.pace.foreground();
        let _permit = self.pace.permit().await?;
        let response = crate::spotify::http().get(url).send().await?;
        artwork_bytes(response.error_for_status()?).await
    }
    async fn save_cover(&self, file: PathBuf, cover: Arc<Vec<u8>>) -> Result<()> {
        let _writing = self.replies.writing.lock().await;
        let save = move || -> Result<()> {
            write_private_file_atomic(&file, cover.as_slice())?;
            trim_disk(file.parent().unwrap(), MAX_DISK_BYTES, MAX_DISK_FILES)
        };
        if let Err(error) = tokio::task::spawn_blocking(save).await? {
            log::debug!("could not save a cover: {error}");
        }
        Ok(())
    }
}

fn read_cached(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_IMAGE_BYTES as u64 {
        return None;
    }
    let _ = file.set_modified(SystemTime::now());
    let mut data = Vec::new();
    file.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() <= MAX_IMAGE_BYTES).then_some(data)
}

fn trim_disk(directory: &Path, max_bytes: u64, max_files: usize) -> Result<()> {
    let mut files = Vec::new();
    let mut bytes = 0;
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if entry.path().extension().is_none_or(|ext| ext != "bin") {
            continue;
        }
        let metadata = entry.metadata()?;
        bytes += metadata.len();
        files.push((metadata.modified()?, metadata.len(), entry.path()));
    }
    files.sort_unstable();
    let mut count = files.len();
    for (_, size, path) in files {
        if bytes <= max_bytes && count <= max_files {
            break;
        }
        std::fs::remove_file(path)?;
        bytes -= size;
        count -= 1;
    }
    Ok(())
}

async fn artwork_bytes(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let length = response.content_length();
    ensure!(
        length.is_none_or(|length| length <= MAX_IMAGE_BYTES as u64),
        "album artwork is too large"
    );
    let mut data = Vec::with_capacity(length.unwrap_or(0) as usize);
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= MAX_IMAGE_BYTES - data.len(),
            "album artwork is too large"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn covers_load_from_disk_after_restart_without_network_access() {
        let dir = tempfile::tempdir().unwrap();
        let account = crate::spotify::Account::spotify(None);
        let catalog = Arc::new(Catalog::new(account, Some(dir.path().into())));
        let uri = "https://unreachable.invalid/cover";
        let file = catalog.artwork_file(uri).unwrap();
        write_private_file_atomic(&file, b"cached cover").unwrap();
        let data = tokio::time::timeout(Duration::from_millis(100), catalog.artwork(uri))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(data.as_slice(), b"cached cover");
        std::fs::remove_file(file).unwrap();
        assert!(Arc::ptr_eq(&data, &catalog.artwork(uri).await.unwrap()));
    }

    #[test]
    fn disk_eviction_respects_bytes_and_file_count() {
        let dir = tempfile::tempdir().unwrap();
        for (name, age) in [("first", 3), ("second", 2), ("third", 1)] {
            let file = dir.path().join(format!("{name}.bin"));
            std::fs::write(&file, b"four").unwrap();
            std::fs::File::open(&file)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        }
        read_cached(&dir.path().join("first.bin")).unwrap();
        trim_disk(dir.path(), 8, 3).unwrap();
        assert!(!dir.path().join("second.bin").exists());
        assert!(dir.path().join("first.bin").exists());
        trim_disk(dir.path(), 8, 1).unwrap();
        assert!(!dir.path().join("third.bin").exists());
        assert!(dir.path().join("first.bin").exists());
    }
    #[tokio::test]
    async fn artwork_downloads_are_bounded_without_a_content_length() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut connection, _) = listener.accept().await.unwrap();
            // Reading one request line suffices for this deliberately incomplete
            // HTTP fixture; the response body ends when its connection closes.
            let mut request = BufReader::new(&mut connection);
            let mut line = String::new();
            request.read_line(&mut line).await.unwrap();
            connection
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let chunk = vec![0; 1024 * 1024];
            for _ in 0..17 {
                if connection.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{address}/cover"))
            .send()
            .await
            .unwrap();
        assert!(response.content_length().is_none());
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), artwork_bytes(response))
                .await
                .unwrap();
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("artwork is too large")
        );
        server.await.unwrap();
    }
}
