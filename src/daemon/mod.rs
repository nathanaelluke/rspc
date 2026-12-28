mod catalog;
mod command_error;
mod crossfade;
mod engine;
mod filter;
mod gx;
pub use gx::import_history;
mod local;
mod options;
mod protocol;
mod queue;
mod subsystem;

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
use subsystem::Subsystem;
use tokio::{net::UnixListener, task::JoinSet};
pub struct DaemonOptions {
    /// An explicit config also supplies the fallback top-level MPD settings.
    /// Otherwise use rspc's config and look for those settings in rmpc's.
    pub config: Option<PathBuf>,
    pub socket: PathBuf,
    pub queue: PathBuf,
    pub demo: bool,
}
struct SocketGuard {
    path: PathBuf,
    dev: u64,
    ino: u64,
}
impl SocketGuard {
    fn new(path: PathBuf) -> Result<Self> {
        let metadata = std::fs::symlink_metadata(&path)?;
        Ok(Self {
            path,
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
}
impl Drop for SocketGuard {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path)
            && metadata.file_type().is_socket()
            && metadata.dev() == self.dev
            && metadata.ino() == self.ino
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
pub fn lock_path(socket: &Path) -> PathBuf {
    let mut path = socket.as_os_str().to_os_string();
    path.push(".lock");
    path.into()
}
async fn remove_stale_socket(path: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        metadata.file_type().is_socket(),
        "there is already a file in place of the socket"
    );
    match tokio::time::timeout(
        Duration::from_secs(1),
        tokio::net::UnixStream::connect(path),
    )
    .await
    {
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
        Ok(Ok(_)) => anyhow::bail!("another program already uses {}", path.display()),
        Ok(Err(error)) => return Err(error).context("could not check who uses the socket"),
        Err(_) => anyhow::bail!("the program that uses {} does not answer", path.display()),
    }
    let current = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        current.file_type().is_socket()
            && current.dev() == metadata.dev()
            && current.ino() == metadata.ino(),
        "another rspc started at the same time"
    );
    std::fs::remove_file(path)?;
    Ok(())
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

/// Errors that end one connection attempt or pass once resources are free.
/// Anything else means the listener itself is broken.
fn accept_can_recover(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::EMFILE
                | libc::ENFILE
                | libc::ENOBUFS
                | libc::ENOMEM
                | libc::ECONNABORTED
                | libc::EINTR
                | libc::EAGAIN
                | libc::EPERM
        )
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
    let guard = SocketGuard::new(path.to_owned())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok((lock, listener, guard))
}

fn configure(engine: &Engine, explicit: Option<&Path>) {
    let config = explicit.map_or_else(
        || crate::paths::xdg("XDG_CONFIG_HOME", ".config").join("rspc/config.ron"),
        Path::to_owned,
    );
    let mut settings = engine.catalog.settings.lock();
    if let Err(error) = settings.configure(Some(config)) {
        // The interface explains config errors. Music must still play, and the
        // settings load as soon as the file is fixed.
        log::warn!("the config is not used until it is fixed: {error:#}");
    }
    if !engine.catalog.account.is_demo() {
        engine.catalog.local.configure(&settings.mpd, explicit);
    }
    engine.gx.configure(settings.gx);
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
    engine.watch_local();
    let mixer = Arc::clone(engine);
    tasks.spawn(async move {
        mixer.seed_volume().await;
    });
    let audio = Arc::clone(engine);
    tasks.spawn(async move {
        if let Err(error) = audio.prepare_audio().await {
            log::warn!("audio setup: {error}");
        }
    });
    tasks.spawn(warm_catalog(Arc::clone(engine)));
    repeat(tasks, engine, Duration::from_secs(30), async |_| {
        if crate::credentials_available().unwrap_or(false)
            && let Err(error) = crate::spotify::connection::maintain().await
        {
            log::debug!("Spotify session maintenance: {error}");
        }
    });
    repeat(tasks, engine, Duration::from_secs(5 * 60), async |engine| {
        engine.catalog.trim_memory().await;
    });
    repeat(
        tasks,
        engine,
        Duration::from_secs(60 * 60),
        async |engine| {
            engine.catalog.trim_cache().await;
            let _ = tokio::task::spawn_blocking(trim_logs).await;
        },
    );
    repeat(tasks, engine, Duration::from_secs(1), async |engine| {
        engine.prepare_crossfade().await;
    });
}

/// Load the library ahead of time and keep it current while someone uses rspc.
async fn warm_catalog(engine: Arc<Engine>) {
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut signed_out_delay = Duration::from_secs(1);
    loop {
        let signed_in = tokio::task::spawn_blocking(crate::credentials_available)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
        if !signed_in {
            tokio::time::sleep(signed_out_delay).await;
            signed_out_delay = (signed_out_delay * 2).min(Duration::from_secs(30));
            continue;
        }
        signed_out_delay = Duration::from_secs(1);
        let progress = engine.catalog.warm().await;
        if progress.changed {
            engine.changed([Subsystem::Database]);
        }
        if progress.pending {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        }
        engine.catalog.trim_memory().await;
        tokio::time::sleep(Duration::from_secs(15 * 60)).await;
        // Nothing displays new data without an interface, so wait for one
        // instead of polling Spotify.
        let mut clients = engine.clients.subscribe();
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
    let mut accept_paused: Option<tokio::time::Instant> = None;
    let mut accept_failing = false;
    let result = loop {
        tokio::select! {
            connection = listener.accept(), if accept_paused.is_none() => {
                let (connection, _) = match connection {
                    Ok(connection) => connection,
                    Err(error) if accept_can_recover(&error) => {
                        // Playback must outlive a shortage of file descriptors.
                        if !accept_failing {
                            log::warn!("cannot accept frontends for now: {error}");
                        }
                        accept_failing = true;
                        accept_paused =
                            Some(tokio::time::Instant::now() + Duration::from_millis(250));
                        continue;
                    }
                    Err(error) => break Err(error.into()),
                };
                accept_failing = false;
                let connected = Connected::new(Arc::clone(engine));
                clients.spawn(async move {
                    let engine = Arc::clone(&connected.0);
                    if let Err(error) = protocol::serve(connection, engine).await {
                        log::debug!("frontend disconnected: {error}");
                    }
                });
            }
            _ = async {
                match accept_paused {
                    Some(until) => tokio::time::sleep_until(until).await,
                    None => std::future::pending().await,
                }
            } => accept_paused = None,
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
        crate::spotify::connection::enable();
        let recent = crate::paths::state().join("recent.json");
        let account = Account::spotify(Some(recent));
        let catalog = Catalog::new(account, Some(catalog::directory()));
        let gx = gx::Files::next_to(&options.queue);
        Engine::new(catalog, Some(gx), options.queue, tx).await?
    };
    configure(&engine, options.config.as_deref());
    let mut tasks = JoinSet::new();
    if !options.demo {
        start_background_work(&engine, &mut tasks);
    }
    tasks.spawn(gx::run(
        Arc::clone(&engine),
        gx::keep_queue_filled(Arc::clone(&engine)),
    ));
    tasks.spawn(gx::run(
        Arc::clone(&engine),
        gx::keep_map_current(Arc::clone(&engine)),
    ));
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
    let tick = Duration::from_millis(if options.demo { 100 } else { 1000 });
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

#[cfg(test)]
mod startup_socket_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn options(dir: &Path, socket: &str) -> DaemonOptions {
        DaemonOptions {
            config: Some(dir.join("config.ron")),
            socket: dir.join(socket),
            queue: dir.join(format!("{socket}.json")),
            demo: true,
        }
    }

    async fn wait_ready(path: &Path) {
        for _ in 0..100 {
            if tokio::net::UnixStream::connect(path).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("daemon did not start: {}", path.display());
    }

    async fn shutdown(path: &Path) {
        let stream = tokio::net::UnixStream::connect(path).await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        stream
            .get_mut()
            .write_all(b"rspc_shutdown\n")
            .await
            .unwrap();
        line.clear();
        stream.read_line(&mut line).await.unwrap();
        assert_eq!(line, "OK\n");
    }

    #[tokio::test]
    async fn startup_socket_refuses_live_listener_and_reuses_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mpd.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let inode = std::fs::symlink_metadata(&path).unwrap().ino();
        let error = run_daemon(options(dir.path(), "mpd.sock"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("another program already uses"));
        assert_eq!(std::fs::symlink_metadata(&path).unwrap().ino(), inode);
        assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
        drop(listener);
        let daemon = tokio::spawn(run_daemon(options(dir.path(), "mpd.sock")));
        wait_ready(&path).await;
        shutdown(&path).await;
        daemon.await.unwrap().unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn startup_socket_guard_preserves_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mpd.sock");
        let daemon = tokio::spawn(run_daemon(options(dir.path(), "mpd.sock")));
        wait_ready(&path).await;
        let stream = tokio::net::UnixStream::connect(&path).await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        let replacement = UnixListener::bind(&path).unwrap();
        stream
            .get_mut()
            .write_all(b"rspc_shutdown\n")
            .await
            .unwrap();
        daemon.await.unwrap().unwrap();
        assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
        drop(replacement);
    }

    #[tokio::test]
    async fn startup_socket_names_have_distinct_locks() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("player.sock");
        let second = dir.path().join("player.socket");
        assert_ne!(lock_path(&first), lock_path(&second));
        let a = tokio::spawn(run_daemon(options(dir.path(), "player.sock")));
        let b = tokio::spawn(run_daemon(options(dir.path(), "player.socket")));
        wait_ready(&first).await;
        wait_ready(&second).await;
        shutdown(&first).await;
        a.await.unwrap().unwrap();
        assert!(tokio::net::UnixStream::connect(&second).await.is_ok());
        shutdown(&second).await;
        b.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn startup_socket_can_restart_after_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("player.sock");
        let a = tokio::spawn(run_daemon(options(dir.path(), "player.sock")));
        wait_ready(&path).await;
        shutdown(&path).await;
        a.await.unwrap().unwrap();
        let b = tokio::spawn(run_daemon(options(dir.path(), "player.sock")));
        wait_ready(&path).await;
        assert!(path.exists());
        shutdown(&path).await;
        b.await.unwrap().unwrap();
    }
}
