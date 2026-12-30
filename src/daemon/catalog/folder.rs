//! The folders that the library is shown in, and what is in them.
use super::{Catalog, TrackInfo, check_id, free_label, insert_named, releases::ARTIST_ALBUM};
use crate::{
    daemon::local,
    fields::on_one_line,
    spotify::{
        reads::{Resource, SongList},
        records::{Album, Playlist, Profile},
    },
    text::{form_decoded, form_encoded},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

const LIBRARY_ALBUM: &str = "rspc://library/album/";
const LIBRARY_ARTIST: &str = "rspc://library/artist/";
const RELEASE: &str = "rspc://catalog/release/";
const PERSON: &str = "People/profile/";
const PUBLIC_PLAYLIST: &str = "People/playlist/";
const TOP: [&str; 8] = [
    "Liked Songs",
    "Recently Played",
    "Playlists",
    "Albums",
    "Artists",
    "People",
    "Local Files",
    "Local Playlists",
];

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
    Person(String),
    PublicPlaylist(&'a str),
    /// Not in the library. These are reached through the ID of a song.
    AlbumOfSong(&'a str),
    ArtistOfSong {
        song: &'a str,
        name: String,
    },
    Release(&'a str),
    /// An album from a page of an artist's releases, on Spotify if it has an ID.
    ArtistAlbum {
        id: Option<&'a str>,
        query: &'a str,
    },
}

/// What is in a folder.
#[derive(Debug, Default)]
pub struct Contents {
    /// Their paths.
    pub directories: Vec<String>,
    pub songs: Vec<TrackInfo>,
}

impl<'a> Folder<'a> {
    /// Returns `None` for what is not a folder, such as the URI of a song.
    pub fn parse(path: &'a str) -> Result<Option<Self>> {
        // A label follows the first part, for people to read.
        let id = |rest: &'a str| rest.split('/').next().unwrap_or_default();
        let name = |rest: &'a str| form_decoded(id(rest)).context("missing name");
        let below = |prefix| path.strip_prefix(prefix);
        Ok(Some(match path {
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
            _ => {
                if let Some(rest) = below("Playlists/") {
                    Self::Playlist(rest)
                } else if let Some(rest) = below("Albums/") {
                    Self::Album(rest.into())
                } else if let Some(rest) = below("Artists/") {
                    Self::Artist(rest.into())
                } else if let Some(rest) = below("Local Files/") {
                    Self::LocalFiles(rest)
                } else if let Some(rest) = below(PERSON) {
                    Self::Person(name(rest)?)
                } else if let Some(rest) = below(PUBLIC_PLAYLIST) {
                    Self::PublicPlaylist(id(rest))
                } else if let Some(rest) = below(LIBRARY_ALBUM) {
                    Self::Album(name(rest)?.into())
                } else if let Some(rest) = below(LIBRARY_ARTIST) {
                    Self::Artist(name(rest)?.into())
                } else if let Some(rest) = below(RELEASE) {
                    Self::Release(id(rest))
                } else if let Some(song) = below("rspc://catalog/album/") {
                    Self::AlbumOfSong(song)
                } else if let Some(rest) = below("rspc://catalog/artist/") {
                    let (song, artist) = rest.split_once('/').context("missing name")?;
                    let name = name(artist)?;
                    Self::ArtistOfSong { song, name }
                } else if let Some(rest) = below(ARTIST_ALBUM) {
                    let (album, query) = rest.split_once('?').context("missing artist")?;
                    let id = album.strip_prefix("spotify/");
                    Self::ArtistAlbum { id, query }
                } else if path.starts_with("rspc://") || path.starts_with("People/") {
                    bail!("unknown folder");
                } else {
                    return Ok(None);
                }
            }
        }))
    }

    /// What the folders in this folder are, if it has any.
    fn kind_of_folders(&self) -> Option<&'static str> {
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
fn labelled(prefix: &str, folders: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
    let mut labels = HashSet::new();
    let path = |(id, name): (String, String)| {
        let name = on_one_line(&name).replace('/', "∕");
        let label = free_label(&name, |label| labels.contains(label));
        let path = format!("{prefix}{}/{label}", form_encoded(&id));
        labels.insert(label);
        path
    };
    folders.into_iter().map(path).collect()
}

impl Catalog {
    pub async fn open(self: &Arc<Self>, folder: &Folder<'_>) -> Result<Contents> {
        let by_name = |prefix, names: Vec<String>| {
            labelled(prefix, names.into_iter().map(|name| (name.clone(), name)))
        };
        let directories = match folder {
            Folder::Top => TOP.map(str::to_owned).into(),
            Folder::Playlists => {
                let names = self.playlist_names().await?.into_keys();
                names.map(|name| format!("Playlists/{name}")).collect()
            }
            Folder::LocalPlaylists => self.local.playlists().await?,
            Folder::Albums => by_name(LIBRARY_ALBUM, self.tags("Album").await?),
            Folder::Artists => by_name(LIBRARY_ARTIST, self.tags("Artist").await?),
            Folder::People => {
                let people = self.people().await?.into_iter();
                labelled(PERSON, people.map(|(name, id)| (id, name)))
            }
            Folder::Person(user) => {
                let playlists = Resource::PublicPlaylists(user.clone());
                let playlists = self.read::<Vec<Playlist>>(&playlists, 0).await?.into_iter();
                let rules = self.settings.lock().rules.clone();
                let shown = playlists.filter(|list| !rules.playlist(&list.uri(), &list.name));
                labelled(PUBLIC_PLAYLIST, shown.map(|list| (list.id, list.name)))
            }
            Folder::ArtistOfSong { song, name } => {
                let releases = self.releases_of(song, name).await?.into_iter();
                let label = |album: Album| {
                    let (date, kind) = (&album.release_date, album.group.label());
                    let label = format!("{date} {} [{kind}]", album.name);
                    (album.id, label.trim().to_owned())
                };
                labelled(RELEASE, releases.map(label))
            }
            Folder::LocalFiles(path) => return self.local.browse(path).await,
            _ => Vec::new(),
        };
        let songs = match folder {
            Folder::Liked => self.liked().await?,
            Folder::Recent => self.recent(),
            Folder::Playlist(name) => self.playlist_tracks(name).await?,
            Folder::Album(name) => self.find_tag("album", name).await?,
            Folder::Artist(name) => self.find_tag("artist", name).await?,
            Folder::PublicPlaylist(id) => {
                check_id(id)?;
                self.songs(SongList::Playlist((*id).to_owned())).await?
            }
            Folder::AlbumOfSong(song) => self.album_of_song(song).await?,
            Folder::Release(id) => self.album_tracks(id).await?,
            Folder::ArtistAlbum { id, query } => self.artist_album_tracks(*id, query).await?,
            _ => Vec::new(),
        };
        Ok(Contents { directories, songs })
    }

    /// Everyone the user follows, and the owners of the playlists they saved.
    pub(super) async fn people(self: &Arc<Self>) -> Result<BTreeMap<String, String>> {
        let (following, playlists) = tokio::join!(
            self.read::<Vec<Profile>>(&Resource::FollowedPeople, 0),
            self.all::<Playlist>(&Resource::Playlists)
        );
        let playlists = match (&following, playlists) {
            (Ok(following), Err(_)) if !following.is_empty() => Vec::new(),
            (_, playlists) => playlists?,
        };
        let following = following.unwrap_or_default().into_iter();
        let mut names: BTreeMap<_, _> = following.map(|person| (person.id, person.name)).collect();
        for playlist in playlists
            .into_iter()
            .filter(|playlist| !playlist.owner.is_empty())
        {
            // Spotify only gives the user names of owners, which are often random
            // letters.
            let name = || format!("Curator of {}", playlist.name);
            names.entry(playlist.owner).or_insert_with(name);
        }
        let mut people = BTreeMap::new();
        for (id, name) in names {
            insert_named(&mut people, name, id);
        }
        Ok(people)
    }

    /// The songs of anything that can be added to the queue.
    pub async fn resolve(self: &Arc<Self>, uri: &str) -> Result<Vec<TrackInfo>> {
        match Folder::parse(uri)? {
            Some(Folder::Top) => self.liked().await,
            Some(Folder::LocalFiles(path)) => Ok(self.remember(self.local.files_in(path).await?)),
            Some(folder) => {
                let only_folders = folder.kind_of_folders().is_some();
                ensure!(!only_folders, "{uri} only contains other folders");
                Ok(Box::pin(self.open(&folder)).await?.songs)
            }
            None => {
                if let Some(song) = self.known(uri) {
                    return Ok(vec![song]);
                }
                match uri.split_once(":track:") {
                    Some(("spotify", id)) => Ok(vec![self.request_song(id).await?]),
                    _ => match uri.strip_prefix("spotify:album:") {
                        Some(id) => self.album_tracks(id).await,
                        None => Ok(self.remember(self.local.resolve(uri).await?)),
                    },
                }
            }
        }
    }

    /// Every song in a folder and in the folders below it.
    pub async fn resolve_recursively(self: &Arc<Self>, path: &str) -> Result<Vec<TrackInfo>> {
        match Folder::parse(path)? {
            Some(Folder::Top) => {
                let (liked, albums) = tokio::join!(self.liked(), self.saved_songs());
                let mut songs = match (liked, albums) {
                    (Ok(mut liked), Ok(albums)) => {
                        liked.extend(albums);
                        Ok(liked)
                    }
                    (Ok(songs), Err(error)) | (Err(error), Ok(songs)) => {
                        self.report_partial(&error);
                        Ok(songs)
                    }
                    (liked, _) => liked,
                };
                let mut seen = HashSet::new();
                if let Ok(songs) = &mut songs {
                    songs.retain(|song| seen.insert(song.uri.clone()));
                }
                self.with_local(songs).await
            }
            // One request for all songs is much faster than one for each album.
            Some(Folder::Albums) => {
                let songs = self.saved_songs().await;
                self.with_local(songs).await
            }
            Some(folder) if folder.kind_of_folders().is_some() => {
                let mut songs = Vec::new();
                for path in Box::pin(self.open(&folder)).await?.directories {
                    songs.extend(Box::pin(self.resolve_recursively(&path)).await?);
                }
                Ok(songs)
            }
            _ => self.resolve(path).await,
        }
    }

    /// How many folders are in a folder. This is empty for one that has songs.
    pub async fn selection_info(self: &Arc<Self>, path: &str) -> Result<Vec<(String, String)>> {
        let folder = Folder::parse(path)?;
        let (name, kind, total) = match &folder {
            // Loading the songs of an artist can take many requests.
            Some(Folder::Artist(name)) => {
                let (_, total) = self.spotify_releases(name, 0).await?;
                let local = self.local_releases(name).await.len();
                (name.as_ref(), "Releases", total + local)
            }
            Some(folder) if let Some(kind) = folder.kind_of_folders() => {
                let total = Box::pin(self.open(folder)).await?.directories.len();
                let name = match folder {
                    Folder::ArtistOfSong { name, .. } => name,
                    _ => path.rsplit('/').next().unwrap_or(path),
                };
                (name, kind, total)
            }
            _ => return Ok(Vec::new()),
        };
        Ok(vec![
            ("Selection".into(), name.into()),
            (kind.into(), total.to_string()),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_keep_names_apart_from_labels() {
        let names = ["A/B + C% & 'D' / 音楽", "A/B", "A∕B"];
        let paths = labelled(LIBRARY_ALBUM, names.map(|name| (name.into(), name.into())));
        let labels: Vec<_> = paths
            .iter()
            .map(|path| path.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(labels, ["A∕B + C% & 'D' ∕ 音楽", "A∕B", "A∕B (2)"]);
        for (path, name) in paths.iter().zip(names) {
            assert_eq!(
                Folder::parse(path).unwrap(),
                Some(Folder::Album(name.into()))
            );
        }
    }

    #[test]
    fn only_folders_are_parsed_as_one() {
        for path in TOP {
            assert!(Folder::parse(path).unwrap().is_some(), "{path}");
        }
        for path in ["spotify:track:one", "mpd:file.flac", "/music/file.flac"] {
            assert_eq!(Folder::parse(path).unwrap(), None);
        }
        assert!(Folder::parse("rspc://library/unknown/name/label").is_err());
        assert!(Folder::parse("People/unknown").is_err());
    }
}
