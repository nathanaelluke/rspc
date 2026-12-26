//! Approve the user's own app in the browser. Spotify sends the browser back
//! to an address on this computer, so nobody else sees the answer.
use super::account::{self, Approval, oauth};
use anyhow::{Context, Result, bail, ensure};
use oauth2::{
    AuthUrl, AuthorizationCode, CsrfToken, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl,
    RequestTokenError, Scope, TokenResponse,
};
use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// The address that has to be registered for the app. The port may differ.
pub const REDIRECT: &str = "http://127.0.0.1:8987/callback";
const PORT: u16 = 8987;
const SCOPES: [&str; 8] = [
    "user-library-read",
    "user-library-modify",
    "user-follow-read",
    "user-follow-modify",
    "playlist-read-private",
    "playlist-read-collaborative",
    "playlist-modify-private",
    "playlist-modify-public",
];

pub struct Login {
    client_id: String,
    listener: TcpListener,
    redirect: RedirectUrl,
    url: String,
    state: CsrfToken,
    verifier: PkceCodeVerifier,
    token_url: String,
    api: String,
    file: PathBuf,
}

/// The client ID entered last time, if there was one.
pub fn client_id() -> Option<String> {
    Approval::load(&super::file()).map(|approval| approval.client_id)
}
pub fn is_client_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}
/// Go back to the unofficial API. Returns false if it was in use already.
pub fn forget() -> Result<bool> {
    match std::fs::remove_file(super::file()) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub async fn begin(client_id: &str) -> Result<Login> {
    Login::new(client_id, account::TOKEN_URL, super::BASE, super::file()).await
}

impl Login {
    pub(super) async fn new(
        client_id: &str,
        token_url: &str,
        api: &str,
        file: PathBuf,
    ) -> Result<Self> {
        let listener = match TcpListener::bind(("127.0.0.1", PORT)).await {
            Ok(listener) => listener,
            Err(_) => TcpListener::bind(("127.0.0.1", 0)).await?,
        };
        let port = listener.local_addr()?.port();
        let redirect = RedirectUrl::new(format!("http://127.0.0.1:{port}/callback"))?;
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let (url, state) = oauth(client_id, token_url)?
            .set_auth_uri(AuthUrl::new(
                "https://accounts.spotify.com/authorize".into(),
            )?)
            .authorize_url(CsrfToken::new_random)
            .add_scopes(SCOPES.map(|name| Scope::new(name.into())))
            .set_pkce_challenge(challenge)
            .set_redirect_uri(std::borrow::Cow::Borrowed(&redirect))
            .url();
        Ok(Self {
            client_id: client_id.into(),
            listener,
            redirect,
            url: url.into(),
            state,
            verifier,
            token_url: token_url.into(),
            api: api.into(),
            file,
        })
    }
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Wait for the browser, or for the address it ended on if it runs on
    /// another computer. Returns the user who approved.
    pub async fn finish(self, pasted: impl Future<Output = String>) -> Result<String> {
        let code = tokio::select! {
            code = self.answer() => code?,
            address = pasted => self.code(&address)?.context("That address has no approval")?,
        };
        let http = crate::spotify::http();
        let tokens = oauth(&self.client_id, &self.token_url)?
            .exchange_code(AuthorizationCode::new(code))
            .set_pkce_verifier(self.verifier)
            .set_redirect_uri(std::borrow::Cow::Owned(self.redirect))
            .request_async(http)
            .await
            .map_err(|error| match error {
                RequestTokenError::ServerResponse(error) => {
                    anyhow::anyhow!("Spotify refused your app: {error}")
                }
                _ => anyhow::anyhow!("Spotify's sign-in could not be reached"),
            })?;
        let answer = http
            .get(format!("{}/me", self.api))
            .bearer_auth(tokens.access_token().secret())
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = answer.status();
        let bytes = crate::spotify::client::read_body(answer, 1024 * 1024).await?;
        let profile: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        ensure!(
            status.is_success(),
            "Spotify does not let your app read your account ({}): {}",
            status.as_u16(),
            refusal(&profile, &bytes)
        );
        let user = profile["id"]
            .as_str()
            .context("Spotify did not say who approved the app")?;
        if let Some(player) = account::player() {
            ensure!(
                player == user,
                "You approved the app as {user}, but rspc plays as {player}. Switch the account in the browser and try again"
            );
        }
        Approval::new(&self.client_id, user, &tokens)?.save(&self.file)?;
        Ok(user.into())
    }

    async fn answer(&self) -> Result<String> {
        // Browsers open spare connections and leave them silent, so read from
        // all of them at the same time.
        let mut requests = tokio::task::JoinSet::new();
        loop {
            let (mut stream, target) = tokio::select! {
                connection = self.listener.accept() => {
                    let (mut stream, _) = connection?;
                    if requests.len() < 32 {
                        requests.spawn(async move {
                            let target = target(&mut stream);
                            let target = tokio::time::timeout(Duration::from_secs(5), target).await;
                            Some((stream, target.ok()??))
                        });
                    }
                    continue;
                }
                Some(request) = requests.join_next() => match request {
                    Ok(Some(request)) => request,
                    _ => continue,
                },
            };
            let code = self.code(&target);
            let (status, text) = match &code {
                Ok(Some(_)) => ("200 OK", "Approved. You can go back to the terminal."),
                Ok(None) => ("404 Not Found", "Nothing here."),
                Err(_) => ("400 Bad Request", "Not approved. See the terminal."),
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                stream.write_all(reply.as_bytes()).await?;
                stream.shutdown().await
            })
            .await;
            if let Some(code) = code? {
                return Ok(code);
            }
        }
    }

    /// The code in the address that Spotify sent the browser to. `None` if the
    /// request was about something else, such as an icon for the page.
    fn code(&self, address: &str) -> Result<Option<String>> {
        let base = url::Url::parse("http://127.0.0.1")?;
        let Ok(address) = base.join(address.trim()) else {
            return Ok(None);
        };
        if address.path() != "/callback" {
            return Ok(None);
        }
        let find = |name: &str| {
            address
                .query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        // Other pages can also open this address. Only Spotify knows the state.
        if find("state").as_ref() != Some(self.state.secret()) {
            return Ok(None);
        }
        match (find("code"), find("error")) {
            (Some(code), _) if !code.is_empty() => Ok(Some(code)),
            (_, Some(error)) if error == "access_denied" => bail!("You did not approve the app"),
            (_, error) => bail!(
                "Spotify did not approve the app: {}",
                error.unwrap_or_default()
            ),
        }
    }
}

/// The path of a simple HTTP request.
async fn target(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut part = [0; 1024];
    while !head.windows(4).any(|end| end == b"\r\n\r\n") {
        let count = stream.read(&mut part).await.ok()?;
        if count == 0 || head.len() > 16 * 1024 {
            return None;
        }
        head.extend_from_slice(&part[..count]);
    }
    let head = String::from_utf8_lossy(&head);
    let mut words = head.lines().next()?.split(' ');
    (words.next()? == "GET").then(|| words.next().map(str::to_owned))?
}

/// Why Spotify refused. For apps in development it says so in plain text.
fn refusal(profile: &serde_json::Value, body: &[u8]) -> String {
    if let Some(message) = profile["error"]["message"].as_str() {
        return message.into();
    }
    let text = String::from_utf8_lossy(body);
    let text: String = (text.trim().chars())
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    if text.is_empty() {
        "no reason given".into()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_refusal_in_plain_text_reaches_the_user() {
        let refusal = |body: &str| {
            let json = serde_json::from_str(body).unwrap_or_default();
            super::refusal(&json, body.as_bytes())
        };
        assert_eq!(
            refusal("The user may not be registered.\u{1b}\n"),
            "The user may not be registered."
        );
        assert_eq!(
            refusal(r#"{"error": {"message": "Not allowed"}}"#),
            "Not allowed"
        );
        assert_eq!(refusal(""), "no reason given");
    }
}
