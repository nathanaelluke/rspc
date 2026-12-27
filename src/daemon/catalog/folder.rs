//! The folders that clients can browse, which they name by path.
use super::{Catalog, TrackInfo, browse, check_id, free_label, path_label};
use crate::{
    daemon::local,
    text::{form_decoded, form_encoded},
};
use anyhow::{Context, Result, bail};
use std::{borrow::Cow, collections::HashSet, sync::Arc};

const PLAYLIST: &str = "Playlists/";
const ALBUM: &str = "Albums/";
const ARTIST: &str = "Artists/";
const LOCAL_FILES: &str = "Local Files/";
const PERSON: &str = "People/profile/";
const PUBLIC_PLAYLIST: &str = "People/playlist/";
const LIBRARY_ALBUM: &str = "rspc://library/album/";
const LIBRARY_ARTIST: &str = "rspc://library/artist/";
const RELEASE: &str = "rspc://catalog/release/";
const ALBUM_OF_SONG: &str = "rspc://catalog/album/";
const ARTIST_OF_SONG: &str = "rspc://catalog/artist/";
pub(super) const ARTIST_ALBUM: &str = "rspc://artist-album/";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Folder<'a> {
    Top,
    Liked,
    Recent,
    Playlists,
    Albums,
    Artists,
    People,
    LocalPlaylists,
    /// A path in MPD's library.
    LocalFiles(&'a str),
    /// By name. The name of a local one starts with `local::PLAYLISTS`.
    Playlist(&'a str),
    Album(Cow<'a, str>),
    Artist(Cow<'a, str>),
    /// The public playlists of a user, by ID.
    Person(Cow<'a, str>),
    PublicPlaylist(&'a str),
    /// Not in the library. These are reached through the ID of a song.
    AlbumOfSong(&'a str),
    ArtistOfSong {
        song: &'a str,
        name: String,
    },
    Release(&'a str),
    /// A page of an artist's releases has the URI.
    ArtistAlbum(&'a str),
}

/// What is in a folder.
#[derive(Debug, Default)]
pub struct Contents {
    /// Their paths.
    pub directories: Vec<String>,
    pub songs: Vec<TrackInfo>,
}

impl<'a> Folder<'a> {
    pub const TOP: [&'static str; 8] = [
        "Liked Songs",
        "Recently Played",
        "Playlists",
        "Albums",
        "Artists",
        "People",
        "Local Files",
        "Local Playlists",
    ];

    /// Returns `None` for what is not a folder, such as the URI of a song.
    pub fn parse(path: &'a str) -> Result<Option<Self>> {
        // A label follows the first part, for people to read.
        let id = |rest: &'a str| rest.split('/').next().unwrap_or_default();
        let name = |rest: &'a str| form_decoded(id(rest)).context("missing name");
        let folder = match path {
            "" | "/" => Self::Top,
            "Liked Songs" => Self::Liked,
            "Recently Played" => Self::Recent,
            "Playlists" => Self::Playlists,
            "Albums" => Self::Albums,
            "Artists" => Self::Artists,
            "People" => Self::People,
            "Local Files" => Self::LocalFiles(""),
            "Local Playlists" => Self::LocalPlaylists,
            _ if path.starts_with(local::PLAYLISTS) => Self::Playlist(path),
            _ if path.starts_with(ARTIST_ALBUM) => Self::ArtistAlbum(path),
            _ => {
                if let Some(rest) = path.strip_prefix(PLAYLIST) {
                    Self::Playlist(rest)
                } else if let Some(rest) = path.strip_prefix(ALBUM) {
                    Self::Album(rest.into())
                } else if let Some(rest) = path.strip_prefix(ARTIST) {
                    Self::Artist(rest.into())
                } else if let Some(rest) = path.strip_prefix(LOCAL_FILES) {
                    Self::LocalFiles(rest)
                } else if let Some(rest) = path.strip_prefix(PERSON) {
                    Self::Person(name(rest)?.into())
                } else if let Some(rest) = path.strip_prefix(PUBLIC_PLAYLIST) {
                    Self::PublicPlaylist(id(rest))
                } else if let Some(rest) = path.strip_prefix(LIBRARY_ALBUM) {
                    Self::Album(name(rest)?.into())
                } else if let Some(rest) = path.strip_prefix(LIBRARY_ARTIST) {
                    Self::Artist(name(rest)?.into())
                } else if let Some(rest) = path.strip_prefix(RELEASE) {
                    Self::Release(id(rest))
                } else if let Some(song) = path.strip_prefix(ALBUM_OF_SONG) {
                    Self::AlbumOfSong(song)
                } else if let Some(rest) = path.strip_prefix(ARTIST_OF_SONG) {
                    let (song, artist) = rest.split_once('/').context("missing name")?;
                    let name = form_decoded(artist).context("missing name")?;
                    Self::ArtistOfSong { song, name }
                } else if path.starts_with("rspc://") || path.starts_with("People/") {
                    bail!("unknown folder");
                } else {
                    return Ok(None);
                }
            }
        };
        Ok(Some(folder))
    }

    /// What the folders in this folder are, if it has any.
    pub(super) fn kind_of_folders(&self) -> Option<&'static str> {
        match self {
            Self::Playlists | Self::LocalPlaylists => Some("Playlists"),
            Self::Albums => Some("Albums"),
            Self::Artists => Some("Artists"),
            Self::People => Some("People"),
            Self::Person(_) => Some("Public playlists"),
            Self::ArtistOfSong { .. } => Some("Releases"),
            _ => None,
        }
    }
}

/// Paths of folders that are found by ID, with a different label for each.
fn labelled<I: AsRef<str>>(prefix: &str, folders: impl Iterator<Item = (I, String)>) -> Contents {
    let mut labels = HashSet::new();
    let directories = folders.map(|(id, name)| {
        let label = free_label(&path_label(&name), |label| labels.contains(label));
        let path = format!("{prefix}{}/{label}", form_encoded(id.as_ref()));
        labels.insert(label);
        path
    });
    Contents {
        directories: directories.collect(),
        songs: Vec::new(),
    }
}

impl Catalog {
    pub async fn open(self: &Arc<Self>, folder: &Folder<'_>) -> Result<Contents> {
        let by_name = |prefix, names: Vec<String>| {
            Ok(labelled(
                prefix,
                names.into_iter().map(|name| (name.clone(), name)),
            ))
        };
        let directories = |directories| {
            Ok(Contents {
                directories,
                songs: Vec::new(),
            })
        };
        let songs = match folder {
            Folder::Top => return directories(Folder::TOP.map(str::to_owned).into()),
            Folder::Playlists => {
                let names = self.playlist_names().await?.into_keys();
                return directories(names.map(|name| format!("{PLAYLIST}{name}")).collect());
            }
            Folder::LocalPlaylists => return directories(self.local.playlists().await?),
            Folder::Albums => return by_name(LIBRARY_ALBUM, self.tags("Album", "").await?),
            Folder::Artists => return by_name(LIBRARY_ARTIST, self.tags("Artist", "").await?),
            Folder::People => {
                let people = self.people().await?.into_iter();
                return Ok(labelled(PERSON, people.map(|(name, id)| (id, name))));
            }
            Folder::Person(user) => {
                let playlists = self.public_playlists(user).await?.into_iter();
                let playlists = playlists.map(|list| (list.id, list.name));
                return Ok(labelled(PUBLIC_PLAYLIST, playlists));
            }
            Folder::ArtistOfSong { song, name } => {
                let releases = self.releases_of(song, name).await?;
                let labels = releases
                    .iter()
                    .map(|album| (&album.id, browse::label(album)));
                let contents = labelled(RELEASE, labels);
                self.keep_albums(releases).await;
                return Ok(contents);
            }
            Folder::LocalFiles(path) => return self.local.browse(path, false).await,
            Folder::Liked => self.liked().await?,
            Folder::Recent => self.recent().await,
            Folder::Playlist(name) => self.playlist_tracks(name).await?,
            Folder::Album(name) => self.find_tag("Album", name).await?,
            Folder::Artist(name) => self.find_tag("Artist", name).await?,
            Folder::PublicPlaylist(id) => self.public_playlist_songs(id).await?,
            Folder::AlbumOfSong(song) => self.album_of_song(song).await?,
            Folder::Release(id) => {
                check_id(id)?;
                self.album_tracks(id).await?
            }
            Folder::ArtistAlbum(uri) => self.artist_album_tracks(uri).await?,
        };
        Ok(Contents {
            directories: Vec::new(),
            songs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_keep_names_apart_from_labels() {
        let names = ["A/B + C% & 'D' / 音楽", "A/B", "A∕B"];
        let folders = names.iter().map(|name| (name, (*name).to_owned()));
        let paths = labelled(LIBRARY_ALBUM, folders).directories;
        let labels = paths.iter().map(|path| path.rsplit('/').next().unwrap());
        assert_eq!(
            labels.collect::<Vec<_>>(),
            ["A∕B + C% & 'D' ∕ 音楽", "A∕B", "A∕B (2)"]
        );
        for (path, name) in paths.iter().zip(names) {
            assert_eq!(
                Folder::parse(path).unwrap(),
                Some(Folder::Album(name.into()))
            );
        }
    }

    #[test]
    fn only_folders_are_parsed_as_one() {
        for path in Folder::TOP {
            assert!(Folder::parse(path).unwrap().is_some(), "{path}");
        }
        for path in ["spotify:track:one", "mpd:file.flac", "/music/file.flac"] {
            assert_eq!(Folder::parse(path).unwrap(), None);
        }
        assert!(Folder::parse("rspc://library/unknown/name/label").is_err());
        assert!(Folder::parse("People/unknown").is_err());
    }
}
