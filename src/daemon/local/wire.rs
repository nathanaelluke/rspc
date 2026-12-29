//! A connection to MPD.
use super::quote;
use crate::{config::MpdSettings, fields, model::TrackInfo};
use anyhow::{Context, Result, ensure};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream},
    net::{TcpStream, UnixStream},
};

pub(super) trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

pub(super) struct Wire(BufStream<Box<dyn Io>>);

#[derive(Debug, Default)]
pub struct Reply {
    pub text: String,
    pub binary: Vec<u8>,
}
impl Reply {
    pub fn field(&self, name: &str) -> Option<&str> {
        fields::parse(&self.text).find_map(|(key, value)| (key == name).then_some(value))
    }
}

/// MPD's answer to a command that it cannot run. The connection still works.
#[derive(Debug)]
pub(super) struct Refused(String);
impl std::fmt::Display for Refused {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "MPD: {}", self.0)
    }
}
impl std::error::Error for Refused {}

impl Wire {
    pub(super) async fn open(settings: &MpdSettings) -> Result<Self> {
        let address = settings
            .address
            .as_deref()
            .context("no MPD server is configured")?;
        let connect = async {
            let stream: Box<dyn Io> = if address.starts_with('/') {
                Box::new(UnixStream::connect(address).await?)
            } else {
                Box::new(TcpStream::connect(address).await?)
            };
            let mut wire = Self(BufStream::new(stream));
            let mut hello = String::new();
            (&mut wire.0).take(1024).read_line(&mut hello).await?;
            ensure!(
                hello.starts_with("OK MPD "),
                "the server at mpd.address is not MPD"
            );
            Ok(wire)
        };
        let wire = tokio::time::timeout(Duration::from_secs(2), connect).await;
        let mut wire = wire.context("MPD does not answer")??;
        if let Some(password) = &settings.password {
            let command = format!("password {}", quote(password)?);
            wire.run(&[&command])
                .await
                .context("MPD refused the password")?;
        }
        Ok(wire)
    }

    pub(super) async fn run(&mut self, lines: &[&str]) -> Result<Reply> {
        let run = async {
            self.send(lines).await?;
            self.receive().await
        };
        let reply = tokio::time::timeout(Duration::from_secs(12), run).await;
        reply.context("MPD does not answer")?
    }
    pub(super) async fn send(&mut self, lines: &[&str]) -> Result<()> {
        for line in lines {
            self.0.write_all(line.as_bytes()).await?;
            self.0.write_all(b"\n").await?;
        }
        Ok(self.0.flush().await?)
    }
    pub(super) async fn receive(&mut self) -> Result<Reply> {
        let mut reply = Reply::default();
        loop {
            let mut line = Vec::new();
            self.0.read_until(b'\n', &mut line).await?;
            let line = String::from_utf8_lossy(&line);
            let line = line
                .strip_suffix('\n')
                .context("MPD closed the connection")?;
            if line == "OK" {
                return Ok(reply);
            }
            if line.starts_with("ACK ") {
                return Err(Refused(line.to_owned()).into());
            }
            if let Some(length) = line.strip_prefix("binary: ") {
                let length: u32 = length.parse()?;
                (&mut self.0)
                    .take(length.into())
                    .read_to_end(&mut reply.binary)
                    .await?;
                ensure!(
                    self.0.read_u8().await? == b'\n',
                    "MPD sent an incomplete picture"
                );
            } else {
                reply.text += line;
                reply.text.push('\n');
            }
        }
    }
}

/// The songs in a reply.
pub fn songs(text: &str) -> Vec<TrackInfo> {
    let mut songs: Vec<TrackInfo> = Vec::new();
    // Folders and playlists can be between songs.
    let mut in_song = false;
    let number = |value: &str| {
        value
            .split('/')
            .next()
            .and_then(|number| number.parse().ok())
    };
    for (name, value) in fields::parse(text) {
        match name {
            "directory" | "playlist" => in_song = false,
            "file" => {
                in_song = true;
                songs.push(TrackInfo {
                    uri: Some(format!("mpd:{value}")),
                    is_local: value.starts_with("file://") || !value.contains("://"),
                    ..TrackInfo::default()
                });
            }
            _ if !in_song => {}
            _ => {
                let song = songs.last_mut().expect("this belongs to one");
                match name {
                    "Title" if song.name.is_empty() => song.name = value.into(),
                    "Album" if song.album.is_empty() => song.album = value.into(),
                    "Artist" => song.artists.push(value.into()),
                    "AlbumArtist" => song.album_artists.push(value.into()),
                    "Genre" => song.genres.push(value.into()),
                    "duration" => {
                        song.duration_ms = (value.parse().unwrap_or(0.0) * 1000.0) as u64;
                    }
                    "Track" => song.track_number = number(value).unwrap_or(0),
                    "Disc" => song.disc_number = number(value).unwrap_or(0),
                    "Date" if song.release_date.is_none() => song.release_date = Some(value.into()),
                    "Added" => song.added_at = value.parse().ok(),
                    "Title" | "Album" | "Date" | "Time" => {}
                    _ => song.tags.push((name.into(), value.into())),
                }
            }
        }
    }
    for song in &mut songs {
        if song.artists.is_empty() {
            song.artists.extend(song.album_artists.first().cloned());
        }
        if song.name.is_empty() {
            let file = song.uri.as_deref().unwrap_or_default();
            song.name = file.rsplit(['/', ':']).next().unwrap_or(file).into();
        }
    }
    songs
}
