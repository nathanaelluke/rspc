//! Library, playlist and catalog reads. What is known is kept until the library
//! or playlist changes, because every request counts.
use super::{
    Api, checked, records,
    shelf::{Row, Shelf},
};
use crate::{
    config::PlaylistExclusions,
    spotify::{
        ApiError,
        catalog::records::Page,
        request::{Window, parameter},
    },
};
use anyhow::{Context, Result, bail, ensure};
use futures::{StreamExt, TryStreamExt, stream};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

/// The most items that Spotify sends at once.
const LIBRARY: usize = 50;
const PLAYLIST: usize = 100;
const SEARCH: usize = 10;
const RELEASES: usize = 10;
const SONGS: usize = 100;

const RECENT: Duration = Duration::from_secs(30);
const MAX_PAGES: usize = 1024;

#[derive(Default)]
pub(super) struct Shelves {
    songs: Mutex<Shelf>,
    albums: Mutex<Shelf>,
    playlists: Mutex<Option<(Instant, Arc<Vec<Value>>)>>,
    pages: Mutex<HashMap<String, Kept>>,
}
#[cfg(test)]
impl Shelves {
    pub async fn recheck(&self) {
        self.songs.lock().await.recheck();
        self.albums.lock().await.recheck();
        *self.playlists.lock().await = None;
    }
}
/// Part of a playlist, for one version of it.
struct Kept {
    at: Instant,
    version: String,
    page: Box<str>,
    /// More pages follow.
    long: bool,
}
#[derive(Clone, Copy)]
pub(super) enum Collection {
    Songs,
    Albums,
}

impl Api {
    /// `None` for anything that only the unofficial connection can answer.
    pub async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
        exclusions: &PlaylistExclusions,
    ) -> Result<Option<Value>> {
        let window = Window::query(query, 100);
        let parts: Vec<_> = path.trim_matches('/').split('/').collect();
        let value = match parts.as_slice() {
            ["me", "tracks"] => self.saved(Collection::Songs, window).await?,
            ["me", "albums"] => self.saved(Collection::Albums, window).await?,
            ["me", "following"] => self.followed_artists(query).await?,
            // Only the unofficial connection knows about playlist folders.
            ["me", "playlists"] if exclusions.exclude_folders.is_empty() => {
                self.own_playlists(window, exclusions).await?
            }
            ["playlists", id, "tracks"] => return self.playlist_items(id, window).await,
            ["tracks"] => {
                self.songs(parameter(query, "ids").unwrap_or_default())
                    .await?
            }
            ["tracks", id] => {
                let source = self.read(&format!("tracks/{}", checked(id)?), &[]).await?;
                records::song(&source).context("Spotify's answer has no song")?
            }
            ["albums", id] => {
                let id = checked(id)?;
                self.whole_album(&self.read(&format!("albums/{id}"), &[]).await?)
                    .await?
            }
            ["artists", id, "albums"] => self.releases(id, window).await?,
            ["search"] => {
                let text = parameter(query, "q").unwrap_or_default();
                match parameter(query, "type") {
                    Some("track") => self.search(text, window).await?,
                    // GX asks for one page of each kind at the same time.
                    Some(kinds @ ("playlist" | "playlist,artist,track,album"))
                        if window.limit <= SEARCH =>
                    {
                        self.discovery_search(text, kinds, window).await?
                    }
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(value))
    }

    /// Items of a list that Spotify only sends in steps, and its full length.
    async fn window(
        &self,
        path: &str,
        filters: &[(&str, String)],
        section: &str,
        step: usize,
        window: Window,
    ) -> Result<(Vec<Value>, usize)> {
        let part = |offset: usize, limit: usize| {
            let mut query = filters.to_vec();
            query.push(("limit", limit.to_string()));
            query.push(("offset", offset.to_string()));
            async move {
                let mut answer = self.read(path, &query).await?;
                let page = if section.is_empty() {
                    answer
                } else {
                    answer
                        .get_mut(section)
                        .context("Spotify's answer is missing the requested section")?
                        .take()
                };
                page["items"]
                    .is_array()
                    .then_some(page)
                    .context("Spotify's answer has no items")
            }
        };
        let mut first = part(window.offset, window.limit.min(step)).await?;
        let total = count(&first);
        let mut items = take_items(&mut first);
        let end = window.offset.saturating_add(window.limit).min(total);
        let rest: Vec<_> = stream::iter((window.offset.saturating_add(step)..end).step_by(step))
            .map(|offset| part(offset, step.min(end - offset)))
            .buffered(2)
            .try_collect()
            .await?;
        for mut page in rest {
            items.append(&mut take_items(&mut page));
        }
        Ok((items, total))
    }

    pub(super) fn shelf(&self, collection: Collection) -> &Mutex<Shelf> {
        match collection {
            Collection::Songs => &self.shelves.songs,
            Collection::Albums => &self.shelves.albums,
        }
    }

    async fn saved(&self, collection: Collection, window: Window) -> Result<Value> {
        let asked = window.offset..window.offset.saturating_add(window.limit);
        let path = collection.path();
        let (mut rows, missing, epoch, total) = {
            let mut shelf = self.shelf(collection).lock().await;
            if !shelf.is_recent() {
                let top = Window {
                    offset: 0,
                    limit: LIBRARY,
                };
                let (mut items, total) = self.window(path, &[], "", LIBRARY, top).await?;
                ensure!(total <= 100_000, "Library exceeds pagination limit");
                items.resize(LIBRARY.min(total), Value::Null);
                let keys: Vec<_> = items.iter().map(|item| collection.identify(item)).collect();
                let new = shelf.update(&keys, total);
                let rows = self.rows(collection, &items[new]).await;
                if rows.is_err() {
                    shelf.recheck();
                }
                shelf.fill(0, rows?);
            }
            let missing = shelf.missing(asked.clone());
            let rows: Vec<_> = shelf.known(asked.start..missing.start).cloned().collect();
            (rows, missing, shelf.epoch, shelf.len())
        };
        if !missing.is_empty() {
            let part = Window {
                offset: missing.start,
                limit: missing.len(),
            };
            let (mut items, current_total) = self.window(path, &[], "", LIBRARY, part).await?;
            if current_total != total {
                self.shelf(collection).lock().await.recheck();
                bail!("The library changed while loading; try again");
            }
            // Spotify may leave out items that it still counts. An empty row in
            // their place keeps the next page from repeating a song.
            items.resize(missing.len(), Value::Null);
            let more = self.rows(collection, &items).await?;
            let mut shelf = self.shelf(collection).lock().await;
            ensure!(
                shelf.epoch == epoch,
                "The library changed while loading; try again"
            );
            shelf.fill(missing.start, more);
            rows.extend(shelf.known(missing.start..asked.end).cloned());
        }
        let rows = rows.iter().filter_map(Row::value).collect();
        Ok(page(rows, window, total))
    }
    async fn rows(&self, collection: Collection, items: &[Value]) -> Result<Vec<Row>> {
        let key = collection.key();
        let mut rows = Vec::new();
        for item in items {
            let record = match collection {
                Collection::Songs => records::song(&item[key]),
                Collection::Albums if item[key]["id"].is_string() => {
                    Some(self.whole_album(&item[key]).await?)
                }
                Collection::Albums => None,
            };
            let row = record.map(|record| {
                let mut row = json!({"added_at": item["added_at"]});
                row[key] = record;
                row
            });
            rows.push(Row::new(
                collection.identify(item),
                &row.unwrap_or_default(),
            ));
        }
        Ok(rows)
    }

    /// Most albums arrive complete; long ones need the rest of their songs.
    async fn whole_album(&self, source: &Value) -> Result<Value> {
        let tracks = &source["tracks"];
        let first = tracks["items"].as_array().map_or(&[][..], Vec::as_slice);
        let total = count(tracks);
        ensure!(total <= 100_000, "Album exceeds pagination limit");
        let mut rest = Vec::new();
        if first.len() < total {
            let id = checked(source["id"].as_str().unwrap_or_default())?;
            let window = Window {
                offset: first.len(),
                limit: total - first.len(),
            };
            (rest, _) = self
                .window(&format!("albums/{id}/tracks"), &[], "", LIBRARY, window)
                .await?;
        }
        Ok(records::album(source, first.iter().chain(&rest)))
    }

    async fn followed_artists(&self, query: &[(&str, String)]) -> Result<Value> {
        let limit = Window::query(query, LIBRARY).limit.min(LIBRARY);
        let mut asked = vec![("type", "artist".to_owned()), ("limit", limit.to_string())];
        if let Some(after) = parameter(query, "after") {
            asked.push(("after", after.to_owned()));
        }
        let answer = self.read("me/following", &asked).await?;
        let source = &answer["artists"];
        let items = source["items"]
            .as_array()
            .context("Spotify's answer has no artists")?;
        Ok(json!({"artists": {
            "items": items.iter().filter(|artist| artist["id"].is_string())
                .map(records::artist).collect::<Vec<_>>(),
            "total": source["total"],
            "limit": limit,
            "next": source["next"].is_string().then_some("internal://page"),
            "cursors": {"after": source["cursors"]["after"]},
        }}))
    }

    async fn playlists(&self) -> Result<Arc<Vec<Value>>> {
        let mut slot = self.shelves.playlists.lock().await;
        if let Some((_, playlists)) = slot.as_ref().filter(|(at, _)| at.elapsed() < RECENT) {
            return Ok(Arc::clone(playlists));
        }
        let everything = Window {
            offset: 0,
            limit: 100_000,
        };
        let (items, _) = self
            .window("me/playlists", &[], "", LIBRARY, everything)
            .await?;
        let playlists = Arc::new(items.iter().filter_map(records::playlist).collect());
        *slot = Some((Instant::now(), Arc::clone(&playlists)));
        Ok(playlists)
    }
    /// Spotify may show the previous version for a moment after an edit.
    pub async fn playlist_edited(&self, id: &str) {
        *self.shelves.playlists.lock().await = None;
        let name = format!("playlists/{id}?");
        let mut pages = self.shelves.pages.lock().await;
        pages.retain(|page, _| !page.starts_with(&name));
    }
    async fn own_playlists(&self, window: Window, rules: &PlaylistExclusions) -> Result<Value> {
        let all = self.playlists().await?;
        let visible: Vec<_> = all
            .iter()
            .filter(|playlist| {
                let text = |key: &str| playlist[key].as_str().unwrap_or_default();
                !rules.playlist(text("uri"), text("name"))
            })
            .collect();
        let rows = window.select(&visible).iter().map(|&row| row.clone());
        Ok(page(rows.collect(), window, visible.len()))
    }

    async fn playlist_items(&self, id: &str, window: Window) -> Result<Option<Value>> {
        let name = format!("playlists/{id}?{}+{}", window.offset, window.limit);
        // Asking for the version pays off once a playlist has several pages.
        let long = {
            let pages = self.shelves.pages.lock().await;
            pages
                .get(&name)
                .is_some_and(|kept| kept.long || window.offset > 0)
        };
        let version = self.playlist_version(id, long).await;
        if let Some(version) = &version
            && let Some(page) = self.kept(&name, version).await
        {
            return Ok(Some(page));
        }
        match self.playlist_rows(id, window).await {
            Ok((rows, total)) => {
                let page = page(rows, window, total);
                if let Some(version) = version {
                    self.keep(name, &version, &page).await;
                }
                Ok(Some(page))
            }
            // The API leaves out Spotify's own playlists.
            Err(error)
                if error
                    .downcast_ref::<ApiError>()
                    .is_some_and(|error| error.status == StatusCode::NOT_FOUND) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
    pub(super) async fn playlist_rows(
        &self,
        id: &str,
        window: Window,
    ) -> Result<(Vec<Value>, usize)> {
        let kinds = [("additional_types", "track,episode".to_owned())];
        let path = format!("playlists/{}/items", checked(id)?);
        let (items, total) = self.window(&path, &kinds, "", PLAYLIST, window).await?;
        Ok((items.iter().map(records::playlist_row).collect(), total))
    }
    /// The version in the list of playlists. The list is only requested for
    /// this if it can save another request.
    async fn playlist_version(&self, id: &str, request: bool) -> Option<String> {
        let list = if request {
            self.playlists().await.ok()?
        } else {
            let slot = self.shelves.playlists.lock().await;
            let (_, list) = slot.as_ref().filter(|(at, _)| at.elapsed() < RECENT)?;
            Arc::clone(list)
        };
        let playlist = list.iter().find(|playlist| playlist["id"] == id)?;
        playlist["snapshot_id"].as_str().map(str::to_owned)
    }

    async fn songs(&self, ids: &str) -> Result<Value> {
        let ids: Vec<_> = ids.split(',').filter(|id| !id.is_empty()).collect();
        let mut songs = Vec::new();
        for ids in ids.chunks(SONGS) {
            for id in ids {
                checked(id)?;
            }
            let answer = self.read("tracks", &[("ids", ids.join(","))]).await?;
            let found = answer["tracks"]
                .as_array()
                .context("Spotify's answer has no songs")?;
            songs.extend(found.iter().filter_map(records::song));
        }
        Ok(json!({"tracks": songs}))
    }

    async fn releases(&self, id: &str, window: Window) -> Result<Value> {
        let path = format!("artists/{}/albums", checked(id)?);
        let (items, total) = self.window(&path, &[], "", RELEASES, window).await?;
        let rows = items
            .iter()
            .filter(|album| album["id"].is_string())
            .map(|album| {
                let mut release = records::release(album);
                // The songs follow when somebody opens the album.
                release["rspc_partial"] = true.into();
                release
            })
            .collect();
        Ok(page(rows, window, total))
    }

    async fn discovery_search(&self, text: &str, kinds: &str, window: Window) -> Result<Value> {
        ensure!(!text.trim().is_empty(), "Search text is empty");
        let query = [
            ("q", text.to_owned()),
            ("type", kinds.to_owned()),
            ("offset", window.offset.to_string()),
            ("limit", window.limit.to_string()),
        ];
        let answer = self.read("search", &query).await?;
        let mut result = json!({});
        for kind in kinds.split(',') {
            let key = format!("{kind}s");
            let section = &answer[&key];
            let items = section["items"]
                .as_array()
                .context("Missing Spotify search results")?;
            let rows = items
                .iter()
                .filter(|row| row["uri"].is_string())
                .filter_map(|row| match kind {
                    "playlist" => records::playlist(row),
                    "track" => records::song(row),
                    "artist" => Some(records::artist(row)),
                    "album" => Some(records::release(row)),
                    _ => None,
                })
                .collect();
            result[key] = page(rows, window, count(section));
        }
        Ok(result)
    }

    async fn search(&self, text: &str, mut window: Window) -> Result<Value> {
        ensure!(!text.trim().is_empty(), "Search text is empty");
        window.limit = window.limit.min(50);
        let filters = [("q", text.to_owned()), ("type", "track".to_owned())];
        let (items, total) = self
            .window("search", &filters, "tracks", SEARCH, window)
            .await?;
        let songs = items.iter().filter_map(records::song).collect();
        Ok(json!({"tracks": page(songs, window, total)}))
    }

    async fn kept(&self, name: &str, version: &str) -> Option<Value> {
        let pages = self.shelves.pages.lock().await;
        pages
            .get(name)
            .filter(|kept| {
                kept.version == version && kept.at.elapsed() < Duration::from_secs(24 * 3600)
            })
            .and_then(|kept| serde_json::from_str(&kept.page).ok())
    }
    async fn keep(&self, name: String, version: &str, page: &Value) {
        let mut pages = self.shelves.pages.lock().await;
        if pages.len() >= MAX_PAGES
            && !pages.contains_key(&name)
            && let Some(oldest) = pages
                .iter()
                .min_by_key(|(_, kept)| kept.at)
                .map(|(name, _)| name.clone())
        {
            pages.remove(&oldest);
        }
        pages.insert(
            name,
            Kept {
                at: Instant::now(),
                version: version.to_owned(),
                page: page.to_string().into(),
                long: page["next"].is_string(),
            },
        );
    }
}

impl Collection {
    fn path(self) -> &'static str {
        match self {
            Self::Songs => "me/tracks",
            Self::Albums => "me/albums",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Self::Songs => "track",
            Self::Albums => "album",
        }
    }
    fn identify(self, item: &Value) -> (String, String) {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let (_, uri) = records::original(&item[self.key()]);
        (text(&item["added_at"]), text(uri))
    }
}

fn count(page: &Value) -> usize {
    let items = page["items"].as_array().map_or(0, Vec::len);
    page["total"].as_u64().map_or(items, |total| total as usize)
}
fn take_items(page: &mut Value) -> Vec<Value> {
    match page["items"].take() {
        Value::Array(items) => items,
        _ => Vec::new(),
    }
}
fn page(rows: Vec<Value>, window: Window, total: usize) -> Value {
    crate::spotify::catalog::records::value(Page::new(rows, window, total))
}
