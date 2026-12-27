mod client;
mod default_config;
mod doctor;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use client::{ensure_same_version, identity, request};
use rspc::paths::{ensure_private_dir, xdg};
use std::{
    ffi::OsString,
    fs,
    io::{IsTerminal, Write},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode, ExitStatus, Stdio},
    time::Duration,
};

#[derive(Parser)]
#[command(
    version,
    about = "A terminal player for Spotify, local music and streams"
)]
struct Args {
    /// Try rspc with a few made-up songs, without Spotify and MPD.
    #[arg(long, global = true)]
    demo: bool,
    /// Control your own MPD directly, with the config of rmpc and without Spotify.
    #[arg(long, global = true)]
    local: bool,
    /// Use this socket to reach the part of rspc that runs in the background.
    #[arg(long, global = true, value_name = "FILE")]
    socket: Option<PathBuf>,
    /// Use this config instead of ~/.config/rspc/config.ron.
    #[arg(short, long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Open this program instead of the rspc-ui next to rspc.
    #[arg(long, global = true, value_name = "FILE")]
    frontend: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Commands>,
    /// Commands and options for the interface, see `rspc -- --help`.
    #[arg(last = true, value_name = "ARGUMENTS")]
    frontend_args: Vec<OsString>,
}
#[derive(Subcommand)]
enum Commands {
    /// Play in the foreground, without the interface. This is what a systemd
    /// service runs.
    Daemon,
    /// Show what is playing, like MPD's `status` command.
    Status,
    /// Show whether Soloist, the Spotify library, MPD and GX work.
    Doctor {
        /// Show everything rspc knows, for a bug report.
        #[arg(long)]
        raw: bool,
    },
    /// Sign in by picking rspc from the devices in a Spotify app on the same
    /// network.
    Pair,
    /// Stop the music and the part of rspc that runs in the background.
    Stop,
    /// Add your past plays to GX from Spotify's data download. They stay on
    /// this computer.
    History {
        /// The downloaded zip file, or the folder with its contents.
        path: PathBuf,
    },
    /// Sign in to Spotify in the browser. Opening rspc for the first time does
    /// the same.
    Login {
        /// Only sign in to the library, without setting up Soloist.
        #[arg(long)]
        catalog: bool,
        /// Restart Soloist and sign it in again. This stops the music.
        #[arg(long, conflicts_with = "catalog")]
        repair: bool,
        /// Enter a different Soloist API key. This stops the music.
        #[arg(long, conflicts_with = "catalog")]
        new_key: bool,
    },
}

impl Args {
    fn validate_mode(&self) -> Result<()> {
        match self.command {
            Some(Commands::Login { .. } | Commands::Pair) if self.demo => {
                bail!("The demo has no Spotify login")
            }
            Some(Commands::History { .. }) if self.demo => {
                bail!("The demo has no listening history")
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
impl Paths {
    fn new(args: &Args) -> Result<Self> {
        let config_dir = xdg("XDG_CONFIG_HOME", ".config").join("rspc");
        let state_dir = rspc::paths::state();
        let cache_dir = rspc::paths::cache();
        for dir in [&config_dir, &state_dir, &cache_dir] {
            ensure_private_dir(dir)?;
        }
        let themes = config_dir.join("themes");
        ensure_private_dir(&themes)?;
        let config = config_dir.join("config.ron");
        default_config::install(&config, &themes, &state_dir)?;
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
/// Whether a daemon is ready. It has to be of the same kind and version.
async fn daemon_ready(socket: &Path, demo: bool) -> Result<bool> {
    let Some(identity) = identity(socket).await else {
        return Ok(false);
    };
    anyhow::ensure!(
        identity.is_set("demo") == demo,
        "{} is already used by rspc {} --demo; choose another --socket",
        socket.display(),
        if demo { "without" } else { "with" }
    );
    ensure_same_version(&identity)?;
    Ok(true)
}
async fn start_daemon(args: &Args, paths: &Paths) -> Result<()> {
    if daemon_ready(&paths.socket, args.demo).await? {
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
            bail!(
                "rspc could not start ({status}); see {}",
                paths.log.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("rspc takes too long to start; see {}", paths.log.display())
}
fn frontend(args: &Args) -> Result<PathBuf> {
    let path = match &args.frontend {
        Some(path) => path.clone(),
        None => std::env::current_exe()?.with_file_name("rspc-ui"),
    };
    anyhow::ensure!(
        path.is_file(),
        "{} is missing. It belongs next to rspc, or choose it with --frontend.",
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
        "--local has no commands of its own; commands for the interface go after --"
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
        Some(Commands::Login {
            catalog: false,
            repair,
            new_key,
            ..
        }) => {
            if repair && identity(&paths.socket).await.is_some() {
                stop(&paths).await?;
            }
            login(&args, &paths, new_key, false).await.map(|_| ())
        }
        Some(Commands::Doctor { raw }) => {
            let state = request(&paths.socket, "rspc_diagnostics").await?;
            if raw {
                print!("{}", state.text());
            } else {
                print!("{}", doctor::report(&state));
            }
            Ok(())
        }
        Some(Commands::Status) => {
            print!("{}", request(&paths.socket, "status").await?.text());
            Ok(())
        }
        Some(Commands::Stop) => stop(&paths).await,
        Some(Commands::History { path }) => {
            let count = rspc::import_history(&path)?;
            println!("Added {count} plays to your listening history.");
            if identity(&paths.socket).await.is_some() {
                request(&paths.socket, "rspc_gx_reload").await?;
            }
            Ok(())
        }
        Some(Commands::Login { catalog: true, .. }) => {
            anyhow::ensure!(
                identity(&paths.socket).await.is_none(),
                "Run `rspc stop` first, which also stops the music."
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
            println!("rspc stopped");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!("rspc is still stopping; see {}", paths.log.display())
}

async fn pair(args: &Args, paths: &Paths) -> Result<()> {
    rspc::setup::player_key(false, false)?;
    start_daemon(args, paths).await?;
    let reply = request(&paths.socket, "rspc_pair").await?;
    let name = reply.get("device").unwrap_or("rspc");
    println!("Select {name} in Spotify's device menu if it is not paired yet.");
    for _ in 0..300 {
        let state = request(&paths.socket, "rspc_diagnostics").await?;
        if state.is_set("logged_in") {
            request(&paths.socket, "rspc_check_spotify").await?;
            println!("Signed in to Spotify.");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    bail!("Nobody selected {name} in Spotify within five minutes. Run rspc pair to try again.")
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
    if let Some(identity) = identity(&paths.socket).await {
        ensure_same_version(&identity)?;
    }
    if !rspc::setup::sign_in(new_key, optional).await? {
        return Ok(false);
    }
    println!("Connecting the player...");
    if new_key && identity(&paths.socket).await.is_some() {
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
    fn demo_cannot_change_credentials_or_import_history() {
        for command in [
            &["login"][..],
            &["login", "--catalog"],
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
        assert!(matches!(
            Args::try_parse_from(["rspc", "login"]).unwrap().command,
            Some(Commands::Login {
                catalog: false,
                repair: false,
                new_key: false,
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
