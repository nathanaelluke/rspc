//! Library access for the manual phone-pairing alternative. Normal sign-in uses
//! a catalog session and derives Soloist's authorization through `connect_auth`.
mod public;
mod store;

use super::{
    SOLOIST_CLIENT_ID, TOKEN_URL,
    client::{Client, confidential, read_body},
    protocol::soloist_session as proto,
    request::ApiError,
};
use librespot_core::session::Session;
use protobuf::{Message, MessageField};
use serde::Deserialize;
use std::{
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::Mutex;

const RESPONSE_LIMIT: usize = 1024 * 1024;
const FAILURE_DELAY: Duration = Duration::from_secs(30);
/// A new token refused within this time is not the cause of the failure.
const REPLACE_DELAY: Duration = Duration::from_secs(60);

pub(super) enum Authentication {
    Catalog(Session),
    Soloist(Box<SoloistAuth>),
    /// For a server that a test pretends to be.
    #[cfg(test)]
    Fixture,
}

pub(super) struct RequestAuth {
    pub access: String,
    pub client: Option<String>,
    pub source: Source,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Catalog,
    Soloist,
    /// An anonymous session.
    Public,
}

struct Grant {
    token: String,
    /// Wall-clock time, because `Instant` stands still while a laptop sleeps.
    until: SystemTime,
}
impl Grant {
    fn new(token: String, seconds: u64) -> Self {
        Self {
            token,
            until: SystemTime::now()
                + Duration::from_secs(seconds.min(14 * 24 * 3600).saturating_sub(30)),
        }
    }
    fn fresh(&self) -> bool {
        SystemTime::now() < self.until
    }
}

#[derive(Default)]
struct PrivateState {
    client: Option<Grant>,
    access: Option<Grant>,
    renewed: Option<Instant>,
    retry_at: Option<Instant>,
}

impl PrivateState {
    /// Discard a refused token unless it was already replaced. Returns false for a new
    /// token, which must have been refused for another reason.
    fn discard(&mut self, refused: &str) -> bool {
        if self.access.as_ref().is_some_and(|it| it.token == refused) {
            if self.renewed.is_some_and(|at| at.elapsed() < REPLACE_DELAY) {
                return false;
            }
            self.access = None;
        }
        true
    }
}

pub(super) struct SoloistAuth {
    data: PathBuf,
    username: String,
    version: String,
    private: Mutex<PrivateState>,
    public: public::PublicSession,
}

/// Whether Soloist has a saved account. An unreadable store counts, so that the
/// error reaches the user instead of looking like a missing login.
pub(crate) fn available() -> bool {
    !matches!(cached_username(), Ok(None))
}

pub(super) async fn paired_username() -> anyhow::Result<Option<String>> {
    tokio::task::spawn_blocking(cached_username).await?
}

pub(super) fn cached_username() -> anyhow::Result<Option<String>> {
    store::read_username(&crate::paths::state().join("soloist"))
}

impl SoloistAuth {
    pub async fn load() -> anyhow::Result<Option<Self>> {
        let data = crate::paths::state().join("soloist");
        let source = data.clone();
        let Some(stored) = tokio::task::spawn_blocking(move || store::read(&source)).await?? else {
            return Ok(None);
        };
        let version = crate::soloist::version(&crate::soloist::binary()).await?;
        Ok(Some(Self {
            data,
            username: stored.username,
            version,
            private: Mutex::new(PrivateState::default()),
            public: public::PublicSession::new(),
        }))
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub async fn public(&self, client: &Client) -> Result<RequestAuth, ApiError> {
        Ok(RequestAuth {
            access: self.public.token(client).await?,
            client: None,
            source: Source::Public,
        })
    }

    /// Try another login after Spotify refused one early. `None` if there is none.
    pub async fn replace(
        &self,
        client: &Client,
        refused: &RequestAuth,
    ) -> Result<Option<RequestAuth>, ApiError> {
        match refused.source {
            Source::Catalog => return Ok(None),
            Source::Public => {
                self.public.invalidate(&refused.access).await;
                return self.public(client).await.map(Some);
            }
            Source::Soloist => {}
        }
        if !self.private.lock().await.discard(&refused.access) {
            return Ok(None);
        }
        self.private(client).await.map(Some)
    }

    pub async fn private(&self, http: &Client) -> Result<RequestAuth, ApiError> {
        let mut state = self.private.lock().await;
        if let (Some(access), Some(client)) = (&state.access, &state.client)
            && access.fresh()
            && client.fresh()
        {
            return Ok(RequestAuth {
                access: access.token.clone(),
                client: Some(client.token.clone()),
                source: Source::Soloist,
            });
        }
        if state.retry_at.is_some_and(|at| Instant::now() < at) {
            return Err(ApiError::unreachable(
                "Spotify refused to renew the login; rspc tries again in a moment",
            ));
        }
        state.retry_at = Some(Instant::now() + FAILURE_DELAY);
        let result = self.renew(http, &mut state, TOKEN_URL).await;
        if result.is_ok() {
            state.retry_at = None;
        }
        result
    }

    async fn renew(
        &self,
        http: &Client,
        state: &mut PrivateState,
        endpoint: &str,
    ) -> Result<RequestAuth, ApiError> {
        let data = self.data.clone();
        let stored = tokio::task::spawn_blocking(move || store::read(&data))
            .await
            .map_err(ApiError::unreachable)?
            .map_err(ApiError::other)?
            .ok_or_else(|| ApiError::other("Spotify is not signed in; run rspc login"))?;
        if stored.username != self.username {
            return Err(ApiError::other(
                "The Spotify account changed. Run rspc stop and open rspc again",
            ));
        }
        if !state.client.as_ref().is_some_and(Grant::fresh) {
            state.client = Some(self.client_token(http).await?);
        }
        let client = &state.client.as_ref().unwrap().token;
        let mut nonce = stored.nonce.clone();
        for attempt in 0..2 {
            let request = super::http()
                .post(endpoint)
                .header("client-token", confidential(client)?)
                .header(
                    "User-Agent",
                    format!("Spotify/{} Soloist/0 (Soloist)", self.version),
                )
                .header(
                    "DPoP",
                    confidential(&stored.proof(endpoint, &nonce).map_err(ApiError::other)?)?,
                )
                .form(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", SOLOIST_CLIENT_ID),
                    ("refresh_token", stored.refresh.as_str()),
                ]);
            let response = http.response(request).await?;
            let status = response.status();
            let next_nonce = response
                .headers()
                .get("DPoP-Nonce")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let body = read_body(response, RESPONSE_LIMIT).await?;
            if !status.is_success() {
                let challenge = serde_json::from_slice::<OAuthFailure>(&body)
                    .ok()
                    .is_some_and(|e| e.error == "use_dpop_nonce");
                if challenge
                    && attempt == 0
                    && let Some(value) = next_nonce
                {
                    nonce = value;
                    continue;
                }
                return Err(ApiError::from(status));
            }
            let grant: AccessGrant = serde_json::from_slice(&body)
                .map_err(|_| ApiError::other("Invalid Spotify login renewal response"))?;
            if grant
                .refresh_token
                .as_ref()
                .is_some_and(|value| value != stored.refresh.as_str())
            {
                // Preserve an unexpected rotated grant privately for recovery;
                // never rewrite the running player's credential store.
                let recovery = self.data.with_file_name("soloist-refresh-recovery.json");
                let saved = tokio::task::spawn_blocking(move || {
                    crate::paths::write_private_file_atomic(&recovery, &body)
                })
                .await
                .map_err(|_| ApiError::unreachable("Cannot save the renewed Spotify login"))?;
                saved
                    .map_err(|_| ApiError::unreachable("Cannot save the renewed Spotify login"))?;
                return Err(ApiError::other(
                    "Soloist needs a new login; run rspc login --repair",
                ));
            }
            if grant.access_token.is_empty()
                || !grant.token_type.eq_ignore_ascii_case("bearer")
                || grant.expires_in <= 30
            {
                return Err(ApiError::other("Unsupported Spotify access grant"));
            }
            state.access = Some(Grant::new(grant.access_token.clone(), grant.expires_in));
            state.renewed = Some(Instant::now());
            return Ok(RequestAuth {
                access: grant.access_token,
                client: Some(client.clone()),
                source: Source::Soloist,
            });
        }
        Err(ApiError::other("Spotify refused the login nonce"))
    }

    async fn client_token(&self, http: &Client) -> Result<Grant, ApiError> {
        let data_dir = self.data.clone();
        let (device, key, os_release) = tokio::task::spawn_blocking(move || {
            let bytes = crate::paths::read_private_file(&data_dir.join(".device_id"), 1024)
                .map_err(|_| ApiError::other("Cannot read Soloist device identifier"))?;
            let device = String::from_utf8(bytes.to_vec())
                .map_err(|_| ApiError::other("Cannot read Soloist device identifier"))?;
            let key = crate::soloist::api_key().map_err(ApiError::other)?;
            let os_release = if cfg!(target_os = "linux") {
                std::fs::read_to_string("/proc/sys/kernel/osrelease")
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            } else {
                String::new()
            };
            Ok::<_, ApiError>((device, key, os_release))
        })
        .await
        .map_err(ApiError::other)??;
        let linux = proto::LinuxData {
            system_name: std::env::consts::OS.into(),
            system_release: os_release,
            system_version: std::env::consts::OS.into(),
            hardware: std::env::consts::ARCH.into(),
            ..Default::default()
        };
        let speaker = proto::SpeakerData {
            brand_name: "Soloist".into(),
            model_name: "Soloist".into(),
            sdk_version: self.version.clone(),
            ..Default::default()
        };
        let data = proto::ConnectivityData {
            device_id: device.trim().into(),
            developer_api_key: (*key).clone(),
            platform_specific_data: MessageField::some(proto::PlatformData {
                desktop_linux: MessageField::some(linux),
                ..Default::default()
            }),
            application_specific_data: MessageField::some(proto::ApplicationData {
                core_speaker: MessageField::some(speaker),
                ..Default::default()
            }),
            ..Default::default()
        };
        let request = proto::ClientTokenRequest {
            request_type: 1,
            client_data: MessageField::some(proto::ClientData {
                client_id: SOLOIST_CLIENT_ID.into(),
                client_version: self.version.clone(),
                connectivity_sdk_data: MessageField::some(data),
                ..Default::default()
            }),
            ..Default::default()
        };
        let response = http
            .response(
                super::http()
                    .post("https://clienttoken.spotify.com/v1/clienttoken")
                    .header("Accept", "application/x-protobuf")
                    .header("Content-Type", "application/x-protobuf")
                    .body(request.write_to_bytes()?),
            )
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(ApiError::from(status));
        }
        let response = proto::ClientTokenResponse::parse_from_bytes(
            &read_body(response, RESPONSE_LIMIT).await?,
        )
        .map_err(|_| ApiError::other("Invalid Soloist client-token response"))?;
        let grant = response
            .granted_token
            .as_ref()
            .ok_or_else(|| ApiError::other("Spotify did not grant a Soloist client token"))?;
        let ttl = grant.refresh_after_seconds.min(grant.expires_after_seconds);
        if response.response_type != 1 || grant.token.is_empty() || ttl <= 30 {
            return Err(ApiError::other(
                "Unsupported Soloist client-token challenge",
            ));
        }
        Ok(Grant::new(grant.token.clone(), u64::from(ttl)))
    }
}

#[derive(Deserialize)]
struct OAuthFailure {
    error: String,
}
#[derive(Deserialize)]
struct AccessGrant {
    access_token: String,
    token_type: String,
    expires_in: u64,
    refresh_token: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    fn fixture(data: PathBuf) -> SoloistAuth {
        store::write_fixture(&data).unwrap();
        SoloistAuth {
            data,
            username: "test-user".into(),
            version: "1.0.0".into(),
            private: Mutex::new(PrivateState::default()),
            public: public::PublicSession::new(),
        }
    }

    fn client_grant() -> PrivateState {
        PrivateState {
            client: Some(Grant::new("unit-client-token".into(), 3600)),
            ..Default::default()
        }
    }

    async fn server(
        replies: Vec<(u16, &'static str, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut nonces = Vec::new();
            for (code, headers, body) in replies {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.trim().split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                        if key.eq_ignore_ascii_case("dpop") {
                            let payload = value.trim().split('.').nth(1).unwrap();
                            let claims: serde_json::Value =
                                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap())
                                    .unwrap();
                            nonces.push(claims["nonce"].as_str().unwrap().to_owned());
                        }
                    }
                }
                let mut payload = vec![0; length];
                reader.read_exact(&mut payload).await.unwrap();
                reader.get_mut().write_all(format!("HTTP/1.1 {code} Test\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            nonces
        });
        (endpoint, task)
    }

    #[test]
    fn a_refused_token_is_replaced_once_and_keeps_the_client_token() {
        let mut state = client_grant();
        state.access = Some(Grant::new("current".into(), 3600));
        // Another request has already replaced the refused one.
        assert!(state.discard("previous"));
        assert!(state.access.is_some());
        assert!(state.discard("current"));
        assert!(state.access.is_none() && state.client.is_some());

        state.access = Some(Grant::new("renewed".into(), 3600));
        state.renewed = Some(Instant::now());
        assert!(!state.discard("renewed"));
        assert!(state.access.is_some());
    }

    #[tokio::test]
    async fn nonce_challenge_gets_one_fresh_signed_request() {
        let temp = tempfile::tempdir().unwrap();
        let auth = fixture(temp.path().join("soloist"));
        let http = Client::new(Session::new(Default::default(), None));
        let (endpoint, task) = server(vec![
            (
                400,
                "DPoP-Nonce: server-nonce\r\n",
                r#"{"error":"use_dpop_nonce"}"#,
            ),
            (
                200,
                "",
                r#"{"access_token":"unit-access","token_type":"Bearer","expires_in":3600}"#,
            ),
        ])
        .await;
        let credentials = auth
            .renew(&http, &mut client_grant(), &endpoint)
            .await
            .unwrap();
        assert_eq!(credentials.access, "unit-access");
        assert_eq!(task.await.unwrap(), ["initial-nonce", "server-nonce"]);
    }

    #[tokio::test]
    async fn generic_authentication_failures_are_not_retried() {
        let temp = tempfile::tempdir().unwrap();
        let auth = fixture(temp.path().join("soloist"));
        let http = Client::new(Session::new(Default::default(), None));
        let (endpoint, task) = server(vec![(
            400,
            "DPoP-Nonce: irrelevant\r\n",
            r#"{"error":"invalid_grant"}"#,
        )])
        .await;
        let error = auth
            .renew(&http, &mut client_grant(), &endpoint)
            .await
            .err()
            .unwrap();
        assert!(matches!(
            error,
            ApiError::Status(reqwest::StatusCode::BAD_REQUEST)
        ));
        assert_eq!(task.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unexpected_rotation_keeps_recovery() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let auth = fixture(temp.path().join("soloist"));
        let original = std::fs::read(auth.data.join("cache/dbrts")).unwrap();
        let http = Client::new(Session::new(Default::default(), None));
        let (endpoint, task) = server(vec![(200, "", r#"{"access_token":"unit-access","token_type":"Bearer","expires_in":3600,"refresh_token":"unit-rotated"}"#)]).await;
        let error = auth
            .renew(&http, &mut client_grant(), &endpoint)
            .await
            .err()
            .unwrap();
        assert!(matches!(error, ApiError::Other(_)));
        task.await.unwrap();
        assert_eq!(
            std::fs::read(auth.data.join("cache/dbrts")).unwrap(),
            original
        );
        let recovery = temp.path().join("soloist-refresh-recovery.json");
        assert!(recovery.is_file());
        assert_eq!(
            recovery.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
