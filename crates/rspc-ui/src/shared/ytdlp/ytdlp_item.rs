use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    str::FromStr,
};

use itertools::Itertools;
use walkdir::WalkDir;

use crate::shared::ytdlp::error::YtDlpParseError;

#[derive(Debug, Clone)]
pub struct YtDlpItem {
    /// id of the video/audio, to be used in the url
    pub id: String,
    /// filename of the video/audio, will be used to cache the file
    pub filename: String,
    pub kind: YtDlpHost,
}

pub struct YtDlpPlaylist {
    pub kind: YtDlpHost,
    pub id: String,
}

pub enum YtDlpContent {
    Single(YtDlpItem),
    Playlist(YtDlpPlaylist),
}

#[derive(Clone, Copy, Debug, strum::AsRefStr, strum::Display)]
pub enum YtDlpHost {
    Youtube,
    Soundcloud,
    NicoVideo,
}

/// IDs come from pasted links and end up in URLs, file names and yt-dlp's
/// output template, so `/`, `..` and `%` must never get through.
pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && !matches!(id, "." | "..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl YtDlpPlaylist {
    pub fn to_url(&self) -> String {
        format!("https://www.youtube.com/playlist?list={}", self.id)
    }
}

impl YtDlpItem {
    pub fn to_url(&self) -> String {
        self.kind.watch_url(&self.id)
    }

    pub fn cache_subdir(&self, root: &Path) -> PathBuf {
        root.join(self.kind.cache_dir_name())
    }

    pub fn get_cached(&self, cache_dir: &Path) -> Option<PathBuf> {
        self.cached_files(cache_dir)
            // An interrupted download can leave just its thumbnail behind
            .find(|path| {
                !path.extension().is_some_and(|ext| {
                    ["jpg", "jpeg", "png", "webp"]
                        .iter()
                        .any(|image| ext == *image)
                })
            })
    }

    pub fn delete_cached(&self, cache_dir: &Path) -> std::io::Result<()> {
        for file in self.cached_files(cache_dir) {
            log::debug!(file:?; "Deleting cached file");
            std::fs::remove_file(file)?;
        }

        Ok(())
    }

    fn cached_files(&self, cache_dir: &Path) -> impl Iterator<Item = PathBuf> {
        WalkDir::new(self.cache_subdir(cache_dir))
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .filter(|path| path.file_stem() == Some(OsStr::new(&self.filename)))
    }
}

impl YtDlpHost {
    fn cache_dir_name(self) -> &'static str {
        match self {
            Self::Youtube => "youtube",
            Self::Soundcloud => "soundcloud",
            Self::NicoVideo => "nicovideo",
        }
    }

    pub fn watch_url(self, id: &str) -> String {
        match self {
            Self::Youtube => format!("https://www.youtube.com/watch?v={id}"),
            Self::NicoVideo => format!("https://www.nicovideo.jp/watch/{id}"),
            Self::Soundcloud if id.bytes().all(|c| c.is_ascii_digit()) => {
                format!("https://api.soundcloud.com/tracks/{id}")
            }
            Self::Soundcloud => format!("https://soundcloud.com/{id}"),
        }
    }

    pub fn search_key(self) -> &'static str {
        match self {
            Self::Youtube => "ytsearch",
            Self::Soundcloud => "scsearch",
            Self::NicoVideo => "nicosearch",
        }
    }
}

impl FromStr for YtDlpContent {
    type Err = YtDlpParseError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let content = Self::parse(s)?;
        let (kind, safe) = match &content {
            // SoundCloud IDs are "user/track", so check each half.
            Self::Single(item) => (item.kind, item.id.split('/').all(is_safe_id)),
            Self::Playlist(list) => (list.kind, is_safe_id(&list.id)),
        };
        if safe {
            Ok(content)
        } else {
            Err(YtDlpParseError::InvalidFormat {
                host: kind,
                url: s.to_string(),
                msg: "the ID contains unsupported characters",
            })
        }
    }
}

impl YtDlpContent {
    fn parse(s: &str) -> std::result::Result<Self, YtDlpParseError> {
        let url = url::Url::parse(s)?;

        let Some(host) = url.host_str() else {
            return Err(YtDlpParseError::NoHost { url: s.to_string() });
        };

        match host.strip_prefix("www.").unwrap_or(host) {
            "youtube.com" => {
                let segments = url
                    .path_segments()
                    .ok_or_else(|| YtDlpParseError::invalid_yt(s, "cannot-be-a-base"))?
                    .collect_vec();

                let is_watch_url = segments.contains(&"watch");
                let is_playlist_url = segments.contains(&"playlist")
                    || url.query_pairs().any(|(key, _)| key == "list");

                if is_playlist_url {
                    url.query_pairs()
                        .find(|(k, _)| k == "list")
                        .map(|(_, v)| YtDlpPlaylist {
                            id: v.to_string(),
                            kind: YtDlpHost::Youtube,
                        })
                        .ok_or_else(|| YtDlpParseError::invalid_yt(s, "no playlist id found"))
                        .map(YtDlpContent::Playlist)
                } else if is_watch_url {
                    url.query_pairs()
                        .find(|(k, _)| k == "v")
                        .map(|(_, v)| YtDlpItem {
                            id: v.to_string(),
                            filename: v.to_string(),
                            kind: YtDlpHost::Youtube,
                        })
                        .ok_or_else(|| YtDlpParseError::invalid_yt(s, "no video id found"))
                        .map(YtDlpContent::Single)
                } else {
                    return Err(YtDlpParseError::invalid_yt(
                        s,
                        "unrecognized youtube url format",
                    ));
                }
            }
            "youtu.be" => url
                .path_segments()
                .ok_or_else(|| YtDlpParseError::invalid_yt(s, "cannot-be-a-base"))?
                .next()
                .map(|x| YtDlpItem {
                    id: x.to_string(),
                    filename: x.to_string(),
                    kind: YtDlpHost::Youtube,
                })
                .ok_or_else(|| YtDlpParseError::invalid_yt(s, "no video id found"))
                .map(YtDlpContent::Single),
            "soundcloud.com" | "api.soundcloud.com" => {
                let mut path_segments = url
                    .path_segments()
                    .ok_or_else(|| YtDlpParseError::invalid_sc(s, "cannot-be-a-base"))?;
                let Some(first) = path_segments.next() else {
                    return Err(YtDlpParseError::invalid_sc(s, "no path segments found"));
                };

                if first == "tracks" {
                    // API form: https://api.soundcloud.com/tracks/<id>
                    let Some(track_id) = path_segments.next() else {
                        return Err(YtDlpParseError::invalid_sc(s, "no track id found"));
                    };

                    Ok(YtDlpContent::Single(YtDlpItem {
                        id: track_id.to_string(),
                        filename: track_id.to_string(),
                        kind: YtDlpHost::Soundcloud,
                    }))
                } else {
                    // Web form: https://soundcloud.com/<user>/<track>
                    let username = first;
                    let Some(track_name) = path_segments.next() else {
                        return Err(YtDlpParseError::invalid_sc(s, "no track name found"));
                    };

                    Ok(YtDlpContent::Single(YtDlpItem {
                        id: format!("{username}/{track_name}"),
                        filename: format!("{username}-{track_name}"),
                        kind: YtDlpHost::Soundcloud,
                    }))
                }
            }
            "nicovideo.jp" => {
                let mut path_segments = url
                    .path_segments()
                    .ok_or_else(|| YtDlpParseError::invalid_nv(s, "cannot-be-a-base"))?;

                let Some(_watch_segment) = path_segments.next() else {
                    return Err(YtDlpParseError::invalid_nv(s, "no watch segment"));
                };

                let Some(id) = path_segments.next() else {
                    return Err(YtDlpParseError::invalid_nv(s, "no video id found"));
                };

                Ok(YtDlpContent::Single(YtDlpItem {
                    id: id.to_string(),
                    filename: id.to_string(),
                    kind: YtDlpHost::NicoVideo,
                }))
            }
            _ => Err(YtDlpParseError::UnsupportedHost {
                host: host.to_string(),
                url: s.to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(url: &str) -> Option<String> {
        match url.parse().ok()? {
            YtDlpContent::Single(item) => Some(item.id),
            YtDlpContent::Playlist(list) => Some(list.id),
        }
    }

    #[test]
    fn ordinary_links_keep_working() {
        for (url, expected) in [
            ("https://www.youtube.com/watch?v=-Ab_9cdEfGh", "-Ab_9cdEfGh"),
            ("https://youtu.be/dQw4w9WgXcQ?t=3", "dQw4w9WgXcQ"),
            ("https://www.youtube.com/playlist?list=PL-x_1", "PL-x_1"),
            (
                "https://soundcloud.com/some-user/some_track",
                "some-user/some_track",
            ),
            ("https://www.nicovideo.jp/watch/sm9", "sm9"),
        ] {
            assert_eq!(id(url).as_deref(), Some(expected), "{url}");
        }
    }

    #[test]
    fn ids_cannot_leave_the_cache_or_reach_the_output_template() {
        for url in [
            "https://www.youtube.com/watch?v=../../x",
            "https://www.youtube.com/watch?v=%25(title)s",
            "https://www.youtube.com/watch?v=",
            "https://youtu.be/",
            "https://www.youtube.com/playlist?list=a%20b",
            "https://soundcloud.com/user/",
        ] {
            assert_eq!(id(url), None, "{url}");
        }
    }

    #[test]
    fn a_leftover_thumbnail_is_not_a_cached_song() {
        let cache = tempfile::tempdir().expect("temporary directory");
        let item = YtDlpItem {
            id: "abc".to_owned(),
            filename: "abc".to_owned(),
            kind: YtDlpHost::Youtube,
        };
        let dir = item.cache_subdir(cache.path());
        std::fs::create_dir_all(&dir).expect("cache directory");
        std::fs::write(dir.join("abc.webp"), "").expect("thumbnail");
        assert_eq!(item.get_cached(cache.path()), None);

        std::fs::write(dir.join("abc.opus"), "").expect("song");
        assert_eq!(item.get_cached(cache.path()), Some(dir.join("abc.opus")));

        item.delete_cached(cache.path()).expect("delete");
        assert_eq!(std::fs::read_dir(dir).expect("cache directory").count(), 0);
    }

    #[test]
    fn playlists_are_passed_to_yt_dlp_as_urls() {
        // The ID alone would be read as an option.
        let Ok(YtDlpContent::Playlist(list)) =
            "https://www.youtube.com/playlist?list=--version".parse()
        else {
            panic!("expected a playlist");
        };
        assert_eq!(
            list.to_url(),
            "https://www.youtube.com/playlist?list=--version"
        );
    }
}
