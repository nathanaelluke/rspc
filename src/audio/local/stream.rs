//! Async cancelable HTTP/HTTPS audio streaming with Content-Type probing,
//! `.m3u`/`.pls` playlist resolution, ICY metadata stripping, and live reconnect.
use super::decode::{OpenedSource, probe_source};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use std::{
    io::{self, Read},
    path::Path,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    time::Duration,
};
use symphonia::core::{
    io::{MediaSourceStream, ReadOnlySource},
    probe::Hint,
};
use tokio::task::AbortHandle;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PLAYLIST_BYTES: usize = 64 * 1024;
const MAX_PLAYLIST_DEPTH: usize = 2;
const CHANNEL_CHUNKS: usize = 16;
const MAX_LIVE_RECONNECTS: usize = 3;

static ASYNC_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(build_http_client);

pub(crate) fn build_http_client() -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .user_agent(concat!("rspc/", env!("CARGO_PKG_VERSION")));
    if let Some(proxy_url) = crate::spotify::login::proxy()
        && let Ok(proxy) = reqwest::Proxy::all(proxy_url.as_str())
    {
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .expect("default async HTTP client builds cleanly")
}

/// Map an HTTP `Content-Type` header to a Symphonia container/codec extension hint.
pub(super) fn extension_for_content_type(content_type: &str) -> Option<&'static str> {
    let mime = content_type.split(';').next()?.trim().to_ascii_lowercase();
    match mime.as_str() {
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/aac" | "audio/aacp" | "audio/x-aac" => Some("aac"),
        "audio/ogg" | "application/ogg" | "audio/vorbis" => Some("ogg"),
        "audio/opus" => Some("opus"),
        "audio/flac" | "audio/x-flac" => Some("flac"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => Some("m4a"),
        "audio/webm" => Some("webm"),
        "audio/aiff" | "audio/x-aiff" => Some("aiff"),
        _ => None,
    }
}

fn is_playlist_response(url: &str, content_type: Option<&str>) -> bool {
    if let Some(ct) = content_type {
        let mime = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if matches!(
            mime.as_str(),
            "audio/x-mpegurl"
                | "application/vnd.apple.mpegurl"
                | "application/x-mpegurl"
                | "audio/mpegurl"
                | "audio/x-scpls"
        ) {
            return true;
        }
    }
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            Path::new(u.path())
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| matches!(e.to_ascii_lowercase().as_str(), "m3u" | "m3u8" | "pls"))
        })
        .unwrap_or(false)
}

/// Extract the first `http://` or `https://` media URL from `.m3u`/`.m3u8`/`.pls` text.
pub(super) fn extract_playlist_url(body: &str, base: &str) -> Option<String> {
    let base_url = url::Url::parse(base).ok();
    for raw in body.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with('#')
            || (line.starts_with('[') && line.ends_with(']'))
        {
            continue;
        }
        // `.pls` entries look like `File1=https://...`
        let candidate = if let Some((key, value)) = line.split_once('=') {
            if key.trim().to_ascii_lowercase().starts_with("file") {
                value.trim()
            } else {
                continue;
            }
        } else {
            line
        };
        if candidate.starts_with("http://") || candidate.starts_with("https://") {
            return Some(candidate.to_owned());
        }
        if let Some(ref base) = base_url
            && let Ok(joined) = base.join(candidate)
            && matches!(joined.scheme(), "http" | "https")
        {
            return Some(joined.into());
        }
    }
    None
}

/// Strips interleaved Shoutcast/Icecast ICY metadata blocks (`icy-metaint`) so
/// the audio decoder sees only clean media bytes.
pub(super) struct IcyDemuxer {
    metaint: usize,
    until_meta: usize,
    meta_remaining: usize,
    expect_len_byte: bool,
}

impl IcyDemuxer {
    pub(super) fn new(metaint: usize) -> Self {
        Self {
            metaint,
            until_meta: metaint,
            meta_remaining: 0,
            expect_len_byte: false,
        }
    }

    pub(super) fn push(&mut self, mut input: &[u8]) -> Vec<u8> {
        let mut audio = Vec::with_capacity(input.len());
        while !input.is_empty() {
            if self.expect_len_byte {
                self.meta_remaining = usize::from(input[0]) * 16;
                self.expect_len_byte = false;
                input = &input[1..];
                if self.meta_remaining == 0 {
                    self.until_meta = self.metaint;
                }
            } else if self.meta_remaining > 0 {
                let skip = self.meta_remaining.min(input.len());
                self.meta_remaining -= skip;
                input = &input[skip..];
                if self.meta_remaining == 0 {
                    self.until_meta = self.metaint;
                }
            } else {
                let take = self.until_meta.min(input.len());
                audio.extend_from_slice(&input[..take]);
                self.until_meta -= take;
                input = &input[take..];
                if self.until_meta == 0 {
                    self.expect_len_byte = true;
                }
            }
        }
        audio
    }
}

struct ChannelReader {
    rx: parking_lot::Mutex<std_mpsc::Receiver<io::Result<Bytes>>>,
    buf: Bytes,
    pos: usize,
    stop_flag: Arc<AtomicBool>,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.stop_flag.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "stream cancelled",
                ));
            }
            if self.pos < self.buf.len() {
                let n = (self.buf.len() - self.pos).min(out.len());
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                if self.pos == self.buf.len() {
                    self.buf = Bytes::new();
                    self.pos = 0;
                }
                return Ok(n);
            }
            match self.rx.lock().recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(chunk)) if chunk.is_empty() => continue,
                Ok(Ok(chunk)) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Ok(Err(err)) => return Err(err),
                Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                    if self.stop_flag.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "stream cancelled",
                        ));
                    }
                    return Ok(0);
                }
            }
        }
    }
}

async fn connect_stream(
    client: &reqwest::Client,
    initial_url: &str,
) -> Result<(reqwest::Response, String)> {
    let mut url = initial_url.to_owned();
    for depth in 0..=MAX_PLAYLIST_DEPTH {
        let response = tokio::time::timeout(
            CONNECT_TIMEOUT,
            client.get(&url).header("Icy-MetaData", "1").send(),
        )
        .await
        .with_context(|| format!("timed out connecting to {url}"))?
        .with_context(|| format!("connecting to {url}"))?
        .error_for_status()
        .with_context(|| format!("stream rejected request for {url}"))?;
        let ct = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if depth < MAX_PLAYLIST_DEPTH && is_playlist_response(&url, ct.as_deref()) {
            let mut body = Vec::new();
            let mut resp = response;
            while let Some(chunk) = tokio::time::timeout(READ_TIMEOUT, resp.chunk())
                .await
                .context("timed out reading stream playlist")??
            {
                ensure!(
                    body.len() + chunk.len() <= MAX_PLAYLIST_BYTES,
                    "stream playlist exceeds size limit"
                );
                body.extend_from_slice(&chunk);
            }
            let text = String::from_utf8_lossy(&body);
            let next = extract_playlist_url(&text, &url)
                .with_context(|| format!("no playable stream URL in playlist {url}"))?;
            url = next;
            continue;
        }
        return Ok((response, url));
    }
    bail!("too many nested stream playlists for {initial_url}")
}

async fn pump_response(
    mut response: reqwest::Response,
    metaint: Option<usize>,
    tx: &std_mpsc::SyncSender<io::Result<Bytes>>,
    stop_flag: &AtomicBool,
) -> std::result::Result<(), io::Error> {
    let mut icy = metaint.filter(|&n| n > 0).map(IcyDemuxer::new);
    loop {
        if stop_flag.load(Ordering::Acquire) {
            return Ok(());
        }
        let next = tokio::time::timeout(READ_TIMEOUT, response.chunk())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "HTTP stream read timed out"))?;
        match next {
            Ok(Some(chunk)) => {
                let bytes = match &mut icy {
                    Some(demux) => Bytes::from(demux.push(&chunk)),
                    None => chunk,
                };
                if bytes.is_empty() {
                    continue;
                }
                let tx_send = tx.clone();
                let sent = tokio::task::spawn_blocking(move || tx_send.send(Ok(bytes))).await;
                if !matches!(sent, Ok(Ok(()))) {
                    return Ok(());
                }
            }
            Ok(None) => return Ok(()),
            Err(err) => return Err(io::Error::other(err)),
        }
    }
}

/// Open an HTTP/HTTPS stream asynchronously on `runtime`, returning a Symphonia
/// source fed via a bounded channel and an [`AbortHandle`] that cancels network
/// I/O immediately on stop.
pub(super) fn open_url(
    url: &str,
    stop_flag: Arc<AtomicBool>,
    runtime: &tokio::runtime::Handle,
    client: Option<&reqwest::Client>,
) -> Result<(OpenedSource, AbortHandle)> {
    let http = client.cloned().unwrap_or_else(|| ASYNC_HTTP_CLIENT.clone());
    let (response, resolved_url) = runtime.block_on(connect_stream(&http, url))?;
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let metaint = response
        .headers()
        .get("icy-metaint")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok());
    let is_live = response.content_length().is_none() || metaint.is_some();

    let mut hint = Hint::new();
    if let Ok(parsed) = url::Url::parse(&resolved_url)
        && let Some(ext) = Path::new(parsed.path())
            .extension()
            .and_then(|e| e.to_str())
    {
        hint.with_extension(ext);
    } else if let Some(ext) = content_type.as_deref().and_then(extension_for_content_type) {
        hint.with_extension(ext);
    }

    let (tx, rx) = std_mpsc::sync_channel::<io::Result<Bytes>>(CHANNEL_CHUNKS);
    let task_stop = Arc::clone(&stop_flag);
    let reconnect_url = resolved_url;
    let handle = runtime.spawn(async move {
        let mut current = Some((response, metaint));
        let mut attempts = 0_usize;
        while !task_stop.load(Ordering::Acquire) {
            let (resp, meta) = match current.take() {
                Some(pair) => pair,
                None => match connect_stream(&http, &reconnect_url).await {
                    Ok((resp, _)) => {
                        let m = resp
                            .headers()
                            .get("icy-metaint")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| v.trim().parse::<usize>().ok());
                        (resp, m)
                    }
                    Err(err) => {
                        attempts += 1;
                        if attempts > MAX_LIVE_RECONNECTS {
                            let _ = tx.try_send(Err(io::Error::other(err)));
                            break;
                        }
                        tokio::time::sleep(Duration::from_secs(1 << (attempts - 1))).await;
                        continue;
                    }
                },
            };
            match pump_response(resp, meta, &tx, &task_stop).await {
                Ok(()) if !is_live || task_stop.load(Ordering::Acquire) => break,
                Ok(()) | Err(_) if is_live && attempts < MAX_LIVE_RECONNECTS => {
                    attempts += 1;
                    log::warn!(
                        "live HTTP stream interrupted; reconnecting ({attempts}/{MAX_LIVE_RECONNECTS})"
                    );
                    tokio::time::sleep(Duration::from_secs(1 << (attempts - 1))).await;
                }
                Err(err) => {
                    let _ = tx.try_send(Err(err));
                    break;
                }
                Ok(()) => break,
            }
        }
    });
    let abort = handle.abort_handle();

    let reader = ChannelReader {
        rx: parking_lot::Mutex::new(rx),
        buf: Bytes::new(),
        pos: 0,
        stop_flag,
    };
    let source = ReadOnlySource::new(reader);
    let mss = MediaSourceStream::new(Box::new(source), Default::default());
    match probe_source(hint, mss, false) {
        Ok(opened) => Ok((opened, abort)),
        Err(err) => {
            abort.abort();
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icy_demuxer_strips_metadata_blocks_cleanly() {
        let mut demux = IcyDemuxer::new(4);
        // 4 audio bytes + len byte 1 (16 bytes metadata) + 4 audio bytes + len byte 0 + 2 audio bytes
        let mut wire = Vec::new();
        wire.extend_from_slice(b"ABCD");
        wire.push(1);
        wire.extend_from_slice(b"StreamTitle='X';");
        wire.extend_from_slice(b"EFGH");
        wire.push(0);
        wire.extend_from_slice(b"IJ");
        // Feed in small irregular slices to test state transitions across chunk boundaries.
        let mut out = Vec::new();
        for chunk in wire.chunks(3) {
            out.extend_from_slice(&demux.push(chunk));
        }
        assert_eq!(out, b"ABCDEFGHIJ");
    }

    #[test]
    fn playlist_parser_extracts_m3u_and_pls_urls() {
        let m3u = "#EXTM3U\n#EXTINF:-1,Station\nhttps://stream.example.com/live.aac\n";
        assert_eq!(
            extract_playlist_url(m3u, "https://host/listen.m3u").as_deref(),
            Some("https://stream.example.com/live.aac")
        );
        let pls = "[playlist]\nNumberOfEntries=1\nFile1=http://radio.example.com:8000/stream\nTitle1=Test\n";
        assert_eq!(
            extract_playlist_url(pls, "http://radio.example.com/listen.pls").as_deref(),
            Some("http://radio.example.com:8000/stream")
        );
        assert_eq!(
            extract_playlist_url(
                "live/stream.ogg\n",
                "https://radio.example.com/dir/list.m3u"
            )
            .as_deref(),
            Some("https://radio.example.com/dir/live/stream.ogg")
        );
    }

    #[test]
    fn content_type_maps_common_audio_mimes() {
        assert_eq!(
            extension_for_content_type("audio/mpeg; charset=utf-8"),
            Some("mp3")
        );
        assert_eq!(extension_for_content_type("audio/aacp"), Some("aac"));
        assert_eq!(extension_for_content_type("application/ogg"), Some("ogg"));
        assert_eq!(extension_for_content_type("audio/flac"), Some("flac"));
        assert_eq!(extension_for_content_type("text/html"), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_http_stream_cancels_immediately_on_stop() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Server sends HTTP headers + 16 bytes of WAV header and then stalls forever.
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\n\r\nRIFF\x24\x00\x00\x00WAVEfmt ")
                .await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let handle = tokio::runtime::Handle::current();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let url = format!("http://{addr}/live");
        let task = tokio::task::spawn_blocking(move || open_url(&url, stop_clone, &handle, None));
        tokio::time::sleep(Duration::from_millis(150)).await;
        let t0 = std::time::Instant::now();
        stop.store(true, Ordering::Release);
        // ChannelReader returns Interrupted promptly once stop_flag is set; aborting cancels the read.
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        assert!(t0.elapsed() < Duration::from_secs(2));
        server.abort();
    }
}
