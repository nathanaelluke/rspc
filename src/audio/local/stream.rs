//! Web radio and other audio on the web.
use super::{Control, Source};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use reqwest::Response;
use std::{
    io::{self, Read},
    sync::Arc,
    time::Duration,
};
use symphonia::core::io::ReadOnlySource;
use tokio::{runtime::Handle, sync::mpsc, time::sleep};

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PLAYLIST: usize = 64 * 1024;
const RECONNECTS: u32 = 3;

fn client() -> Result<reqwest::Client> {
    let mut client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(TIMEOUT)
        .user_agent(concat!("rspc/", env!("CARGO_PKG_VERSION")));
    if let Some(proxy) = crate::spotify::login::proxy() {
        client = client.proxy(reqwest::Proxy::all(proxy.as_str())?);
    }
    Ok(client.build()?)
}

fn header<'a>(response: &'a Response, name: &str) -> &'a str {
    let value = response.headers().get(name);
    value.and_then(|value| value.to_str().ok()).unwrap_or("")
}

fn is_playlist(response: &Response) -> bool {
    let kind = header(response, "content-type").to_ascii_lowercase();
    let path = response.url().path().to_ascii_lowercase();
    ["mpegurl", "scpls"].iter().any(|name| kind.contains(name))
        || [".m3u", ".m3u8", ".pls"]
            .iter()
            .any(|end| path.ends_with(end))
}

/// The first address in an M3U or PLS playlist.
fn first_address(playlist: &str, base: &url::Url) -> Option<url::Url> {
    let is_pls = playlist
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("[playlist]");
    playlist.lines().map(str::trim).find_map(|line| {
        let address = if is_pls {
            let (key, address) = line.split_once('=')?;
            key.to_ascii_lowercase()
                .starts_with("file")
                .then_some(address)?
        } else {
            line
        };
        if address.is_empty() || address.starts_with('#') {
            return None;
        }
        let url = base.join(address.trim()).ok()?;
        ["http", "https"].contains(&url.scheme()).then_some(url)
    })
}

/// Connect to a stream, or to the one that a playlist names.
async fn connect(client: &reqwest::Client, url: &str) -> Result<Response> {
    let mut url = url::Url::parse(url)?;
    for _ in 0..3 {
        // Stations then add the names of their songs, and say how often.
        let request = client.get(url.clone()).header("Icy-MetaData", "1");
        let response = tokio::time::timeout(TIMEOUT, request.send()).await;
        let mut response = response
            .context("the station does not answer")??
            .error_for_status()?;
        if !is_playlist(&response) {
            return Ok(response);
        }
        let mut playlist = Vec::new();
        while let Some(part) = response.chunk().await? {
            playlist.extend(part);
            ensure!(
                playlist.len() <= MAX_PLAYLIST,
                "this playlist is unusually long"
            );
        }
        let playlist = String::from_utf8_lossy(&playlist);
        url = first_address(&playlist, response.url()).context("this playlist is empty")?;
    }
    bail!("this playlist only leads to other playlists")
}

/// Removes the names of songs that a station puts between the audio.
struct Names {
    /// Bytes of audio between two names. 0 if there are no names.
    interval: usize,
    audio_left: usize,
    name_left: usize,
}

impl Names {
    fn new(interval: usize) -> Self {
        Self {
            interval,
            audio_left: interval,
            name_left: 0,
        }
    }

    fn remove(&mut self, bytes: Bytes) -> Bytes {
        if self.interval == 0 {
            return bytes;
        }
        let mut bytes = &bytes[..];
        let mut audio = Vec::with_capacity(bytes.len());
        while !bytes.is_empty() {
            if self.name_left > 0 {
                let count = self.name_left.min(bytes.len());
                self.name_left -= count;
                bytes = &bytes[count..];
            } else if self.audio_left == 0 {
                self.name_left = usize::from(bytes[0]) * 16;
                self.audio_left = self.interval;
                bytes = &bytes[1..];
            } else {
                let (now, later) = bytes.split_at(self.audio_left.min(bytes.len()));
                self.audio_left -= now.len();
                audio.extend(now);
                bytes = later;
            }
        }
        audio.into()
    }
}

type Parts = mpsc::Sender<Result<Bytes>>;

/// Download into the channel until the reader is gone or the stream ends.
async fn download(mut response: Response, parts: &Parts) -> Result<()> {
    let interval = header(&response, "icy-metaint").trim().parse().unwrap_or(0);
    let mut names = Names::new(interval);
    while let Some(part) = response.chunk().await? {
        if parts.send(Ok(names.remove(part))).await.is_err() {
            break;
        }
    }
    Ok(())
}

/// A station that stops is connected again a few times.
async fn download_live(client: reqwest::Client, url: String, response: Response, parts: Parts) {
    let is_live =
        response.content_length().is_none() || !header(&response, "icy-metaint").is_empty();
    let mut result = download(response, &parts).await;
    for attempt in 0..RECONNECTS {
        if !is_live || parts.is_closed() {
            break;
        }
        log::warn!("the station stopped, connecting again");
        sleep(Duration::from_secs(1 << attempt)).await;
        result = match connect(&client, &url).await {
            Ok(response) => download(response, &parts).await,
            Err(error) => Err(error),
        };
    }
    if let Err(error) = result {
        let _ = parts.send(Err(error)).await;
    }
}

struct Reader {
    parts: mpsc::Receiver<Result<Bytes>>,
    part: Bytes,
}

impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.part.is_empty() {
            match self.parts.blocking_recv() {
                Some(part) => self.part = part.map_err(io::Error::other)?,
                None => return Ok(0),
            }
        }
        let count = self.part.len().min(out.len());
        out[..count].copy_from_slice(&self.part.split_to(count));
        Ok(count)
    }
}

/// Runs on the decoder's thread. Stopping the song aborts the download, which
/// also ends every wait for it.
pub fn open(url: &str, control: &Arc<Control>, runtime: &Handle) -> Result<Source> {
    let client = client()?;
    let response = runtime.block_on(connect(&client, url))?;
    let (sender, parts) = mpsc::channel(16);
    let download = runtime.spawn(download_live(client, url.to_owned(), response, sender));
    *control.download.lock() = Some(download.abort_handle());
    if control.is_stopped() {
        control.stop();
    }
    let part = Bytes::new();
    Source::open(Box::new(ReadOnlySource::new(Reader { parts, part })), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_songs_are_removed_from_the_audio() {
        let mut stream = b"ABCD\x01StreamTitle='X';EFGH\0IJ".to_vec();
        let mut names = Names::new(4);
        let parts = stream.chunks_mut(3);
        let audio: Vec<_> = parts
            .flat_map(|part| names.remove(Bytes::copy_from_slice(part)))
            .collect();
        assert_eq!(audio, b"ABCDEFGHIJ");
    }

    #[test]
    fn playlists_lead_to_their_first_address() {
        let base = "https://radio.example/dir/list".parse().unwrap();
        for (playlist, expected) in [
            (
                "#EXTM3U\n#EXTINF:-1,Station\nhttps://a.example/live?id=1\n",
                "https://a.example/live?id=1",
            ),
            (
                "[playlist]\nNumberOfEntries=1\nFile1=http://a.example:8000/live\nTitle1=Test\n",
                "http://a.example:8000/live",
            ),
            (
                "live/stream.ogg",
                "https://radio.example/dir/live/stream.ogg",
            ),
        ] {
            let address = first_address(playlist, &base).unwrap();
            assert_eq!(address.as_str(), expected);
        }
        assert_eq!(first_address("#EXTM3U\n", &base), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopping_ends_the_wait_for_a_silent_station() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/live", listener.local_addr().unwrap());
        let control = Arc::new(Control::default());
        let (runtime, song) = (Handle::current(), control.clone());
        let opened = tokio::task::spawn_blocking(move || open(&url, &song, &runtime).is_ok());
        let (mut client, _) = listener.accept().await.unwrap();
        client.read_u8().await.unwrap();
        let start = b"HTTP/1.1 200 OK\r\n\r\nRIFF\x24\0\0\0WAVEfmt ";
        client.write_all(start).await.unwrap();
        while control.download.lock().is_none() {
            sleep(Duration::from_millis(5)).await;
        }
        control.stop();
        let ended = tokio::time::timeout(Duration::from_secs(2), opened).await;
        assert!(!ended.unwrap().unwrap());
    }
}
