//! The user's Spotify account, through librespot and Spotify's internal API.
mod account;
mod catalog;
mod client;
mod collection;
pub mod demo;
pub mod discovery;
pub mod login;
mod people;
mod playlists;
pub mod reads;
mod recent;
pub mod records;
#[cfg(test)]
mod tests;
mod protocol {
    include!(concat!(env!("OUT_DIR"), "/spotify-protocol/mod.rs"));
}

pub use account::{Account, connect, is_signed_out};
pub use client::{ApiError, Client};
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, strum::EnumString, strum::IntoStaticStr)]
#[strum(serialize_all = "lowercase")]
pub enum CollectionEdit {
    Add,
    Remove,
    Toggle,
}
#[derive(Clone, Debug)]
pub enum PlaylistChange {
    Add(Vec<String>),
    /// By position, with the URI that is expected there.
    Remove(Vec<(usize, String)>),
    Move {
        entries: Vec<(usize, String)>,
        to: usize,
    },
    Rename(String),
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
