//! Optional Spotify Soloist playback backend controlled over localhost WebSocket.
mod state;
mod ws;

use crate::{
    config::{Normalization, PlayerSettings},
    playback::AudioUpdate,
};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use serde_json::{Value, json};
use state::SoloistState;
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    process::{Child, Command},
    sync::{Notify, mpsc, oneshot},
    time::timeout,
};
use ws::ws_loop;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(4);
const VOLUME_DEFENSE: Duration = Duration::from_secs(3);

/// Locate an installed `soloist` executable if present on this system.
pub fn binary() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("RSPC_SOLOIST_PATH") {
        let path = PathBuf::from(explicit);
        return is_executable(&path).then_some(path);
    }
    if let Some(path_var) = std::env::var_os("PATH")
        && let Some(found) = std::env::split_paths(&path_var)
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join("soloist"))
            .find(|p| is_executable(p))
    {
        return Some(found);
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let brew_prefix = exe_dir.as_deref().and_then(|dir| {
        dir.ancestors()
            .find(|a| a.ends_with("Caskroom"))
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    });
    let state = crate::paths::state();
    [
        exe_dir.map(|d| d.join("soloist")),
        brew_prefix.map(|p| p.join("bin/soloist")),
        Some(state.join("soloist-bin/soloist")),
        Some(state.join("soloist-package/bin/soloist")),
    ]
    .into_iter()
    .flatten()
    .find(|p| is_executable(p))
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
    crate::paths::write_private_file_atomic(&key_file(), format!("{trimmed}\n").as_bytes())
}

pub fn has_credentials() -> bool {
    let users = data_dir().join("settings/Users");
    std::fs::read_dir(users)
        .ok()
        .is_some_and(|mut entries| entries.next().is_some())
}

/// Remove Soloist's stored user session on `rspc login --logout` while keeping
/// any configured Soloist API key.
pub fn forget_session() -> Result<()> {
    let data = data_dir();
    for parent in ["settings", "cache"] {
        let parent = data.join(parent);
        for dir in [&data, &parent] {
            match dir.symlink_metadata() {
                Ok(meta) => ensure!(meta.is_dir(), "{} must be a directory", dir.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let users = parent.join("Users");
        if let Err(error) = std::fs::remove_dir_all(&users)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error).with_context(|| format!("removing {}", users.display()));
        }
    }
    Ok(())
}

/// Whether Soloist is installed and has either an API key or saved session.
pub fn is_ready() -> bool {
    binary().is_some() && (api_key().is_some() || has_credentials())
}

/// Interactive Spotify Connect pairing using Soloist's native `--pair` flag.
pub async fn pair_interactive(device_name: &str) -> Result<()> {
    let exe = binary().context(
        "Soloist is not installed. Install spotify-soloist (Homebrew) or spotify-soloist-bin (AUR).",
    )?;
    let data = data_dir();
    let cache = cache_dir();
    crate::paths::ensure_private_dir(&data)?;
    crate::paths::ensure_private_dir(&cache)?;
    if let Some(key) = api_key() {
        store_api_key(&exe, &data, &key).await?;
    }
    println!(
        "Open Spotify on your phone or computer and select \"{device_name}\" in Connect devices..."
    );
    let status = Command::new(&exe)
        .args(["-n", device_name])
        .arg("-D")
        .arg(&data)
        .arg("-C")
        .arg(&cache)
        .arg("--pair")
        .status()
        .await
        .context("running soloist --pair")?;
    ensure!(
        status.success(),
        "Soloist pairing did not finish ({status})"
    );
    Ok(())
}

async fn store_api_key(exe: &Path, data: &Path, key: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut child = Command::new(exe)
        .arg("setup-api-key")
        .arg("-D")
        .arg(data)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("running soloist setup-api-key")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(format!("{key}\n").as_bytes()).await?;
    }
    let status = timeout(Duration::from_secs(10), child.wait())
        .await
        .context("soloist setup-api-key timed out")??;
    ensure!(status.success(), "soloist setup-api-key failed ({status})");
    Ok(())
}

struct WsRequest {
    value: Value,
    deadline: Instant,
    done: oneshot::Sender<Result<()>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<SoloistState>,
    closed: AtomicBool,
    changed: Notify,
}

impl Shared {
    fn update<T>(&self, f: impl FnOnce(&mut SoloistState) -> T) -> T {
        let out = f(&mut self.state.lock());
        self.changed.notify_waiters();
        out
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.changed.notify_waiters();
    }

    async fn wait_until(&self, limit: Duration, done: impl Fn(&SoloistState) -> bool) -> bool {
        timeout(limit, async {
            loop {
                let notified = self.changed.notified();
                if done(&self.state.lock()) {
                    return true;
                }
                if self.closed.load(Ordering::Acquire) {
                    return false;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or(false)
    }
}

pub struct SoloistPlayback {
    tx: mpsc::Sender<WsRequest>,
    shared: Arc<Shared>,
    configured: AtomicBool,
    child: Mutex<Option<Child>>,
    task: tokio::task::JoinHandle<()>,
}

impl SoloistPlayback {
    pub async fn connect(
        settings: &PlayerSettings,
        initial_volume: u8,
        events: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Self> {
        let exe = binary().context(
            "Soloist is not installed. Install spotify-soloist (Homebrew) or spotify-soloist-bin (AUR), or set RSPC_SOLOIST_PATH.",
        )?;
        let data = data_dir();
        let cache = cache_dir();
        crate::paths::ensure_private_dir(&data)?;
        crate::paths::ensure_private_dir(&cache)?;
        if let Some(key) = api_key() {
            store_api_key(&exe, &data, &key).await?;
        }

        let log_path = crate::paths::state().join("soloist.log");
        let log = crate::paths::open_private_log(&log_path)
            .with_context(|| format!("opening {}", log_path.display()))?;

        let mut cmd = Command::new(&exe);
        cmd.args(["-n", &settings.device_name])
            .args(["-z", &settings.cache_size_mb.to_string()])
            .args(["-i", &initial_volume.min(100).to_string()])
            .arg("-D")
            .arg(&data)
            .arg("-C")
            .arg(&cache)
            .args(["-w", "127.0.0.1:0"]);
        if let Some(device) = &settings.audio_device {
            cmd.args(["-d", device]);
        }
        if settings.exclusive_output {
            cmd.arg("-e");
        }
        if let Some(level) = settings.normalization {
            let name = match level {
                Normalization::Off => "off",
                Normalization::Quiet => "quiet",
                Normalization::Normal => "normal",
                Normalization::Loud => "loud",
            };
            cmd.args(["--volume-normalization", name]);
        }
        cmd.stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true);

        let mut child = cmd.spawn().context("starting Soloist")?;
        let pid_str = child.id().context("Soloist has no PID")?.to_string();
        let start = Instant::now();
        let (endpoint, socket) = loop {
            if let Some(status) = child.try_wait()? {
                if status.code() == Some(10) {
                    bail!(
                        "This Soloist build has expired. Update spotify-soloist and restart rspc."
                    );
                }
                bail!(
                    "Soloist exited during startup ({status}); see {}",
                    log_path.display()
                );
            }
            let pid_file = tokio::fs::read_to_string(data.join("soloist.pid"))
                .await
                .unwrap_or_default();
            if pid_file.trim() == pid_str
                && let Ok(port_text) = tokio::fs::read_to_string(data.join("ws.port")).await
                && let Ok(port) = port_text.trim().parse::<u16>()
            {
                let endpoint = format!("ws://127.0.0.1:{port}");
                if let Ok(Ok((socket, _))) = timeout(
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
                "Soloist took too long to start; see {}",
                log_path.display()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        let shared = Arc::new(Shared::default());
        let (tx, rx) = mpsc::channel(32);
        let task = tokio::spawn(ws_loop(socket, endpoint, Arc::clone(&shared), events, rx));
        let player = Self {
            tx,
            shared,
            configured: AtomicBool::new(false),
            child: Mutex::new(Some(child)),
            task,
        };
        ensure!(
            player
                .shared
                .wait_until(Duration::from_secs(2), |s| s.received_auth)
                .await,
            "Soloist did not report its authentication state"
        );
        if has_credentials() {
            player
                .shared
                .wait_until(COMMAND_TIMEOUT, |s| s.logged_in)
                .await;
        }
        Ok(player)
    }

    pub fn is_invalid(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    pub fn logged_in(&self) -> bool {
        self.shared.state.lock().logged_in
    }

    async fn send(&self, command: &str, extra: Value) -> Result<()> {
        ensure!(
            self.logged_in(),
            "Soloist is not paired with Spotify; run `rspc login` to pair it"
        );
        let mut obj = extra.as_object().cloned().unwrap_or_default();
        obj.insert("type".into(), json!("command"));
        obj.insert("command".into(), json!(command));
        let (done, reply) = oneshot::channel();
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        let req = WsRequest {
            value: Value::Object(obj),
            deadline,
            done,
        };
        timeout(COMMAND_TIMEOUT, async {
            self.tx.send(req).await.context("Soloist is not running")?;
            reply.await.context("Soloist disconnected")?
        })
        .await
        .context("Soloist did not respond in time")?
    }

    pub async fn load(&self, uri: &str, request: u64, position_ms: u64, volume: u8) -> Result<()> {
        let active = self.shared.state.lock().active;
        if !active {
            self.send("activate", json!({})).await?;
        }
        if !self.configured.swap(true, Ordering::Relaxed) {
            let init = async {
                self.send("set_shuffle", json!({"enabled": false})).await?;
                self.send("set_repeat_context", json!({"enabled": false}))
                    .await?;
                self.send("set_repeat_track", json!({"enabled": false}))
                    .await
            }
            .await;
            if let Err(err) = init {
                self.configured.store(false, Ordering::Relaxed);
                return Err(err);
            }
        }
        if !active || self.shared.state.lock().volume != Some(volume) {
            self.set_volume(volume).await?;
            if !active {
                self.shared.state.lock().start_volume =
                    Some((volume, Instant::now() + VOLUME_DEFENSE));
            }
        }
        self.shared.update(|s| s.begin_request(uri, request));
        self.send("play", json!({"uri": uri})).await?;
        if position_ms > 0 {
            self.seek(position_ms).await?;
        }
        Ok(())
    }

    pub async fn pause(&self) -> Result<()> {
        self.shared.state.lock().manual_pause = true;
        self.send("pause", json!({})).await
    }

    pub async fn resume(&self) -> Result<()> {
        self.shared.state.lock().manual_pause = false;
        self.send("resume", json!({})).await
    }

    pub async fn stop(&self) {
        let was_active = {
            let mut s = self.shared.state.lock();
            let active = s.active && !s.status.is_quiet();
            s.mark_stopped();
            active
        };
        if was_active {
            let _ = self.send("pause", json!({})).await;
        }
    }

    pub async fn seek(&self, position_ms: u64) -> Result<()> {
        ensure!(
            self.shared
                .wait_until(COMMAND_TIMEOUT, |s| !s.is_loading())
                .await,
            "Spotify is still loading the selected track"
        );
        self.send(
            "seek",
            json!({"position_ms": position_ms.min(u32::MAX as u64)}),
        )
        .await
    }

    pub async fn set_volume(&self, volume: u8) -> Result<()> {
        let vol = volume.min(100);
        self.shared.state.lock().start_volume = None;
        self.send("set_volume", json!({"volume": vol})).await
    }

    pub async fn shutdown(&self) {
        self.task.abort();
        self.shared.close();
        let child = self.child.lock().take();
        if let Some(mut child) = child {
            terminate(&mut child).await;
        }
    }
}

async fn terminate(child: &mut Child) {
    use rustix::process::{Pid, Signal, kill_process};

    if let Some(pid) = child.id().and_then(|id| Pid::from_raw(id as i32))
        && kill_process(pid, Signal::TERM).is_ok()
        && matches!(
            timeout(Duration::from_millis(500), child.wait()).await,
            Ok(Ok(_))
        )
    {
        return;
    }
    // Child::kill also waits for the process to be reaped.
    let _ = child.kill().await;
}

impl Drop for SoloistPlayback {
    fn drop(&mut self) {
        // Cancelled startup can bypass shutdown. The child has kill_on_drop set.
        self.task.abort();
        self.shared.close();
    }
}
