mod doctor;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use rspc::{fields, paths, run_command, setup};
use std::{
    io::{IsTerminal, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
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

/// The part of rspc that runs in the background.
struct Daemon {
    demo: bool,
    /// Only if the user chose one.
    config: Option<PathBuf>,
    socket: PathBuf,
    log: PathBuf,
}

impl Daemon {
    fn ask(&self, command: &str) -> Result<String> {
        run_command(&self.socket, &[command.to_owned()])
    }

    /// What it says about itself, if it runs.
    fn identity(&self) -> Option<String> {
        let identity = self.ask("rspc_identity").ok();
        identity.filter(|text| fields::get(text, "name") == Some("rspc"))
    }

    fn start(&self) -> Result<()> {
        if let Some(identity) = self.identity() {
            ensure!(
                (fields::get(&identity, "demo") == Some("1")) == self.demo,
                "{} is already used by rspc {} --demo; choose another --socket",
                self.socket.display(),
                if self.demo { "without" } else { "with" }
            );
            let version = env!("CARGO_PKG_VERSION");
            if fields::get(&identity, "version") == Some(version) {
                return Ok(());
            }
            eprintln!("Restarting rspc daemon for {version}...");
            self.stop()?;
        }
        let log = paths::open_log(&self.log)?;
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("--socket").arg(&self.socket);
        if let Some(config) = &self.config {
            command.arg("--config").arg(config);
        }
        if self.demo {
            command.arg("--demo");
        }
        command
            .arg("daemon")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // It has to outlive the terminal.
        // SAFETY: setsid is async-signal-safe and takes no arguments.
        unsafe {
            command.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let mut child = command.spawn()?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if self.identity().is_some() {
                return Ok(());
            }
            if let Some(status) = child.try_wait()? {
                bail!(
                    "rspc could not start ({status}); see {}",
                    self.log.display()
                );
            }
            sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        bail!("rspc takes too long to start; see {}", self.log.display())
    }

    fn stop(&self) -> Result<()> {
        self.ask("rspc_shutdown")?;
        let start = Instant::now();
        // The players get several seconds before they are killed.
        while start.elapsed() < Duration::from_secs(15) {
            let lock = std::fs::File::open(rspc::lock_path(&self.socket));
            if !self.socket.exists() && lock.map_or(true, |lock| lock.try_lock().is_ok()) {
                println!("rspc stopped");
                return Ok(());
            }
            sleep(Duration::from_millis(50));
        }
        bail!("rspc is still stopping; see {}", self.log.display())
    }

    /// Let it use what has changed, if it runs.
    fn tell(&self, command: &str) -> Result<()> {
        if self.identity().is_some() {
            self.ask(command)?;
        }
        Ok(())
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    Ok(runtime.worker_threads(2).enable_all().build()?)
}

/// Offer to sign in before the interface opens, so a new user only has to run
/// `rspc`.
fn first_launch() -> Result<()> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if interactive
        && setup::offer()?
        && let Err(error) = runtime()?.block_on(setup::sign_in())
    {
        println!("\nSpotify sign-in did not finish: {error:#}");
        setup::ask("Press Enter to open rspc anyway, or Ctrl-C to quit. ")?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args = Args::parse();
    let default_config = paths::xdg("XDG_CONFIG_HOME", ".config").join("rspc/config.ron");
    let state = paths::state();
    let file = |demo, usual| state.join(if args.demo { demo } else { usual });
    let queue = file("demo-queue.json", "queue.json");
    let daemon = Daemon {
        demo: args.demo,
        log: file("demo.log", "daemon.log"),
        socket: args
            .socket
            .unwrap_or_else(|| paths::runtime(args.demo).join("mpd.sock")),
        config: args.config,
    };
    for folder in [&state, &paths::cache(), &paths::runtime(args.demo)] {
        paths::create_folder(folder)?;
    }
    if !default_config.exists() {
        paths::save(&default_config, include_bytes!("../config/config.ron"))?;
    }
    match args.command {
        None => {
            if args.control.is_empty() && !args.demo {
                first_launch()?;
            }
            daemon.start()?;
            if args.control.is_empty() {
                rspc::run_ui(&daemon.socket, &daemon.config.unwrap_or(default_config))?;
            } else {
                print!("{}", run_command(&daemon.socket, &args.control)?);
            }
        }
        Some(Commands::Login { .. } | Commands::History { .. }) if args.demo => {
            bail!("The demo has no Spotify login and no listening history")
        }
        Some(Commands::Daemon) => runtime()?.block_on(rspc::run_daemon(rspc::DaemonOptions {
            config: daemon.config.unwrap_or(default_config),
            socket: daemon.socket,
            queue,
            demo: args.demo,
        }))?,
        Some(Commands::Login { logout: false }) => {
            runtime()?.block_on(setup::sign_in())?;
            let _ = daemon.tell("rspc_auth_reload");
        }
        Some(Commands::Login { logout: true }) => {
            setup::sign_out()?;
            let told = daemon.tell("rspc_auth_reload");
            // Soloist writes its login again when it ends.
            setup::sign_out()?;
            told.context("the login is gone, but rspc still uses it")?;
            println!("Removed Spotify login.");
        }
        Some(Commands::Doctor { raw: true }) => print!("{}", daemon.ask("rspc_diagnostics")?),
        Some(Commands::Doctor { raw: false }) => {
            print!("{}", doctor::report(&daemon.ask("rspc_diagnostics")?));
        }
        Some(Commands::Status) => print!("{}", daemon.ask("status")?),
        Some(Commands::Stop) => daemon.stop()?,
        Some(Commands::History { path }) => {
            let count = rspc::import_history(&path)?;
            println!("Added {count} plays to your listening history.");
            daemon.tell("rspc_gx_reload")?;
        }
    }
    std::io::stdout().flush()?;
    Ok(())
}
