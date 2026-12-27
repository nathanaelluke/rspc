use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use rspc::paths::{ensure_private_dir, write_private_file_atomic, xdg};
use std::{
    ffi::OsString,
    fs,
    io::{IsTerminal, Write},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode, ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

#[derive(Parser)]
#[command(
    version,
    about = "A terminal player for Spotify, local music and streams"
)]
struct Args {
    #[arg(
        long,
        global = true,
        help = "Use the isolated offline demonstration backend"
    )]
    demo: bool,
    #[arg(
        long,
        global = true,
        help = "Use your existing MPD and rmpc configuration for local files"
    )]
    local: bool,
    #[arg(long, global = true, help = "Path to the daemon's socket")]
    socket: Option<PathBuf>,
    #[arg(
        short,
        long,
        global = true,
        help = "Path to the RON configuration file"
    )]
    config: Option<PathBuf>,
    #[arg(long, global = true, help = "Path to the rspc-ui executable")]
    frontend: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Commands>,
    #[arg(last = true, help = "Arguments forwarded to rspc-ui")]
    frontend_args: Vec<OsString>,
}
#[derive(Subcommand)]
enum Commands {
    /// Run the Spotify engine in the foreground (also used by systemd).
    Daemon,
    /// Print daemon playback status without starting it.
    Status,
    /// Report direct audio output counters and backend errors.
    Doctor,
    /// Start Soloist and wait for Spotify Connect pairing.
    Pair,
    /// Stop the background engine and its playback.
    Stop,
    /// Add your past plays to GX from Spotify's data download. They stay on
    /// this computer.
    History {
        /// The downloaded zip file, or the folder with its contents.
        path: PathBuf,
    },
    /// Sign in to Spotify for library access and playback. Opening rspc for the
    /// first time does the same.
    Login {
        /// Authorize only the catalog, without setting up the audio player.
        #[arg(long)]
        catalog: bool,
        /// Restart the player and renew its authorization; stops playback.
        #[arg(long, conflicts_with = "catalog")]
        repair: bool,
        /// Enter a different Soloist API key; stops playback.
        #[arg(long, conflicts_with = "catalog")]
        new_key: bool,
        /// Use Spotify's official API for the library, playlists and search,
        /// through a free Spotify app of your own.
        #[arg(long, conflicts_with_all = ["catalog", "repair", "new_key"])]
        official: bool,
        /// Stop using the official API.
        #[arg(long, conflicts_with_all = ["catalog", "repair", "new_key", "official"])]
        no_official: bool,
    },
}

impl Args {
    fn validate_mode(&self) -> Result<()> {
        match self.command {
            Some(Commands::Login { .. } | Commands::Pair) if self.demo => {
                bail!("Spotify login is unavailable in demo mode")
            }
            Some(Commands::History { .. }) if self.demo => {
                bail!("History import is unavailable in demo mode")
            }
            _ => Ok(()),
        }
    }
}

struct Paths {
    socket: PathBuf,
    config: PathBuf,
    queue: PathBuf,
    log: PathBuf,
}
/// A file that could not be written completely must not stay behind, because it
/// would count as the user's own from then on.
fn install_if_absent(path: &Path, content: &str) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            write_private_file_atomic(path, content.as_bytes())
        }
        found => Ok(found.map(|_| ())?),
    }
}
/// SHA-256 of the default configurations of earlier versions. Add the current
/// one here before changing it.
const OLD_CONFIGS: [&str; 6] = [
    "ecae725b3dc952d726678284817d268ea76bd79d111a74d9cd5c611fc0f539f6",
    "662e33cf93b53afa8b33acefb876936312b8237cdbcf8ee68e49b17817d91820",
    "293e4c358d8b62788201a77c0c9e851372e2e71eb0ffc8069d0de6a816da825d",
    "81e6f8a68bdf561c5429fba02ae5aed6a13a24aeea3efcf5430b585d92369868",
    "72802b3bfba30e52a68134aaa3d172abaf58aca1c9e525f262d6273048d24d24",
    "31ac6d31f98a1438b9fd29dd61b822b9cc74027b137e9b75f81fc6497a36b774",
];
/// Bring a configuration that was never edited up to date, so that it gets new
/// tabs. Edited files and links to files elsewhere stay as they are. The old
/// one is kept for going back to an earlier version.
fn update_untouched(path: &Path, content: &str) -> Result<()> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Ok(());
    }
    let old = fs::read(path)?;
    let digest: String = openssl::sha::sha256(&old)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if OLD_CONFIGS.contains(&digest.as_str()) {
        write_private_file_atomic(&path.with_extension("ron.old"), &old)?;
        write_private_file_atomic(path, content.as_bytes())?;
    }
    Ok(())
}
impl Paths {
    fn new(args: &Args) -> Result<Self> {
        let config_dir = xdg("XDG_CONFIG_HOME", ".config").join("rspc");
        let state_dir = rspc::paths::state();
        let cache_dir = rspc::paths::cache();
        for dir in [&config_dir, &state_dir, &cache_dir] {
            ensure_private_dir(dir)?;
        }
        ensure_private_dir(&config_dir.join("themes"))?;
        install_if_absent(
            &config_dir.join("themes/default.ron"),
            include_str!("../config/themes/default.ron"),
        )?;
        let config = config_dir.join("config.ron");
        let default_config = include_str!("../config/config.ron");
        install_if_absent(&config, default_config)?;
        if let Err(error) = update_untouched(&config, default_config) {
            eprintln!("Cannot update {}: {error:#}", config.display());
        }
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| state_dir.join("run"));
        let runtime = runtime.join(if args.demo { "rspc-demo" } else { "rspc" });
        ensure_private_dir(&runtime)?;
        Ok(Self {
            socket: args
                .socket
                .clone()
                .unwrap_or_else(|| runtime.join("mpd.sock")),
            config: args.config.clone().unwrap_or(config),
            queue: state_dir.join(if args.demo {
                "demo-queue.json"
            } else {
                "queue.json"
            }),
            log: state_dir.join(if args.demo { "demo.log" } else { "daemon.log" }),
        })
    }
}
async fn request(socket: &Path, command: &str) -> Result<String> {
    tokio::time::timeout(Duration::from_secs(45), request_reply(socket, command))
        .await
        .context("rspc daemon response timed out")?
}
async fn request_reply(socket: &Path, command: &str) -> Result<String> {
    const MAX_REPLY: usize = 1024 * 1024;
    let stream = UnixStream::connect(socket)
        .await
        .context("rspc daemon is not running")?;
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let mut greeting = String::new();
    (&mut read).take(128).read_line(&mut greeting).await?;
    anyhow::ensure!(
        greeting.starts_with("OK MPD ") && greeting.ends_with('\n'),
        "invalid rspc daemon handshake"
    );
    write.write_all(format!("{command}\n").as_bytes()).await?;
    let mut output = String::new();
    loop {
        let mut line = String::new();
        anyhow::ensure!(
            (&mut read)
                .take((MAX_REPLY - output.len() + 1) as u64)
                .read_line(&mut line)
                .await?
                > 0,
            "daemon disconnected"
        );
        anyhow::ensure!(
            output.len() + line.len() <= MAX_REPLY && line.ends_with('\n'),
            "rspc daemon response exceeded its limit"
        );
        if line == "OK\n" {
            break;
        }
        if line.starts_with("ACK ") {
            bail!("{}", line.trim());
        }
        output.push_str(&line);
    }
    Ok(output)
}
async fn daemon_identity(socket: &Path) -> Option<String> {
    match tokio::time::timeout(Duration::from_secs(1), request(socket, "rspc_identity")).await {
        Ok(Ok(reply)) if reply.contains("name: rspc\n") => Some(reply),
        _ => None,
    }
}

async fn daemon_ready(socket: &Path, demo: bool) -> Result<bool> {
    let Some(identity) = daemon_identity(socket).await else {
        return Ok(false);
    };
    anyhow::ensure!(
        identity.contains(&format!("demo: {}\n", u8::from(demo))),
        "socket belongs to a different rspc mode; choose another socket"
    );
    Ok(true)
}
async fn start_daemon(args: &Args, paths: &Paths) -> Result<()> {
    if daemon_ready(&paths.socket, args.demo).await? {
        ensure_daemon_compatible(&paths.socket).await?;
        return Ok(());
    }
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&paths.log)?;
    let mut child = Command::new(std::env::current_exe()?);
    child.args([
        OsString::from("--socket"),
        paths.socket.as_os_str().to_owned(),
    ]);
    if let Some(config) = &args.config {
        child.arg("--config").arg(config);
    }
    if args.demo {
        child.arg("--demo");
    }
    child
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe and takes no arguments.
    unsafe {
        child.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = child.spawn()?;
    for _ in 0..100 {
        if daemon_ready(&paths.socket, args.demo).await? {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            bail!("daemon exited with {status}; see {}", paths.log.display());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("daemon did not become ready; see {}", paths.log.display())
}
async fn ensure_daemon_compatible(socket: &Path) -> Result<()> {
    let commands = request(socket, "commands").await?;
    // The newest commands. Without them, new features would silently be missing.
    anyhow::ensure!(
        ["rspc_library_toggle", "rspc_gx", "crossfade"]
            .iter()
            .all(|command| commands
                .lines()
                .any(|line| line.strip_prefix("command: ") == Some(*command))),
        "The running rspc daemon is older than this build. Run `rspc stop`, then reopen rspc to load the updated daemon."
    );
    Ok(())
}
fn frontend(args: &Args) -> Result<PathBuf> {
    let path = match &args.frontend {
        Some(path) => path.clone(),
        None => std::env::current_exe()?.with_file_name("rspc-ui"),
    };
    anyhow::ensure!(
        path.is_file(),
        "Frontend missing: {}. Build with `cargo build -p rspc -p rspc-ui`.",
        path.display()
    );
    Ok(path)
}

/// Whether the options in front of the command already say which config to use.
/// The interface accepts them only once, and `config -c` means something else.
fn chooses_config(frontend_args: &[OsString]) -> bool {
    let mut args = frontend_args.iter().map(|arg| arg.to_string_lossy());
    while let Some(arg) = args.next().filter(|arg| arg.starts_with('-')) {
        match &*arg {
            "--config" | "--clean" => return true,
            "-a" | "--address" | "-p" | "--password" | "-t" | "--theme" | "--partition" => {
                args.next();
            }
            _ if arg.starts_with("-c") || arg.starts_with("--config=") => return true,
            _ => {}
        }
    }
    false
}

fn frontend_exit(status: ExitStatus) -> Result<ExitCode> {
    let code = status
        .code()
        .with_context(|| format!("rspc interface exited with {status}"))?;
    Ok(ExitCode::from(u8::try_from(code)?))
}

async fn local(args: &Args) -> Result<ExitCode> {
    anyhow::ensure!(
        args.command.is_none(),
        "--local forwards frontend commands after --"
    );
    let config = args
        .config
        .clone()
        .unwrap_or_else(|| xdg("XDG_CONFIG_HOME", ".config").join("rmpc/config.ron"));
    let mut command = tokio::process::Command::new(frontend(args)?);
    if (args.config.is_some() || config.is_file()) && !chooses_config(&args.frontend_args) {
        command.arg("--config").arg(config);
    }
    if let Some(address) = &args.socket {
        command.arg("--address").arg(address);
    }
    let status = command.args(&args.frontend_args).status().await?;
    frontend_exit(status)
}

fn main() -> Result<ExitCode> {
    let args = Args::parse();
    args.validate_mode()?;
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if matches!(args.command, Some(Commands::Daemon)) {
        // SAFETY: Set glibc's process-wide arena limit before Tokio starts workers.
        unsafe { libc::mallopt(libc::M_ARENA_MAX, 2) };
    }
    run(args)
}

#[tokio::main(worker_threads = 2)]
async fn run(args: Args) -> Result<ExitCode> {
    if args.local {
        return local(&args).await;
    }
    let paths = Paths::new(&args)?;
    match args.command {
        Some(Commands::Daemon) => {
            rspc::run_daemon(rspc::DaemonOptions {
                config: args.config,
                socket: paths.socket,
                queue: paths.queue,
                demo: args.demo,
            })
            .await
        }
        Some(Commands::Pair) => pair(&args, &paths).await,
        // The daemon notices either change by itself.
        Some(Commands::Login { official: true, .. }) => rspc::setup::official().await,
        Some(Commands::Login {
            no_official: true, ..
        }) => rspc::setup::unofficial(),
        Some(Commands::Login {
            catalog: false,
            repair,
            new_key,
            ..
        }) => {
            if repair && daemon_identity(&paths.socket).await.is_some() {
                stop(&paths).await?;
            }
            login(&args, &paths, new_key, false).await.map(|_| ())
        }
        Some(Commands::Doctor) => {
            print!("{}", request(&paths.socket, "rspc_diagnostics").await?);
            Ok(())
        }
        Some(Commands::Status) => {
            print!("{}", request(&paths.socket, "status").await?);
            Ok(())
        }
        Some(Commands::Stop) => stop(&paths).await,
        Some(Commands::History { path }) => {
            let count = rspc::import_history(&path)?;
            println!("Added {count} plays to your listening history.");
            if daemon_identity(&paths.socket).await.is_some() {
                request(&paths.socket, "rspc_gx_reload").await?;
            }
            Ok(())
        }
        Some(Commands::Login { catalog: true, .. }) => {
            anyhow::ensure!(
                daemon_identity(&paths.socket).await.is_none(),
                "Stop the daemon with `rspc stop` before changing the Spotify login."
            );
            rspc::setup::catalog().await
        }
        None => {
            let frontend = frontend(&args)?;
            first_launch(&args, &paths).await?;
            start_daemon(&args, &paths).await?;
            let status = tokio::process::Command::new(frontend)
                .arg("--config")
                .arg(&paths.config)
                .arg("--address")
                .arg(&paths.socket)
                .args(&args.frontend_args)
                .status()
                .await?;
            return frontend_exit(status);
        }
    }?;
    Ok(ExitCode::SUCCESS)
}

async fn stop(paths: &Paths) -> Result<()> {
    request(&paths.socket, "rspc_shutdown").await?;
    // An unresponsive player gets several seconds before it is killed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        if !paths.socket.exists() {
            println!("rspc daemon stopped");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!("rspc daemon is still stopping; see {}", paths.log.display())
}

async fn pair(args: &Args, paths: &Paths) -> Result<()> {
    rspc::setup::player_key(false, false)?;
    start_daemon(args, paths).await?;
    let reply = request(&paths.socket, "rspc_pair").await?;
    let name = reply
        .lines()
        .find_map(|line| line.strip_prefix("device: "))
        .unwrap_or("rspc");
    println!("Select {name} in Spotify's device menu if it is not paired yet.");
    for _ in 0..300 {
        if request(&paths.socket, "rspc_diagnostics")
            .await?
            .contains("logged_in: 1\n")
        {
            request(&paths.socket, "rspc_check_spotify").await?;
            println!("Spotify playback paired.");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    bail!("Soloist is still waiting for pairing; select {name} in Spotify and run rspc doctor.")
}

/// Offer the Spotify sign-in before the interface opens, so that a new user
/// only has to run `rspc`. Scripts, demos and finished setups are unaffected.
async fn first_launch(args: &Args, paths: &Paths) -> Result<()> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if args.demo || !args.frontend_args.is_empty() || !interactive || !rspc::setup::needed() {
        return Ok(());
    }
    if let Err(error) = login(args, paths, false, true).await {
        // Local music must stay reachable while Spotify is not.
        println!("\nSpotify sign-in did not finish: {error:#}");
        print!("Press Enter to open rspc anyway, or Ctrl-C to quit. ");
        std::io::stdout().flush()?;
        std::io::stdin().read_line(&mut String::new())?;
    }
    Ok(())
}

/// Returns false if the user chose to continue without Spotify.
async fn login(args: &Args, paths: &Paths, new_key: bool, optional: bool) -> Result<bool> {
    if daemon_identity(&paths.socket).await.is_some() {
        anyhow::ensure!(
            request(&paths.socket, "commands")
                .await?
                .contains("command: rspc_login\n"),
            "The running daemon needs an update: run rspc stop, then rspc login."
        );
    }
    if !rspc::setup::sign_in(new_key, optional).await? {
        return Ok(false);
    }
    println!("Connecting the player...");
    if new_key && daemon_identity(&paths.socket).await.is_some() {
        // The running player keeps the previous key until it restarts.
        stop(paths).await?;
    }
    start_daemon(args, paths).await?;
    request(&paths.socket, "rspc_login").await.context(
        "Automatic sign-in failed. Try rspc pair on the same network as your Spotify app. If your Soloist key changed, run rspc login --new-key",
    )?;
    println!("Signed in to Spotify.");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_options_before_the_command_choose_the_config() {
        for (args, expected) in [
            ("-c a.ron", true),
            ("-ca.ron status", true),
            ("-c=a.ron status", true),
            ("-a host --config=a.ron status", true),
            ("--clean", true),
            ("config -c", false),
            ("-t theme.ron config -c", false),
            ("status", false),
        ] {
            let args: Vec<OsString> = args.split(' ').map(Into::into).collect();
            assert_eq!(chooses_config(&args), expected, "{args:?}");
        }
    }

    #[test]
    fn defaults_are_installed_whole_and_never_over_an_existing_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.ron");
        install_if_absent(&path, "default").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "default");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        install_if_absent(&path, "other").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "default");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        // The target may only be missing for now, such as on an unmounted disk.
        let link = directory.path().join("link.ron");
        symlink("missing.ron", &link).unwrap();
        install_if_absent(&link, "default").unwrap();
        assert!(link.is_symlink());
    }

    #[test]
    fn only_an_untouched_configuration_is_brought_up_to_date() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.ron");
        let old = include_str!("../config/config.ron")
            .replace("    modal_max_aspect_ratio: Some(2.0),\n", "")
            .replace(
                r#"        (
            name: "GX",
            pane: Split(direction: Vertical, panes: [
                (size: "100%", pane: Pane(GX)),
            ]),
        ),
"#,
                "",
            );
        fs::write(&path, &old).unwrap();
        update_untouched(&path, "new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        let kept = directory.path().join("config.ron.old");
        assert_eq!(fs::read_to_string(kept).unwrap(), old);

        let edited = old.replace("volume_step: 5", "volume_step: 2");
        fs::write(&path, &edited).unwrap();
        update_untouched(&path, "new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);

        let target = directory.path().join("dotfiles.ron");
        fs::write(&target, &old).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        update_untouched(&path, "new").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), old);
    }
    #[tokio::test]
    async fn launcher_rejects_an_oversized_daemon_greeting() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.write_all(&vec![b'x'; 512]).await;
        });
        assert!(request(&socket, "status").await.is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn launcher_bounds_unterminated_daemon_responses() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"OK MPD 0.24.0\n").await.unwrap();
            let mut read = BufReader::new(stream);
            let mut line = String::new();
            read.read_line(&mut line).await.unwrap();
            let _ = read.get_mut().write_all(&vec![b'x'; 1024 * 1024 + 1]).await;
        });
        assert!(request(&socket, "status").await.is_err());
        server.await.unwrap();
    }
    #[tokio::test]
    async fn launcher_detects_stale_daemons_before_opening_the_interface() {
        for (commands, supported) in [
            ("command: status\n", false),
            (
                "command: rspc_library_add\ncommand: rspc_library_remove\n",
                false,
            ),
            (
                "command: rspc_library_add\ncommand: rspc_library_remove\ncommand: rspc_library_toggle\n",
                false,
            ),
            (
                "command: crossfade\ncommand: rspc_gx\ncommand: rspc_library_toggle\n",
                true,
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("daemon.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                stream.write_all(b"OK MPD 0.24.0\n").await.unwrap();
                let mut read = BufReader::new(stream);
                let mut line = String::new();
                read.read_line(&mut line).await.unwrap();
                assert_eq!(line, "commands\n");
                read.get_mut()
                    .write_all(format!("{commands}OK\n").as_bytes())
                    .await
                    .unwrap();
            });
            let result = ensure_daemon_compatible(&socket).await;
            if supported {
                result.unwrap();
            } else {
                assert!(result.unwrap_err().to_string().contains("rspc stop"));
            }
            server.await.unwrap();
        }
    }
    #[test]
    fn demo_cannot_change_spotify_credentials_or_import_real_history() {
        for command in [
            &["login"][..],
            &["login", "--catalog"],
            &["login", "--official"],
            &["login", "--no-official"],
            &["login", "--repair"],
            &["login", "--new-key"],
            &["pair"],
            &["history", "plays.zip"],
        ] {
            let args = Args::try_parse_from(["rspc", "--demo"].iter().chain(command)).unwrap();
            assert!(args.validate_mode().is_err(), "{command:?}");
        }
        for command in ["status", "daemon", "doctor", "stop"] {
            Args::try_parse_from(["rspc", "--demo", command])
                .unwrap()
                .validate_mode()
                .unwrap();
        }
    }

    #[test]
    fn pairing_repair_and_catalog_login_cannot_run_together() {
        assert!(Args::try_parse_from(["rspc", "login", "--repair", "--catalog"]).is_err());
        for other in ["--catalog", "--repair", "--new-key", "--no-official"] {
            assert!(Args::try_parse_from(["rspc", "login", "--official", other]).is_err());
        }
        assert!(matches!(
            Args::try_parse_from(["rspc", "login"]).unwrap().command,
            Some(Commands::Login {
                catalog: false,
                repair: false,
                new_key: false,
                official: false,
                no_official: false,
            })
        ));
        assert!(matches!(
            Args::try_parse_from(["rspc", "login", "--repair"])
                .unwrap()
                .command,
            Some(Commands::Login {
                catalog: false,
                repair: true,
                new_key: false,
                ..
            })
        ));
    }
}
