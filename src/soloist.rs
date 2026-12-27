//! Spotify's official Soloist player, controlled over one persistent local socket.
pub(crate) mod discovery;
mod process;
mod state;

use crate::{
    config::{Normalization, PlayerSettings},
    playback::{AudioEvent, AudioUpdate},
};
use anyhow::{Context, Result, bail, ensure};
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use state::{Ahead, Phase, State, Status};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
    sync::{Notify, mpsc, oneshot},
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a pause may go unnoticed before Soloist is asked for its state.
const PAUSE_UNCONFIRMED: Duration = Duration::from_millis(400);
/// How long the player may stay idle after a request before the song counts as
/// dropped.
const DROPPED: Duration = Duration::from_secs(2);
/// Spotify restores its own volume shortly after a player becomes active.
/// Changes after this time are made by the user.
const VOLUME_REPLACED: Duration = Duration::from_secs(3);
fn frame(value: &Value) -> Message {
    Message::Text(value.to_string().into())
}
struct Request {
    value: Value,
    deadline: Instant,
    done: oneshot::Sender<Result<()>>,
}
/// The state shared with the task that reads the socket.
#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// Soloist is gone and has to be started again.
    closed: AtomicBool,
    changed: Notify,
}
impl Shared {
    /// Change the state and wake everyone who waits for it.
    fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let result = change(&mut self.state.lock());
        self.changed.notify_waiters();
        result
    }
    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.changed.notify_waiters();
    }
    /// Wait until the state meets the condition. Returns false if it does not
    /// within the time limit, or if the connection is lost.
    async fn wait_until(&self, limit: Duration, done: impl Fn(&State) -> bool) -> bool {
        tokio::time::timeout(limit, async {
            loop {
                let changed = self.changed.notified();
                if done(&self.state.lock()) {
                    return true;
                }
                if self.closed.load(Ordering::Relaxed) {
                    return false;
                }
                changed.await;
            }
        })
        .await
        .unwrap_or(false)
    }
}

pub struct Soloist {
    tx: mpsc::Sender<Request>,
    shared: Arc<Shared>,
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
/// Convert the config options to command line arguments.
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
            .as_ref()
            .and_then(Child::id)
            .context("Soloist is not running")?;
        let port = tokio::task::spawn_blocking(move || discovery::port(pid)).await??;
        let device =
            tokio::fs::read_to_string(crate::paths::state().join("soloist/.device_id")).await?;
        crate::spotify::connect_auth::authorize(session, port, device.trim(), self.logged_in())
            .await?;
        ensure!(
            self.shared
                .wait_until(Duration::from_secs(15), |state| state.logged_in)
                .await,
            "Soloist did not complete Spotify authorization; see soloist.log"
        );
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
        ensure!(
            soloist
                .shared
                .wait_until(Duration::from_secs(2), |state| state.received_auth)
                .await,
            "Soloist did not send its initial authentication state"
        );
        // The first auth event can precede restoration of a saved session.
        // Pairing still needs an unauthenticated receiver when no store exists.
        if crate::spotify::login::audio_available() {
            soloist.wait_for_restored_login().await;
        }
        Ok(soloist)
    }
    async fn wait_for_restored_login(&self) {
        self.shared
            .wait_until(COMMAND_TIMEOUT, |state| state.logged_in)
            .await;
    }
    fn from_socket(
        epoch: u64,
        socket: Socket,
        endpoint: Option<String>,
        child: Option<Child>,
        events: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Self {
        let shared = Arc::new(Shared::default());
        let (tx, rx) = mpsc::channel(32);
        let task = tokio::spawn(Self::pump(
            epoch,
            socket,
            endpoint,
            rx,
            Arc::clone(&shared),
            events,
        ));
        Self {
            tx,
            shared,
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
        shared: Arc<Shared>,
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
                                                let (updates, replaced) = shared.update(|state| {
                                                    match state.replaced_volume(&value) {
                                                        Some(volume) => (Vec::new(), Some(volume)),
                                                        None => (state.event(&value), None),
                                                    }
                                                });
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
            let near_end = shared.state.lock().is_near_end();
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
                    shared.close();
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
        let child = self.child.lock().take();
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
        self.shared.closed.load(Ordering::Relaxed)
    }
    pub fn logged_in(&self) -> bool {
        self.shared.state.lock().logged_in
    }
    pub fn is_playing(&self) -> bool {
        let state = self.shared.state.lock();
        state.active && state.status == Status::Playing
    }
    pub fn reserve(&self, uri: &str, duration: u64) -> Result<u64> {
        self.ensure_logged_in()?;
        let request = self.request.fetch_add(1, Ordering::Relaxed) + 1;
        self.shared.update(|state| {
            state.reserve(uri, request);
            state.duration = duration;
            state.phase = Phase::Reserved;
        });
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
            let state = self.shared.state.lock();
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
            && (!active || self.shared.state.lock().volume != Some(volume))
        {
            self.volume(volume).await?;
            if !active {
                self.shared.state.lock().start_volume =
                    Some((volume, Instant::now() + VOLUME_REPLACED));
            }
        }
        let (arrived, ahead, playing) = self.shared.update(|state| {
            state.reserve(uri, request);
            let arrived = state.arrived.take();
            state.duration = duration;
            let arrived = arrived.as_deref() == Some(uri) && state.uri == uri;
            (
                arrived && state.active && state.audible,
                state.ahead.as_ref().map(|ahead| ahead.uri.clone()),
                state.audible,
            )
        });
        if arrived && self.adopt().await {
            return Ok(());
        }
        self.shared.state.lock().recommended.clear();
        if let Some(ahead) = ahead {
            // It would still play after this song. Going on to it takes it off
            // Spotify's queue, and is also the quickest way to start it.
            self.skip(false).await?;
            self.shared
                .state
                .lock()
                .ahead
                .take_if(|next| next.uri == ahead);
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
        let confirmed = |state: &State| state.phase == Phase::Confirmed;
        if self
            .shared
            .wait_until(Duration::from_secs(1), confirmed)
            .await
        {
            return true;
        }
        log::warn!("Soloist left the song that it had faded into; starting it again");
        false
    }
    /// How long songs overlap at the moment.
    pub fn set_fade(&self, ms: u64) {
        self.shared.state.lock().fade = ms;
    }
    /// Whether this song can be the next one in Spotify's own queue.
    pub fn can_queue(&self, uri: &str) -> bool {
        let state = self.shared.state.lock();
        !state.others_queued && (state.ahead.is_none() || state.is_ahead(uri))
    }
    /// Hand over the song that follows `request`, so that Spotify can fade
    /// into it.
    pub async fn queue_next(&self, request: u64, uri: &str) -> Result<()> {
        {
            let mut state = self.shared.state.lock();
            if state.request != request || state.phase != Phase::Confirmed || state.ahead.is_some()
            {
                return Ok(());
            }
            state.ahead = Some(Ahead {
                uri: uri.to_owned(),
                listed: false,
            });
        }
        let result = self.send("add_to_queue", json!({"uri":uri})).await;
        if result.is_err() {
            self.shared
                .state
                .lock()
                .ahead
                .take_if(|ahead| !ahead.listed);
        }
        result
    }
    /// Ask once more for a song that the player dropped.
    pub async fn ask_again(&self) -> Result<()> {
        let uri = {
            let mut state = self.shared.state.lock();
            if state.repeated || !state.dropped() {
                return Ok(());
            }
            state.repeated = true;
            state.status = Status::Loading;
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
            let mut state = self.shared.state.lock();
            let previous = state.manual_pause;
            state.manual_pause = paused;
            (previous, state.request)
        };
        let result = self
            .send(if paused { "pause" } else { "play" }, json!({}))
            .await;
        if result.is_err() {
            let mut state = self.shared.state.lock();
            if state.request == request && state.manual_pause == paused {
                state.manual_pause = previous;
            }
        }
        result
    }
    pub async fn stop(&self) {
        let active = self.shared.update(|state| {
            state.stop();
            state.logged_in && state.active
        });
        if active && let Err(error) = self.pause().await {
            log::warn!("stopping Soloist: {error:#}");
        }
    }
    /// Pause and wait until the output is free for the local player.
    pub async fn suspend(&self) -> Result<()> {
        let quiet = self.shared.update(|state| {
            state.stop();
            !state.logged_in || state.is_quiet()
        });
        if quiet {
            return Ok(());
        }
        self.pause().await?;
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        while !self
            .shared
            .wait_until(PAUSE_UNCONFIRMED, State::is_quiet)
            .await
        {
            ensure!(
                !self.invalid() && Instant::now() < deadline,
                "Spotify did not pause before switching to local playback"
            );
            // A player that was not playing yet has nothing to report after
            // the pause, and a song may start in spite of it.
            if self.is_playing() {
                self.pause().await?;
            }
            self.send("get_state", json!({})).await?;
        }
        Ok(())
    }
    pub async fn seek(&self, position: u32) -> Result<()> {
        // A play acknowledgement precedes the receiver's track-ready event.
        // Seeking in that interval fails with seek_to_restricted, even for a
        // seekable track.
        ensure!(
            self.shared
                .wait_until(COMMAND_TIMEOUT, |state| !state.is_loading())
                .await,
            "Spotify is still loading the selected track"
        );
        self.send("seek", json!({"position_ms":position})).await
    }
    pub async fn skip(&self, previous: bool) -> Result<()> {
        self.send(if previous { "skip_prev" } else { "skip_next" }, json!({}))
            .await
    }
    pub async fn volume(&self, value: u8) -> Result<()> {
        self.shared.state.lock().start_volume = None;
        self.send("set_volume", json!({"volume":value})).await
    }
    pub fn diagnostics(&self) -> String {
        let s = self.shared.state.lock();
        format!(
            "audio_engine: soloist\nlogged_in: {}\nactive: {}\nsoloist_status: {}\nsoloist_position_ms: {}\nsoloist_duration_ms: {}\nsoloist_request: {}\nsoloist_confirmed: {}\nsoloist_ended: {}\n",
            u8::from(s.logged_in),
            u8::from(s.active),
            format!("{:?}", s.status).to_lowercase(),
            s.position(),
            s.duration,
            s.request,
            u8::from(s.phase == Phase::Confirmed),
            u8::from(matches!(s.phase, Phase::Finished | Phase::Stopped))
        )
    }
}
impl Drop for Soloist {
    fn drop(&mut self) {
        self.events.abort();
        if let Some(child) = self.child.get_mut().as_mut() {
            let _ = child.start_kill();
        }
    }
}

#[cfg(test)]
mod tests;
