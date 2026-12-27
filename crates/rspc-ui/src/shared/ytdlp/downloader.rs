use std::{
    ffi::OsString,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
    process::Command,
};

use crate::shared::ytdlp::{
    error::YtDlpDownloadError,
    ytdlp_item::{YtDlpHost, YtDlpItem, YtDlpPlaylist, is_safe_id},
};

pub struct YtDlp {
    pub cache_dir: PathBuf,
}

#[derive(Debug)]
pub struct YtDlpDownloadResult {
    pub file_path: PathBuf,
    pub stderr: String,
    pub stdout: String,
    pub exit_code: Option<i32>,
    pub was_already_downloaded: bool,
}

impl YtDlpDownloadResult {
    pub fn new_already_downloaded(file_path: PathBuf) -> Self {
        Self {
            file_path,
            stderr: String::new(),
            stdout: String::new(),
            was_already_downloaded: true,
            exit_code: None,
        }
    }
}

#[derive(serde::Deserialize)]
struct SearchEntry {
    id: Option<String>,
    url: Option<String>,
    #[serde(default)]
    webpage_url: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(serde::Deserialize)]
struct SearchJson {
    entries: Vec<SearchEntry>,
}

#[derive(Debug, Clone)]
pub struct YtDlpSearchItem {
    pub title: Option<String>,
    pub url: String,
}

impl YtDlp {
    pub fn new(cache_dir: PathBuf) -> Self {
        Self { cache_dir }
    }

    pub fn search(
        kind: YtDlpHost,
        query: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<YtDlpSearchItem>> {
        let expr = format!("{}{}:{query}", kind.search_key(), limit.max(1));
        let out = Command::new("yt-dlp")
            .args(["-J", "--flat-playlist", "--", &expr])
            .output()?;
        if !out.status.success() {
            anyhow::bail!(
                "yt-dlp search failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let parsed: SearchJson = serde_json::from_slice(&out.stdout)?;
        Ok(parsed
            .entries
            .into_iter()
            .filter_map(|e| {
                let url = match kind {
                    YtDlpHost::Soundcloud => e.webpage_url.or(e.url),
                    _ => e.url.or(e.webpage_url),
                }
                .or_else(|| e.id.map(|id| kind.watch_url(&id)))?;
                Some(YtDlpSearchItem {
                    title: e.title,
                    url,
                })
            })
            .collect())
    }

    pub fn download_single(
        &self,
        id: &YtDlpItem,
    ) -> Result<YtDlpDownloadResult, YtDlpDownloadError> {
        if let Some(cached_file) = id.get_cached(&self.cache_dir) {
            return Ok(YtDlpDownloadResult::new_already_downloaded(cached_file));
        }

        let dir = id.cache_subdir(&self.cache_dir);
        std::fs::create_dir_all(&dir)?;

        let output = run(Command::new("yt-dlp")
            .args(["-x", "--embed-thumbnail", "--embed-metadata"])
            .args(["-f", "bestaudio", "--convert-thumbnails", "jpg", "--output"])
            .arg(output_template(&dir, &id.filename))
            // Everything after `--` is a URL, whatever it looks like.
            .arg("--")
            .arg(id.to_url()));
        let (stdout, stderr) = match output {
            Ok(output) => output,
            Err(err) => {
                if let Err(err) = id.delete_cached(&self.cache_dir) {
                    log::error!(err:?; "Failed to cleanup after yt-dlp failed");
                }
                return Err(err);
            }
        };

        // yt-dlp for some reason does not respect output file template when
        // doing post processing with ffmpeg. This results in the file
        // having different extensions than the one specified so we work
        // around it by trying to find the file in the cache directory as that
        // should still be reliable.
        match id.get_cached(&self.cache_dir) {
            Some(file_path) => Ok(YtDlpDownloadResult {
                file_path,
                stderr,
                stdout,
                was_already_downloaded: false,
                exit_code: Some(0),
            }),
            None => Err(YtDlpDownloadError::FileNotFound {
                stdout,
                stderr,
                code: Some(0),
            }),
        }
    }

    pub fn resolve_playlist_urls(
        &self,
        playlist: &YtDlpPlaylist,
    ) -> Result<Vec<YtDlpItem>, YtDlpDownloadError> {
        let (stdout, _) = run(Command::new("yt-dlp")
            .args(["--print", "%(id)s", "--flat-playlist"])
            .args(["--compat-options", "no-youtube-unavailable-videos", "--"])
            .arg(playlist.to_url()))?;

        Ok(stdout
            .lines()
            .filter(|id| {
                let safe = is_safe_id(id);
                if !safe {
                    log::warn!(id; "Skipping playlist entry with an unusable ID");
                }
                safe
            })
            .map(|id| YtDlpItem {
                id: id.to_owned(),
                filename: id.to_owned(),
                kind: playlist.kind,
            })
            .collect())
    }
}

/// Runs yt-dlp and returns its stdout and stderr.
fn run(command: &mut Command) -> Result<(String, String), YtDlpDownloadError> {
    log::debug!(command:?; "Executing yt-dlp");

    let out = command.output()?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let code = out.status.code();
    log::debug!(stdout = stdout.trim(), stderr = stderr.trim(), code:?; "yt-dlp finished");

    if !out.status.success() {
        log::error!(stderr = stderr.trim(); "yt-dlp failed");
        return Err(YtDlpDownloadError::YtDlpError {
            stdout,
            stderr,
            code,
        });
    }

    Ok((stdout, stderr))
}

/// Only the extension is left to yt-dlp, a `%` in the directory is taken as is.
fn output_template(dir: &Path, filename: &str) -> OsString {
    let mut template = Vec::new();
    for byte in dir.join(filename).into_os_string().into_vec() {
        template.push(byte);
        if byte == b'%' {
            template.push(b'%');
        }
    }
    template.extend(b".%(ext)s");
    OsString::from_vec(template)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_signs_in_the_cache_dir_are_not_part_of_the_template() {
        assert_eq!(
            output_template(Path::new("/cache/100%(id)s/youtube"), "abc"),
            OsString::from("/cache/100%%(id)s/youtube/abc.%(ext)s")
        );
    }
}
