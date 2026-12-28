//! Spotify catalog transport. Reads, edits and search share one authenticated
//! session, HTTP pool, response limit and rate-limit deadline.
use super::auth::{Authentication, RequestAuth, SoloistAuth, Source};
use super::protocol::collection::{PageRequest, PageResponse, WriteRequest};
use super::protocol::playback_settings::{
    Field, FieldValue, GetSettingsRequest, GetSettingsResponse, WriteUserSettingValueRequest,
    field_value,
};
use super::request::ApiError;
use crate::fields::Fields;
use librespot_core::{SpotifyId, session::Session};
use librespot_protocol::playlist4_external::{ListChanges, SelectedListContent};
use protobuf::Message;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const COLLECTION_TYPE: &str = "application/vnd.collection-v2.spotify.proto";
pub(super) const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

// Catalog requests and HTTP 429 responses across reconnects.
static REQUESTS: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

pub fn diagnostics(fields: &mut Fields) {
    fields.add("spotify_requests", REQUESTS.load(Ordering::Relaxed));
    fields.add("spotify_requests_refused", REFUSED.load(Ordering::Relaxed));
}

/// Which servers get the requests.
struct Servers {
    /// Everything but searches. Without one, librespot knows the nearest.
    catalog: Option<String>,
    search: String,
}
impl Servers {
    fn spotify(catalog: Option<&str>) -> Self {
        Self {
            catalog: catalog.map(str::to_owned),
            search: "https://api-partner.spotify.com/pathfinder/v2/query".into(),
        }
    }
}

/// Which login a request needs. This only matters if Soloist's is used, which
/// cannot read everything.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Login {
    Account,
    /// The one that `rspc login --catalog` saves.
    Library,
    /// None. The web player's works for everyone.
    Public,
    Search,
}

struct Call<'a> {
    method: Method,
    url: String,
    content_type: &'a str,
    body: bytes::Bytes,
    login: Login,
}

pub struct Client {
    servers: Servers,
    auth: Authentication,
    pub(super) entities: super::catalog::entities::EntityCache,
    pub(super) collections: super::catalog::collection::CollectionCache,
    pub(super) playlists: super::catalog::playlists::PlaylistCache,
    pub(super) search: super::catalog::search::SearchCache,
    fallback: Mutex<Fallback>,
    cooldown: Mutex<Option<Instant>>,
}

#[derive(Default)]
struct Fallback {
    session: Option<Session>,
    /// Next time to re-probe catalog fallback credentials (after failure or absence).
    retry_at: Option<Instant>,
    /// Whether `retry_at` represents a transient connection error (vs no credentials).
    failed: bool,
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Authentication::Catalog(session) = &self.auth {
            session.shutdown();
        }
        if let Some(session) = self.fallback.get_mut().session.take() {
            session.shutdown();
        }
    }
}

impl Client {
    #[cfg(test)]
    pub(super) fn fixture(endpoint: String) -> Self {
        let servers = Servers {
            search: format!("{endpoint}/pathfinder"),
            catalog: Some(endpoint),
        };
        Self::with_auth(Authentication::Fixture, servers)
    }
    pub fn new(session: Session) -> Self {
        Self::with_auth(Authentication::Catalog(session), Servers::spotify(None))
    }

    pub(super) fn paired(auth: SoloistAuth) -> Self {
        let servers = Servers::spotify(Some("https://spclient.wg.spotify.com"));
        Self::with_auth(Authentication::Soloist(Box::new(auth)), servers)
    }

    fn with_auth(auth: Authentication, servers: Servers) -> Self {
        Self {
            servers,
            auth,
            entities: Default::default(),
            collections: Default::default(),
            playlists: Default::default(),
            search: Default::default(),
            fallback: Mutex::new(Fallback::default()),
            cooldown: Mutex::new(None),
        }
    }
    pub fn is_paired(&self) -> bool {
        matches!(self.auth, Authentication::Soloist(_))
    }
    pub fn is_invalid(&self) -> bool {
        matches!(&self.auth, Authentication::Catalog(session) if session.is_invalid())
    }
    pub fn catalog_session(&self) -> Option<Session> {
        match &self.auth {
            Authentication::Catalog(session) => Some(session.clone()),
            _ => None,
        }
    }
    pub fn username(&self) -> String {
        match &self.auth {
            #[cfg(test)]
            Authentication::Fixture => "fixture-user".into(),
            Authentication::Catalog(session) => session.username(),
            Authentication::Soloist(auth) => auth.username().to_owned(),
        }
    }
    async fn base_url(&self) -> Result<String, ApiError> {
        match (&self.servers.catalog, &self.auth) {
            (Some(server), _) => Ok(server.clone()),
            (None, Authentication::Catalog(session)) => Ok(session.spclient().base_url().await?),
            (None, _) => Err(ApiError::unreachable("Spotify's server is not known")),
        }
    }
    pub async fn prepare(&self) -> Result<(), ApiError> {
        if let Authentication::Soloist(auth) = &self.auth {
            let (private, public) = tokio::join!(auth.private(self), auth.public(self));
            private?;
            public?;
        }
        Ok(())
    }

    pub async fn get(
        &self,
        path: &str,
        content_type: &str,
        login: Login,
    ) -> Result<Vec<u8>, ApiError> {
        let base = self.base_url().await?;
        self.send(Call {
            method: Method::GET,
            url: format!("{base}{path}"),
            content_type,
            body: bytes::Bytes::new(),
            login,
        })
        .await
    }

    pub async fn extended_metadata(
        &self,
        request: &librespot_protocol::extended_metadata::BatchedEntityRequest,
    ) -> Result<librespot_protocol::extended_metadata::BatchedExtensionResponse, ApiError> {
        let bytes = self
            .post(
                "/extended-metadata/v0/extended-metadata",
                "application/x-protobuf",
                request.write_to_bytes()?,
            )
            .await?;
        Ok(
            librespot_protocol::extended_metadata::BatchedExtensionResponse::parse_from_bytes(
                &bytes,
            )?,
        )
    }

    pub async fn collection_page(
        &self,
        set: &str,
        token: &str,
        limit: i32,
    ) -> Result<PageResponse, ApiError> {
        let request = PageRequest {
            username: self.username(),
            set: set.to_owned(),
            pagination_token: token.to_owned(),
            limit,
            ..Default::default()
        };
        let bytes = self
            .post(
                "/collection/v2/paging",
                COLLECTION_TYPE,
                request.write_to_bytes()?,
            )
            .await?;
        Ok(PageResponse::parse_from_bytes(&bytes)?)
    }

    pub async fn collection_write(&self, request: &WriteRequest) -> Result<(), ApiError> {
        self.post(
            "/collection/v2/write",
            COLLECTION_TYPE,
            request.write_to_bytes()?,
        )
        .await?;
        Ok(())
    }

    pub async fn playlist_changes(
        &self,
        id: &SpotifyId,
        changes: &ListChanges,
    ) -> Result<SelectedListContent, ApiError> {
        self.list_changes(
            &format!("/playlist/v2/playlist/{}/changes", id.to_base62()?),
            changes,
        )
        .await
    }

    pub async fn rootlist_changes(
        &self,
        changes: &ListChanges,
    ) -> Result<SelectedListContent, ApiError> {
        let path = format!("{}/changes", self.rootlist_path());
        self.list_changes(&path, changes).await
    }

    pub(super) fn rootlist_path(&self) -> String {
        let username = super::request::segment(&self.username());
        format!("/playlist/v2/user/{username}/rootlist")
    }

    async fn list_changes(
        &self,
        path: &str,
        changes: &ListChanges,
    ) -> Result<SelectedListContent, ApiError> {
        // Playlist-v2 uses this content type even though its body is protobuf.
        // No transport retry: an ambiguous response can otherwise duplicate edits.
        // Only an explicit authorization refusal may use the optional login.
        let bytes = self
            .post(
                path,
                "application/x-www-form-urlencoded",
                changes.write_to_bytes()?,
            )
            .await?;
        Ok(SelectedListContent::parse_from_bytes(&bytes)?)
    }

    /// How many seconds songs overlap on this Spotify account.
    pub async fn crossfade(&self) -> Result<u8, ApiError> {
        let bytes = self
            .post(
                "/playback-settings/spotify.playbacksettings.PlaybackSettingsService/GetSettings",
                "application/x-protobuf",
                GetSettingsRequest {
                    requested_setting_fields: vec![CROSSFADE, CROSSFADE_DURATION_MS],
                    ..Default::default()
                }
                .write_to_bytes()?,
            )
            .await?;
        crossfade_seconds(&GetSettingsResponse::parse_from_bytes(&bytes)?)
            .ok_or_else(|| ApiError::unreachable("Spotify did not report its crossfade setting"))
    }

    /// Set how long songs overlap, for every player of this Spotify account
    /// that follows its playback settings. Zero turns the overlap off and keeps
    /// the length that is stored.
    pub async fn set_crossfade(&self, seconds: u8) -> Result<(), ApiError> {
        self.post(
            "/playback-settings/spotify.playbacksettings.PlaybackSettingsService/WriteUserSettingValue",
            "application/x-protobuf",
            crossfade_request(seconds).write_to_bytes()?,
        )
        .await?;
        Ok(())
    }

    /// Songs that Spotify would add to a playlist with these ones.
    pub async fn more_like(&self, songs: &[&str], count: usize) -> Result<Value, ApiError> {
        let body = json!({"trackIDs": songs, "trackSkipIDs": songs, "numResults": count});
        let bytes = self
            .post(
                "/playlistextender/extendp/",
                "application/json",
                serde_json::to_vec(&body)?,
            )
            .await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn post(
        &self,
        path: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, ApiError> {
        let base = self.base_url().await?;
        self.send(Call {
            method: Method::POST,
            url: format!("{base}{path}"),
            content_type,
            body: body.into(),
            login: Login::Account,
        })
        .await
    }

    pub async fn search_query(
        &self,
        name: &str,
        hash: &str,
        variables: Value,
    ) -> Result<Value, ApiError> {
        let body = serde_json::to_vec(&json!({
            "operationName": name, "variables": variables,
            "extensions": {"persistedQuery": {"version": 1, "sha256Hash": hash}},
        }))?;
        let bytes = self
            .send(Call {
                method: Method::POST,
                url: self.servers.search.clone(),
                content_type: "application/json;charset=UTF-8",
                body: body.into(),
                login: Login::Search,
            })
            .await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn send(&self, call: Call<'_>) -> Result<Vec<u8>, ApiError> {
        self.check_cooldown().await?;
        let credentials = self.credentials(call.login).await?;
        let mut result = self.send_as(&call, &credentials).await;
        // A 401 refuses the login before anything happens, so writes are safe too.
        if matches!(result, Err(ApiError::Status(StatusCode::UNAUTHORIZED)))
            && let Authentication::Soloist(auth) = &self.auth
            && let Some(refreshed) = auth.replace(self, &credentials).await?
        {
            result = self.send_as(&call, &refreshed).await;
        }
        // A 403 is a definite authorization refusal. Never repeat an ambiguous
        // write (timeouts, disconnects or server failures) with another grant.
        if matches!(result, Err(ApiError::Status(StatusCode::FORBIDDEN)))
            && self.is_paired()
            && call.login != Login::Library
            && let Some(session) = self.fallback().await?
        {
            let credentials = Self::catalog_auth(&session).await?;
            return self.send_as(&call, &credentials).await;
        }
        result
    }

    async fn credentials(&self, login: Login) -> Result<RequestAuth, ApiError> {
        let auth = match &self.auth {
            #[cfg(test)]
            Authentication::Fixture => {
                return Ok(RequestAuth {
                    access: "fixture-access".into(),
                    client: None,
                    source: Source::Catalog,
                });
            }
            Authentication::Catalog(session) => return Self::catalog_auth(session).await,
            Authentication::Soloist(auth) => auth,
        };
        match login {
            Login::Account => auth.private(self).await,
            Login::Library => {
                let session = self.fallback().await?.ok_or_else(|| {
                    ApiError::other("Run rspc login --catalog to see who you follow")
                })?;
                Self::catalog_auth(&session).await
            }
            Login::Public | Login::Search => match auth.public(self).await {
                Err(error) if !matches!(error, ApiError::Limited) => match self.fallback().await? {
                    Some(session) => Self::catalog_auth(&session).await,
                    None => Err(error),
                },
                result => result,
            },
        }
    }

    async fn catalog_auth(session: &Session) -> Result<RequestAuth, ApiError> {
        Ok(RequestAuth {
            access: session.login5().auth_token().await?.access_token,
            client: session
                .spclient()
                .client_token()
                .await
                .inspect_err(|error| log::debug!("Spotify client token: {error}"))
                .ok(),
            source: Source::Catalog,
        })
    }

    async fn fallback(&self) -> Result<Option<Session>, ApiError> {
        let mut cache = self.fallback.lock().await;
        if let Some(session) = &cache.session
            && !session.is_invalid()
        {
            return Ok(Some(session.clone()));
        }
        if cache.retry_at.is_some_and(|at| Instant::now() < at) {
            return if cache.failed {
                Err(ApiError::unreachable(
                    "The login for the library could not connect",
                ))
            } else {
                Ok(None)
            };
        }
        cache.failed = true;
        cache.retry_at = Some(Instant::now() + Duration::from_secs(30));
        let session = super::connection::catalog_fallback(&self.username())
            .await
            .map_err(|_| ApiError::unreachable("The login for the library could not connect"))?;
        cache.failed = false;
        cache.retry_at = session
            .is_none()
            .then(|| Instant::now() + Duration::from_secs(30));
        if let Some(old) = std::mem::replace(&mut cache.session, session) {
            old.shutdown();
        }
        Ok(cache.session.clone())
    }

    async fn send_as(&self, call: &Call<'_>, auth: &RequestAuth) -> Result<Vec<u8>, ApiError> {
        let mut request = super::http()
            .request(call.method.clone(), &call.url)
            .bearer_auth(&auth.access)
            .header(reqwest::header::CONTENT_TYPE, call.content_type)
            .header(reqwest::header::ACCEPT, call.content_type)
            .body(call.body.clone());
        if let Some(token) = &auth.client {
            request = request.header("client-token", confidential(token)?);
        }
        if call.login == Login::Search {
            // The search server only answers apps that it knows.
            let app = match auth.source {
                Source::Public => "WebPlayer",
                _ => "Win32_x86_64",
            };
            let version = librespot_core::version::spotify_semantic_version();
            request = request
                .header("app-platform", app)
                .header("spotify-app-version", version);
        }
        self.execute(request).await
    }

    async fn check_cooldown(&self) -> Result<(), ApiError> {
        if self
            .cooldown
            .lock()
            .await
            .is_some_and(|until| Instant::now() < until)
        {
            return Err(ApiError::Limited);
        }
        Ok(())
    }

    pub(super) async fn response(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ApiError> {
        self.check_cooldown().await?;
        REQUESTS.fetch_add(1, Ordering::Relaxed);
        let response = request
            .send()
            .await
            .map_err(|error| ApiError::unreachable(error.without_url()))?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            REFUSED.fetch_add(1, Ordering::Relaxed);
            let delay = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(retry_after)
                .unwrap_or(Duration::from_secs(60))
                .max(Duration::from_secs(1));
            let mut cooldown = self.cooldown.lock().await;
            let now = Instant::now();
            let until = now
                .checked_add(delay)
                .unwrap_or_else(|| now + Duration::from_secs(365 * 24 * 60 * 60));
            *cooldown = Some(cooldown.map_or(until, |previous| previous.max(until)));
        }
        Ok(response)
    }

    async fn execute(&self, request: reqwest::RequestBuilder) -> Result<Vec<u8>, ApiError> {
        let response = self.response(request).await?;
        let status = response.status();
        if !status.is_success() {
            // Never include upstream response bodies: login errors can contain credentials.
            return Err(ApiError::from(status));
        }
        read_body(response, MAX_RESPONSE_BYTES).await
    }
}

// Numbers from Spotify's own list of playback settings.
const CROSSFADE: i32 = 10;
const CROSSFADE_DURATION_MS: i32 = 11;

fn crossfade_seconds(settings: &GetSettingsResponse) -> Option<u8> {
    let value = |id| {
        let field = settings.user_settings.iter().find(|field| field.id == id)?;
        field.value.value.as_ref()
    };
    let Some(field_value::Value::BoolValue(enabled)) = value(CROSSFADE) else {
        return None;
    };
    if !enabled {
        return Some(0);
    }
    match value(CROSSFADE_DURATION_MS) {
        Some(field_value::Value::IntValue(ms)) => u8::try_from(ms.saturating_add(999) / 1000).ok(),
        _ => None,
    }
}

fn crossfade_request(seconds: u8) -> WriteUserSettingValueRequest {
    let field = |id, value| Field {
        id,
        value: Some(FieldValue {
            value: Some(value),
            ..Default::default()
        })
        .into(),
        ..Default::default()
    };
    let mut user_settings = vec![field(CROSSFADE, field_value::Value::BoolValue(seconds > 0))];
    if seconds > 0 {
        user_settings.push(field(
            CROSSFADE_DURATION_MS,
            field_value::Value::IntValue(i32::from(seconds) * 1000),
        ));
    }
    WriteUserSettingValueRequest {
        user_settings,
        ..Default::default()
    }
}

pub(super) fn confidential(value: &str) -> Result<reqwest::header::HeaderValue, ApiError> {
    let mut header = reqwest::header::HeaderValue::from_str(value)
        .map_err(|_| ApiError::other("Invalid Spotify authentication header"))?;
    header.set_sensitive(true);
    Ok(header)
}

pub(super) async fn read_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, ApiError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(ApiError::other("Spotify response exceeds its size limit"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ApiError::unreachable(error.without_url()))?
    {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(ApiError::other("Spotify response exceeds its size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(super) fn retry_after(header: &str) -> Option<Duration> {
    let header = header.trim();
    if let Ok(seconds) = header.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let deadline = chrono::DateTime::parse_from_rfc2822(header).ok()?;
    Some(
        (deadline.with_timezone(&chrono::Utc) - chrono::Utc::now())
            .to_std()
            .unwrap_or(Duration::ZERO),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::PlaylistExclusions,
        spotify::{
            Account,
            reads::{
                AlbumById, ArtistAlbums, FollowedArtists, List, PageOf, Playlists, PublicPlaylists,
                Read, SavedAlbums, Search, SearchFor,
            },
        },
    };
    use anyhow::Context;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn response(reply: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/test", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut read = BufReader::new(&mut socket);
            loop {
                let mut line = String::new();
                assert_ne!(read.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            socket.write_all(reply.as_bytes()).await.unwrap();
        });
        (url, task)
    }

    fn client() -> Client {
        Client::new(Session::new(Default::default(), None))
    }

    #[tokio::test]
    async fn rate_limits_apply_to_all_endpoints() {
        let client = client();
        let (url, server) = response("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 120\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        let error = client
            .execute(super::super::http().post(url))
            .await
            .unwrap_err();
        assert!(matches!(error, ApiError::Limited));
        server.await.unwrap();
        // This address is deliberately unusable. A request during the cooldown
        // must return the rate-limit error before touching the network.
        let error = client
            .execute(super::super::http().get("http://127.0.0.1:1/other"))
            .await
            .unwrap_err();
        assert!(matches!(error, ApiError::Limited));
        assert!(
            client
                .cooldown
                .lock()
                .await
                .unwrap()
                .duration_since(Instant::now())
                > Duration::from_secs(110)
        );
    }

    #[tokio::test]
    async fn playlist_edits_are_not_retried_or_logged() {
        let client = client();
        let (url, server) = response("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 23\r\nConnection: close\r\n\r\nprivate-account-details").await;
        let error = client
            .execute(super::super::http().post(url))
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(matches!(
            error,
            ApiError::Status(StatusCode::SERVICE_UNAVAILABLE)
        ));
        assert!(error.to_string().contains("503"));
        assert!(!error.to_string().contains("private-account-details"));
    }

    #[tokio::test]
    async fn oversized_metadata_is_rejected_before_reading_its_body() {
        let client = client();
        let (url, server) =
            response("HTTP/1.1 200 OK\r\nContent-Length: 33554433\r\nConnection: close\r\n\r\n")
                .await;
        let error = client
            .execute(super::super::http().get(url))
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(matches!(error, ApiError::Other(_)));
    }

    #[tokio::test]
    async fn chunked_responses_respect_the_same_body_limit() {
        let (url, server) = response(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
        )
        .await;
        let reply = super::super::http().get(url).send().await.unwrap();
        let error = read_body(reply, 4).await.unwrap_err();
        server.await.unwrap();
        assert!(matches!(error, ApiError::Other(_)));
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        assert_eq!(retry_after("172800"), Some(Duration::from_secs(172800)));
        let date = (chrono::Utc::now() + chrono::Duration::minutes(5)).to_rfc2822();
        let delay = retry_after(&date).unwrap();
        assert!(delay > Duration::from_secs(298) && delay <= Duration::from_secs(300));
        assert_eq!(retry_after("not a deadline"), None);
    }

    fn first_page<L: List>(list: L) -> PageOf<L> {
        PageOf { list, offset: 0 }
    }
    fn bach() -> Search {
        Search {
            text: "Bach".into(),
            kind: SearchFor::Tracks,
            limit: 1,
        }
    }

    #[tokio::test]
    #[ignore = "requires a saved Spotify login and network; reads catalog only"]
    async fn live_catalog_smoke() -> anyhow::Result<()> {
        super::super::connection::enable();
        let account = Account::spotify(None);
        let rules = PlaylistExclusions::default();
        account.read(&first_page(Playlists), &rules).await?;
        account.read(&first_page(SavedAlbums), &rules).await?;
        account.read(&first_page(FollowedArtists), &rules).await?;
        let found = account.read(&bach(), &rules).await?;
        anyhow::ensure!(!found.tracks.is_empty(), "search did not return tracks");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "uses Soloist's saved pairing and network; no catalog login, playback controls or playlist edits"]
    async fn live_single_login() -> anyhow::Result<()> {
        let auth = SoloistAuth::load()
            .await?
            .ok_or_else(|| anyhow::anyhow!("Soloist needs pairing"))?;
        let client = Client::paired(auth);
        // Deliberately disable the optional catalog fallback. This test must
        // prove the new path works even when old credentials are present.
        client.fallback.lock().await.retry_at = Some(Instant::now() + Duration::from_secs(3600));
        client.prepare().await?;
        let rules = PlaylistExclusions::default();
        first_page(Playlists).send(&client, &rules).await?;
        first_page(SavedAlbums).send(&client, &rules).await?;
        first_page(FollowedArtists).send(&client, &rules).await?;
        let found = bach().send(&client, &rules).await?;
        let song = found.tracks.first().context("search returned no songs")?;
        let album = song.album_id.clone().context("the song has no album")?;
        let album = AlbumById(album).send(&client, &rules).await?;
        anyhow::ensure!(!album.track_uris.is_empty(), "the album has no songs");
        let artist = song.artist_refs[0].id.clone();
        let releases = ArtistAlbums(artist.context("the song has no artist")?);
        let releases = first_page(releases).send(&client, &rules).await?;
        anyhow::ensure!(!releases.items.is_empty(), "the artist has no releases");
        PublicPlaylists(client.username())
            .send(&client, &rules)
            .await?;
        Ok(())
    }

    #[test]
    fn crossfade_requests_use_spotify_s_field_numbers() {
        assert_eq!(
            crossfade_request(6).write_to_bytes().unwrap(),
            [
                10, 6, 8, 10, 18, 2, 16, 1, 10, 7, 8, 11, 18, 3, 24, 0xf0, 0x2e
            ]
        );
        let mut settings = GetSettingsResponse::default();
        assert_eq!(crossfade_seconds(&settings), None);
        settings.user_settings = crossfade_request(6).user_settings;
        assert_eq!(crossfade_seconds(&settings), Some(6));
        settings.user_settings = crossfade_request(0).user_settings;
        assert_eq!(crossfade_seconds(&settings), Some(0));
        // "Off" is written as a value; a missing one would change nothing.
        assert_eq!(
            crossfade_request(0).write_to_bytes().unwrap(),
            [10, 6, 8, 10, 18, 2, 16, 0]
        );
    }

    #[tokio::test]
    #[ignore = "changes the crossfade of the whole Spotify account to RSPC_TEST_CROSSFADE seconds"]
    async fn live_crossfade() -> anyhow::Result<()> {
        let seconds = std::env::var("RSPC_TEST_CROSSFADE")?.parse()?;
        let auth = SoloistAuth::load()
            .await?
            .ok_or_else(|| anyhow::anyhow!("Soloist needs pairing"))?;
        let client = Client::paired(auth);
        client.set_crossfade(seconds).await?;
        anyhow::ensure!(
            client.crossfade().await? == seconds,
            "the setting was not kept"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires matching Soloist and optional catalog credentials; reads followed profiles only"]
    async fn live_optional_catalog_fallback() -> anyhow::Result<()> {
        let auth = SoloistAuth::load()
            .await?
            .ok_or_else(|| anyhow::anyhow!("Soloist needs pairing"))?;
        let client = Client::paired(auth);
        anyhow::ensure!(
            client.fallback().await?.is_some(),
            "No matching optional catalog login"
        );
        super::super::people::following(&client).await?;
        Ok(())
    }
}
