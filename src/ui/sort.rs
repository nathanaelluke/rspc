//! The order of songs in playlists and albums, which is remembered for each.
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, collections::BTreeMap, path::PathBuf};

use super::client::Song;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortKey {
    #[default]
    Original,
    Recent,
    Title,
    Artist,
    Album,
    Duration,
}

impl SortKey {
    pub const ALL: [(Self, &'static str); 6] = [
        (Self::Original, "Original order"),
        (Self::Recent, "Recently added"),
        (Self::Title, "Title"),
        (Self::Artist, "Artist"),
        (Self::Album, "Album"),
        (Self::Duration, "Duration"),
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Original => "original order",
            Self::Recent => "date added",
            Self::Title => "title",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::Duration => "duration",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongSort {
    pub by: SortKey,
    pub reverse: bool,
}

impl SongSort {
    pub fn new(by: SortKey) -> Self {
        Self {
            by,
            reverse: by == SortKey::Recent,
        }
    }

    pub fn compare(self, a: &Song, b: &Song) -> Ordering {
        let direction = |order: Ordering| if self.reverse { order.reverse() } else { order };
        let tags: &[&str] = match self.by {
            SortKey::Original => return Ordering::Equal,
            // Songs without a date come last either way.
            SortKey::Recent => {
                return match (a.added, b.added) {
                    (Some(a), Some(b)) => direction(a.cmp(&b)),
                    (a, b) => b.is_some().cmp(&a.is_some()),
                };
            }
            SortKey::Title => &["title", "artist", "album", "track"],
            SortKey::Artist => &["artist", "album", "disc", "track", "title"],
            SortKey::Album => &["album", "disc", "track", "title"],
            SortKey::Duration => {
                let order = present_first(a.duration, b.duration);
                return direction(order.then_with(|| compare_tags(a, b, &["title"])));
            }
        };
        direction(compare_tags(a, b, tags))
    }
}

/// How the songs of an album follow each other.
pub fn compare_in_album(a: &Song, b: &Song) -> Ordering {
    compare_tags(a, b, &["disc", "track", "artist", "title"])
}

fn compare_tags(a: &Song, b: &Song, tags: &[&str]) -> Ordering {
    let mut orders = tags.iter().map(|tag| {
        let (a, b) = (a.tag(tag), b.tag(tag));
        if matches!(*tag, "disc" | "track") {
            let number = |text: Option<String>| text?.parse::<u32>().ok();
            return present_first(number(a), number(b));
        }
        let lower = |text: Option<String>| text.map(|text| text.to_lowercase());
        present_first(lower(a), lower(b))
    });
    orders
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

fn present_first<T: Ord>(a: Option<T>, b: Option<T>) -> Ordering {
    (b.is_some().cmp(&a.is_some())).then_with(|| a.cmp(&b))
}

/// The chosen orders by playlist or album.
pub struct Sorts(BTreeMap<String, SongSort>);

impl Sorts {
    fn file() -> PathBuf {
        crate::paths::state().join("song-sorts.json")
    }

    pub fn load() -> Self {
        Self(crate::paths::read_json_or_default(&Self::file()))
    }

    pub fn get(&self, context: &str) -> SongSort {
        self.0.get(context).copied().unwrap_or_default()
    }

    pub fn set(&mut self, context: &str, sort: SongSort) {
        self.0.insert(context.to_owned(), sort);
        self.0.retain(|_, sort| *sort != SongSort::default());
        let saved = serde_json::to_vec(&self.0).map_err(anyhow::Error::from);
        let saved =
            saved.and_then(|json| crate::paths::write_private_file_atomic(&Self::file(), &json));
        if let Err(error) = saved {
            log::warn!("The order of songs cannot be saved: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str, tags: &[(&str, &str)], added: Option<&str>) -> Song {
        let tags = [("title", title)].into_iter().chain(tags.iter().copied());
        Song {
            tags: tags
                .map(|(tag, value)| (tag.into(), vec![value.into()]))
                .collect(),
            added: added.map(|date| date.parse().unwrap()),
            ..Song::default()
        }
    }

    #[test]
    fn songs_without_a_value_come_last() {
        let mut songs = [
            song("b", &[("disc", "1"), ("track", "10")], None),
            song(
                "C",
                &[("disc", "1"), ("track", "9")],
                Some("2020-01-01T00:00:00Z"),
            ),
            song("a", &[], Some("2024-01-01T00:00:00Z")),
        ];
        let titles = |songs: &[Song]| -> String {
            songs.iter().filter_map(|song| song.tag("title")).collect()
        };
        songs.sort_by(compare_in_album);
        assert_eq!(titles(&songs), "Cba");
        let mut sort = SongSort::new(SortKey::Recent);
        songs.sort_by(|a, b| sort.compare(a, b));
        assert_eq!(titles(&songs), "aCb");
        sort.reverse = false;
        songs.sort_by(|a, b| sort.compare(a, b));
        assert_eq!(titles(&songs), "Cab");
        songs.sort_by(|a, b| SongSort::new(SortKey::Title).compare(a, b));
        assert_eq!(titles(&songs), "abC");
    }
}
