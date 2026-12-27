//! Listeners and their public playlists.
use super::{
    Catalog, TrackInfo, check_id, insert_named, path_label, selection,
    views::{Names, recent},
};
use crate::spotify::reads::{FollowedPeople, Playlists, PublicPlaylists, SongList};
use anyhow::{Context, Result, bail};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Instant,
};

impl Catalog {
    /// Everyone the user follows, and the owners of the playlists they saved.
    async fn people(self: &Arc<Self>) -> Result<Names> {
        let mut cache = self.views.people.lock().await;
        if let Some(people) = recent(cache.as_ref()) {
            return Ok(people);
        }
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
        *cache = Some((Instant::now(), people.clone()));
        Ok(people)
    }

    /// Returns directories and songs.
    pub async fn browse_people(
        self: &Arc<Self>,
        path: &str,
    ) -> Result<(Vec<String>, Vec<TrackInfo>)> {
        let parts: Vec<_> = path.splitn(4, '/').collect();
        match parts.as_slice() {
            ["People"] => {
                let people = self.people().await?.into_iter();
                let paths = people
                    .map(|(name, id)| format!("People/profile/{}/{name}", selection::encoded(&id)));
                Ok((paths.collect(), Vec::new()))
            }
            ["People", "profile", id, ..] => {
                let id = selection::decoded(id).context("unknown person or playlist")?;
                Ok((self.public_playlists(id).await?, Vec::new()))
            }
            ["People", "playlist", id, ..] => {
                check_id(id)?;
                let list = SongList::Playlist((*id).to_owned());
                let songs = self.all(list).await?.into_iter().flatten().collect();
                Ok((Vec::new(), self.remember(songs).await))
            }
            _ => bail!("unknown person or playlist"),
        }
    }
    async fn public_playlists(self: &Arc<Self>, user: String) -> Result<Vec<String>> {
        let mut playlists = self.read(&PublicPlaylists(user)).await?;
        let rules = self.settings.lock().rules.clone();
        playlists.retain(|list| !rules.playlist(&list.uri(), &list.name));
        let mut names = HashMap::<String, usize>::new();
        let directory = |list: crate::spotify::records::Playlist| {
            let mut name = path_label(&list.name);
            let count = names.entry(name.clone()).or_default();
            *count += 1;
            if *count > 1 {
                name.push_str(&format!(" ({count})"));
            }
            format!("People/playlist/{}/{name}", list.id)
        };
        Ok(playlists.into_iter().map(directory).collect())
    }
}
