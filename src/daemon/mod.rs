//! The background process: it plays music, and interfaces connect to its socket.
mod catalog;
mod engine;
mod filter;
mod gx;
pub use gx::import_history;
mod local;
mod options;
mod protocol;
mod queue;
#[cfg(test)]
mod tests;

use crate::spotify::Account;
use anyhow::{Context, Result};
use catalog::Catalog;
use engine::Engine;
use std::{
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{net::UnixListener, task::JoinSet, time::sleep};

/// What a client can wait for changes of. These are MPD's names, except for GX.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum Subsystem {
    Database,
    StoredPlaylist,
    Playlist,
    Player,
    Mixer,
    Options,
    #[strum(serialize = "rspc_gx")]
    Gx,
}

pub struct DaemonOptions {
    pub config: Option<PathBuf>,
    pub socket: PathBuf,
    pub queue: PathBuf,
    pub demo: bool,
}
/// Removes the socket at the end, unless another process has replaced it.
struct SocketGuard {
    path: PathBuf,
    inode: u64,
}
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let file = std::fs::symlink_metadata(&self.path);
        if file.is_ok_and(|file| file.ino() == self.inode) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
pub fn lock_path(socket: &Path) -> PathBuf {
    let mut path = socket.as_os_str().to_os_string();
    path.push(".lock");
    path.into()
}
/// Remove what a killed process left behind. The caller holds the lock.
async fn remove_stale_socket(path: &Path) -> Result<()> {
    let Ok(file) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    let is_socket = file.file_type().is_socket();
    anyhow::ensure!(is_socket, "there is already a file in place of the socket");
    let connect = tokio::net::UnixStream::connect(path);
    match tokio::time::timeout(Duration::from_secs(1), connect).await {
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
            Ok(std::fs::remove_file(path)?)
        }
        Ok(Err(error)) => Err(error).context("could not check who uses the socket"),
        _ => anyhow::bail!("another program already uses {}", path.display()),
    }
}
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

fn format_log(
    writer: &mut dyn std::io::Write,
    now: &mut flexi_logger::DeferredNow,
    record: &log::Record,
) -> std::io::Result<()> {
    write!(
        writer,
        "{} [{}] {}: {}",
        now.now_utc_owned().to_rfc3339(),
        record.level(),
        record.target(),
        record.args()
    )
}

struct Connected(Arc<Engine>);
impl Connected {
    fn new(engine: Arc<Engine>) -> Self {
        engine.clients.send_modify(|count| *count += 1);
        Self(engine)
    }
}
impl Drop for Connected {
    fn drop(&mut self) {
        self.0.clients.send_modify(|count| *count -= 1);
    }
}
/// Take the lock and listen on the socket. The lock is held as long as the file is
/// open.
async fn open_socket(path: &Path) -> Result<(std::fs::File, UnixListener, SocketGuard)> {
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path(path))?;
    lock.try_lock().context("rspc is already running")?;
    remove_stale_socket(path).await?;
    let listener = UnixListener::bind(path)?;
    let guard = SocketGuard {
        path: path.to_owned(),
        inode: std::fs::symlink_metadata(path)?.ino(),
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok((lock, listener, guard))
}

async fn configure(engine: &Engine, config: Option<PathBuf>) {
    let config = config
        .unwrap_or_else(|| crate::paths::xdg("XDG_CONFIG_HOME", ".config").join("rspc/config.ron"));
    let (mpd, cache_size, gx) = {
        let mut settings = engine.catalog.settings.lock();
        if let Err(error) = settings.configure(Some(config)) {
            // The interface explains config errors. Music must still play, and the
            // settings load as soon as the file is fixed.
            log::warn!("the config is not used until it is fixed: {error:#}");
        }
        (
            settings.mpd.clone(),
            settings.player.cache_size_mb,
            settings.gx,
        )
    };
    if !engine.catalog.account.is_demo() {
        engine.catalog.local.configure(&mpd).await;
        engine.catalog.account.set_audio_cache_mb(cache_size);
    }
    engine.gx.configure(gx);
}

/// Do something now and then every `period`, but never twice at the same time.
fn repeat<F: Future<Output = ()> + Send + 'static>(
    tasks: &mut JoinSet<()>,
    engine: &Arc<Engine>,
    period: Duration,
    work: impl Fn(Arc<Engine>) -> F + Send + 'static,
) {
    let engine = Arc::clone(engine);
    tasks.spawn(async move {
        let mut clock = tokio::time::interval(period);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            clock.tick().await;
            work(Arc::clone(&engine)).await;
        }
    });
}

/// The tasks that need Spotify, MPD or the user's files.
fn start_background_work(engine: &Arc<Engine>, tasks: &mut JoinSet<()>) {
    let watching = Arc::clone(engine);
    tasks.spawn(async move {
        let changed = |files| {
            watching.changed([Subsystem::StoredPlaylist]);
            if files {
                watching.changed([Subsystem::Database]);
            }
        };
        watching.catalog.local.watch(changed).await;
    });
    tasks.spawn(warm_catalog(Arc::clone(engine)));
    let refreshed = Arc::clone(engine);
    tasks.spawn(async move {
        let mut changes = refreshed.catalog.changes.subscribe();
        while changes.changed().await.is_ok() {
            // More replies usually follow.
            sleep(Duration::from_secs(2)).await;
            changes.mark_unchanged();
            refreshed.changed([Subsystem::Database]);
        }
    });
    let hour = Duration::from_secs(60 * 60);
    repeat(tasks, engine, hour, async |engine| {
        let trim = move || {
            engine.catalog.trim();
            trim_logs();
        };
        let _ = tokio::task::spawn_blocking(trim).await;
    });
}

/// Load the library ahead of time and keep it current while someone uses rspc.
async fn warm_catalog(engine: Arc<Engine>) {
    let mut clients = engine.clients.subscribe();
    loop {
        let signed_in = tokio::task::spawn_blocking(crate::credentials_available).await;
        if !matches!(signed_in, Ok(Ok(true))) {
            sleep(Duration::from_secs(10)).await;
            continue;
        }
        engine.catalog.warm().await;
        sleep(Duration::from_secs(15 * 60)).await;
        // Nothing displays new data without an interface, so wait for one
        // instead of polling Spotify.
        let _ = clients.wait_for(|count| *count > 0).await;
    }
}

fn trim_logs() {
    for name in ["daemon.log", "soloist.log"] {
        let path = crate::paths::state().join(name);
        if let Err(error) = crate::paths::limit_log(&path, MAX_LOG_BYTES) {
            log::debug!("trimming {name}: {error}");
        }
    }
}

/// Save changes until the sender is used or dropped.
async fn save_changes(engine: Arc<Engine>, mut stop: tokio::sync::oneshot::Receiver<()>) {
    let mut clock = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = clock.tick() => {
                if let Err(error) = engine.flush().await {
                    log::error!("saving the session: {error:#}");
                    // Report a full disk once instead of every 250 ms.
                    clock.reset_after(Duration::from_secs(5));
                }
            }
        }
    }
}

/// Accept clients until the daemon is told to stop or one of its tasks fails.
async fn serve_clients(
    listener: &UnixListener,
    engine: &Arc<Engine>,
    tasks: &mut JoinSet<()>,
) -> Result<()> {
    let mut shutdown = engine.shutdown.subscribe();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let mut clients = JoinSet::new();
    let result = loop {
        tokio::select! {
            connection = listener.accept() => {
                let Ok((connection, _)) = connection else {
                    // Playback must outlive a shortage of file descriptors.
                    sleep(Duration::from_millis(250)).await;
                    continue;
                };
                let connected = Connected::new(Arc::clone(engine));
                clients.spawn(async move {
                    let engine = Arc::clone(&connected.0);
                    if let Err(error) = protocol::serve(connection, engine).await {
                        log::debug!("frontend disconnected: {error}");
                    }
                });
            }
            Some(result) = clients.join_next() => {
                // One frontend's failure must not take playback down with it.
                if let Err(error) = result {
                    log::error!("frontend connection failed: {error}");
                }
            }
            Some(result) = tasks.join_next() => {
                if let Err(error) = result {
                    break Err(error.into());
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break Ok(()); }
            }
            _ = term.recv() => break Ok(()),
            result = &mut interrupt => break result.map_err(Into::into),
        }
    };
    clients.shutdown().await;
    result
}

pub async fn run_daemon(options: DaemonOptions) -> Result<()> {
    let _ = flexi_logger::Logger::try_with_str("info")
        .map(|logger| logger.log_to_stderr().format(format_log).start());
    let (lock, listener, socket) = open_socket(&options.socket).await?;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let engine = if options.demo {
        Engine::demo(options.queue, tx).await?
    } else {
        let recent = crate::paths::state().join("recent.json");
        let account = Account::spotify(Some(recent));
        let catalog = Catalog::new(account, catalog::directory());
        let gx = gx::Files::next_to(&options.queue);
        Engine::new(catalog, Some(gx), options.queue, tx).await?
    };
    configure(&engine, options.config).await;
    let mut tasks = JoinSet::new();
    if !options.demo {
        start_background_work(&engine, &mut tasks);
    }
    tasks.spawn(gx::keep_queue_filled(Arc::clone(&engine)));
    tasks.spawn(gx::keep_map_current(Arc::clone(&engine)));
    let (stop_saving, stopped) = tokio::sync::oneshot::channel();
    let saving = tokio::spawn(save_changes(Arc::clone(&engine), stopped));
    let updates = Arc::clone(&engine);
    tasks.spawn(async move {
        while let Some(update) = events.recv().await {
            if let Err(error) = updates
                .audio_event(update.backend, update.epoch, update.event)
                .await
            {
                log::error!("player event: {error}");
            }
        }
    });
    let tick = Duration::from_millis(if options.demo { 100 } else { 250 });
    repeat(&mut tasks, &engine, tick, async |engine| {
        if let Err(error) = engine.tick().await {
            log::error!("player tick: {error}");
        }
    });
    let result = serve_clients(&listener, &engine, &mut tasks).await;
    tasks.shutdown().await;
    let _ = stop_saving.send(());
    let _ = saving.await;
    // An interrupted task may have changed the queue without announcing it.
    // Save before stopping the players, which can take longer than the caller
    // waits.
    engine.mark_dirty();
    let saved = engine.flush().await;
    engine.stop().await;
    engine.gx.flush_history().await;
    engine.shutdown_audio().await;
    drop(listener);
    drop(socket);
    drop(lock);
    result.and(saved)
}
