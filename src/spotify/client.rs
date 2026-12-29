//! Requests to Spotify, with the login of librespot's session.
use super::protocol::playback_settings::{GetSettingsRequest, GetSettingsResponse};
use anyhow::{Result, bail};
use librespot_core::session::Session;
use protobuf::Message;
use reqwest::{StatusCode, header};
use serde_json::Value;
use std::{collections::HashMap, time::Duration};
use tokio::sync::Mutex;

pub const PROTOBUF: &str = "application/x-protobuf";
pub const JSON: &str = "application/json";

/// The numbers of two settings of the account.
const CROSSFADE: i32 = 10;
const CROSSFADE_MS: i32 = 11;

/// Why Spotify did not answer a request.
#[derive(Debug)]
pub enum ApiError {
    /// Too many requests. It wants none for this long.
    Limited(Duration),
    Status(StatusCode),
    Unreachable(String),
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Limited(_) => {
                out.write_str("Spotify is limiting requests; try again in a moment")
            }
            Self::Status(status) => write!(out, "Spotify answered with HTTP {status}"),
            Self::Unreachable(reason) => out.write_str(reason),
        }
    }
}
impl std::error::Error for ApiError {}
fn unreachable(reason: impl std::fmt::Display) -> ApiError {
    ApiError::Unreachable(reason.to_string())
}

pub struct Client {
    pub session: Session,
    pub username: String,
    /// Replaces Spotify's servers in tests.
    server: Option<String>,
    pub(super) metadata: super::catalog::Cache,
    pub(super) collections: parking_lot::Mutex<HashMap<&'static str, super::collection::Snapshot>>,
    pub(super) playlists: Mutex<Option<super::playlists::Snapshot>>,
    pub(super) playlist_edits: Mutex<()>,
}

impl Client {
    pub fn new(session: Session) -> Self {
        Self {
            username: session.username(),
            session,
            server: None,
            metadata: Default::default(),
            collections: Default::default(),
            playlists: Default::default(),
            playlist_edits: Default::default(),
        }
    }
    #[cfg(test)]
    pub(super) fn of_server(server: String) -> Self {
        Self {
            server: Some(server),
            username: "fixture-user".into(),
            ..Self::new(Session::new(Default::default(), None))
        }
    }

    /// Read something. This is tried up to three times.
    pub async fn read(&self, path: &str, kind: &str, body: Option<Vec<u8>>) -> Result<Vec<u8>> {
        let mut retries = 0;
        loop {
            let error = match self.send(path, kind, body.clone()).await {
                Ok(reply) => return Ok(reply),
                Err(error) => error,
            };
            let may_work_later = match &error {
                ApiError::Limited(_) => false,
                ApiError::Status(status) => status.is_server_error(),
                ApiError::Unreachable(_) => true,
            };
            if !may_work_later || retries == 2 {
                bail!(error);
            }
            retries += 1;
            tokio::time::sleep(Duration::from_millis(200 * retries)).await;
        }
    }
    pub async fn read_json(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        let body = body.map(serde_json::to_vec).transpose()?;
        Ok(serde_json::from_slice(&self.read(path, JSON, body).await?)?)
    }

    /// How many milliseconds songs overlap on this account.
    pub async fn crossfade(&self) -> Result<u64> {
        let path =
            "/playback-settings/spotify.playbacksettings.PlaybackSettingsService/GetSettings";
        let request = GetSettingsRequest {
            requested_setting_fields: vec![CROSSFADE, CROSSFADE_MS],
            ..Default::default()
        };
        let reply = self.read(path, PROTOBUF, Some(request.write_to_bytes()?));
        let reply = GetSettingsResponse::parse_from_bytes(&reply.await?)?;
        let setting = |id| reply.user_settings.iter().find(|field| field.id == id);
        if !setting(CROSSFADE).is_some_and(|field| field.value.bool_value()) {
            return Ok(0);
        }
        let length = setting(CROSSFADE_MS).map_or(0, |field| field.value.int_value());
        Ok(length.max(0) as u64)
    }

    /// Send a request once. An edit without an answer may still have been made.
    pub async fn send(
        &self,
        path: &str,
        kind: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, ApiError> {
        let (url, login) = match &self.server {
            Some(server) => (format!("{server}{path}"), None),
            None => {
                let api = self.session.spclient();
                let url = if path.starts_with('/') {
                    api.base_url().await.map_err(unreachable)? + path
                } else {
                    path.to_owned()
                };
                let access = self.session.login5().auth_token().await;
                let access = access.map_err(unreachable)?.access_token;
                (url, Some((access, api.client_token().await)))
            }
        };
        let mut request = match body {
            Some(body) => super::http().post(url).body(body),
            None => super::http().get(url),
        };
        request = request
            .header(header::CONTENT_TYPE, kind)
            .header(header::ACCEPT, kind);
        if let Some((access, client)) = login {
            request = request.bearer_auth(access);
            match client {
                Ok(token) => request = request.header("client-token", token),
                Err(error) => log::debug!("Spotify client token: {error}"),
            }
        }
        if !path.starts_with('/') {
            let version = librespot_core::version::spotify_semantic_version();
            request = request
                .header("app-platform", "Win32_x86_64")
                .header("spotify-app-version", version);
        }
        let reply = request.send().await;
        let reply = reply.map_err(|error| unreachable(error.without_url()))?;
        match reply.status() {
            StatusCode::TOO_MANY_REQUESTS => {
                let wait = reply.headers().get(header::RETRY_AFTER);
                let wait = wait.and_then(|value| value.to_str().ok()?.trim().parse().ok());
                Err(ApiError::Limited(Duration::from_secs(
                    wait.unwrap_or(60).clamp(1, 300),
                )))
            }
            // Without the body, which can contain credentials.
            status if !status.is_success() => Err(ApiError::Status(status)),
            _ => {
                let body = reply.bytes().await;
                Ok(body
                    .map_err(|error| unreachable(error.without_url()))?
                    .into())
            }
        }
    }
}
