use std::{borrow::Cow, cmp::Ordering, time::Duration};

use chrono::{DateTime, Utc};

use crate::{
    config::{
        ShowPlaylistsMode,
        sort_mode::{SortMode, SortOptions},
        theme::properties::SongProperty,
    },
    mpd::commands::{
        Song,
        lsinfo::{Dir, LsInfoEntry},
    },
    shared::cmp::StringCompare,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DirOrSong {
    Dir {
        name: String,
        full_path: String,
        last_modified: DateTime<Utc>,
        playlist: bool,
    },
    Song(Song),
}

impl DirOrSong {
    pub fn name_only(name: String) -> Self {
        DirOrSong::Dir {
            name,
            full_path: String::new(),
            last_modified: Utc::now(),
            playlist: false,
        }
    }

    pub fn playlist_name_only(name: String) -> Self {
        DirOrSong::Dir {
            name,
            full_path: String::new(),
            last_modified: Utc::now(),
            playlist: true,
        }
    }

    pub fn last_modified(&self) -> DateTime<Utc> {
        match self {
            DirOrSong::Dir { last_modified, .. } => *last_modified,
            DirOrSong::Song(song) => song.last_modified,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SongCustomSort<'a, 'opts> {
    song: &'a Song,
    opts: &'opts SortOptions,
}

impl Song {
    pub(crate) fn with_custom_sort<'song, 'opts>(
        &'song self,
        opts: &'opts SortOptions,
    ) -> SongCustomSort<'song, 'opts> {
        SongCustomSort { song: self, opts }
    }
}

impl Ord for SongCustomSort<'_, '_> {
    fn cmp(&self, other: &Self) -> Ordering {
        let order = match &self.opts.mode {
            SortMode::Format(properties) => compare_by_properties(
                Sortable::Song(self.song),
                Sortable::Song(other.song),
                properties,
                self.opts,
            ),
            SortMode::ModifiedTime => self.song.last_modified.cmp(&other.song.last_modified),
        };
        if self.opts.reverse {
            order.reverse()
        } else {
            order
        }
    }
}

impl PartialOrd for SongCustomSort<'_, '_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DirOrSongCustomSort<'dirsong, 'opts> {
    dir_or_song: &'dirsong DirOrSong,
    opts: &'opts SortOptions,
}

impl DirOrSong {
    pub(crate) fn with_custom_sort<'dirsong, 'opts>(
        &'dirsong self,
        opts: &'opts SortOptions,
    ) -> DirOrSongCustomSort<'dirsong, 'opts> {
        DirOrSongCustomSort {
            dir_or_song: self,
            opts,
        }
    }
}

impl DirOrSong {
    /// Position of the item's type when items are grouped by it.
    fn group(&self) -> u8 {
        match self {
            DirOrSong::Dir {
                playlist: false, ..
            } => 0,
            DirOrSong::Song(_) => 1,
            DirOrSong::Dir { playlist: true, .. } => 2,
        }
    }

    fn as_sortable(&self) -> Sortable<'_> {
        match self {
            DirOrSong::Dir { name, .. } => Sortable::Dir(name),
            DirOrSong::Song(song) => Sortable::Song(song),
        }
    }
}

impl Ord for DirOrSongCustomSort<'_, '_> {
    fn cmp(&self, other: &Self) -> Ordering {
        let (a, b) = (self.dir_or_song, other.dir_or_song);
        let group = if self.opts.group_by_type {
            a.group().cmp(&b.group())
        } else {
            Ordering::Equal
        };
        let order = group.then_with(|| match &self.opts.mode {
            SortMode::ModifiedTime => a.last_modified().cmp(&b.last_modified()),
            SortMode::Format(properties) => {
                compare_by_properties(a.as_sortable(), b.as_sortable(), properties, self.opts)
            }
        });
        if self.opts.reverse {
            order.reverse()
        } else {
            order
        }
    }
}

impl PartialOrd for DirOrSongCustomSort<'_, '_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl LsInfoEntry {
    pub(crate) fn into_dir_or_song(
        self,
        show_playlists_mode: ShowPlaylistsMode,
    ) -> Option<DirOrSong> {
        match self {
            LsInfoEntry::File(song) => Some(DirOrSong::Song(song)),
            LsInfoEntry::Dir(Dir {
                name,
                full_path,
                last_modified,
            }) => Some(DirOrSong::Dir {
                name,
                full_path,
                last_modified,
                playlist: false,
            }),
            LsInfoEntry::Playlist(playlist) => {
                let shown = match show_playlists_mode {
                    ShowPlaylistsMode::All => true,
                    ShowPlaylistsMode::None => false,
                    ShowPlaylistsMode::NonRoot => playlist.name != playlist.full_path,
                };
                shown.then_some(DirOrSong::Dir {
                    name: playlist.name,
                    full_path: playlist.full_path,
                    last_modified: playlist.last_modified,
                    playlist: true,
                })
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Sortable<'a> {
    Dir(&'a str),
    Song(&'a Song),
}

/// The value of one property. Values of different kinds sort in the order of
/// the variants, which keeps the order total: sorting panics otherwise.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum SortKey<'a> {
    Number(i64),
    Duration(Duration),
    Time(DateTime<Utc>),
    Text(Cow<'a, str>),
}

impl<'a> Sortable<'a> {
    fn key(self, property: &SongProperty) -> Option<SortKey<'a>> {
        let song = match self {
            // A directory only has a name, which stands in for every property.
            Sortable::Dir(name) => return Some(SortKey::Text(name.into())),
            Sortable::Song(song) => song,
        };
        let tag = |name: &str| song.metadata.get(name).map(|tag| tag.join(""));
        let text = |value: Cow<'a, str>| SortKey::Text(value);
        let number = |value: Cow<'a, str>| match value.parse() {
            Ok(number) => SortKey::Number(number),
            Err(_) => SortKey::Text(value),
        };
        let count = |value: u32| SortKey::Number(value.into());
        match property {
            SongProperty::Filename => song.file_name().map(text),
            SongProperty::FileExtension => song.file_ext().map(text),
            SongProperty::File => Some(SortKey::Text(song.file.as_str().into())),
            SongProperty::Title => tag("title").map(text),
            SongProperty::Artist => tag("artist").map(text),
            SongProperty::Album => tag("album").map(text),
            SongProperty::Other(name) => tag(name).map(text),
            SongProperty::Track => tag("track").map(number),
            SongProperty::Disc => tag("disc").map(number),
            // A song never has more than one position.
            SongProperty::Position => song
                .metadata
                .get("pos")
                .map(|position| number(position.last().into())),
            SongProperty::Duration => song.duration.map(SortKey::Duration),
            SongProperty::SampleRate() => song.samplerate().map(count),
            SongProperty::Bits() => song.bits().map(count),
            SongProperty::Channels() => song.channels().map(count),
            SongProperty::Added() => song.added.map(SortKey::Time),
            SongProperty::LastModified() => Some(SortKey::Time(song.last_modified)),
        }
    }
}

/// Compares the properties one after the other. A missing value comes last, and
/// a directory comes before a song that is otherwise equal.
fn compare_by_properties(
    a: Sortable<'_>,
    b: Sortable<'_>,
    properties: &[SongProperty],
    opts: &SortOptions,
) -> Ordering {
    // Only the first word of the whole text can be a leading "the".
    let mut a_is_leading = true;
    let mut b_is_leading = true;

    for property in properties {
        let (a, b) = (a.key(property), b.key(property));
        let order = match (&a, &b) {
            (Some(SortKey::Text(a)), Some(SortKey::Text(b))) => StringCompare::builder()
                .fold_case(opts.fold_case)
                .ignore_leading_the_in_a(a_is_leading && opts.ignore_leading_the)
                .ignore_leading_the_in_b(b_is_leading && opts.ignore_leading_the)
                .build()
                .compare(a, b),
            (Some(a), Some(b)) => a.cmp(b),
            (a, b) => b.is_some().cmp(&a.is_some()),
        };
        if order != Ordering::Equal {
            return order;
        }

        let is_empty = |key: Option<SortKey<'_>>| match key {
            Some(SortKey::Text(text)) => text.is_empty(),
            key => key.is_none(),
        };
        a_is_leading &= is_empty(a);
        b_is_leading &= is_empty(b);
    }

    match (a, b) {
        (Sortable::Dir(a), Sortable::Dir(b)) => StringCompare::from(opts).compare(a, b),
        (Sortable::Dir(_), Sortable::Song(_)) => Ordering::Less,
        (Sortable::Song(_), Sortable::Dir(_)) => Ordering::Greater,
        (Sortable::Song(_), Sortable::Song(_)) => Ordering::Equal,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod ordtest {
    use std::sync::{LazyLock, atomic::AtomicU32};

    use itertools::Itertools;

    use super::*;
    use crate::{mpd::commands::metadata_tag::MetadataTag, ui::dirstack::DirStackItem as _};

    static LAST_ID: AtomicU32 = AtomicU32::new(1);
    static NOW: LazyLock<chrono::DateTime<chrono::Utc>> = LazyLock::new(chrono::Utc::now);
    pub fn new_id() -> u32 {
        LAST_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn song(name: &str, metadata: &[(&str, &str)]) -> DirOrSong {
        song_mtime(name, metadata, &NOW.to_rfc3339())
    }

    fn song_mtime(name: &str, metadata: &[(&str, &str)], mtime: &str) -> DirOrSong {
        DirOrSong::Song(Song {
            id: new_id(),
            file: name.to_string(),
            duration: Some(Duration::from_secs(1)),
            metadata: metadata
                .iter()
                .map(|(k, v)| ((*k).to_string(), MetadataTag::Single((*v).to_string())))
                .collect(),
            last_modified: mtime.parse().unwrap(),
            added: None,
        })
    }

    fn dir(name: &str) -> DirOrSong {
        dir_mtime(name, &NOW.to_rfc3339())
    }
    fn dir_mtime(name: &str, mtime: &str) -> DirOrSong {
        DirOrSong::Dir {
            name: name.to_string(),
            full_path: name.to_string(),
            last_modified: mtime.parse().unwrap(),
            playlist: false,
        }
    }

    fn assert_equivalent(actual: &[DirOrSong], expected: &[DirOrSong]) {
        assert_eq!(actual.len(), expected.len());
        for (a, b) in actual.iter().zip(expected.iter()) {
            assert_eq!(a.as_path(), b.as_path());
        }
    }

    #[test]
    fn group_dirs_first() {
        let sort = SortOptions {
            mode: SortMode::Format(vec![SongProperty::Title]),
            group_by_type: true,
            reverse: false,
            ignore_leading_the: false,
            fold_case: true,
        };
        let input = [
            song("song3", &[("title", "c")]),
            dir("dir1"),
            song("song2", &[("title", "b")]),
            dir("dir3"),
            song("song1", &[("title", "a")]),
            dir("dir2"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                dir("dir1"),
                dir("dir2"),
                dir("dir3"),
                song("song1", &[]),
                song("song2", &[]),
                song("song3", &[]),
            ],
        );
    }

    #[test]
    fn group_dirs_first_reversed() {
        let sort = SortOptions {
            mode: SortMode::Format(vec![SongProperty::Title]),
            group_by_type: true,
            reverse: true,
            ignore_leading_the: false,
            fold_case: true,
        };
        let input = [
            song("song3", &[("title", "c")]),
            dir("dir1"),
            song("song2", &[("title", "b")]),
            dir("dir3"),
            song("song1", &[("title", "a")]),
            dir("dir2"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                song("song3", &[]),
                song("song2", &[]),
                song("song1", &[]),
                dir("dir3"),
                dir("dir2"),
                dir("dir1"),
            ],
        );
    }

    #[test]
    fn no_grouping() {
        let sort = SortOptions {
            mode: SortMode::Format(vec![SongProperty::Title]),
            group_by_type: false,
            reverse: false,
            ignore_leading_the: false,
            fold_case: true,
        };
        let input = [
            song("song3", &[("title", "e")]),
            song("song2", &[("title", "c")]),
            dir("b_dir1"),
            dir("f_dir3"),
            song("song1", &[("title", "a")]),
            dir("d_dir2"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                song("song1", &[]),
                dir("b_dir1"),
                song("song2", &[]),
                dir("d_dir2"),
                song("song3", &[]),
                dir("f_dir3"),
            ],
        );
    }

    #[test]
    fn no_grouping_reversed() {
        let sort = SortOptions {
            mode: SortMode::Format(vec![SongProperty::Title]),
            group_by_type: false,
            reverse: true,
            ignore_leading_the: false,
            fold_case: true,
        };
        let input = [
            song("e", &[("title", "e")]),
            song("c", &[("title", "c")]),
            dir("b"),
            dir("f"),
            song("a", &[("title", "a")]),
            dir("d"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                dir("f"),
                song("e", &[]),
                dir("d"),
                song("c", &[]),
                dir("b"),
                song("a", &[]),
            ],
        );
    }

    #[test]
    fn group_dirs_mtime() {
        let sort = SortOptions {
            mode: SortMode::ModifiedTime,
            group_by_type: true,
            reverse: false,
            ignore_leading_the: false,
            fold_case: true,
        };
        let input = [
            song_mtime("e", &[], "2025-04-02T14:52:05Z"),
            song_mtime("c", &[], "2025-04-02T14:52:03Z"),
            dir_mtime("b", "2025-04-02T14:52:02Z"),
            dir_mtime("f", "2025-04-02T14:52:06Z"),
            song_mtime("a", &[], "2025-04-02T14:52:01Z"),
            dir_mtime("d", "2025-04-02T14:52:04Z"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                dir("b"),
                dir("d"),
                dir("f"),
                song("a", &[]),
                song("c", &[]),
                song("e", &[]),
            ],
        );
    }

    #[test]
    fn group_dirs_mtime_reversed() {
        let sort = SortOptions {
            mode: SortMode::ModifiedTime,
            group_by_type: true,
            reverse: true,
            ignore_leading_the: false,
            fold_case: true,
        };
        let input = [
            song_mtime("e", &[], "2025-04-02T14:52:05Z"),
            song_mtime("c", &[], "2025-04-02T14:52:03Z"),
            dir_mtime("b", "2025-04-02T14:52:02Z"),
            dir_mtime("f", "2025-04-02T14:52:06Z"),
            song_mtime("a", &[], "2025-04-02T14:52:01Z"),
            dir_mtime("d", "2025-04-02T14:52:04Z"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                song("e", &[]),
                song("c", &[]),
                song("a", &[]),
                dir("f"),
                dir("d"),
                dir("b"),
            ],
        );
    }

    #[test]
    fn no_grouping_dirs_mtime() {
        let sort = SortOptions {
            mode: SortMode::ModifiedTime,
            group_by_type: false,
            reverse: false,
            ignore_leading_the: false,
            fold_case: true,
        };
        let input = [
            song_mtime("e", &[], "2025-04-02T14:52:05Z"),
            song_mtime("c", &[], "2025-04-02T14:52:03Z"),
            dir_mtime("b", "2025-04-02T14:52:02Z"),
            dir_mtime("f", "2025-04-02T14:52:06Z"),
            song_mtime("a", &[], "2025-04-02T14:52:01Z"),
            dir_mtime("d", "2025-04-02T14:52:04Z"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                song("a", &[]),
                dir("b"),
                song("c", &[]),
                dir("d"),
                song("e", &[]),
                dir("f"),
            ],
        );
    }

    #[test]
    fn no_grouping_dirs_mtime_reversed() {
        let sort = SortOptions {
            mode: SortMode::ModifiedTime,
            group_by_type: false,
            reverse: true,
            ignore_leading_the: false,
            fold_case: true,
        };
        let input = [
            song_mtime("e", &[], "2025-04-02T14:52:05Z"),
            song_mtime("c", &[], "2025-04-02T14:52:03Z"),
            dir_mtime("b", "2025-04-02T14:52:02Z"),
            dir_mtime("f", "2025-04-02T14:52:06Z"),
            song_mtime("a", &[], "2025-04-02T14:52:01Z"),
            dir_mtime("d", "2025-04-02T14:52:04Z"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                dir("f"),
                song("e", &[]),
                dir("d"),
                song("c", &[]),
                dir("b"),
                song("a", &[]),
            ],
        );
    }

    #[test]
    fn song_sort_ignore_leading_the() {
        let sort = SortOptions {
            mode: SortMode::Format(vec![SongProperty::Title, SongProperty::Artist]),
            group_by_type: false,
            reverse: false,
            ignore_leading_the: true,
            fold_case: true,
        };
        let input = [
            song("a", &[("title", "Gee")]),
            song("b", &[("title", "The b is second")]),
            song("c", &[("title", "a is first")]),
            song("d", &[("title", "the Foo"), ("artist", "b")]),
            song("e", &[("title", "the Foo"), ("artist", "the a")]),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                song("c", &[]),
                song("b", &[]),
                song("d", &[]),
                song("e", &[]),
                song("a", &[]),
            ],
        );
    }

    #[test]
    fn song_fold_case() {
        let sort = SortOptions {
            mode: SortMode::Format(vec![SongProperty::File]),
            group_by_type: false,
            reverse: false,
            ignore_leading_the: true,
            fold_case: true,
        };
        let input = [
            song("a", &[]), //
            song("C", &[]),
            song("b", &[]),
            song("d", &[]),
            song("c", &[]),
            song("B", &[]),
            song("G", &[]),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                song("a", &[]),
                song("b", &[]),
                song("B", &[]),
                song("C", &[]),
                song("c", &[]),
                song("d", &[]),
                song("G", &[]),
            ],
        );
    }

    #[test]
    fn song_no_fold_case() {
        let sort = SortOptions {
            mode: SortMode::Format(vec![SongProperty::File]),
            group_by_type: false,
            reverse: false,
            ignore_leading_the: true,
            fold_case: false,
        };
        let input = [
            song("a", &[]),
            song("C", &[]),
            song("b", &[]),
            song("d", &[]),
            song("c", &[]),
            song("B", &[]),
            song("G", &[]),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                song("B", &[]),
                song("C", &[]),
                song("G", &[]),
                song("a", &[]),
                song("b", &[]),
                song("c", &[]),
                song("d", &[]),
            ],
        );
    }

    #[test]
    fn dir_sort_ignore_leading_the() {
        let sort = SortOptions {
            mode: SortMode::Format(vec![SongProperty::Title, SongProperty::Artist]),
            group_by_type: false,
            reverse: false,
            ignore_leading_the: true,
            fold_case: true,
        };
        let input = [
            dir("Gee"),
            dir("The b is second"),
            dir("a is first"),
            dir("the Foo"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                dir("a is first"),
                dir("The b is second"),
                dir("the Foo"),
                dir("Gee"),
            ],
        );
    }

    #[test]
    fn dir_fold_case() {
        let sort = SortOptions {
            mode: SortMode::Format(vec![SongProperty::File]),
            group_by_type: false,
            reverse: false,
            ignore_leading_the: true,
            fold_case: true,
        };
        let input = [
            dir("a"),
            dir("C"),
            dir("b"),
            dir("d"),
            dir("c"),
            dir("B"),
            dir("G"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                dir("a"),
                dir("b"),
                dir("B"),
                dir("C"),
                dir("c"),
                dir("d"),
                dir("G"),
            ],
        );
    }

    #[test]
    fn dir_no_fold_case() {
        let sort = SortOptions {
            mode: SortMode::Format(vec![SongProperty::File]),
            group_by_type: false,
            reverse: false,
            ignore_leading_the: true,
            fold_case: false,
        };
        let input = [
            dir("a"),
            dir("C"),
            dir("b"),
            dir("d"),
            dir("c"),
            dir("B"),
            dir("G"),
        ];

        let result = input
            .into_iter()
            .sorted_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)))
            .collect_vec();

        assert_equivalent(
            &result,
            &[
                dir("B"),
                dir("C"),
                dir("G"),
                dir("a"),
                dir("b"),
                dir("c"),
                dir("d"),
            ],
        );
    }

    #[test]
    fn mixed_items_have_a_total_order() {
        let items = [
            song("two", &[("track", "2"), ("title", "The b")]),
            song("ten", &[("track", "10"), ("title", "b")]),
            song("vinyl", &[("track", "1a")]),
            song("untagged", &[]),
            dir("1"),
            dir("15"),
            dir("3:45"),
            dir("The b"),
            dir("b"),
        ];
        for property in [
            SongProperty::Track,
            SongProperty::Title,
            SongProperty::Duration,
        ] {
            let sort = SortOptions {
                mode: SortMode::Format(vec![property, SongProperty::Title]),
                group_by_type: false,
                reverse: false,
                ignore_leading_the: true,
                fold_case: true,
            };
            let cmp = |a: &DirOrSong, b: &DirOrSong| {
                a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort))
            };
            for (a, b) in items.iter().tuple_combinations() {
                assert_eq!(cmp(a, b), cmp(b, a).reverse(), "{a:?} {b:?}");
            }
            for (a, b, c) in items.iter().permutations(3).map(|v| (v[0], v[1], v[2])) {
                if cmp(a, b).is_le() && cmp(b, c).is_le() {
                    assert!(cmp(a, c).is_le(), "{a:?} <= {b:?} <= {c:?}");
                }
            }
        }
    }
}
