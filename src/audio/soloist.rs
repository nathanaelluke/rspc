//! Plays Spotify through Soloist, Spotify's own player for the background.
mod state;
#[cfg(test)]
mod tests;
mod ws;

use crate::{config::PlayerSettings, playback::Updates};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use state::{Phase, State, Status};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    process::{Child, Command},
    sync::{mpsc, oneshot, watch},
    time::timeout,
};

/// Everyone who waits for a change of the state subscribes to it.
type SharedState = Arc<watch::Sender<State>>;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(4);
const VOLUME_DEFENSE: Duration = Duration::from_secs(3);
const ARRIVAL_TIMEOUT: Duration = Duration::from_secs(1);

/// Locate an installed `soloist` executable if present on this system.
pub fn binary() -> Option<PathBuf> {
    // Tests must never use the login of whoever runs them.
    if cfg!(test) {
        return None;
    }
    if let Some(explicit) = std::env::var_os("RSPC_SOLOIST_PATH") {
        let path = PathBuf::from(explicit);
        return is_executable(&path).then_some(path);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut places: Vec<_> = std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    let own = std::env::current_exe().unwrap_or_default();
    // Next to rspc, or in Homebrew's `bin`.
    places.extend(own.parent().map(Path::to_path_buf));
    let caskroom = own.ancestors().find(|dir| dir.ends_with("Caskroom"));
    places.extend(caskroom.map(|dir| dir.with_file_name("bin")));
    let mut found = places.into_iter().map(|dir| dir.join("soloist"));
    found.find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

pub fn data_dir() -> PathBuf {
    crate::paths::state().join("soloist")
}

pub fn cache_dir() -> PathBuf {
    crate::paths::cache().join("soloist")
}

pub fn key_file() -> PathBuf {
    crate::paths::xdg("XDG_CONFIG_HOME", ".config").join("rspc/soloist-api-key")
}

pub fn api_key() -> Option<String> {
    let raw = std::env::var("RSPC_SOLOIST_API_KEY")
        .ok()
        .or_else(|| std::fs::read_to_string(key_file()).ok())?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub fn save_api_key(key: &str) -> Result<()> {
    let trimmed = key.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 4096
            && trimmed.bytes().all(|b| b.is_ascii_graphic()),
        "that does not look like a valid Soloist API key"
    );
    crate::paths::save(&key_file(), format!("{trimmed}\n").as_bytes())
}

pub fn has_credentials() -> bool {
    let users = data_dir().join("settings/Users");
    std::fs::read_dir(users)
        .ok()
        .is_some_and(|mut entries| entries.next().is_some())
}

/// Remove the Spotify login, but not the API key.
pub fn forget_session() -> Result<()> {
    for parent in ["settings", "cache"] {
        let users = data_dir().join(parent).join("Users");
        match std::fs::remove_dir_all(&users) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| format!("removing {}", users.display()));
            }
            _ => {}
        }
    }
    Ok(())
}

pub const NOT_INSTALLED: &str = "Spotify songs need Soloist. Install spotify-soloist (Homebrew) or \
                             spotify-soloist-bin (AUR), and then run `rspc login`";

const NOT_PAIRED: &str = "Soloist is not paired with Spotify; run `rspc login` to pair it";

/// A command that uses our Soloist account.
async fn soloist() -> Result<Command> {
    let binary = binary().context(NOT_INSTALLED)?;
    let (data, cache) = (data_dir(), cache_dir());
    crate::paths::create_folder(&data)?;
    crate::paths::create_folder(&cache)?;
    if let Some(key) = api_key() {
        store_api_key(&binary, &data, &key).await?;
    }
    let mut command = Command::new(binary);
    command.arg("-D").arg(data).arg("-C").arg(cache);
    Ok(command)
}

/// Let the user pick this computer in the Spotify app, which logs Soloist in.
pub async fn pair_interactive(device_name: &str) -> Result<()> {
    let mut command = soloist().await?;
    println!(
        "Open Spotify on your phone or computer and select \"{device_name}\" in Connect devices..."
    );
    let status = command.args(["-n", device_name, "--pair"]).status().await?;
    ensure!(
        status.success(),
        "Soloist pairing did not finish ({status})"
    );
    Ok(())
}

async fn store_api_key(binary: &Path, data: &Path, key: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut child = Command::new(binary)
        .args(["setup-api-key", "-D"])
        .arg(data)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    if let Some(mut input) = child.stdin.take() {
        input.write_all(format!("{key}\n").as_bytes()).await?;
    }
    let status = timeout(Duration::from_secs(10), child.wait());
    let status = status
        .await
        .context("Soloist did not accept its API key")??;
    ensure!(status.success(), "Soloist refused its API key ({status})");
    Ok(())
}

pub struct SoloistPlayer {
    requests: mpsc::Sender<ws::Request>,
    state: SharedState,
    /// Sending ends the process. The receiver is gone when it has ended.
    shutdown: watch::Sender<()>,
}

impl SoloistPlayer {
    pub async fn start(settings: &PlayerSettings, volume: u8, updates: Updates) -> Result<Self> {
        let mut command = soloist().await?;
        ensure!(api_key().is_some() || has_credentials(), NOT_PAIRED);
        let log_path = crate::paths::state().join("soloist.log");
        let log = crate::paths::open_log(&log_path)?;
        command
            .args(["-n", &settings.device_name])
            .args(["-z", &settings.cache_size_mb.to_string()])
            .args(["-i", &volume.to_string()])
            .args(["-w", "127.0.0.1:0"]);
        if let Some(device) = &settings.audio_device {
            command.args(["-d", device]);
        }
        if settings.exclusive_output {
            command.arg("-e");
        }
        if let Some(level) = settings.normalization {
            let level = format!("{level:?}").to_lowercase();
            command.args(["--volume-normalization", &level]);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .context("starting Soloist")?;
        let started = timeout(Duration::from_secs(12), connect(&mut child)).await;
        let (address, socket) = started
            .context("it took too long")
            .and_then(|started| started)
            .with_context(|| format!("Soloist did not start; see {}", log_path.display()))?;

        let state = SharedState::default();
        let connection = ws::Connection {
            socket,
            address,
            state: Arc::clone(&state),
            updates: updates.clone(),
            waiting: Vec::new(),
        };
        let (requests, receiver) = mpsc::channel(32);
        let player = Self {
            requests,
            shutdown: supervise(child, connection.run(receiver), Arc::clone(&state), updates),
            state,
        };
        let auth = player.wait_until(Duration::from_secs(2), |state| state.received_auth);
        ensure!(auth.await, "Soloist did not say whether it is logged in");
        if has_credentials() {
            let login = player.wait_until(COMMAND_TIMEOUT, |state| state.logged_in);
            login.await;
        }
        Ok(player)
    }

    /// Returns false if that did not happen in time.
    async fn wait_until(&self, limit: Duration, done: impl Fn(&State) -> bool) -> bool {
        let mut state = self.state.subscribe();
        let state = timeout(limit, state.wait_for(|state| state.closed || done(state)));
        matches!(state.await, Ok(Ok(state)) if done(&state))
    }

    pub fn is_closed(&self) -> bool {
        self.state.borrow().closed
    }

    pub fn is_logged_in(&self) -> bool {
        self.state.borrow().logged_in
    }

    async fn send(&self, command: &str, fields: Value) -> Result<()> {
        ensure!(self.is_logged_in(), NOT_PAIRED);
        let (done, reply) = oneshot::channel();
        let request = (ws::command(command, fields), done);
        timeout(COMMAND_TIMEOUT, async {
            self.requests.send(request).await?;
            reply.await?
        })
        .await
        .context("Soloist did not respond in time")?
    }

    /// Play a song from a position in milliseconds.
    pub async fn load(&self, uri: &str, request: u64, position: u64, volume: u8) -> Result<()> {
        let was_active = self.state.borrow().active;
        if !was_active {
            self.send("activate", json!({})).await?;
        }
        if !self.state.borrow().configured {
            // The queue is ours, so Soloist must play what it is told.
            for mode in ["set_shuffle", "set_repeat_context", "set_repeat_track"] {
                self.send(mode, json!({"enabled": false})).await?;
            }
            self.state.send_modify(|state| state.configured = true);
        }
        if !was_active || self.state.borrow().volume != Some(volume) {
            self.set_volume(volume).await?;
        }
        if !was_active {
            let start = (volume, Instant::now() + VOLUME_DEFENSE);
            self.state
                .send_modify(|state| state.start_volume = Some(start));
        }
        let (mut arrived, mut ahead) = (false, None);
        self.state.send_modify(|state| {
            let sounds = !matches!(state.status, Status::Paused | Status::Idle);
            arrived = state.arrived && state.uri == uri && sounds && position == 0;
            ahead = state.ahead.take();
            state.begin(uri, request);
        });
        if arrived {
            // It already fades in. The reply confirms that it is ours.
            let asked = self.send("get_state", json!({})).await;
            let confirmed = self.wait_until(ARRIVAL_TIMEOUT, |state| !state.is_loading());
            if asked.is_ok() && confirmed.await {
                return Ok(());
            }
            log::warn!("Soloist left the song that it had faded into, so it starts again");
        }
        if ahead.is_some() {
            // It would still play after this song, unless it is skipped.
            self.send("skip_next", json!({})).await?;
        }
        self.send("play", json!({"uri": uri})).await?;
        if position > 0 {
            self.seek(position).await?;
        }
        Ok(())
    }

    /// Tell Spotify what follows our song, so that the two can overlap. It cannot be
    /// taken back.
    pub async fn queue_next(&self, request: u64, uri: &str) -> Result<()> {
        let mut wanted = false;
        self.state.send_modify(|state| {
            wanted = state.request == request
                && state.phase == Phase::Confirmed
                && state.ahead.is_none()
                && !state.queued
                && state.uri != uri;
            if wanted {
                state.ahead = Some(uri.into());
            }
        });
        if !wanted {
            return Ok(());
        }
        let result = self.send("add_to_queue", json!({"uri": uri})).await;
        if result.is_err() {
            self.state.send_modify(|state| state.ahead = None);
        }
        result
    }

    pub async fn set_paused(&self, paused: bool) -> Result<()> {
        let before = self.state.borrow().manual_pause;
        self.state.send_modify(|state| state.manual_pause = paused);
        let command = if paused { "pause" } else { "play" };
        let result = self.send(command, json!({})).await;
        if result.is_err() {
            self.state.send_modify(|state| state.manual_pause = before);
        }
        result
    }

    pub async fn stop(&self) -> Result<()> {
        let mut sounds = false;
        self.state.send_modify(|state| {
            if !matches!(state.phase, Phase::Idle | Phase::Stopped) {
                sounds = !matches!(state.status, Status::Paused | Status::Idle);
                state.phase = Phase::Stopped;
                state.manual_pause = true;
            }
        });
        if sounds {
            self.send("pause", json!({})).await?;
        }
        Ok(())
    }

    pub async fn seek(&self, position: u64) -> Result<()> {
        let loaded = self.wait_until(COMMAND_TIMEOUT, |state| !state.is_loading());
        ensure!(loaded.await, "Spotify is still loading the song");
        self.send("seek", json!({"position_ms": position})).await
    }

    pub async fn set_volume(&self, volume: u8) -> Result<()> {
        self.state.send_modify(|state| state.start_volume = None);
        self.send("set_volume", json!({"volume": volume})).await
    }

    pub async fn shutdown(&self) {
        let _ = self.shutdown.send(());
        self.shutdown.closed().await;
    }
}

/// Wait until Soloist tells its port, and connect to it.
async fn connect(child: &mut Child) -> Result<(String, ws::Socket)> {
    let read = |name| tokio::fs::read_to_string(data_dir().join(name));
    let id = child.id().unwrap_or_default().to_string();
    loop {
        match child.try_wait()? {
            Some(status) if status.code() == Some(10) => {
                bail!("this version has expired. Update spotify-soloist and restart rspc")
            }
            Some(status) => bail!("it ended with {status}"),
            None => {}
        }
        // The files can be from an earlier process.
        if read("soloist.pid")
            .await
            .is_ok_and(|other| other.trim() == id)
            && let Ok(port) = read("ws.port").await
        {
            let address = format!("ws://127.0.0.1:{}", port.trim());
            if let Some(socket) = ws::connect(&address).await {
                return Ok((address, socket));
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// End the process with the connection and the other way around. Dropping the
/// sender ends both.
fn supervise(
    mut child: Child,
    connection: impl Future<Output = ()> + Send + 'static,
    state: SharedState,
    updates: Updates,
) -> watch::Sender<()> {
    let (shutdown, mut stop) = watch::channel(());
    tokio::spawn(async move {
        let wanted = tokio::select! {
            biased;
            _ = stop.changed() => true,
            _ = child.wait() => false,
            () = connection => false,
        };
        state.send_modify(|state| state.closed = true);
        if !wanted {
            let problem = "Soloist stopped. Play the song again to restart it";
            ws::fail(&state, &updates, problem.into());
        }
        if let Some(id) = child.id() {
            // SAFETY: the process has not been waited for, so the number is still its own.
            unsafe { libc::kill(id as i32, libc::SIGTERM) };
            if timeout(Duration::from_millis(500), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
        }
        drop(stop);
    });
    shutdown
}
