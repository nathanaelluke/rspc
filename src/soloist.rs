//! Spotify's official Soloist player, controlled over one persistent local socket.
pub(crate) mod discovery;
mod process;
use crate::{
    config::{Normalization, PlayerSettings},
    model::{ArtistRef, TrackInfo},
    playback::{AudioEvent, AudioUpdate},
};
use anyhow::{Context, Result, bail, ensure};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
    sync::{mpsc, oneshot},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a pause may go unnoticed before Soloist is asked for its state.
const PAUSE_UNCONFIRMED: Duration = Duration::from_millis(400);
/// A player that does nothing for this long has dropped the song it was asked
/// for.
const DROPPED: Duration = Duration::from_secs(2);
/// Spotify puts back the volume it remembers shortly after a player becomes
/// active. Later changes come from someone who wants them.
const VOLUME_REPLACED: Duration = Duration::from_secs(3);
#[derive(Default)]
struct State {
    logged_in: bool,
    active: bool,
    uri: String,
    track: Option<TrackInfo>,
    status: String,
    position: u64,
    at: Option<Instant>,
    speed: f64,
    duration: u64,
    request: u64,
    requested: String,
    confirmed: bool,
    ended: bool,
    finishing: bool,
    manual_pause: bool,
    volume: Option<u8>,
    /// The volume that the player became active with, and until when.
    start_volume: Option<(u8, Instant)>,
    received_auth: bool,
    awaiting_play: bool,
    /// The song was asked for a second time.
    repeated: bool,
    /// What Spotify would play after this song. Nobody chose these.
    recommended: Vec<String>,
    /// How long before its end a song starts to make way for the next one.
    fade: u64,
    /// The song handed over early, so that Spotify can fade into it. Soloist
    /// cannot take it back, so it stays here until it has been played.
    ahead: Option<String>,
    /// Soloist has shown that song in its queue.
    ahead_listed: bool,
    /// Something else waits in Spotify's own queue, for example from a phone.
    others_queued: bool,
    /// Soloist moved on to the song handed over early and is playing it.
    arrived: Option<String>,
    /// The player was not paused when the current request was made.
    audible: bool,
}
impl State {
    /// The volume to set once more because Spotify replaced it with its own.
    fn replaced_volume(&mut self, event: &Value) -> Option<u8> {
        let (wanted, until) = self.start_volume?;
        if Instant::now() >= until {
            self.start_volume = None;
            return None;
        }
        if event["type"] != "volume_changed" || event["volume"] == wanted {
            return None;
        }
        self.start_volume = None;
        Some(wanted)
    }

    fn volume_event(&mut self, snapshot: &Value) -> Option<AudioEvent> {
        let value = snapshot["volume"].as_u64()?.min(100) as u8;
        self.volume = Some(value);
        Some(AudioEvent::Volume {
            value,
            observed_at: Instant::now(),
        })
    }

    fn position(&self) -> u64 {
        self.position.saturating_add(self.at.map_or(0, |at| {
            (at.elapsed().as_millis() as f64 * self.speed.max(0.0)) as u64
        }))
    }
    fn reserve(&mut self, uri: &str, request: u64) {
        self.audible = match self.status.as_str() {
            "loading" => self.audible,
            status => matches!(status, "playing" | "buffering"),
        };
        self.request = request;
        self.requested = uri.into();
        self.confirmed = false;
        self.ended = false;
        self.finishing = false;
        self.manual_pause = false;
        self.position = 0;
        self.at = Some(Instant::now());
        self.speed = 0.0;
        self.status = "loading".into();
        self.repeated = false;
        if self.arrived.is_none() {
            self.recommended.clear();
        }
    }
    /// A song ended because Soloist went on by itself.
    fn hand_over(&mut self, out: &mut Vec<AudioEvent>) {
        self.ended = true;
        self.finishing = true;
        out.push(AudioEvent::Ended {
            request: self.request,
        });
    }
    /// Keep track of the song handed over early.
    fn queue_event(&mut self, upcoming: &[Value], out: &mut Vec<AudioEvent>) {
        let uris = |source: &'static str| {
            upcoming
                .iter()
                .filter(move |next| next["source"] == source)
                .filter_map(|next| next["item"]["uri"].as_str())
        };
        self.recommended = uris("autoplay").map(str::to_owned).collect();
        let listed = uris("queue").any(|uri| self.ahead.as_deref() == Some(uri));
        self.others_queued = uris("queue").count() > usize::from(listed);
        if listed {
            self.ahead_listed = true;
        } else if std::mem::take(&mut self.ahead_listed) {
            let started = self.ahead.take();
            // A song that follows itself changes nothing but the queue.
            if self.confirmed && !self.ended && started.as_ref() == Some(&self.uri) {
                self.arrived = started;
                self.hand_over(out);
            }
        }
    }
    /// The player stopped instead of loading the song. This happens when its
    /// last song ends at the same moment.
    fn dropped(&self) -> bool {
        self.request != 0
            && !(self.confirmed || self.ended || self.awaiting_play || self.manual_pause)
            && matches!(self.status.as_str(), "idle" | "paused")
            && self.at.is_some_and(|at| at.elapsed() >= DROPPED)
    }
    fn set_active(&mut self, active: bool) {
        self.active = active;
        if !active && self.confirmed && !self.ended && !self.awaiting_play {
            // The daemon releases this request when Connect moves away. A later
            // snapshot must establish ownership again, even for the same URI.
            self.follow_external();
        }
    }
    fn event(&mut self, v: &Value) -> Vec<AudioEvent> {
        let mut out = Vec::new();
        let kind = v["type"].as_str().unwrap_or("");
        if kind == "auth_state" {
            self.received_auth = true;
            self.logged_in = v["logged_in"].as_bool().unwrap_or(false);
            self.set_active(v["is_active"].as_bool().unwrap_or(false));
            if self.logged_in {
                out.push(AudioEvent::Authenticated);
            }
            if !self.active {
                out.push(AudioEvent::Inactive);
            }
            return out;
        }
        if kind == "volume_changed" {
            out.extend(self.volume_event(v));
            return out;
        }
        if kind == "queue_changed" {
            let upcoming = v["upcoming"].as_array().map_or(&[][..], Vec::as_slice);
            self.queue_event(upcoming, &mut out);
            return out;
        }
        if (kind == "device_changed" || kind == "playback_state")
            && let Some(active) = v["is_active"].as_bool()
        {
            self.set_active(active);
            if !active {
                out.push(AudioEvent::Inactive);
            }
        }
        // Configuration/activation can replay the restored Spotify context.
        // Those snapshots do not acknowledge the track the queue selected.
        if self.awaiting_play {
            return out;
        }
        let observe_volume = kind == "playback_state"
            && (self.request == 0
                || self.confirmed
                || v["item"]["uri"].as_str() == Some(self.requested.as_str()));
        let old_position = self.position();
        let old_duration = self.duration;
        let mut track_changed = false;
        if (kind == "playback_state" || kind == "track_changed")
            && let Some(uri) = v["item"]["uri"].as_str().filter(|uri| !uri.is_empty())
        {
            // A delayed snapshot for the old track must not replace a new
            // queue selection while its play command is still loading.
            if self.request != 0 && !self.confirmed && !self.ended && uri != self.requested {
                return out;
            }
            track_changed = uri != self.uri;
            let handed_over = track_changed && self.ahead.as_deref() == Some(uri);
            if track_changed {
                self.arrived = None;
            }
            if handed_over {
                self.ahead = None;
                self.ahead_listed = false;
            }
            if track_changed && self.confirmed && !self.ended && self.request != 0 {
                // The position may be out of date, for example after seeking.
                let margin = (old_duration / 10)
                    .min(2000)
                    .max(self.fade.saturating_add(2000 * u64::from(self.fade > 0)));
                let near_end =
                    old_duration > 0 && old_position.saturating_add(margin) >= old_duration;
                if handed_over {
                    self.arrived = Some(uri.to_owned());
                }
                if handed_over || near_end || self.recommended.iter().any(|next| next == uri) {
                    self.hand_over(&mut out);
                } else {
                    self.ended = true;
                    self.follow_external();
                }
            } else if track_changed && self.ended && !self.finishing {
                self.follow_external();
            }
            self.uri = uri.to_owned();
            self.track = track_from_entity(&v["item"]);
            if let Some(duration) = v["item"]["decorations"]["playback"]["duration_ms"]
                .as_u64()
                .filter(|n| *n > 0)
            {
                self.duration = duration;
            } else if track_changed && uri != self.requested {
                self.duration = 0;
            }
            if uri == self.requested && self.request != 0 {
                self.confirmed = true;
            }
            if track_changed {
                self.position = 0;
                self.at = Some(Instant::now());
            }
        }
        if let Some(position) = v["position"].as_object() {
            self.position = position
                .get("position_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.speed = position.get("speed").and_then(Value::as_f64).unwrap_or(0.0);
            let timestamp = position
                .get("timestamp_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
            let lag = now.saturating_sub(timestamp);
            if timestamp != 0 && lag < 86_400_000 {
                self.position = self
                    .position
                    .saturating_add((lag as f64 * self.speed.max(0.0)) as u64);
            }
            self.at = Some(Instant::now());
            if !self.ended && (self.confirmed || (self.request == 0 && self.active)) {
                out.push(AudioEvent::Position {
                    request: self.request,
                    position: self.position,
                });
            }
        }
        if let Some(status) = v["status"].as_str() {
            if self.ended && !self.finishing && self.status == "paused" && status == "playing" {
                // Playback resumed from Spotify after an MPD stop.
                self.follow_external();
            }
            // Only an end makes the player idle. It may come early after a seek.
            let close = match status {
                "idle" => (old_duration / 10).clamp(250, 10_000),
                "paused" if !self.manual_pause => 250,
                _ => 0,
            };
            if self.confirmed
                && !self.ended
                && close > 0
                && old_duration > 0
                && old_position.saturating_add(close) >= old_duration
            {
                self.hand_over(&mut out);
            }
            if v.get("position").is_none() {
                if !track_changed {
                    self.position = old_position;
                }
                self.at = Some(Instant::now());
                if status == "playing" {
                    self.speed = 1.0;
                }
            }
            // A natural end may be followed by Spotify recommendation events
            // before the daemon loads its next queue entry or pauses at the end.
            // Only a confirmed pause completes that handoff.
            if self.finishing && self.manual_pause && matches!(status, "paused" | "idle") {
                self.finishing = false;
            }
            self.status = status.into();
            if status != "playing" {
                self.speed = 0.0;
            }
        }
        if self.confirmed
            && !self.ended
            && self.active
            && (kind == "playback_state" || kind == "playback_changed" || kind == "track_changed")
        {
            out.push(AudioEvent::State {
                request: self.request,
                position: self.position(),
                playing: self.status == "playing",
            });
        } else if self.request == 0
            && !self.ended
            && self.active
            && matches!(
                kind,
                "playback_state" | "playback_changed" | "track_changed"
            )
            && let Some(track) = &self.track
        {
            out.push(AudioEvent::ExternalState {
                track: track.clone(),
                position: self.position(),
                playing: self.status == "playing",
                stopped: self.status == "idle",
            });
        }
        if observe_volume && let Some(update) = self.volume_event(v) {
            if matches!(out.last(), Some(AudioEvent::ExternalState { .. })) {
                out.push(update);
            } else {
                out.insert(0, update);
            }
        }
        out
    }
    fn follow_external(&mut self) {
        self.request = 0;
        self.requested.clear();
        self.confirmed = false;
        self.ended = false;
        self.finishing = false;
        self.manual_pause = false;
        self.arrived = None;
    }
}
fn track_from_entity(entity: &Value) -> Option<TrackInfo> {
    let uri = entity["uri"].as_str()?;
    if !uri.starts_with("spotify:track:") && !uri.starts_with("spotify:episode:") {
        return None;
    }
    let d = &entity["decorations"];
    let parent = &d["parent"]["entity"];
    let artist_refs: Vec<_> = d["creators"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|creator| {
            let creator = &creator["entity"];
            ArtistRef {
                id: creator["uri"]
                    .as_str()
                    .and_then(|u| u.strip_prefix("spotify:artist:"))
                    .map(str::to_owned),
                name: creator["decorations"]["identity"]["name"]
                    .as_str()
                    .unwrap_or("Unknown")
                    .into(),
            }
        })
        .collect();
    Some(TrackInfo {
        uri: Some(uri.into()),
        id: uri.strip_prefix("spotify:track:").map(str::to_owned),
        name: d["identity"]["name"].as_str().unwrap_or(uri).into(),
        artists: artist_refs.iter().map(|a| a.name.clone()).collect(),
        album_artists: parent["decorations"]["creators"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| {
                a["entity"]["decorations"]["identity"]["name"]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect(),
        artist_refs,
        album: parent["decorations"]["identity"]["name"]
            .as_str()
            .unwrap_or_default()
            .into(),
        album_id: parent["uri"]
            .as_str()
            .and_then(|u| u.strip_prefix("spotify:album:"))
            .map(str::to_owned),
        duration_ms: d["playback"]["duration_ms"].as_u64().unwrap_or(0),
        image_url: d["visual_identity"]["cover"]
            .as_array()
            .and_then(|covers| {
                covers
                    .iter()
                    .find(|c| c["size"] == "large")
                    .or_else(|| covers.first())
            })
            .and_then(|cover| cover["url"].as_str())
            .map(str::to_owned),
        explicit: d["playback"]["content_ratings"]
            .as_array()
            .is_some_and(|ratings| ratings.iter().any(|r| r == "explicit")),
        ..TrackInfo::default()
    })
}
fn frame(value: &Value) -> Message {
    Message::Text(value.to_string().into())
}
struct Request {
    value: Value,
    deadline: Instant,
    done: oneshot::Sender<Result<()>>,
}
pub struct Soloist {
    tx: mpsc::Sender<Request>,
    state: Arc<Mutex<State>>,
    closed: Arc<AtomicBool>,
    request: AtomicU64,
    configured: AtomicBool,
    child: Mutex<Option<Child>>,
    events: tokio::task::JoinHandle<()>,
}
pub fn binary() -> PathBuf {
    find_binary(
        std::env::var_os("RSPC_SOLOIST_PATH"),
        std::env::var_os("PATH"),
        std::env::current_exe().ok().as_deref(),
        &crate::paths::state(),
    )
}

fn find_binary(
    explicit: Option<std::ffi::OsString>,
    search: Option<std::ffi::OsString>,
    launcher: Option<&Path>,
    state: &Path,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    if let Some(path) = explicit {
        return PathBuf::from(path);
    }
    let executable = |path: &PathBuf| {
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    // Prefer the package manager's player so upgrades replace legacy installs.
    // An explicit override remains authoritative, including when it is invalid.
    if let Some(path) = search.and_then(|path| {
        std::env::split_paths(&path)
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join("soloist"))
            .find(executable)
    }) {
        return path;
    }
    let launcher_dir = launcher.and_then(Path::parent);
    let homebrew_prefix = launcher_dir
        .and_then(|dir| dir.ancestors().find(|parent| parent.ends_with("Caskroom")))
        .and_then(Path::parent);
    let candidates = [
        launcher_dir.map(|dir| dir.join("soloist")),
        homebrew_prefix.map(|prefix| prefix.join("bin/soloist")),
        Some(state.join("soloist-bin/soloist")),
        Some(state.join("soloist-package/bin/soloist")),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(executable)
        .unwrap_or_else(|| state.join("soloist-bin/soloist"))
}
/// The installed player's version, as it is reported to Spotify.
pub(crate) async fn version(executable: &Path) -> Result<String> {
    let output = tokio::time::timeout(
        COMMAND_TIMEOUT,
        Command::new(executable)
            .arg("--version")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("Soloist did not report its version")??;
    ensure!(output.status.success(), "Cannot query Soloist's version");
    parse_version(std::str::from_utf8(&output.stdout)?)
        .context("Cannot identify the installed Soloist version")
}
fn parse_version(text: &str) -> Option<String> {
    regex::Regex::new(r"(?i)soloist\s+(\d+(?:\.\d+){2,3})")
        .expect("valid version pattern")
        .captures(text)
        .map(|found| found[1].to_owned())
}
/// Soloist 1.4 added a way to receive the key on standard input.
fn accepts_private_key(version: &str) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    let part = |value: Option<Option<u32>>| value.flatten().unwrap_or(0);
    (part(parts.next()), part(parts.next())) >= (1, 4)
}
/// Hand the key to Soloist without putting it on a command line, where every
/// user of this computer could read it. Soloist keeps it in its data directory.
async fn store_key(executable: &Path, data: &Path, key: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    check_api_key(key)?;
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        let mut child = Command::new(executable)
            .arg("setup-api-key")
            .arg("-D")
            .arg(data)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut input = child.stdin.take().context("Soloist has no input")?;
        input.write_all(format!("{key}\n").as_bytes()).await?;
        drop(input);
        Ok::<_, anyhow::Error>(child.wait().await?)
    })
    .await
    .context("Soloist did not finish saving the API key")??;
    ensure!(
        result.success(),
        "Soloist could not save the API key ({result})"
    );
    Ok(())
}
fn key_file() -> PathBuf {
    crate::paths::xdg("XDG_CONFIG_HOME", ".config").join("rspc/soloist-api-key")
}
pub(crate) fn api_key() -> Result<String> {
    let key = match std::env::var("RSPC_SOLOIST_API_KEY") {
        Ok(key) => key,
        Err(_) => read_key(&key_file())?,
    };
    ensure!(
        !key.trim().is_empty(),
        "Soloist API key is empty; run rspc login to add it"
    );
    Ok(key.trim().into())
}
/// The choices from the config, the way Soloist takes them.
fn arguments(options: &PlayerSettings) -> Vec<String> {
    let mut list = vec!["-n".into(), options.device_name.clone()];
    list.extend(["-z".into(), options.cache_size_mb.to_string()]);
    if let Some(device) = &options.audio_device {
        list.extend(["-d".into(), device.clone()]);
    }
    if options.exclusive_output {
        list.push("-e".into());
    }
    if let Some(level) = options.normalization {
        let level = match level {
            Normalization::Off => "off",
            Normalization::Quiet => "quiet",
            Normalization::Normal => "normal",
            Normalization::Loud => "loud",
        };
        list.extend(["--volume-normalization".into(), level.into()]);
    }
    list
}
fn read_key(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bail!("Soloist API key missing; run rspc login to add it")
        }
        key => {
            key.with_context(|| format!("Cannot read the Soloist API key in {}", path.display()))
        }
    }
}
/// Reject text that cannot be a key. Spotify checks the key itself at login.
pub(crate) fn check_api_key(key: &str) -> Result<()> {
    ensure!(
        key.len() <= 4096 && !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic()),
        "That does not look like a Soloist API key; copy the whole key and try again"
    );
    Ok(())
}
/// Save the user's own key where only they can read it.
pub(crate) fn save_api_key(key: &str) -> Result<()> {
    check_api_key(key)?;
    crate::paths::write_private_file_atomic(&key_file(), format!("{key}\n").as_bytes())
}

impl Soloist {
    pub(crate) async fn authenticate(
        &self,
        session: &librespot_core::session::Session,
    ) -> Result<()> {
        let pid = self
            .child
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Child::id)
            .context("Soloist is not running")?;
        let port = tokio::task::spawn_blocking(move || discovery::port(pid)).await??;
        let device =
            tokio::fs::read_to_string(crate::paths::state().join("soloist/.device_id")).await?;
        crate::spotify::connect_auth::authorize(session, port, device.trim(), self.logged_in())
            .await?;
        let deadline = Instant::now() + Duration::from_secs(15);
        while !self.logged_in() {
            ensure!(
                !self.invalid() && Instant::now() < deadline,
                "Soloist did not complete Spotify authorization; see soloist.log"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    pub async fn connect(
        epoch: u64,
        options: &PlayerSettings,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Self> {
        let executable = binary();
        ensure!(
            executable.is_file(),
            "Soloist is missing; install spotify-soloist-bin (AUR), spotify-soloist (Homebrew cask), or use the rspc Nix package. See README.md for source installs."
        );
        let key = api_key()?;
        let data = crate::paths::state().join("soloist");
        let cache = crate::paths::cache().join("soloist");
        crate::paths::ensure_private_dir(&data)?;
        crate::paths::ensure_private_dir(&cache)?;
        {
            let data = data.clone();
            tokio::task::spawn_blocking(move || process::stop_orphan(&data)).await?;
        }
        let private_key = accepts_private_key(&version(&executable).await?);
        if private_key {
            store_key(&executable, &data, &key).await?;
        } else {
            log::warn!(
                "this Soloist only takes its API key on the command line, where other users of this computer can see it; update Soloist to 1.4 or later"
            );
        }
        use std::os::unix::fs::OpenOptionsExt;
        let log_path = crate::paths::state().join("soloist.log");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&log_path)?;
        let mut command = Command::new(executable);
        command.args(arguments(options));
        if !private_key {
            command.arg("-k").arg(key);
        }
        command
            .arg("-D")
            .arg(&data)
            .arg("-C")
            .arg(cache)
            .args(["-w", "127.0.0.1:0"])
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true);
        let mut child = process::start(command).await.context("starting Soloist")?;
        let id = child.id().context("Soloist has no process id")?;
        if let Err(error) = process::record(&data, id) {
            log::warn!("could not record the player's process: {error:#}");
        }
        let id = id.to_string();
        let start = Instant::now();
        let (endpoint, socket) = loop {
            if let Some(status) = child.try_wait()? {
                if status.code() == Some(10) {
                    bail!(
                        "This Soloist build has expired. Update spotify-soloist and restart rspc. Your key and pairing can stay."
                    );
                }
                bail!(
                    "Soloist exited with {status}; check {} (exit 10 means update required)",
                    log_path.display()
                );
            }
            let owner = tokio::fs::read_to_string(data.join("soloist.pid"))
                .await
                .unwrap_or_default();
            if owner.trim() == id
                && let Ok(port) = tokio::fs::read_to_string(data.join("ws.port")).await
                && let Ok(port) = port.trim().parse::<u16>()
            {
                // The PID can change before the port file or listener is ready.
                let endpoint = format!("ws://127.0.0.1:{port}");
                if let Ok(Ok((socket, _))) = tokio::time::timeout(
                    Duration::from_secs(1),
                    tokio_tungstenite::connect_async(&endpoint),
                )
                .await
                {
                    break (endpoint, socket);
                }
            }
            ensure!(
                start.elapsed() < Duration::from_secs(12),
                "Soloist local API did not become ready; see soloist.log"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let soloist = Self::from_socket(epoch, socket, Some(endpoint), Some(child), tx);
        let start = Instant::now();
        while !soloist.state.lock().unwrap().received_auth {
            ensure!(
                start.elapsed() < Duration::from_secs(2),
                "Soloist did not send its initial authentication state"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The first auth event can precede restoration of a saved session.
        // Pairing still needs an unauthenticated receiver when no store exists.
        if crate::spotify::login::audio_available() {
            soloist.wait_for_restored_login().await;
        }
        Ok(soloist)
    }
    async fn wait_for_restored_login(&self) {
        let started = Instant::now();
        while !self.logged_in() && !self.invalid() && started.elapsed() < COMMAND_TIMEOUT {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    fn from_socket(
        epoch: u64,
        socket: Socket,
        endpoint: Option<String>,
        child: Option<Child>,
        events: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let closed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(32);
        let task = tokio::spawn(Self::pump(
            epoch,
            socket,
            endpoint,
            rx,
            Arc::clone(&state),
            Arc::clone(&closed),
            events,
        ));
        Self {
            tx,
            state,
            closed,
            request: AtomicU64::new(0),
            configured: AtomicBool::new(false),
            child: Mutex::new(child),
            events: task,
        }
    }
    #[cfg(test)]
    pub(crate) fn test_connection(socket: Socket, tx: mpsc::UnboundedSender<AudioUpdate>) -> Self {
        Self::from_socket(1, socket, None, None, tx)
    }
    async fn pump(
        epoch: u64,
        mut socket: Socket,
        endpoint: Option<String>,
        mut rx: mpsc::Receiver<Request>,
        state: Arc<Mutex<State>>,
        closed: Arc<AtomicBool>,
        events: mpsc::UnboundedSender<AudioUpdate>,
    ) {
        let mut pending: VecDeque<Request> = VecDeque::new();
        let mut check = tokio::time::interval(Duration::from_secs(1));
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let deadline = pending.iter().map(|request| request.deadline).min();
            let failure = tokio::select! {
                request = rx.recv() => {
                    let Some(request) = request else { break };
                    if request.done.is_closed() || request.deadline <= Instant::now() {
                        let _ = request.done.send(Err(anyhow::anyhow!("Soloist command expired before dispatch")));
                        continue;
                    }
                    match tokio::time::timeout_at(request.deadline.into(), socket.send(frame(&request.value))).await {
                        Ok(Ok(())) => {
                            // Its answer is a snapshot instead of a result.
                            if request.value["command"] == "get_state" {
                                let _ = request.done.send(Ok(()));
                            } else {
                                pending.push_back(request);
                            }
                            None
                        }
                        _ => {
                            let reason = "Soloist command could not be sent";
                            let _ = request.done.send(Err(anyhow::anyhow!(reason)));
                            Some(reason)
                        }
                    }
                }
                message = socket.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let mut failure = None;
                        if let Ok(value) = serde_json::from_str::<Value>(&text) {
                            match value["type"].as_str() {
                                Some("command_result") => {
                                    let command = value["command"].as_str();
                                    let index = pending.iter().position(|request| request.value["command"].as_str() == command);
                                    if let Some(request) = index.and_then(|index| pending.remove(index)) {
                                        let _ = request.done.send(Ok(()));
                                    }
                                }
                                Some("error") => {
                                    let message = value["message"].as_str().unwrap_or("command failed");
                                    if let Some(request) = pending.pop_front() {
                                        let _ = request.done.send(Err(anyhow::anyhow!("Soloist: {message}")));
                                    } else {
                                        let _ = events.send(AudioUpdate::spotify(epoch, AudioEvent::Error(message.into())));
                                    }
                                }
                                _ => {
                                    let refresh = (value["type"] == "auth_state" && value["logged_in"] == true)
                                        || (value["type"] == "device_changed" && value["is_active"] == true);
                                    let (updates, replaced) = {
                                        let mut state = state.lock().unwrap();
                                        match state.replaced_volume(&value) {
                                            Some(volume) => (Vec::new(), Some(volume)),
                                            None => (state.event(&value), None),
                                        }
                                    };
                                    for update in updates {
                                        let _ = events.send(AudioUpdate::spotify(epoch, update));
                                    }
                                    if let Some(volume) = replaced
                                        && Self::write(&mut socket, "set_volume", json!({"volume":volume})).await.is_err()
                                    {
                                        failure = Some("Soloist volume could not be restored");
                                    }
                                    // Granular login/device events may omit track metadata.
                                    if refresh && Self::request_state(&mut socket).await.is_err() {
                                        failure = Some("Soloist state refresh failed");
                                    }
                                }
                            }
                        }
                        failure
                    }
                    Some(Ok(Message::Ping(data))) => {
                        match tokio::time::timeout(COMMAND_TIMEOUT, socket.send(Message::Pong(data))).await {
                            Ok(Ok(())) => None,
                            _ => Some("Soloist ping response failed"),
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => Some("Soloist disconnected"),
                    _ => None,
                },
                _ = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                        None => std::future::pending().await,
                    }
                } => Some("Soloist did not acknowledge command"),
                _ = check.tick() => {
                    let near_end = {
                        let state = state.lock().unwrap();
                        state.logged_in && state.active && state.confirmed && !state.ended
                            && state.duration > 0 && state.position().saturating_add(1000) >= state.duration
                    };
                    if near_end && Self::request_state(&mut socket).await.is_err() {
                        Some("Soloist state refresh failed")
                    } else {
                        None
                    }
                }
            };
            let Some(reason) = failure else { continue };
            // Results identify only the command name. Once an acknowledgement is
            // late, reconnect before accepting another result for that command.
            for request in pending.drain(..) {
                let _ = request
                    .done
                    .send(Err(anyhow::anyhow!("{reason}; retry command")));
            }
            match Self::reconnect(endpoint.as_deref()).await {
                Some(connection) => socket = connection,
                None => {
                    closed.store(true, Ordering::Relaxed);
                    let _ = events.send(AudioUpdate::spotify(
                        epoch,
                        AudioEvent::Error(
                            "Soloist disconnected; retry play to restart the player".into(),
                        ),
                    ));
                    break;
                }
            }
        }
    }

    async fn request_state(socket: &mut Socket) -> Result<()> {
        Self::write(socket, "get_state", json!({})).await
    }
    /// Send a command from the reader itself, without waiting for its result.
    async fn write(socket: &mut Socket, command: &str, mut fields: Value) -> Result<()> {
        fields["type"] = json!("command");
        fields["command"] = json!(command);
        tokio::time::timeout(COMMAND_TIMEOUT, socket.send(frame(&fields))).await??;
        Ok(())
    }

    async fn reconnect(endpoint: Option<&str>) -> Option<Socket> {
        let endpoint = endpoint?;
        for delay in [100, 300, 1000] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            if let Ok(Ok((socket, _))) = tokio::time::timeout(
                Duration::from_secs(1),
                tokio_tungstenite::connect_async(endpoint),
            )
            .await
            {
                return Some(socket);
            }
        }
        None
    }
    pub async fn shutdown(&self) {
        let child = self.child.lock().unwrap().take();
        if let Some(mut child) = child
            && let Some(pid) = child.id()
        {
            // SAFETY: The child has not been waited for, so its PID is still its own.
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
            if tokio::time::timeout(Duration::from_secs(3), child.wait())
                .await
                .is_err()
            {
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
        }
        self.events.abort();
    }
    pub fn invalid(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
    pub fn logged_in(&self) -> bool {
        self.state.lock().unwrap().logged_in
    }
    pub fn is_playing(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.active && state.status == "playing"
    }
    pub fn reserve(&self, uri: &str, duration: u64) -> Result<u64> {
        self.ensure_logged_in()?;
        let request = self.request.fetch_add(1, Ordering::Relaxed) + 1;
        let mut state = self.state.lock().unwrap();
        state.reserve(uri, request);
        state.duration = duration;
        state.awaiting_play = true;
        Ok(request)
    }
    fn ensure_logged_in(&self) -> Result<()> {
        ensure!(
            self.logged_in(),
            "Spotify audio is not authorized; run rspc login"
        );
        Ok(())
    }
    async fn send(&self, command: &str, extra: Value) -> Result<()> {
        self.ensure_logged_in()?;
        let mut fields = extra.as_object().cloned().unwrap_or_default();
        fields.insert("type".into(), json!("command"));
        fields.insert("command".into(), json!(command));
        let value = Value::Object(fields);
        let (done, reply) = oneshot::channel();
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        let request = Request {
            value,
            deadline,
            done,
        };
        tokio::time::timeout_at(deadline.into(), async {
            self.tx
                .send(request)
                .await
                .context("Soloist command channel closed")?;
            reply.await.context("Soloist disconnected")?
        })
        .await
        .context("Soloist did not acknowledge command")?
    }
    pub async fn load(&self, uri: &str, volume: Option<u8>) -> Result<()> {
        let (request, duration, active) = {
            let state = self.state.lock().unwrap();
            (state.request, state.duration, state.active)
        };
        if !active {
            self.send("activate", json!({})).await?;
        }
        if !self.configured.swap(true, Ordering::Relaxed) {
            let result = async {
                self.send("set_shuffle", json!({"enabled":false})).await?;
                self.send("set_repeat_context", json!({"enabled":false}))
                    .await?;
                self.send("set_repeat_track", json!({"enabled":false}))
                    .await
            }
            .await;
            if let Err(error) = result {
                self.configured.store(false, Ordering::Relaxed);
                return Err(error);
            }
        }
        if let Some(volume) = volume
            && (!active || self.state.lock().unwrap().volume != Some(volume))
        {
            self.volume(volume).await?;
            if !active {
                self.state.lock().unwrap().start_volume =
                    Some((volume, Instant::now() + VOLUME_REPLACED));
            }
        }
        let (arrived, ahead, playing) = {
            let mut state = self.state.lock().unwrap();
            state.reserve(uri, request);
            let arrived = state.arrived.take();
            state.duration = duration;
            state.awaiting_play = false;
            let arrived = arrived.as_deref() == Some(uri) && state.uri == uri;
            (
                arrived && state.active && state.audible,
                state.ahead.clone(),
                state.audible,
            )
        };
        if arrived && self.adopt().await {
            return Ok(());
        }
        self.state.lock().unwrap().recommended.clear();
        if let Some(ahead) = ahead {
            // It would still play after this song. Going on to it takes it off
            // Spotify's queue, and is also the quickest way to start it.
            self.skip(false).await?;
            {
                let mut state = self.state.lock().unwrap();
                if state.ahead.as_ref() == Some(&ahead) {
                    state.ahead = None;
                    state.ahead_listed = false;
                }
            }
            if playing && ahead == uri {
                return Ok(());
            }
        }
        self.send("play", json!({"uri":uri})).await
    }
    /// Take over a song that Soloist started by itself, without interrupting it.
    async fn adopt(&self) -> bool {
        if self.send("get_state", json!({})).await.is_err() {
            return false;
        }
        let asked = Instant::now();
        while asked.elapsed() < Duration::from_secs(1) {
            if self.state.lock().unwrap().confirmed {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        log::warn!("Soloist left the song that it had faded into; starting it again");
        false
    }
    /// How long songs overlap at the moment.
    pub fn set_fade(&self, ms: u64) {
        self.state.lock().unwrap().fade = ms;
    }
    /// Whether this song can be the next one in Spotify's own queue.
    pub fn can_queue(&self, uri: &str) -> bool {
        let state = self.state.lock().unwrap();
        !state.others_queued && state.ahead.as_deref().is_none_or(|ahead| ahead == uri)
    }
    /// Hand over the song that follows `request`, so that Spotify can fade
    /// into it.
    pub async fn queue_next(&self, request: u64, uri: &str) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            if state.request != request || !state.confirmed || state.ended || state.ahead.is_some()
            {
                return Ok(());
            }
            state.ahead = Some(uri.to_owned());
            state.ahead_listed = false;
        }
        let result = self.send("add_to_queue", json!({"uri":uri})).await;
        if result.is_err() {
            let mut state = self.state.lock().unwrap();
            if !state.ahead_listed {
                state.ahead = None;
            }
        }
        result
    }
    /// Ask once more for a song that the player dropped.
    pub async fn ask_again(&self) -> Result<()> {
        let uri = {
            let mut state = self.state.lock().unwrap();
            if state.repeated || !state.dropped() {
                return Ok(());
            }
            state.repeated = true;
            state.status = "loading".into();
            state.requested.clone()
        };
        log::info!("asking Soloist for the same song again");
        self.send("play", json!({"uri":uri})).await
    }
    pub async fn play(&self) -> Result<()> {
        self.set_paused(false).await
    }
    pub async fn pause(&self) -> Result<()> {
        self.set_paused(true).await
    }
    async fn set_paused(&self, paused: bool) -> Result<()> {
        let (previous, request) = {
            let mut state = self.state.lock().unwrap();
            let previous = state.manual_pause;
            state.manual_pause = paused;
            (previous, state.request)
        };
        let result = self
            .send(if paused { "pause" } else { "play" }, json!({}))
            .await;
        if result.is_err() {
            let mut state = self.state.lock().unwrap();
            if state.request == request && state.manual_pause == paused {
                state.manual_pause = previous;
            }
        }
        result
    }
    pub async fn stop(&self) {
        let active = {
            let mut state = self.state.lock().unwrap();
            state.ended = true;
            state.arrived = None;
            state.awaiting_play = false;
            state.logged_in && state.active
        };
        if active && let Err(error) = self.pause().await {
            log::warn!("stopping Soloist: {error:#}");
        }
    }
    pub async fn suspend(&self) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            state.ended = true;
            state.arrived = None;
            // A play request that was given up would hide the pause below.
            state.awaiting_play = false;
            if !state.logged_in
                || !state.active
                || matches!(state.status.as_str(), "paused" | "idle")
            {
                return Ok(());
            }
        }
        self.pause().await?;
        let start = Instant::now();
        let mut asked = start;
        while {
            let state = self.state.lock().unwrap();
            state.active && !matches!(state.status.as_str(), "paused" | "idle")
        } {
            ensure!(
                start.elapsed() < Duration::from_secs(3),
                "Spotify did not pause before switching to local playback"
            );
            // A player that was not playing yet has nothing to report after
            // the pause, and a song may start in spite of it.
            if asked.elapsed() >= PAUSE_UNCONFIRMED {
                if self.is_playing() {
                    self.pause().await?;
                }
                self.send("get_state", json!({})).await?;
                asked = Instant::now();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }
    pub async fn seek(&self, position: u32) -> Result<()> {
        // A play acknowledgement precedes the receiver's track-ready event.
        // Seeking in that interval fails with seek_to_restricted, even for a
        // seekable track. Keep the socket pump running while we wait for it.
        let started = Instant::now();
        loop {
            let loading = {
                let state = self.state.lock().unwrap();
                state.request != 0
                    && !state.ended
                    && (!state.confirmed || state.awaiting_play || state.status == "loading")
            };
            if !loading {
                break;
            }
            ensure!(
                !self.invalid() && started.elapsed() < COMMAND_TIMEOUT,
                "Spotify is still loading the selected track"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.send("seek", json!({"position_ms":position})).await
    }
    pub async fn skip(&self, previous: bool) -> Result<()> {
        self.send(if previous { "skip_prev" } else { "skip_next" }, json!({}))
            .await
    }
    pub async fn volume(&self, value: u8) -> Result<()> {
        self.state.lock().unwrap().start_volume = None;
        self.send("set_volume", json!({"volume":value})).await
    }
    pub fn diagnostics(&self) -> String {
        let s = self.state.lock().unwrap();
        format!(
            "audio_engine: soloist\nlogged_in: {}\nactive: {}\nsoloist_status: {}\nsoloist_position_ms: {}\nsoloist_duration_ms: {}\nsoloist_request: {}\nsoloist_confirmed: {}\nsoloist_ended: {}\n",
            u8::from(s.logged_in),
            u8::from(s.active),
            s.status,
            s.position(),
            s.duration,
            s.request,
            u8::from(s.confirmed),
            u8::from(s.ended)
        )
    }
}
impl Drop for Soloist {
    fn drop(&mut self) {
        self.events.abort();
        if let Some(child) = self.child.get_mut().unwrap().as_mut() {
            let _ = child.start_kill();
        }
    }
}

#[cfg(test)]
mod tests;
