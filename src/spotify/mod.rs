//! Only Spotify session, pairing and catalog protocol code; no application runtime.
mod account;
mod auth;
mod catalog;
pub mod demo;
mod protocol {
    include!(concat!(env!("OUT_DIR"), "/spotify-protocol/mod.rs"));
}
pub(crate) mod client;
pub(crate) mod connect_auth;
pub mod connection;
pub mod login;
mod people;
pub mod reads;
mod recent;
pub mod records;
mod request;

pub use account::Account;
use anyhow::Result;
pub(crate) use catalog::{
    collection::{CollectionEdit, CollectionKind, NOT_LIKABLE},
    discovery as discover,
};
pub(crate) use request::ApiError;
use std::sync::OnceLock;

const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
/// Spotify's desktop app, which librespot signs in as to read the catalog.
const DESKTOP_CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
/// Spotify's Soloist, whose saved login rspc renews when nothing else is signed in.
const SOLOIST_CLIENT_ID: &str = "334d00fed24f4e7b9abbe02ee28e0b5f";

#[derive(Clone, Debug)]
pub enum PlaylistChange {
    Add {
        uris: Vec<String>,
        position: Option<usize>,
    },
    Replace {
        uris: Vec<String>,
    },
    Remove {
        entries: Vec<(usize, String)>,
    },
    Move {
        entries: Vec<(usize, String)>,
        to: usize,
    },
    Clear,
    Rename(String),
}
/// The account's crossfade in seconds.
pub async fn crossfade() -> Result<u8> {
    Ok(connection::current().await?.crossfade().await?)
}
pub async fn set_crossfade(seconds: u8) -> Result<()> {
    Ok(connection::current().await?.set_crossfade(seconds).await?)
}
pub fn http() -> &'static reqwest::Client {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(12))
            .build()
            .unwrap()
    })
}

#[cfg(test)]
pub(crate) mod test_http {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    pub(crate) struct Captured {
        pub request_line: String,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    impl Captured {
        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    pub(crate) struct Reply {
        pub status: u16,
        pub headers: String,
        pub body: Vec<u8>,
    }

    impl Reply {
        pub(crate) fn new(
            status: u16,
            headers: impl Into<String>,
            body: impl Into<Vec<u8>>,
        ) -> Self {
            Self {
                status,
                headers: headers.into(),
                body: body.into(),
            }
        }
    }

    pub(crate) async fn serve(
        path: &str,
        replies: Vec<Reply>,
    ) -> (String, tokio::task::JoinHandle<Vec<Captured>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{path}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut captured = Vec::with_capacity(replies.len());
            for reply in replies {
                let (stream, _) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                assert_ne!(reader.read_line(&mut request_line).await.unwrap(), 0);
                let mut headers = Vec::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.trim().split_once(':') {
                        let key = key.trim().to_owned();
                        let value = value.trim().to_owned();
                        if key.eq_ignore_ascii_case("content-length") {
                            length = value.parse().unwrap();
                        }
                        headers.push((key, value));
                    }
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).await.unwrap();
                captured.push(Captured {
                    request_line,
                    headers,
                    body,
                });
                let head = format!(
                    "HTTP/1.1 {} Test\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
                    reply.status,
                    reply.body.len(),
                    reply.headers
                );
                let stream = reader.get_mut();
                stream.write_all(head.as_bytes()).await.unwrap();
                stream.write_all(&reply.body).await.unwrap();
            }
            captured
        });
        (url, task)
    }

    pub(crate) async fn serve_raw(
        path: &str,
        raw: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{path}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut socket);
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            socket.write_all(raw.as_bytes()).await.unwrap();
        });
        (url, task)
    }
}
