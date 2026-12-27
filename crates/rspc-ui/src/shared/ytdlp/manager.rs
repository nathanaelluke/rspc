use std::{cell::RefCell, collections::BTreeMap, path::PathBuf, str::FromStr};

use anyhow::{Context, Result, bail};
use crossbeam::channel::Sender;

use crate::{
    mpd::QueuePosition,
    shared::{
        events::WorkRequest,
        id::{self, Id},
        macros::{status_error, status_info},
        mpd_client_ext::QueuePlace,
        ytdlp::{
            YtDlpDownloadError, YtDlpDownloadResult,
            error::YtDlpParseError,
            ytdlp_item::{YtDlpContent, YtDlpItem},
        },
    },
};

#[derive(Debug, derive_more::Deref, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub struct DownloadId(Id);

impl DownloadId {
    pub fn new() -> Self {
        Self(id::new())
    }
}

#[derive(Debug)]
pub struct YtDlpManager {
    queue: RefCell<BTreeMap<DownloadId, QueuedYtDlpItem>>,
    work_sender: Sender<WorkRequest>,
}

#[derive(Debug, Clone)]
pub struct QueuedYtDlpItem {
    pub state: DownloadState,
    pub place: QueuePlace,
    pub inner: YtDlpItem,
}

#[derive(Debug, Clone, strum::AsRefStr, strum::EnumDiscriminants, strum::Display)]
#[strum_discriminants(derive(strum::AsRefStr))]
pub enum DownloadState {
    Queued,
    Downloading,
    Completed { logs: Vec<String>, path: PathBuf },
    AlreadyDownloaded { path: PathBuf },
    Failed { logs: Vec<String> },
    Canceled,
}

impl YtDlpManager {
    pub fn new(work_sender: Sender<WorkRequest>) -> Self {
        Self {
            queue: RefCell::new(BTreeMap::new()),
            work_sender,
        }
    }

    pub fn len(&self) -> usize {
        self.queue.borrow().len()
    }

    pub fn ids(&self) -> Vec<DownloadId> {
        self.queue.borrow().keys().copied().collect()
    }

    pub fn get(&self, id: DownloadId) -> Option<QueuedYtDlpItem> {
        self.queue.borrow().get(&id).cloned()
    }

    pub fn map_values<F, T>(&self, f: F) -> Vec<T>
    where
        F: FnMut(&QueuedYtDlpItem) -> T,
    {
        self.queue.borrow().values().map(f).collect()
    }

    pub fn download_url(
        &self,
        url: &str,
        position: Option<QueuePosition>,
    ) -> Result<(), YtDlpParseError> {
        let place = QueuePlace::from(position);
        let resolved = YtDlpContent::from_str(url)?;

        match resolved {
            YtDlpContent::Single(host) => {
                self.queue_download(host, place);
                self.download_next();
            }
            YtDlpContent::Playlist(playlist) => {
                if let Err(err) = self
                    .work_sender
                    .send(WorkRequest::YtDlpResolvePlaylist { playlist, place })
                {
                    status_error!(err:?; "Failed to send playlist download request");
                } else {
                    status_info!("Fetching playlist info");
                }
            }
        }

        Ok(())
    }

    /// Starts the first queued download, unless one is still running.
    pub fn download_next(&self) {
        let mut queue = self.queue.borrow_mut();
        if queue
            .values()
            .any(|item| matches!(item.state, DownloadState::Downloading))
        {
            return;
        }
        let Some((id, item)) = queue
            .iter_mut()
            .find(|(_, item)| matches!(item.state, DownloadState::Queued))
        else {
            return;
        };

        if let Err(err) = self.work_sender.send(WorkRequest::YtDlpDownload {
            id: *id,
            url: item.inner.clone(),
        }) {
            status_error!(err:?; "Failed to send download request");
            return;
        }

        status_info!("Downloading {} from {}", item.inner.id, item.inner.kind);
        item.state = DownloadState::Downloading;
    }

    pub fn redownload(&self, id: DownloadId) {
        if let Some(item) = self.queue.borrow_mut().get_mut(&id) {
            item.state = DownloadState::Queued;
        }
        self.download_next();
    }

    pub fn cancel_download(&self, id: DownloadId) {
        if let Some(item) = self.queue.borrow_mut().get_mut(&id) {
            item.state = DownloadState::Canceled;
        }
    }

    pub fn queue_download(&self, item: YtDlpItem, place: QueuePlace) {
        self.queue.borrow_mut().insert(
            DownloadId::new(),
            QueuedYtDlpItem {
                state: DownloadState::Queued,
                place,
                inner: item,
            },
        );
    }

    pub fn queue_download_many(&self, items: Vec<YtDlpItem>, place: &QueuePlace) {
        status_info!("Queueing {} items for download", items.len());
        for item in items {
            self.queue_download(item, place.clone());
        }
    }

    pub fn resolve_download(
        &self,
        id: DownloadId,
        result: Result<YtDlpDownloadResult, YtDlpDownloadError>,
    ) -> Result<(PathBuf, QueuePlace)> {
        let mut queue = self.queue.borrow_mut();
        let item = queue.get_mut(&id).context("Download ID not found")?;

        let (logs, message) = match result {
            Ok(result) if result.was_already_downloaded => {
                item.state = DownloadState::AlreadyDownloaded {
                    path: result.file_path.clone(),
                };
                status_info!(
                    "File for {} was already downloaded, skipping download",
                    item.inner.id
                );
                return Ok((result.file_path, item.place.clone()));
            }
            Ok(result) => {
                item.state = DownloadState::Completed {
                    logs: Self::join_stdout_stderr(
                        &result.stdout,
                        &result.stderr,
                        result.exit_code,
                    ),
                    path: result.file_path.clone(),
                };
                status_info!("Downloaded {}", item.inner.id);
                return Ok((result.file_path, item.place.clone()));
            }
            Err(YtDlpDownloadError::YtDlpError {
                stdout,
                stderr,
                code,
            }) => (
                Self::join_stdout_stderr(&stdout, &stderr, code),
                "Download failed",
            ),
            Err(YtDlpDownloadError::FileNotFound {
                stdout,
                stderr,
                code,
            }) => (
                Self::join_stdout_stderr(&stdout, &stderr, code),
                "Download failed because the downloaded file was not found",
            ),
            Err(YtDlpDownloadError::IoError(err)) => {
                (vec![err.to_string()], "Download failed because of IO error")
            }
            Err(YtDlpDownloadError::InvalidConfig(err)) => (vec![err.to_string()], err),
        };
        item.state = DownloadState::Failed { logs };
        bail!(message)
    }

    fn join_stdout_stderr(stdout: &str, stderr: &str, exit_code: Option<i32>) -> Vec<String> {
        if stdout.is_empty() && stderr.is_empty() {
            return vec!["<no output>".to_string()];
        }
        let mut logs: Vec<_> = stdout.lines().map(|line| line.to_string()).collect();

        if !stderr.is_empty() {
            logs.push(String::from("\n")); // separate stdout and stderr
            logs.extend(stderr.lines().map(|line| line.to_string()));
        }

        if let Some(code) = exit_code {
            logs.push(String::from("\n"));
            logs.push(format!("yt-dlp exited with code: {code}"));
        }

        logs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::ytdlp::YtDlpHost;

    #[test]
    fn retrying_a_download_waits_for_the_running_one() {
        let (tx, rx) = crossbeam::channel::unbounded();
        let manager = YtDlpManager::new(tx);
        for id in ["first", "second"] {
            manager.queue_download(
                YtDlpItem {
                    id: id.to_owned(),
                    filename: id.to_owned(),
                    kind: YtDlpHost::Youtube,
                },
                QueuePlace::default(),
            );
        }
        let ids = manager.ids();
        let failure = || Err(YtDlpDownloadError::InvalidConfig("test"));

        manager.download_next();
        assert!(manager.resolve_download(ids[0], failure()).is_err());
        manager.download_next();
        assert_eq!(rx.try_iter().count(), 2);

        manager.redownload(ids[0]);
        assert_eq!(rx.try_iter().count(), 0);

        assert!(manager.resolve_download(ids[1], failure()).is_err());
        manager.download_next();
        assert_eq!(rx.try_iter().count(), 1);
    }
}
