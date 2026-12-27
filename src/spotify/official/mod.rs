//! Spotify's documented Web API, used once the user has connected an app of
//! their own with `rspc login --official`. Everything it does not offer stays
//! with the unofficial catalog connection.
//!
//! A refused or exhausted request is reported. It is never repeated through
//! the unofficial connection to get around Spotify's limits.
mod account;
mod edits;
pub mod login;
mod reads;
mod records;
mod shelf;
#[cfg(test)]
mod tests;

use super::{
    client::{MAX_RESPONSE_BYTES, read_body, retry_after},
    request::failure,
};
use account::Account;
use anyhow::{Context, Result, ensure};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const BASE: &str = "https://api.spotify.com/v1";
/// Longer waits are reported instead, so that nothing hangs.
const PATIENCE: Duration = Duration::from_secs(5);
const ATTEMPTS: usize = 3;

pub struct Api {
    http: reqwest::Client,
    base: String,
    token_url: String,
    /// The approval, readable only by the user.
    file: PathBuf,
    account: Arc<Mutex<Account>>,
    /// Kinds of requests that Spotify refuses for now, and until when.
    pauses: Mutex<HashMap<String, Pause>>,
    shelves: reads::Shelves,
    writes: Mutex<()>,
}

struct Pause {
    until: Instant,
    quota: bool,
}
impl Pause {
    fn message(&self) -> String {
        let left = self.until.saturating_duration_since(Instant::now());
        let limit = if self.quota {
            "The request quota of your Spotify app is used up"
        } else {
            "Spotify received too many requests"
        };
        format!("{limit}; try again in {}", duration(left))
    }
}

fn duration(left: Duration) -> String {
    let (count, unit) = match left.as_secs() + 1 {
        seconds @ ..=90 => (seconds, "second"),
        seconds @ ..=5400 => (seconds.div_ceil(60), "minute"),
        seconds => (seconds.div_ceil(3600), "hour"),
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

fn file() -> PathBuf {
    crate::paths::state().join("spotify-app.json")
}

fn shared() -> &'static Api {
    static API: OnceLock<Api> = OnceLock::new();
    API.get_or_init(|| Api::new(super::http().clone(), BASE, account::TOKEN_URL, file()))
}

/// The official API, unless it is not set up, its approval has ended or it
/// belongs to a different account than the player.
pub async fn api() -> Option<&'static Api> {
    // Tests must never use the approval of the person running them.
    if cfg!(test) {
        return None;
    }
    shared().usable().await.then(shared)
}

/// Why rspc went back to the unofficial API although the user set this up.
static NOTICE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
pub fn notice() -> Option<String> {
    NOTICE.lock().unwrap().clone()
}
pub fn clear_notice() {
    *NOTICE.lock().unwrap() = None;
}
fn announce(news: &str) {
    log::warn!("{news}");
    // Tests run at the same time and share this.
    if !cfg!(test) {
        *NOTICE.lock().unwrap() = Some(news.into());
    }
}

/// For people who look for a reason: which API serves the library.
pub async fn description() -> &'static str {
    if cfg!(test) {
        return "unofficial";
    }
    shared().description().await
}

impl Api {
    fn new(http: reqwest::Client, base: &str, token_url: &str, file: PathBuf) -> Self {
        Self {
            http,
            base: base.into(),
            token_url: token_url.into(),
            file,
            account: Default::default(),
            pauses: Default::default(),
            shelves: Default::default(),
            writes: Default::default(),
        }
    }

    async fn read(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.call(Method::GET, path, query, None).await
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let kind = kind(&method, path);
        let mut refused = None;
        let mut attempt = 0;
        loop {
            attempt += 1;
            self.check_pause(&kind).await?;
            let token = self.token(refused.as_deref()).await?;
            let mut request = self
                .http
                .request(method.clone(), format!("{}/{path}", self.base))
                .query(query)
                .bearer_auth(&token);
            if let Some(body) = body {
                request = request.json(body);
            } else if method != Method::GET {
                request = request.header(reqwest::header::CONTENT_LENGTH, 0);
            }
            let response = match request.send().await {
                Ok(response) => response,
                // An edit may have arrived even though its answer did not.
                Err(_) if method == Method::GET && attempt < ATTEMPTS => {
                    tokio::time::sleep(Duration::from_millis(200 * attempt as u64)).await;
                    continue;
                }
                Err(error) => {
                    return Err(anyhow::Error::from(error.without_url())
                        .context("Spotify's official API could not be reached"));
                }
            };
            let status = response.status();
            let wait = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| retry_after(value.to_str().ok()?.trim()));
            let bytes = read_body(response, MAX_RESPONSE_BYTES)
                .await
                .context("Spotify's answer could not be read")?;
            if status.is_success() {
                if bytes.iter().all(u8::is_ascii_whitespace) {
                    return Ok(Value::Null);
                }
                return serde_json::from_slice(&bytes)
                    .or_else(|error| {
                        // Some edits answer with something other than JSON.
                        if method == Method::GET {
                            Err(error)
                        } else {
                            Ok(Value::Null)
                        }
                    })
                    .context("Spotify's official API gave an unreadable answer");
            }
            let answer: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            match status {
                StatusCode::UNAUTHORIZED if refused.is_none() => refused = Some(token),
                StatusCode::TOO_MANY_REQUESTS => {
                    let quota = answer["error"]["reason"] == "QUOTA_EXCEEDED";
                    let wait = wait.unwrap_or(Duration::from_secs(if quota { 600 } else { 1 }));
                    if !quota && wait <= PATIENCE && attempt < ATTEMPTS {
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    let pause = Pause {
                        until: Instant::now() + wait.min(Duration::from_secs(7 * 24 * 3600)),
                        quota,
                    };
                    let message = pause.message();
                    // A quota covers some kinds of requests, a rate all of them.
                    let kind = if quota { kind } else { String::new() };
                    let mut pauses = self.pauses.lock().await;
                    if pauses.get(&kind).is_none_or(|old| old.until < pause.until) {
                        pauses.insert(kind, pause);
                    }
                    return Err(if quota {
                        super::request::quota_exceeded(message)
                    } else {
                        failure(status, message)
                    });
                }
                _ if status.is_server_error() && method == Method::GET && attempt < ATTEMPTS => {
                    tokio::time::sleep(Duration::from_millis(200 * attempt as u64)).await;
                }
                _ => {
                    let message = answer["error"]["message"]
                        .as_str()
                        .or(answer["error"].as_str())
                        .unwrap_or("the official API refused the request");
                    return Err(failure(status, message));
                }
            }
        }
    }

    async fn check_pause(&self, kind: &str) -> Result<()> {
        let mut pauses = self.pauses.lock().await;
        pauses.retain(|_, pause| pause.until > Instant::now());
        for kind in [kind, ""] {
            if let Some(pause) = pauses.get(kind) {
                anyhow::bail!(pause.message());
            }
        }
        Ok(())
    }
}

/// Requests that differ only in the item they are about.
fn kind(method: &Method, path: &str) -> String {
    let mut parts: Vec<_> = path.split('/').collect();
    if parts[0] != "me"
        && let Some(id) = parts.get_mut(1)
    {
        *id = "*";
    }
    format!("{method} {}", parts.join("/"))
}

/// IDs become part of an address, so nothing else may pass.
fn checked(id: &str) -> Result<&str> {
    ensure!(
        !id.is_empty() && id.len() <= 64 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()),
        "Invalid Spotify ID"
    );
    Ok(id)
}
