//! Optional rspc release-index extension; ordinary MPD uses its normal find path.
use crate::config::artists::AlbumDateTag;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct ArtistAlbum {
    pub uri: String,
    pub name: String,
    pub date: String,
    #[serde(default)]
    pub original_date: String,
}

impl ArtistAlbum {
    /// The first of these dates that the release has.
    pub fn date_from(&self, tags: &[AlbumDateTag]) -> Option<&str> {
        tags.iter()
            .map(|tag| match tag {
                AlbumDateTag::Date => self.date.as_str(),
                AlbumDateTag::OriginalDate => self.original_date.as_str(),
            })
            .find(|date| !date.is_empty())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ArtistAlbumPage {
    pub albums: Vec<ArtistAlbum>,
    pub next: Option<usize>,
}
