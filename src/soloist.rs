//! Spotify's official Soloist player, controlled over one persistent local socket.
mod connection;
pub(crate) mod discovery;
mod process;
mod state;

use crate::{
    config::{Normalization, PlayerSettings},
    fields::Fields,
    playback::{AudioEvent, AudioUpdate, Direction},
};
use anyhow::{Context, Result, bail, ensure};
use connection::{Connection, Request, Socket};
use parking_lot::Mutex;
use serde_json::{Value, json};
use state::{Ahead, Phase, State, Status};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    process::{Child, Command},
    sync::{Notify, mpsc, oneshot},
};
use zeroize::Zeroizing;
pub const MISSING_MESSAGE: &str = "Soloist is missing. Install spotify-soloist-bin (AUR) or spotify-soloist (Homebrew), or set RSPC_SOLOIST_PATH to where it is.";

const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a pause may go unnoticed before Soloist is asked for its state.
const PAUSE_UNCONFIRMED: Duration = Duration::from_millis(400);
/// How long the player may stay idle after a request before the song counts as
/// dropped.
const DROPPED: Duration = Duration::from_secs(2);
/// Spotify restores its own volume shortly after a player becomes active.
/// Changes after this time are made by the user.
const VOLUME_REPLACED: Duration = Duration::from_secs(3);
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
        self.closed.store(true, Ordering::Release);
        self.changed.notify_waiters();
    }
    /// Wait until the state meets the condition. Returns false if it does not
    /// within the time limit, or if the connection is lost.
    async fn wait_until(&self, limit: Duration, done: impl Fn(&State) -> bool) -> bool {
        tokio::time::timeout(limit, async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if done(&self.state.lock()) {
                    return true;
                }
                if self.closed.load(Ordering::Acquire) {
                    return false;
                }
                changed.await;
            }
        })
        .await
        .unwrap_or(false)
    }
}

/// Soloist builds expire 90 days after their build date.
const BUILD_LIFETIME_DAYS: u64 = 90;
/// Warn at startup when fewer than this many days remain before expiry.
const EXPIRY_WARN_DAYS: i64 = 14;

#[derive(Clone, Debug, PartialEq, Eq)]
struct BuildInfo {
    version: String,
    built: Option<chrono::NaiveDate>,
}
impl BuildInfo {
    fn days_until_expiry(&self, today: chrono::NaiveDate) -> Option<i64> {
        let expiry = self
            .built?
            .checked_add_days(chrono::Days::new(BUILD_LIFETIME_DAYS))?;
        Some((expiry - today).num_days())
    }
}

pub struct Soloist {
    tx: mpsc::Sender<Request>,
    shared: Arc<Shared>,
    request: AtomicU64,
    configured: tokio::sync::OnceCell<()>,
    device_name: String,
    build: Option<BuildInfo>,
    child: Mutex<Option<Child>>,
    events: tokio::task::JoinHandle<()>,
}
pub fn binary() -> PathBuf {
    find_binary(
        std::env::var_os("RSPC_SOLOIST_PATH").filter(|path| !path.is_empty()),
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
/// The installed player's version and build date, parsed from `soloist --version`.
async fn build_info(executable: &Path) -> Result<BuildInfo> {
    let output = tokio::time::timeout(
        COMMAND_TIMEOUT,
        Command::new(executable)
            .arg("--version")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("Soloist does not start")??;
    ensure!(output.status.success(), "Soloist does not start");
    parse_build_info(std::str::from_utf8(&output.stdout)?)
        .context("Cannot identify the installed Soloist version")
}
fn parse_build_info(text: &str) -> Option<BuildInfo> {
    static VERSION: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)soloist\s+(\d+(?:\.\d+){2,3})").expect("valid version pattern")
    });
    static BUILD_DATE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\((\d{8})\)").expect("valid date pattern"));
    let version = VERSION.captures(text)?[1].to_owned();
    let built = BUILD_DATE
        .captures(text)
        .and_then(|found| chrono::NaiveDate::parse_from_str(&found[1], "%Y%m%d").ok());
    Some(BuildInfo { version, built })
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
        input.write_all(key.as_bytes()).await?;
        input.write_all(b"\n").await?;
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
pub(crate) fn api_key() -> Result<Zeroizing<String>> {
    let key = match std::env::var("RSPC_SOLOIST_API_KEY") {
        Ok(key) => Zeroizing::new(key),
        Err(_) => read_key(&key_file())?,
    };
    let trimmed = key.trim();
    ensure!(
        !trimmed.is_empty(),
        "Soloist API key is empty; run rspc login to add it"
    );
    check_api_key(trimmed)?;
    Ok(Zeroizing::new(trimmed.to_owned()))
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
fn read_key(path: &Path) -> Result<Zeroizing<String>> {
    let mut bytes = match crate::paths::read_private_file(path, 8192) {
        Ok(bytes) => bytes,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            bail!("Soloist API key missing; run rspc login to add it")
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Cannot read the Soloist API key in {}", path.display()));
        }
    };
    let key = String::from_utf8(std::mem::take(&mut *bytes))
        .with_context(|| format!("Cannot read the Soloist API key in {}", path.display()))?;
    Ok(Zeroizing::new(key))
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
    let mut bytes = Zeroizing::new(Vec::with_capacity(key.len() + 1));
    bytes.extend_from_slice(key.as_bytes());
    bytes.push(b'\n');
    crate::paths::write_private_file_atomic(&key_file(), &bytes)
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
        let (port, device) = tokio::task::spawn_blocking(move || -> Result<(u16, String)> {
            let port = discovery::port(pid)?;
            let bytes = crate::paths::read_private_file(
                &crate::paths::state().join("soloist/.device_id"),
                1024,
            )
            .context("Cannot read Soloist device identifier")?;
            let device =
                String::from_utf8(bytes.to_vec()).context("Invalid Soloist device identifier")?;
            Ok((port, device))
        })
        .await??;
        crate::spotify::connect_auth::authorize(
            session,
            port,
            device.trim(),
            &self.device_name,
            self.logged_in(),
        )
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
        ensure!(executable.is_file(), MISSING_MESSAGE);
        let key = api_key()?;
        let data = crate::paths::state().join("soloist");
        let cache = crate::paths::cache().join("soloist");
        crate::paths::ensure_private_dir(&data)?;
        crate::paths::ensure_private_dir(&cache)?;
        {
            let data = data.clone();
            tokio::task::spawn_blocking(move || process::stop_orphan(&data)).await?;
        }
        let build = build_info(&executable).await?;
        if let Some(days) = build.days_until_expiry(chrono::Utc::now().date_naive()) {
            if days <= 0 {
                log::warn!(
                    "Soloist {} has passed its {BUILD_LIFETIME_DAYS}-day expiry; update spotify-soloist",
                    build.version
                );
            } else if days <= EXPIRY_WARN_DAYS {
                log::warn!(
                    "Soloist {} expires in {days} days; update spotify-soloist soon",
                    build.version
                );
            }
        }
        let private_key = accepts_private_key(&build.version);
        if private_key {
            store_key(&executable, &data, &key).await?;
        } else {
            log::warn!(
                "this Soloist only takes its API key on the command line, where other users of this computer can see it; update Soloist to 1.4 or later"
            );
        }
        let log_path = crate::paths::state().join("soloist.log");
        let log = crate::paths::open_private_log(&log_path)?;
        let mut command = Command::new(executable);
        command.args(arguments(options));
        if !private_key {
            command.arg("-k").arg(key.as_str());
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
                    "Soloist stopped with {status}; see {}. Status 10 means that it needs an update",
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
                "Soloist takes too long to start; see soloist.log"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let soloist = Self::from_socket(
            epoch,
            socket,
            Some(endpoint),
            Some(child),
            options.device_name.clone(),
            Some(build),
            tx,
        );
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
        device_name: String,
        build: Option<BuildInfo>,
        events: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Self {
        let shared = Arc::new(Shared::default());
        let (tx, rx) = mpsc::channel(32);
        let connection = Connection {
            epoch,
            socket,
            endpoint,
            shared: Arc::clone(&shared),
            events,
            pending: VecDeque::new(),
        };
        let task = tokio::spawn(connection.run(rx));
        Self {
            tx,
            shared,
            request: AtomicU64::new(0),
            configured: tokio::sync::OnceCell::new(),
            device_name,
            build,
            child: Mutex::new(child),
            events: task,
        }
    }
    #[cfg(test)]
    pub(crate) fn test_connection(socket: Socket, tx: mpsc::UnboundedSender<AudioUpdate>) -> Self {
        Self::from_socket(1, socket, None, None, "rspc".into(), None, tx)
    }
    pub async fn shutdown(&self) {
        self.shared.close();
        self.events.abort();
        let child = self.child.lock().take();
        if let Some(mut child) = child
            && let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok())
            && pid > 1
            && let Some(pid) = rustix::process::Pid::from_raw(pid)
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
            if tokio::time::timeout(Duration::from_secs(3), child.wait())
                .await
                .is_err()
            {
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
        }
    }
    pub fn invalid(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }
    pub fn logged_in(&self) -> bool {
        self.shared.state.lock().logged_in
    }
    pub fn is_playing(&self) -> bool {
        let state = self.shared.state.lock();
        state.active && state.playback.status == Status::Playing
    }
    pub fn reserve(&self, uri: &str, duration: u64) -> Result<u64> {
        self.ensure_logged_in()?;
        let request = self.request.fetch_add(1, Ordering::Relaxed) + 1;
        self.shared.update(|state| {
            state.reserve(uri, request, duration);
        });
        Ok(request)
    }
    fn ensure_logged_in(&self) -> Result<()> {
        ensure!(self.logged_in(), "Spotify is not signed in; run rspc login");
        Ok(())
    }
    async fn send(&self, command: &str, extra: Value) -> Result<()> {
        self.ensure_logged_in()?;
        let value = connection::command_value(command, extra);
        let (done, reply) = oneshot::channel();
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        let request = Request {
            value,
            expects_ack: command != "get_state",
            deadline,
            done: Some(done),
        };
        tokio::time::timeout_at(deadline.into(), async {
            self.tx
                .send(request)
                .await
                .context("Soloist is not running")?;
            reply.await.context("Soloist disconnected")?
        })
        .await
        .context("Soloist does not react")?
    }
    pub async fn load(&self, uri: &str, volume: Option<u8>) -> Result<()> {
        let (request, duration, active) = {
            let state = self.shared.state.lock();
            (state.request.id, state.playback.duration, state.active)
        };
        let setup = async {
            if let Some(volume) = volume
                && !active
            {
                self.shared.state.lock().volume.start =
                    Some((volume, Instant::now() + VOLUME_REPLACED));
            }
            if !active {
                self.send("activate", json!({})).await?;
            }
            self.configured
                .get_or_try_init(|| async {
                    self.send("set_shuffle", json!({"enabled":false})).await?;
                    self.send("set_repeat_context", json!({"enabled":false}))
                        .await?;
                    self.send("set_repeat_track", json!({"enabled":false}))
                        .await
                })
                .await?;
            if let Some(volume) = volume
                && (!active || self.shared.state.lock().volume.current != Some(volume))
            {
                self.volume(volume).await?;
                if !active {
                    self.shared.state.lock().volume.start =
                        Some((volume, Instant::now() + VOLUME_REPLACED));
                }
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = setup {
            self.shared.update(|state| {
                if state.request.id == request && state.request.phase == state::Phase::Reserved {
                    state.stop();
                }
            });
            return Err(error);
        }
        let Some((arrived, ahead, playing)) = self.shared.update(|state| {
            if state.request.id != request || state.request.phase != state::Phase::Reserved {
                return None;
            }
            state.begin_request(uri, request, duration);
            let arrived = state.queue.arrived.take();
            let arrived = arrived.as_deref() == Some(uri) && state.playback.uri == uri;
            Some((
                arrived && state.active && state.request.audible,
                state.queue.ahead.as_ref().map(|ahead| ahead.uri.clone()),
                state.request.audible,
            ))
        }) else {
            return Ok(());
        };
        if arrived && self.adopt().await {
            return Ok(());
        }
        self.shared.state.lock().queue.recommended.clear();
        if let Some(ahead) = ahead {
            // It would still play after this song. Going on to it takes it off
            // Spotify's queue, and is also the quickest way to start it.
            self.skip(Direction::Next).await?;
            self.shared
                .state
                .lock()
                .queue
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
        let confirmed = |state: &State| state.request.phase == Phase::Confirmed;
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
        self.shared.state.lock().queue.fade = ms;
    }
    /// Whether this song can be the next one in Spotify's own queue.
    pub fn can_queue(&self, uri: &str) -> bool {
        let state = self.shared.state.lock();
        !state.queue.others_queued && (state.queue.ahead.is_none() || state.is_ahead(uri))
    }
    /// Hand over the song that follows `request`, so that Spotify can fade
    /// into it.
    pub async fn queue_next(&self, request: u64, uri: &str) -> Result<()> {
        {
            let mut state = self.shared.state.lock();
            if state.request.id != request
                || state.request.phase != Phase::Confirmed
                || state.queue.ahead.is_some()
            {
                return Ok(());
            }
            state.queue.ahead = Some(Ahead {
                uri: uri.to_owned(),
                listed: false,
            });
        }
        let result = self.send("add_to_queue", json!({"uri":uri})).await;
        if result.is_err() {
            self.shared
                .state
                .lock()
                .queue
                .ahead
                .take_if(|ahead| ahead.uri == uri && !ahead.listed);
        }
        result
    }
    /// Ask once more for a song that the player dropped.
    pub async fn request_again(&self) -> Result<()> {
        let uri = {
            let mut state = self.shared.state.lock();
            if state.request.repeated || !state.dropped() {
                return Ok(());
            }
            state.request.repeated = true;
            state.playback.status = Status::Loading;
            state.request.uri.clone()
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
            let previous = state.request.manual_pause;
            state.request.manual_pause = paused;
            (previous, state.request.id)
        };
        let result = self
            .send(if paused { "pause" } else { "play" }, json!({}))
            .await;
        if result.is_err() {
            let mut state = self.shared.state.lock();
            if state.request.id == request && state.request.manual_pause == paused {
                state.request.manual_pause = previous;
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
                "Spotify did not pause, so the local song did not start"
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
    pub async fn skip(&self, direction: Direction) -> Result<()> {
        let command = match direction {
            Direction::Next => "skip_next",
            Direction::Previous => "skip_prev",
        };
        self.send(command, json!({})).await
    }
    pub async fn volume(&self, value: u8) -> Result<()> {
        self.shared.state.lock().volume.start = None;
        self.send("set_volume", json!({"volume":value})).await
    }
    pub fn diagnostics(&self, fields: &mut Fields) {
        let state = self.shared.state.lock();
        let confirmed = state.request.phase == Phase::Confirmed;
        let ended = matches!(state.request.phase, Phase::Finished | Phase::Stopped);
        fields.add("logged_in", u8::from(state.logged_in));
        fields.add("active", u8::from(state.active));
        fields.add(
            "soloist_status",
            format!("{:?}", state.playback.status).to_lowercase(),
        );
        fields.add("soloist_position_ms", state.position());
        fields.add("soloist_duration_ms", state.playback.duration);
        fields.add("soloist_request", state.request.id);
        fields.add("soloist_confirmed", u8::from(confirmed));
        fields.add("soloist_ended", u8::from(ended));
        if let Some(build) = &self.build {
            fields.add("soloist_version", &build.version);
            if let Some(days) = build.days_until_expiry(chrono::Utc::now().date_naive()) {
                fields.add("soloist_expires_in_days", days);
            }
        }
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
