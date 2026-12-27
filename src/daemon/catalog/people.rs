//! Listeners and their public playlists.
use super::{Catalog, TrackInfo, check_id, insert_named, path_label, views::Names};
use crate::spotify::{
    reads::{FollowedPeople, Playlists, PublicPlaylists, SongList},
    records::Playlist,
};
use anyhow::Result;
use futures::FutureExt;
use std::{collections::BTreeMap, sync::Arc};

impl Catalog {
    /// Everyone the user follows, and the owners of the playlists they saved.
    pub(super) async fn people(self: &Arc<Self>) -> Result<Names> {
        let people = self.collect_people();
        self.views.people.get_or_prepare(&(), people.boxed()).await
    }
    async fn collect_people(self: &Arc<Self>) -> Result<Names> {
        let (following, playlists) = tokio::join!(self.read(&FollowedPeople), self.all(Playlists));
        let following = following.unwrap_or_else(|error| {
            log::debug!("followed people are unavailable: {error:#}");
            Vec::new()
        });
        let playlists = match playlists {
            Err(error) if !following.is_empty() => {
                log::debug!("playlist owners are unavailable: {error:#}");
                Vec::new()
            }
            playlists => playlists?,
        };
        let following = following.into_iter().map(|person| (person.id, person.name));
        let mut names: BTreeMap<_, _> = following.collect();
        for playlist in playlists {
            if !playlist.owner.is_empty() {
                // Spotify only gives the user names of owners, which are often
                // random letters.
                let name = || format!("Curator of {}", playlist.name);
                names.entry(playlist.owner).or_insert_with(name);
            }
        }
        let mut people = Names::new();
        for (id, name) in names {
            insert_named(&mut people, path_label(&name), id);
        }
        Ok(people)
    }

    pub(super) async fn public_playlists(self: &Arc<Self>, user: &str) -> Result<Vec<Playlist>> {
        let mut playlists = self.read(&PublicPlaylists(user.to_owned())).await?;
        let rules = self.settings.lock().rules.clone();
        playlists.retain(|list| !rules.playlist(&list.uri(), &list.name));
        Ok(playlists)
    }
    pub(super) async fn public_playlist_songs(
        self: &Arc<Self>,
        id: &str,
    ) -> Result<Vec<TrackInfo>> {
        check_id(id)?;
        let list = SongList::Playlist(id.to_owned());
        let songs = self.all(list).await?.into_iter().flatten().collect();
        Ok(self.remember(songs).await)
    }
}
