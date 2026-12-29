mod client;
mod doctor;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use client::{ensure_same_version, identity, request};
use rspc::paths::{ensure_private_dir, open_private_log, xdg};
use std::{
    ffi::OsString,
    io::{IsTerminal, Write},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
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
    /// Use this socket to reach the part of rspc that runs in the background.
    #[arg(long, global = true, value_name = "FILE")]
    socket: Option<PathBuf>,
    /// Use this config instead of ~/.config/rspc/config.ron.
    #[arg(short, long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Commands>,
    /// Control the player, for example `rspc -- volume +5`.
    #[arg(last = true, value_name = "COMMAND")]
    control: Vec<String>,
}
#[derive(Subcommand)]
enum Commands {
    /// Play in the foreground, without the interface. This is what a systemd
    /// service runs.
    Daemon,
    /// Show what is playing, like MPD's `status` command.
    Status,
    /// Show whether audio, Spotify, MPD and GX work.
    Doctor {
        /// Show everything rspc knows, for a bug report.
        #[arg(long)]
        raw: bool,
    },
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
        /// Remove the saved Spotify login from this computer.
        #[arg(long)]
        logout: bool,
    },
}

impl Args {
    fn validate_mode(&self) -> Result<()> {
        match self.command {
            Some(Commands::Login { .. }) if self.demo => {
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
    config_dir: PathBuf,
    state_dir: PathBuf,
    cache_dir: PathBuf,
    runtime_dir: PathBuf,
    default_config: PathBuf,
    socket: PathBuf,
    config: PathBuf,
    queue: PathBuf,
    log: PathBuf,
}
impl Paths {
    fn resolve(args: &Args) -> Self {
        let config_dir = xdg("XDG_CONFIG_HOME", ".config").join("rspc");
        let state_dir = rspc::paths::state();
        let cache_dir = rspc::paths::cache();
        let runtime_dir = rspc::paths::runtime(args.demo);
        let default_config = config_dir.join("config.ron");
        Self {
            socket: args
                .socket
                .clone()
                .unwrap_or_else(|| runtime_dir.join("mpd.sock")),
            config: args
                .config
                .clone()
                .unwrap_or_else(|| default_config.clone()),
            queue: state_dir.join(if args.demo {
                "demo-queue.json"
            } else {
                "queue.json"
            }),
            log: state_dir.join(if args.demo { "demo.log" } else { "daemon.log" }),
            config_dir,
            state_dir,
            cache_dir,
            runtime_dir,
            default_config,
        }
    }

    fn prepare(&self) -> Result<()> {
        for dir in [
            &self.config_dir,
            &self.state_dir,
            &self.cache_dir,
            &self.runtime_dir,
        ] {
            ensure_private_dir(dir)?;
        }
        let mut options = std::fs::OpenOptions::new();
        match options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.default_config)
        {
            Ok(mut file) => file.write_all(include_bytes!("../config/config.ron"))?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }
}
/// Whether a daemon is ready. Restarts an outdated daemon automatically.
async fn daemon_ready(paths: &Paths, demo: bool) -> Result<bool> {
    let Some(identity) = identity(&paths.socket).await else {
        return Ok(false);
    };
    anyhow::ensure!(
        identity.is_set("demo") == demo,
        "{} is already used by rspc {} --demo; choose another --socket",
        paths.socket.display(),
        if demo { "without" } else { "with" }
    );
    if ensure_same_version(&identity).is_err() {
        eprintln!(
            "Restarting rspc daemon for {}...",
            env!("CARGO_PKG_VERSION")
        );
        stop(paths).await?;
        return Ok(false);
    }
    Ok(true)
}
async fn start_daemon(args: &Args, paths: &Paths) -> Result<()> {
    if daemon_ready(paths, args.demo).await? {
        return Ok(());
    }
    let log = open_private_log(&paths.log)?;
    let mut child = std::process::Command::new(std::env::current_exe()?);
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if daemon_ready(paths, args.demo).await? {
            // Reap the child if it exits while this process runs the UI.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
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
    let _ = child.kill();
    let _ = child.wait();
    bail!("rspc takes too long to start; see {}", paths.log.display())
}

fn main() -> Result<ExitCode> {
    let args = Args::parse();
    args.validate_mode()?;
    let paths = Paths::resolve(&args);
    if args.command.is_some() {
        return run_command(args, paths);
    }
    paths.prepare()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let prepared = runtime.block_on(async {
        first_launch(&args).await?;
        start_daemon(&args, &paths).await
    });
    drop(runtime);
    if let Err(error) = prepared {
        if error.is::<rspc::setup::Cancelled>() {
            return Ok(ExitCode::from(130));
        }
        return Err(error);
    }
    if args.control.is_empty() {
        rspc::run_ui(&paths.socket, &paths.config)?;
    } else {
        print!("{}", rspc::run_command(&paths.socket, &args.control)?);
    }
    Ok(ExitCode::SUCCESS)
}

#[tokio::main(worker_threads = 2)]
async fn run_command(mut args: Args, paths: Paths) -> Result<ExitCode> {
    let result = match args.command.take().expect("handled above") {
        Commands::Daemon => {
            paths.prepare()?;
            rspc::run_daemon(rspc::DaemonOptions {
                config: args.config,
                socket: paths.socket,
                queue: paths.queue,
                demo: args.demo,
            })
            .await
        }
        Commands::Login { logout } => {
            paths.prepare()?;
            if logout {
                rspc::setup::logout()?;
                let reload = if identity(&paths.socket).await.is_some() {
                    request(&paths.socket, "rspc_auth_reload").await.map(|_| ())
                } else {
                    Ok(())
                };
                rspc::setup::finish_logout()?;
                reload?;
                println!("Removed Spotify login.");
                return Ok(ExitCode::SUCCESS);
            }
            rspc::setup::sign_in(false).await?;
            if identity(&paths.socket).await.is_some() {
                let _ = request(&paths.socket, "rspc_auth_reload").await;
            }
            Ok(())
        }
        Commands::Doctor { raw } => {
            let state = request(&paths.socket, "rspc_diagnostics").await?;
            if raw {
                print!("{}", state.text());
            } else {
                print!("{}", doctor::report(&state));
            }
            Ok(())
        }
        Commands::Status => {
            print!("{}", request(&paths.socket, "status").await?.text());
            Ok(())
        }
        Commands::Stop => stop(&paths).await,
        Commands::History { path } => {
            let count = rspc::import_history(&path)?;
            println!("Added {count} plays to your listening history.");
            if identity(&paths.socket).await.is_some() {
                request(&paths.socket, "rspc_gx_reload").await?;
            }
            Ok(())
        }
    };
    match result {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(error) if error.is::<rspc::setup::Cancelled>() => Ok(ExitCode::from(130)),
        Err(error) => Err(error),
    }
}

fn daemon_lock_free(socket: &Path) -> bool {
    let lock = rspc::lock_path(socket);
    match std::fs::OpenOptions::new().read(true).open(&lock) {
        Ok(file) => file.try_lock().is_ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

async fn stop(paths: &Paths) -> Result<()> {
    request(&paths.socket, "rspc_shutdown").await?;
    // An unresponsive player gets several seconds before it is killed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline {
        if !paths.socket.exists() && daemon_lock_free(&paths.socket) {
            println!("rspc stopped");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!("rspc is still stopping; see {}", paths.log.display())
}

/// Offer Spotify sign-in before the interface opens, so a new user only has to
/// run `rspc`. Scripts, demos, and finished setups are unaffected.
async fn first_launch(args: &Args) -> Result<()> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if args.demo || !args.control.is_empty() || !interactive || !rspc::setup::needed() {
        return Ok(());
    }
    if let Err(error) = rspc::setup::sign_in(true).await {
        if error.is::<rspc::setup::Cancelled>() {
            return Err(error);
        }
        println!("\nSpotify sign-in did not finish: {error:#}");
        print!("Press Enter to open rspc anyway, or Ctrl-C to quit. ");
        std::io::stdout().flush()?;
        std::io::stdin().read_line(&mut String::new())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_rejects_credential_and_history_commands() {
        for command in [
            &["login"][..],
            &["login", "--logout"],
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
    fn login_flags_parse() {
        assert!(matches!(
            Args::try_parse_from(["rspc", "login"]).unwrap().command,
            Some(Commands::Login { logout: false })
        ));
        assert!(matches!(
            Args::try_parse_from(["rspc", "login", "--logout"])
                .unwrap()
                .command,
            Some(Commands::Login { logout: true })
        ));
    }
}
