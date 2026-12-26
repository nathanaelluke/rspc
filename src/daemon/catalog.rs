mod artist_albums;
mod artist_views;
mod artwork;
mod background;
mod browse;
mod disk;
mod gx;
mod library;
mod pages;
pub use gx::{GxLibrary, Played};
mod people;
mod playlist_views;
mod playlists;
mod selection;
mod songs;

use self::pages::{Cached, Pages};
use self::songs::Songs;
use super::filter;
use crate::model::{ArtistRef, TrackInfo};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::hash::{Hash, Hasher};
use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};
use tokio::sync::{Mutex, Semaphore};

const MAX_GATES: usize = 2048;
/// How often each path was edited, which is part of its pages' keys.
const VERSIONS: &str = "catalog-versions.json";

fn insert_named(items: &mut BTreeMap<String, String>, name: String, id: String) {
    let base = if items.contains_key(&name) {
        format!("{name} [{id}]")
    } else {
        name
    };
    let mut label = base.clone();
    let mut suffix = 2;
    while items.contains_key(&label) {
        label = format!("{base} ({suffix})");
        suffix += 1;
    }
    items.insert(label, id);
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn account_namespace(account: Option<&str>) -> String {
    match account {
        Some(account) => openssl::sha::sha256(account.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        // An unknown account must never inherit another receiver's disk pages.
        None => uuid::Uuid::new_v4().to_string(),
    }
}

pub struct Catalog {
    pub playlist_settings: std::sync::Mutex<crate::config::PlaylistSettings>,
    pub local: Arc<super::local::Library>,
    tracks: Mutex<Songs>,
    artwork: Mutex<artwork::Memory>,
    albums: Mutex<HashMap<String, Value>>,
    library_added: Mutex<HashMap<String, chrono::DateTime<chrono::Utc>>>,
    /// IDs by the names that MPD clients see, and when they were read.
    playlists: Mutex<Option<(std::time::Instant, BTreeMap<String, String>)>>,
    cache: Mutex<Pages>,
    gates: Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>,
    disk_writes: Mutex<()>,
    limit: Semaphore,
    /// The same for the many small questions of GX.
    discovery: Semaphore,
    foreground: AtomicUsize,
    content_revision: AtomicU64,
    warming: Mutex<background::WarmPlan>,
    generation: AtomicU64,
    playlist_view_epoch: AtomicU64,
    playlist_views: Mutex<HashMap<String, playlist_views::PlaylistView>>,
    pub demo: bool,
    disk_root: std::path::PathBuf,
    tag_cache: Mutex<HashMap<String, (std::time::Instant, Vec<String>)>>,
    artist_views: Mutex<HashMap<String, artist_views::ArtistView>>,
    artist_pages: Mutex<HashMap<(String, usize), artist_albums::ArtistPageView>>,
    artist_view_epoch: AtomicU64,
    people_cache: Mutex<Option<(std::time::Instant, BTreeMap<String, String>)>>,
    next_request: Mutex<std::time::Instant>,
    cooldown: Mutex<Option<std::time::Instant>>,
    versions: std::sync::Mutex<HashMap<String, u64>>,
    /// Why Spotify results are missing from replies that still succeeded.
    notice: std::sync::Mutex<Option<String>>,
    demo_playlists: Mutex<BTreeMap<String, Vec<TrackInfo>>>,
    demo_liked: Mutex<Vec<TrackInfo>>,
    demo_saved_albums: Mutex<Vec<Value>>,
    demo_followed_artists: Mutex<Vec<(String, String)>>,
}
impl Catalog {
    pub fn new(demo: bool) -> Self {
        #[cfg(not(test))]
        let account = (!demo)
            .then(crate::spotify::login::cached_account)
            .flatten();
        #[cfg(test)]
        let account: Option<String> = None;
        let disk_root = crate::paths::cache()
            .join("catalog-v2")
            .join(account_namespace(account.as_deref()));
        let versions = if demo {
            HashMap::new()
        } else {
            std::fs::read(disk_root.join(VERSIONS))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default()
        };
        Self {
            playlist_settings: std::sync::Mutex::new(Default::default()),
            local: Arc::new(super::local::Library::new()),
            demo,
            disk_root,
            tag_cache: Mutex::new(HashMap::new()),
            artist_views: Mutex::new(HashMap::new()),
            artist_pages: Mutex::new(HashMap::new()),
            artist_view_epoch: AtomicU64::new(0),
            people_cache: Mutex::new(None),
            next_request: Mutex::new(std::time::Instant::now()),
            cooldown: Mutex::new(None),
            versions: std::sync::Mutex::new(versions),
            notice: std::sync::Mutex::new(None),
            demo_playlists: Mutex::new(BTreeMap::from([("Demo Mix".into(), demo_tracks())])),
            demo_liked: Mutex::new(demo_tracks()),
            demo_saved_albums: Mutex::new(demo_albums()),
            demo_followed_artists: Mutex::new(vec![(
                "demo-artist".into(),
                "The Example Ensemble".into(),
            )]),
            tracks: Mutex::new(Default::default()),
            artwork: Mutex::new(Default::default()),
            albums: Mutex::new(HashMap::new()),
            library_added: Mutex::new(HashMap::new()),
            playlists: Mutex::new(None),
            cache: Mutex::new(Default::default()),
            gates: Mutex::new(HashMap::new()),
            disk_writes: Mutex::new(()),
            limit: Semaphore::new(4),
            discovery: Semaphore::new(8),
            foreground: AtomicUsize::new(0),
            content_revision: AtomicU64::new(0),
            warming: Mutex::new(Default::default()),
            generation: AtomicU64::new(0),
            playlist_view_epoch: AtomicU64::new(0),
            playlist_views: Mutex::new(HashMap::new()),
        }
    }
    /// Local music stays usable while Spotify fails, but the missing half of a
    /// result must be explained. People who never signed in see nothing.
    pub fn report_partial(&self, error: &anyhow::Error) {
        if background::is_background() || crate::spotify::connection::is_signed_out(error) {
            return;
        }
        log::warn!("showing local music only: {error:#}");
        self.notice
            .lock()
            .unwrap()
            .get_or_insert_with(|| format!("{error}; showing local music only"));
    }
    pub fn notice(&self) -> Option<String> {
        let notice = self.notice.lock().unwrap().clone();
        notice.or_else(crate::spotify::official::notice)
    }
    pub fn clear_notice(&self) {
        *self.notice.lock().unwrap() = None;
    }
    fn disk(&self, key: &str) -> std::path::PathBuf {
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hash);
        self.disk_root.join(format!("{:016x}.json", hash.finish()))
    }
    pub async fn invalidate(self: &Arc<Self>) {
        self.local.invalidate().await;
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.warming.lock().await.clear();
        self.playlist_views.lock().await.clear();
        self.artist_view_epoch.fetch_add(1, Ordering::Relaxed);
        self.artist_views.lock().await.clear();
        self.artist_pages.lock().await.clear();
        self.cache.lock().await.clear();
        self.tag_cache.lock().await.clear();
        self.tracks.lock().await.clear();
        self.albums.lock().await.clear();
        self.library_added.lock().await.clear();
        *self.people_cache.lock().await = None;
        self.playlist_view_epoch.fetch_add(1, Ordering::Relaxed);
        *self.playlists.lock().await = None;
        let _writes = self.disk_writes.lock().await;
        match tokio::fs::remove_dir_all(&self.disk_root).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                log::warn!("clearing the catalog cache: {error}");
            }
            _ => {}
        }
        // Counting from zero after a restart would bring back pages from before
        // later edits.
        if let Err(error) = self.save_versions().await {
            log::warn!("saving the catalog versions: {error:#}");
        }
    }

    /// Callers hold `disk_writes`, so that older versions never replace newer ones.
    async fn save_versions(&self) -> Result<()> {
        let bytes = serde_json::to_vec(&*self.versions.lock().unwrap())?;
        let file = self.disk_root.join(VERSIONS);
        tokio::task::spawn_blocking(move || crate::paths::write_private_file_atomic(&file, &bytes))
            .await?
    }

    async fn request_gate(&self, key: &str) -> Arc<Mutex<()>> {
        let mut gates = self.gates.lock().await;
        if gates.len() >= MAX_GATES {
            gates.retain(|_, gate| gate.strong_count() > 0);
        }
        if let Some(gate) = gates.get(key).and_then(std::sync::Weak::upgrade) {
            return gate;
        }
        let gate = Arc::new(Mutex::new(()));
        gates.insert(key.to_owned(), Arc::downgrade(&gate));
        gate
    }
    async fn fetch(
        self: &Arc<Self>,
        key: &str,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Value> {
        let generation = self.generation.load(Ordering::Relaxed);
        let _foreground = background::ForegroundRequest::new(&self.foreground);
        if let Some(until) = self
            .cooldown
            .lock()
            .await
            .filter(|at| *at > std::time::Instant::now())
        {
            bail!(
                "Spotify is cooling down for {} seconds; cached music remains available",
                until
                    .saturating_duration_since(std::time::Instant::now())
                    .as_secs()
                    + 1
            );
        }
        let _permit = self.request_permit().await?;
        // Another in-flight request may have received a limit response while
        // this one was waiting for its scheduled slot.
        ensure!(
            self.cooldown
                .lock()
                .await
                .is_none_or(|until| until <= std::time::Instant::now()),
            "Spotify is cooling down; cached music remains available"
        );
        let rules = self.playlist_settings.lock().unwrap().rules.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(12),
            crate::spotify::get(path, query, &rules),
        )
        .await
        .context("Spotify catalog request timed out")?;
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                if error
                    .downcast_ref::<crate::spotify::ApiError>()
                    .is_some_and(|error| {
                        !error.endpoint_quota
                            && error.status == reqwest::StatusCode::TOO_MANY_REQUESTS
                    })
                {
                    *self.cooldown.lock().await =
                        Some(std::time::Instant::now() + Duration::from_secs(30));
                }
                return Err(error);
            }
        };
        self.clear_notice();
        Ok(self.cache_response(generation, key, path, value).await)
    }

    async fn cache_response(
        self: &Arc<Self>,
        generation: u64,
        key: &str,
        path: &str,
        value: Value,
    ) -> Value {
        let entry = match Cached::new(&value) {
            Ok(entry) => Arc::new(entry),
            Err(error) => {
                log::debug!("could not cache a Spotify response: {error}");
                return value;
            }
        };
        let mut cache = self.cache.lock().await;
        if generation == self.generation.load(Ordering::Relaxed) {
            let library_changed = match cache.get(key) {
                Some(previous) => !previous.same_value(&entry),
                None => matches!(
                    path,
                    "me/playlists" | "me/albums" | "me/tracks" | "me/following"
                ),
            };
            if library_changed {
                self.content_revision.fetch_add(1, Ordering::Relaxed);
            }
            cache.insert(key.to_owned(), entry.clone());
            drop(cache);
            if matches!(path, "me/albums" | "me/tracks" | "me/following") {
                self.tag_cache.lock().await.clear();
            }
            self.invalidate_artist_view(path).await;
            if path == "me/tracks" || path.starts_with("playlists/") && path.ends_with("/tracks") {
                self.invalidate_playlist_view(path).await;
            }
            let catalog = Arc::clone(self);
            let key = key.to_owned();
            tokio::spawn(async move {
                if let Err(error) = catalog.persist_entry(&key, generation, entry).await {
                    log::debug!("could not persist Spotify catalog cache: {error}");
                }
            });
        }
        value
    }

    async fn persist_entry(&self, key: &str, generation: u64, entry: Arc<Cached>) -> Result<()> {
        let _writes = self.disk_writes.lock().await;
        if generation != self.generation.load(Ordering::Relaxed) {
            return Ok(());
        }
        let file = self.disk(key);
        tokio::task::spawn_blocking(move || {
            crate::paths::write_private_file_atomic(&file, &serde_json::to_vec(entry.as_ref())?)
        })
        .await??;
        Ok(())
    }
    fn cache_key(&self, path: &str, query: &[(&str, String)]) -> String {
        let version = self
            .versions
            .lock()
            .unwrap()
            .get(path)
            .copied()
            .unwrap_or(0);
        let mut key = if version == 0 {
            format!("{path}|{query:?}")
        } else {
            format!("{path}|{query:?}|v{version}")
        };
        if path == "me/playlists" {
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            self.playlist_settings.lock().unwrap().rules.hash(&mut hash);
            key.push_str(&format!("|exclusions-v1:{:016x}", hash.finish()));
        }
        key
    }
    pub async fn get(self: &Arc<Self>, path: &str, query: &[(&str, String)]) -> Result<Value> {
        ensure!(!self.demo, "demo backend has no Spotify connection");
        let generation = self.generation.load(Ordering::Relaxed);
        let key = self.cache_key(path, query);
        let cached = self.cache.lock().await.get(&key).cloned();
        let cached = match cached {
            Some(v) => Some(v),
            None => tokio::fs::read(self.disk(&key))
                .await
                .ok()
                .and_then(|b| serde_json::from_slice::<Cached>(&b).ok().map(Arc::new)),
        };
        if let Some((cached, value)) = cached.and_then(|c| c.value().ok().map(|v| (c, v))) {
            let age = now().saturating_sub(cached.fetched);
            background::used_response(age);
            {
                let mut memory = self.cache.lock().await;
                // A disk read begun before invalidation may finish after the
                // memory cache was cleared. Do not promote that old page.
                if generation != self.generation.load(Ordering::Relaxed) {
                    return Ok(value);
                }
                memory.insert(key.clone(), cached);
            }
            if age > background::max_age(path) {
                let gate = self.request_gate(&key).await;
                if background::is_background() {
                    // Keep warming within its request budget. Detached refresh
                    // tasks would otherwise turn one stale library into a burst.
                    if let Ok(_guard) = gate.try_lock() {
                        match self.fetch(&key, path, query).await {
                            Ok(value) => return Ok(value),
                            Err(error) => log::debug!("background catalog refresh: {error}"),
                        }
                    }
                    return Ok(value);
                }
                let this = Arc::clone(self);
                let path = path.to_owned();
                let query: Vec<_> = query
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect();
                tokio::spawn(background::run(async move {
                    if let Ok(_guard) = gate.try_lock() {
                        if this.cache.lock().await.get(&key).is_some_and(|entry| {
                            now().saturating_sub(entry.fetched) <= background::max_age(&path)
                        }) {
                            return;
                        }
                        let q: Vec<_> =
                            query.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                        if let Err(e) = this.fetch(&key, &path, &q).await {
                            log::debug!("background catalog refresh failed: {e}");
                        }
                    }
                }));
            }
            return Ok(value);
        }
        let gate = self.request_gate(&key).await;
        let _guard = gate.lock().await;
        let cached = self.cache.lock().await.get(&key).cloned();
        if let Some(cached) = cached {
            return cached.value();
        }
        self.fetch(&key, path, query).await
    }
    async fn pages(self: &Arc<Self>, path: &str) -> Result<Vec<Value>> {
        use futures::{StreamExt, TryStreamExt, stream};
        let mut first = self
            .get(path, &[("limit", "100".into()), ("offset", "0".into())])
            .await?;
        let items = take_items(&mut first).context("Spotify response has no items array")?;
        let total = first["total"]
            .as_u64()
            .context("Spotify response has no total")?;
        ensure!(total <= 100_000, "library exceeds pagination limit");
        let pages: Vec<Vec<Value>> = stream::iter((100..total).step_by(100))
            .map(|offset| async move {
                let mut page = self
                    .get(
                        path,
                        &[("limit", "100".into()), ("offset", offset.to_string())],
                    )
                    .await?;
                take_items(&mut page).context("missing page items")
            })
            .buffered(4)
            .try_collect()
            .await?;
        Ok(items
            .into_iter()
            .chain(pages.into_iter().flatten())
            .collect())
    }
    pub async fn remember(self: &Arc<Self>, tracks: Vec<TrackInfo>) -> Vec<TrackInfo> {
        self.tracks.lock().await.remember(&tracks);
        tracks
    }
    pub async fn liked(self: &Arc<Self>) -> Result<Vec<TrackInfo>> {
        if self.demo {
            return Ok(self.remember(self.demo_liked.lock().await.clone()).await);
        }
        Ok(self.playlist_view("me/tracks").await?.as_ref().clone())
    }
    pub async fn recent(self: &Arc<Self>) -> Result<Vec<TrackInfo>> {
        if self.demo {
            return self.liked().await;
        }
        let tracks = crate::spotify::load_recent()
            .into_iter()
            .filter_map(|v| serde_json::from_value(v["track"].clone()).ok())
            .collect();
        Ok(self.remember(tracks).await)
    }
    async fn set_library_dates(
        &self,
        prefix: &str,
        entries: impl IntoIterator<Item = (String, chrono::DateTime<chrono::Utc>)>,
    ) {
        let mut dates = self.library_added.lock().await;
        dates.retain(|uri, _| !uri.starts_with(prefix));
        dates.extend(entries);
    }
    pub async fn saved_albums(self: &Arc<Self>) -> Result<Vec<Value>> {
        if self.demo {
            return Ok(self.demo_saved_albums.lock().await.clone());
        }
        let items = self.pages("me/albums").await?;
        self.set_library_dates(
            "spotify:album:",
            items.iter().filter_map(|item| {
                Some((
                    item["album"]["uri"].as_str()?.to_owned(),
                    addition_date(item)?,
                ))
            }),
        )
        .await;
        let albums: Vec<Value> = items
            .into_iter()
            .map(|mut item| take(&mut item, "album"))
            .collect();
        let mut cache = self.albums.lock().await;
        for album in &albums {
            if let Some(id) = album["id"].as_str() {
                cache.insert(id.into(), known_album(album));
            }
        }
        Ok(albums)
    }
    pub async fn artists(self: &Arc<Self>) -> Result<Vec<(String, String)>> {
        if self.demo {
            return Ok(self.demo_followed_artists.lock().await.clone());
        }
        let mut result = Vec::new();
        let mut known = std::collections::HashSet::new();
        let mut cursors = std::collections::HashSet::new();
        let mut after: Option<String> = None;
        loop {
            let mut query = vec![("limit", "100".to_owned())];
            if let Some(cursor) = &after {
                query.push(("after", cursor.clone()));
            }
            let mut page = self.get("me/following", &query).await?;
            let artists = &mut take(&mut page, "artists");
            let items = take_items(artists).context("missing saved artists")?;
            let empty = items.is_empty();
            for mut artist in items {
                if let (Value::String(id), Value::String(name)) =
                    (take(&mut artist, "id"), take(&mut artist, "name"))
                    && known.insert(id.clone())
                {
                    result.push((id, name));
                }
            }
            if empty || !artists["next"].is_string() {
                break;
            }
            let next = artists["cursors"]["after"]
                .as_str()
                .context("missing artist cursor")?
                .to_owned();
            ensure!(
                cursors.insert(next.clone()),
                "artist pagination did not advance"
            );
            ensure!(
                result.len() < 100_000,
                "saved artist pagination limit exceeded"
            );
            after = Some(next);
        }
        result.sort_by(|(_, a), (_, b)| a.cmp(b));
        Ok(result)
    }
    pub async fn artist_albums(self: &Arc<Self>, name: &str) -> Result<Vec<Value>> {
        if self.demo {
            return Ok(demo_albums());
        }
        Ok(self
            .saved_albums()
            .await?
            .into_iter()
            .filter(|album| {
                album["artists"].as_array().into_iter().flatten().any(|a| {
                    a["name"]
                        .as_str()
                        .is_some_and(|artist| artist.eq_ignore_ascii_case(name))
                })
            })
            .collect())
    }
    pub async fn album_tracks(self: &Arc<Self>, id: &str) -> Result<Vec<TrackInfo>> {
        if self.demo {
            return self.liked().await;
        }
        let album = self.whole_album(id).await?;
        self.album_tracks_many(&[album]).await
    }
    /// An album together with the URIs of its songs.
    async fn whole_album(self: &Arc<Self>, id: &str) -> Result<Value> {
        let cached = self
            .albums
            .lock()
            .await
            .get(id)
            .filter(|album| album["rspc_partial"] != true)
            .cloned();
        match cached {
            Some(album) => Ok(album),
            None => self.get(&format!("albums/{id}"), &[]).await,
        }
    }
    async fn album_tracks_many(self: &Arc<Self>, albums: &[Value]) -> Result<Vec<TrackInfo>> {
        let uris: Vec<String> = albums
            .iter()
            .flat_map(|a| {
                a["rspc_track_uris"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
            })
            .collect();
        use futures::{StreamExt, TryStreamExt, stream};
        let mut known: HashMap<String, TrackInfo> = {
            let cache = self.tracks.lock().await;
            uris.iter()
                .filter_map(|uri| cache.get(uri).map(|track| (uri.clone(), track)))
                .collect()
        };
        // The official API sends the songs along with the album.
        let mut included = Vec::new();
        for album in albums {
            let mut release = album.clone();
            let songs = release["rspc_tracks"].take();
            for song in songs.as_array().into_iter().flatten() {
                let mut song = song.clone();
                song["album"] = release.clone();
                included.extend(track_from_json(&song).filter(|track| {
                    let uri = track.uri.as_deref().unwrap_or_default();
                    !known.contains_key(uri)
                }));
            }
        }
        for track in self.remember(included).await {
            if let Some(uri) = &track.uri {
                known.insert(uri.clone(), track);
            }
        }
        let mut requested = std::collections::HashSet::new();
        let missing: Vec<_> = uris
            .iter()
            .filter(|uri| !known.contains_key(*uri) && requested.insert(uri.as_str()))
            .cloned()
            .collect();
        let pages: Vec<Vec<TrackInfo>> = stream::iter(missing.chunks(100).map(<[_]>::to_vec))
            .map(|chunk| async move {
                let ids = chunk
                    .iter()
                    .filter_map(|u| u.strip_prefix("spotify:track:"))
                    .collect::<Vec<_>>()
                    .join(",");
                let page = self.get("tracks", &[("ids", ids)]).await?;
                let tracks = page["tracks"].as_array().context("missing tracks")?;
                Ok::<_, anyhow::Error>(tracks.iter().filter_map(track_from_json).collect())
            })
            .buffered(4)
            .try_collect()
            .await?;
        for track in self.remember(pages.concat()).await {
            if let Some(uri) = &track.uri {
                known.insert(uri.clone(), track);
            }
        }
        // Playlist timestamps in the track cache belong to that playlist.
        // Album views use only known library membership dates.
        let dates = self.library_added.lock().await;
        let mut repeated = std::collections::HashSet::new();
        let repeats = !uris.iter().all(|uri| repeated.insert(uri.as_str()));
        Ok(uris
            .iter()
            .filter_map(|uri| {
                let mut track = if repeats {
                    known.get(uri)?.clone()
                } else {
                    known.remove(uri)?
                };
                let album_date = track
                    .album_id
                    .as_ref()
                    .and_then(|id| dates.get(&format!("spotify:album:{id}")));
                track.added_at = dates.get(uri).into_iter().chain(album_date).min().copied();
                Some(track)
            })
            .collect())
    }
    pub async fn resolve(self: &Arc<Self>, uri: &str) -> Result<Vec<TrackInfo>> {
        if let Some((kind, name)) = selection::library_target(uri)? {
            let tag = if kind == "album" { "Album" } else { "Artist" };
            return self
                .find(&format!("({tag} == '{}')", escape(&name)), false)
                .await;
        }
        if uri.starts_with("rspc://artist-album/") {
            return self.artist_album_tracks(uri).await;
        }
        if uri.starts_with("People/playlist/") {
            return Ok(self.browse_people(uri).await?.1);
        }
        if uri == super::local::ROOT {
            return Ok(self
                .remember(self.local.all().await?.as_ref().clone())
                .await);
        }
        if let Some(path) = uri.strip_prefix("Local Files/") {
            return Ok(self
                .remember(self.local.browse(path, true).await?.tracks)
                .await);
        }
        if uri.starts_with(super::local::PLAYLISTS) {
            return self.playlist_tracks(uri).await;
        }
        if uri.starts_with("mpd:")
            || (uri.starts_with('/') && uri != "/")
            || uri.starts_with("file://")
            || uri.starts_with("http://")
            || uri.starts_with("https://")
        {
            if let Some(track) = self.tracks.lock().await.get(uri) {
                return Ok(vec![track]);
            }
            return Ok(self.remember(self.local.resolve(uri).await?).await);
        }
        if uri.is_empty() || uri == "/" || uri == "Liked Songs" {
            return self.liked().await;
        }
        if uri == "Recently Played" {
            return self.recent().await;
        }
        if let Some(name) = uri.strip_prefix("Playlists/") {
            return self.playlist_tracks(name).await;
        }
        if let Some(name) = uri.strip_prefix("Albums/") {
            return self
                .find(&format!("(Album == '{}')", escape(name)), false)
                .await;
        }
        if let Some(name) = uri.strip_prefix("Artists/") {
            return self
                .find(&format!("(Artist == '{}')", escape(name)), false)
                .await;
        }
        if let Some(id) = uri.strip_prefix("spotify:album:") {
            return self.album_tracks(id).await;
        }
        if let Some(track) = self.tracks.lock().await.get(uri) {
            return Ok(vec![track]);
        }
        if self.demo {
            self.liked().await?;
            return self
                .tracks
                .lock()
                .await
                .get(uri)
                .map(|t| vec![t])
                .context("demo track not found");
        }
        if let Some(id) = uri.strip_prefix("spotify:track:") {
            ensure!(
                !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()),
                "invalid Spotify track URI"
            );
            let item = self.get(&format!("tracks/{id}"), &[]).await?;
            return Ok(self
                .remember(vec![
                    track_from_json(&item).context("invalid Spotify track")?,
                ])
                .await);
        }
        bail!("unsupported Spotify path: {uri}")
    }
    pub async fn find(self: &Arc<Self>, query: &str, search: bool) -> Result<Vec<TrackInfo>> {
        self.find_filtered(&filter::parse(query)?, search).await
    }

    pub async fn find_filtered(
        self: &Arc<Self>,
        filters: &[filter::Predicate],
        search: bool,
    ) -> Result<Vec<TrackInfo>> {
        if self.demo {
            return self.spotify_find(filters, search).await;
        }
        if let Some(uri) = filters.iter().find(|f| {
            matches!(f.tag.as_str(), "file" | "filename")
                && f.op == "=="
                && f.value.starts_with("mpd:")
        }) {
            let cached = self.tracks.lock().await.get(&uri.value);
            let tracks = match cached {
                Some(track) => vec![track],
                None => self.local.resolve(&uri.value).await?,
            };
            return tracks
                .into_iter()
                .filter_map(|t| match filter::matches(&t, filters, search) {
                    Ok(true) => Some(Ok(t)),
                    Ok(false) => None,
                    Err(e) => Some(Err(e)),
                })
                .collect();
        }
        let (spotify, local) = tokio::join!(self.spotify_find(filters, search), self.local.all());
        let local_available = local.is_ok();
        let mut local_matches = Vec::new();
        if let Ok(local) = local {
            for track in local.iter() {
                if filter::matches(track, filters, search)? {
                    local_matches.push(track.clone());
                }
            }
        }
        let tracks = match spotify {
            Ok(t) => t,
            Err(e) if !local_available => return Err(e),
            Err(e) => {
                self.report_partial(&e);
                Vec::new()
            }
        };
        let tracks = prefer_local_tracks(tracks, local_matches);
        Ok(self.remember(tracks).await)
    }
    async fn spotify_find(
        self: &Arc<Self>,
        filters: &[filter::Predicate],
        search: bool,
    ) -> Result<Vec<TrackInfo>> {
        let tracks = if self.demo {
            self.liked().await?
        } else if search {
            let text = filters
                .iter()
                .map(|f| match f.tag.as_str() {
                    "artist" | "albumartist" => format!("artist:{}", f.value),
                    "album" => format!("album:{}", f.value),
                    "title" => format!("track:{}", f.value),
                    _ => f.value.clone(),
                })
                .collect::<Vec<_>>()
                .join(" ");
            let page = self
                .get(
                    "search",
                    &[
                        ("q", text),
                        ("type", "track".into()),
                        ("limit", "50".into()),
                    ],
                )
                .await;
            let page = match page {
                Ok(page) => page,
                Err(error) => {
                    let tracks = self.cached_matches(filters).await?;
                    if tracks.is_empty() {
                        return Err(error);
                    }
                    *self.notice.lock().unwrap() =
                        Some(format!("{error}; showing cached Spotify matches"));
                    return Ok(tracks);
                }
            };
            self.remember(
                page["tracks"]["items"]
                    .as_array()
                    .context("missing search tracks")?
                    .iter()
                    .filter_map(track_from_json)
                    .collect(),
            )
            .await
        } else {
            let artist = filters
                .iter()
                .find(|f| matches!(f.tag.as_str(), "artist" | "albumartist") && f.op == "==")
                .map(|f| f.value.as_str());
            let album = filters
                .iter()
                .find(|f| f.tag == "album" && f.op == "==")
                .map(|f| f.value.as_str());
            if let Some(uri) = filters
                .iter()
                .find(|f| matches!(f.tag.as_str(), "file" | "filename") && f.op == "==")
            {
                // Only literal track URIs reach this arm; no recursive filter resolution.
                if let Some(track) = self.tracks.lock().await.get(&uri.value) {
                    vec![track]
                } else if let Some(id) = uri.value.strip_prefix("spotify:track:") {
                    vec![
                        track_from_json(&self.get(&format!("tracks/{id}"), &[]).await?)
                            .context("track not found")?,
                    ]
                } else {
                    Vec::new()
                }
            } else if artist.is_some() || album.is_some() {
                let album_artist = filters
                    .iter()
                    .any(|f| f.tag == "albumartist" && f.op == "==");
                if let Some(name) = artist.filter(|_| !album_artist) {
                    match album {
                        Some(album) => self.artist_release_tracks(name, album).await?,
                        None => self.artist_tracks(name).await?.as_ref().clone(),
                    }
                } else {
                    let albums = if let Some(artist) = artist {
                        self.artist_albums(artist).await?
                    } else {
                        self.saved_albums().await?
                    };
                    let albums: Vec<_> = albums
                        .into_iter()
                        .filter(|a| album.is_none_or(|name| a["name"].as_str() == Some(name)))
                        .collect();
                    self.album_tracks_many(&albums).await?
                }
            } else {
                self.liked().await?
            }
        };
        let mut selected = Vec::new();
        for track in tracks {
            if filter::matches(&track, filters, search)? {
                selected.push(track);
            }
        }
        Ok(self.remember(selected).await)
    }
    pub async fn tags(self: &Arc<Self>, tag: &str, query: &str) -> Result<Vec<String>> {
        if self.demo {
            return self.spotify_tags(tag, query).await;
        }
        let filters = filter::parse(query)?;
        let (spotify, local) = tokio::join!(self.spotify_tags(tag, query), self.local.all());
        let local_available = local.is_ok();
        let mut values = std::collections::BTreeSet::new();
        if let Ok(local) = local {
            for track in local.iter() {
                if filter::matches(track, &filters, false)? {
                    values.extend(filter::values(track, tag)?);
                }
            }
        }
        match spotify {
            Ok(v) => values.extend(v),
            Err(e) if !local_available => return Err(e),
            Err(e) => self.report_partial(&e),
        }
        Ok(values.into_iter().collect())
    }
    async fn spotify_tags(self: &Arc<Self>, tag: &str, query: &str) -> Result<Vec<String>> {
        let cache_key = format!("{tag}|{query}");
        if let Some((at, values)) = self.tag_cache.lock().await.get(&cache_key)
            && at.elapsed() < Duration::from_secs(30)
        {
            return Ok(values.clone());
        }
        let state = || {
            (
                self.generation.load(Ordering::Relaxed),
                self.content_revision.load(Ordering::Relaxed),
            )
        };
        let before = state();
        let filters = filter::parse(query)?;
        let mut values = std::collections::BTreeSet::new();
        match tag.to_lowercase().as_str() {
            "genre" => {} // Spotify has no per-track genre tag; local MPD provides it.
            "artist" if filters.is_empty() => {
                for (_, name) in self.artists().await? {
                    values.insert(name);
                }
            }
            "albumartist" if filters.is_empty() => {
                for album in self.saved_albums().await? {
                    values.extend(
                        album["artists"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|a| a["name"].as_str().map(str::to_owned)),
                    );
                }
            }
            "album"
                if filters.is_empty()
                    || filters.len() == 1
                        && filters[0].tag == "albumartist"
                        && filters[0].op == "==" =>
            {
                let albums = if let Some(artist) = filters.first() {
                    self.artist_albums(&artist.value).await?
                } else {
                    self.saved_albums().await?
                };
                for album in albums {
                    if let Some(name) = album["name"].as_str() {
                        values.insert(name.to_owned());
                    }
                }
            }
            _ => {
                for track in self.find(query, false).await? {
                    values.extend(filter::values(&track, tag)?);
                }
            }
        }
        let values: Vec<String> = values.into_iter().collect();
        let mut cache = self.tag_cache.lock().await;
        // The library may have changed while its values were collected.
        if before == state() {
            if cache.len() > 128 {
                cache.clear();
            }
            cache.insert(cache_key, (std::time::Instant::now(), values.clone()));
        }
        Ok(values)
    }
}
pub fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

// Only collapse copies across sources. Keep different releases, recordings,
// and multiple local files intact; metadata alone is not a global track ID.
fn prefer_local_tracks(spotify: Vec<TrackInfo>, local: Vec<TrackInfo>) -> Vec<TrackInfo> {
    if local.is_empty() {
        return spotify;
    }
    if spotify.is_empty() {
        return local;
    }
    fn normalized(value: &str) -> String {
        value
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    }
    fn key(track: &TrackInfo) -> (String, String, Vec<String>) {
        let mut artists: Vec<_> = track
            .artists
            .iter()
            .filter(|artist| !artist.trim().is_empty())
            .map(|a| normalized(a))
            .collect();
        artists.sort();
        artists.dedup();
        (normalized(&track.name), normalized(&track.album), artists)
    }
    let mut candidates = HashMap::<_, Vec<usize>>::new();
    for (index, track) in local.iter().enumerate() {
        if track.is_local
            && track.is_playable
            && track.uri.as_deref().is_some_and(|u| u.starts_with("mpd:"))
            && !track.name.trim().is_empty()
            && !track.album.trim().is_empty()
            && track.artists.iter().any(|artist| !artist.trim().is_empty())
        {
            candidates.entry(key(track)).or_default().push(index);
        }
    }
    if candidates.is_empty() {
        let mut merged = spotify;
        merged.extend(local);
        return merged;
    }
    let mut used = vec![false; local.len()];
    let mut merged = Vec::with_capacity(spotify.len() + local.len());
    for track in spotify {
        let replacement = track
            .uri
            .as_deref()
            .filter(|u| u.starts_with("spotify:track:"))
            .and_then(|_| candidates.get(&key(&track)))
            .and_then(|indices| {
                indices.iter().copied().find(|&index| {
                    let other = &local[index];
                    track.duration_ms > 0
                        && other.duration_ms > 0
                        && track.duration_ms.abs_diff(other.duration_ms) <= 2000
                        && (track.track_number == 0
                            || other.track_number == 0
                            || track.track_number == other.track_number)
                        && (track.disc_number == 0
                            || other.disc_number == 0
                            || track.disc_number == other.disc_number)
                })
            });
        if let Some(index) = replacement {
            if !used[index] {
                merged.push(local[index].clone());
                used[index] = true;
            }
        } else {
            merged.push(track);
        }
    }
    merged.extend(
        local
            .into_iter()
            .enumerate()
            .filter_map(|(index, track)| (!used[index]).then_some(track)),
    );
    merged
}
/// The parts of an album that are read again later. Only the official API sends
/// songs along, and they need the rest of the album.
fn known_album(album: &Value) -> Value {
    if !album["rspc_tracks"].is_null() {
        return album.clone();
    }
    ["id", "name", "rspc_partial", "rspc_track_uris"]
        .into_iter()
        .filter_map(|field| Some((field.to_owned(), album.get(field)?.clone())))
        .collect::<serde_json::Map<_, _>>()
        .into()
}
/// Move a field out of an answer, which saves copying it. Assigning by index
/// would panic on an answer of another shape.
fn take(value: &mut Value, field: &str) -> Value {
    value.get_mut(field).map(Value::take).unwrap_or_default()
}
fn take_items(page: &mut Value) -> Option<Vec<Value>> {
    match take(page, "items") {
        Value::Array(items) => Some(items),
        _ => None,
    }
}
fn addition_date(item: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    item["added_at"]
        .as_str()?
        .parse()
        .ok()
        .filter(|date: &chrono::DateTime<chrono::Utc>| date.timestamp() > 0)
}
fn track_from_playlist_item(item: &Value) -> Option<TrackInfo> {
    let mut track = track_from_json(&item["item"]).or_else(|| track_from_json(&item["track"]))?;
    track.added_at = addition_date(item);
    Some(track)
}

pub fn track_from_json(v: &Value) -> Option<TrackInfo> {
    let uri = v["uri"].as_str()?.to_string();
    if !uri.starts_with("spotify:track:") {
        return None;
    }
    let artists: Vec<ArtistRef> = v["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| ArtistRef {
            id: a["id"].as_str().map(String::from),
            name: a["name"].as_str().unwrap_or("Unknown").into(),
        })
        .collect();
    Some(TrackInfo {
        uri: Some(uri),
        genres: Vec::new(),
        name: v["name"].as_str()?.into(),
        artists: artists.iter().map(|a| a.name.clone()).collect(),
        album_artists: v["album"]["artists"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["name"].as_str().map(str::to_owned))
            .collect(),
        artist_refs: artists,
        album: v["album"]["name"].as_str().unwrap_or_default().into(),
        album_id: v["album"]["id"].as_str().map(String::from),
        image_url: v["album"]["images"][0]["url"].as_str().map(String::from),
        release_date: v["album"]["release_date"].as_str().map(String::from),
        added_at: None,
        duration_ms: v["duration_ms"].as_u64().unwrap_or(0),
        id: v["id"].as_str().map(String::from),
        is_playable: v["is_playable"].as_bool().unwrap_or(true),
        is_local: false,
        track_number: v["track_number"].as_u64().unwrap_or(0) as u32,
        disc_number: v["disc_number"].as_u64().unwrap_or(0) as u32,
        explicit: v["explicit"].as_bool().unwrap_or(false),
    })
}
pub fn demo_tracks() -> Vec<TrackInfo> {
    ["Morning Light", "Second Window", "After Hours"].iter().enumerate().map(|(i, name)| {
        let mut track = track_from_json(&json!({
        "id":format!("demo{}",i+1), "uri":format!("spotify:track:demo{}",i+1), "name":name, "duration_ms":180000 + i as u64 * 30000, "track_number":i+1,
        "artists":[{"id":"demo-artist","name":"The Example Ensemble"}], "album":{"id":"demo-album","name":"Example Sessions","release_date":"2026-01-01"}
    })).unwrap();
        track.added_at = chrono::DateTime::from_timestamp(1_767_225_600 + i as i64 * 86_400, 0);
        track
    }).collect()
}
fn demo_albums() -> Vec<Value> {
    vec![
        json!({"id":"demo-album","name":"Example Sessions","release_date":"2026-01-01","artists":[{"id":"demo-artist","name":"The Example Ensemble"}]}),
    ]
}

#[cfg(test)]
mod tests;
