use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SelectionKind {
    Track,
    Path,
    Artist,
    AlbumArtist,
    Album,
    Playlist,
}

impl SelectionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Track => "track",
            Self::Path => "path",
            Self::Artist => "artist",
            Self::AlbumArtist => "albumartist",
            Self::Album => "album",
            Self::Playlist => "playlist",
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct LibraryItem {
    pub uri: String,
    pub name: String,
    pub saved: bool,
}
