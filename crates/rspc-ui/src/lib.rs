use core::{command::NoResult, config_watcher::ERROR_CONFIG_MODAL_ID, scheduler::Scheduler};
use std::{
    ffi::OsString,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use crossbeam::channel::unbounded;
use ctx::Ctx;
use log::info;
use shared::{
    dependencies::CAVA,
    macros::{status_warn, try_skip},
};

use crate::{
    config::{
        Config, ConfigFile,
        cli::{Args, Command},
        cli_config::{CliConfig, CliConfigFile},
    },
    mpd::{client::Client, mpd_client::MpdClient, proto_client::SocketClient},
    shared::{
        config_read::{
            ConfigReadError, ConfigResult, find_first_existing_path, read_cli_config,
            read_config_and_theme, read_config_file, read_config_for_debuginfo,
        },
        dependencies::{DEPENDENCIES, FFMPEG, FFPROBE, PYTHON3, PYTHON3MUTAGEN, UEBERZUGPP, YTDLP},
        env::ENV,
        events::{AppEvent, ClientRequest, WorkRequest},
        logging,
        mpd_query::{MpdCommand, MpdQuery, MpdQueryResult},
        paths::{config_paths, theme_paths},
        terminal::{TERMINAL, Terminal},
        tmux::{self, IS_TMUX},
    },
};

#[cfg(test)]
mod tests {
    mod cli_integration;
    pub mod fixtures;
    mod remote_ipc;

    #[test]
    fn a_raw_response_ends_with_its_last_line_or_the_connection() {
        let mut out = Vec::new();
        let mut answer = b"volume: 5\nOK\nleft".as_slice();
        super::print_response(&mut answer, &mut out).expect("complete response");
        assert_eq!(out, b"volume: 5\nOK\n");
        assert_eq!(answer, b"left");
        assert!(super::print_response(&mut b"volume: 5\n".as_slice(), &mut out).is_err());
    }
}

mod config;
mod core;
mod ctx;
mod mpd;
mod shared;
mod ui;

fn version() -> String {
    format!(
        "rspc {}{}",
        env!("CARGO_PKG_VERSION"),
        option_env!("VERGEN_GIT_DESCRIBE")
            .map(|g| format!(" git {g}"))
            .unwrap_or_default()
    )
}

/// The path of the config that is in use, for the commands that print it.
fn current_config_path(path: Option<&Path>) -> Result<PathBuf> {
    let config_paths = config_paths(path);
    ensure!(!config_paths.is_empty(), "No available config path");
    find_first_existing_path(config_paths).context("No config file found.")
}

/// Copies one answer of MPD, up to and including its final line.
fn print_response(read: &mut impl BufRead, out: &mut impl Write) -> Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        ensure!(
            read.read_until(b'\n', &mut line)? > 0,
            "MPD closed the connection before the end of its response"
        );
        out.write_all(&line)?;
        if line.starts_with(b"OK") || line.starts_with(b"ACK") {
            return Ok(());
        }
    }
}

/// A command with an unreadable config still reaches the player it was given.
fn cli_config(path: Option<&Path>, address: Option<String>, password: Option<String>) -> CliConfig {
    read_cli_config(path, address.clone(), password.clone()).unwrap_or_else(|err| {
        eprintln!("Error: Failed to read config");
        eprintln!("Caused by:");
        eprintln!("  {err}");
        eprintln!("\nUsing the default values");

        CliConfigFile::default().into_config(address, password)
    })
}

/// Run the terminal interface or one of its CLI subcommands using the given argv.
///
/// # Errors
/// Returns an error if config loading, MPD connection, or terminal setup fails.
pub fn run<I, T>(args: I) -> Result<ExitCode>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut args = Args::parse_from(args);
    match args.command {
        Some(Command::Config { current: false }) => {
            std::io::stdout().write_all(include_bytes!("../assets/example_config.ron"))?;
        }
        Some(Command::Theme { current: false }) => {
            std::io::stdout().write_all(include_bytes!("../assets/example_theme.ron"))?;
        }
        Some(Command::Config { current: true }) => {
            std::io::stdout().write_all(&std::fs::read(current_config_path(
                args.config.as_deref(),
            )?)?)?;
        }
        Some(Command::Theme { current: true }) => {
            let chosen_config_path = current_config_path(args.config.as_deref())?;
            let config = read_config_file(&chosen_config_path)?;
            let Some(theme_name) = config.theme else {
                eprintln!(
                    "No theme set in the config file at '{}'. Default theme is used.",
                    chosen_config_path.display()
                );
                return Ok(ExitCode::SUCCESS);
            };
            let theme_paths = theme_paths(args.theme.as_deref(), &chosen_config_path, &theme_name);
            let Some(theme_path) = find_first_existing_path(theme_paths) else {
                bail!(
                    "Theme '{}' specified in the config file at '{}' was not found",
                    theme_name,
                    chosen_config_path.display()
                );
            };

            std::io::stdout().write_all(&std::fs::read(theme_path)?)?;
        }
        Some(Command::Raw { command }) => {
            let config = cli_config(args.config.as_deref(), args.address, args.password);

            let mut client = Client::init(
                config.address.clone(),
                config.password.clone(),
                "debug",
                None,
                false,
                (Duration::from_secs(3), Duration::from_secs(3)),
            )?;

            client.stream.write_all(command.as_bytes())?;
            client.stream.write_all(b"\n")?;
            client.stream.flush()?;

            print_response(client.read(), &mut std::io::stdout())?;
        }
        Some(Command::DebugInfo) => {
            println!("{}", version());

            let (config_file, config, config_path) = read_config_for_debuginfo(
                args.config.as_deref(),
                args.theme.as_deref(),
                args.address.clone(),
                args.password.clone(),
            )
            .map_or_else(
                |err| {
                    // use stdout here in case a user pipes the debug info to a
                    // file/clipboard so its copied to the github issue as well
                    if let ConfigReadError::ConfigNotFound = err {
                        // Do not print error when config was not found, this is fine for
                        // debuginfo
                        println!("\nWarning:");
                        println!("No config file was found. Using default values.");
                    } else {
                        println!("\nError: Failed to read config");
                        println!("Caused by:");
                        println!("  {err}");
                        println!("\nUsing the default values");
                    }

                    (ConfigFile::default(), Config::default_cli(&mut args), None)
                },
                |(config_file, config, config_path)| (config_file, config, Some(config_path)),
            );

            let mut mpd_host = ENV.var("MPD_HOST").unwrap_or_else(|_| "unset".to_string());
            if let Some(at_idx) = mpd_host.find('@') {
                mpd_host.replace_range(..at_idx, "***");
            }
            let mpd_port = ENV.var("MPD_PORT").unwrap_or_else(|_| "unset".to_string());

            let term = ENV.var("TERM").unwrap_or_else(|_| "unset".to_string());
            let term_program = if *IS_TMUX {
                tmux::environment()?
                    .into_iter()
                    .find(|(k, _)| k == "TERM_PROGRAM")
                    .map_or_else(|| "unset".to_owned(), |(_, v)| v)
            } else {
                ENV.var("TERM_PROGRAM")
                    .unwrap_or_else(|_| "unset".to_owned())
            };

            let tmux_passthrough = match tmux::is_passthrough_enabled() {
                Ok(v) => v,
                Err(err) => {
                    println!("Failed to check if tmux passthrough is enabled: {err}");
                    false
                }
            };
            let tmux_version = match tmux::version() {
                Ok(v) => v,
                Err(err) => {
                    println!("Failed to get tmux version: {err}");
                    None
                }
            };

            let mpd_info = Client::init(
                config.address.clone(),
                config.password.clone(),
                "debug",
                None,
                false,
                (config.mpd_read_timeout, config.mpd_write_timeout),
            )
            .and_then(|mut client| -> Result<_, _> {
                let version = client.version();
                let commands = client.commands().map(|c| c.0)?;
                let not_commands = client.not_commands().map(|c| c.0)?;
                Ok((version, commands, not_commands))
            });

            let theme_path = config.theme_name.as_ref().and_then(|theme_name| {
                find_first_existing_path(theme_paths(
                    args.theme.as_deref(),
                    config_path.as_ref()?,
                    theme_name,
                ))
            });

            println!("\nrspc:");
            println!(
                "{:<20} {:?}",
                "Config path",
                config_path.map(|c| c.display().to_string())
            );
            println!("{:<20} {:?}", "Theme name", config.theme_name);
            println!("{:<20} {:?}", "Theme path", theme_path);
            println!("{:<20} {:?}", "Debug mode", cfg!(debug_assertions));

            println!("\nMPD:");
            println!("{:<20} {:?}", "Address", config_file.address);
            println!("{:<20} {:?}", "Resolved Address", config.address);
            println!("{:<20} {mpd_host}", "MPD_HOST");
            println!("{:<20} {mpd_port}", "MPD_PORT");
            match mpd_info {
                Ok((version, commands, not_commands)) => {
                    println!("{:<20} Success", "Connection");
                    println!("{:<20} {version}", "Version");
                    println!("{:<20} {commands:?}", "Supported commands");
                    println!("{:<20} {not_commands:?}", "Unsupported commands");
                }
                Err(err) => {
                    println!("{:<20} Error {err:?}", "Connection");
                }
            }

            println!("\nYoutube playback:");
            println!("{:<20} {:?}", "Cache dir", config.cache_dir);
            println!("{}", FFMPEG.display());
            println!("{}", FFPROBE.display());
            println!("{}", YTDLP.display());
            println!("{}", PYTHON3.display());
            println!("{}", PYTHON3MUTAGEN.display());

            println!("\nImage protocol:");
            println!("{:<20} {}", "Requested", config_file.album_art.method);
            println!("{:<20} {}", "Resolved", config.album_art.method);
            println!("{}", UEBERZUGPP.display());

            println!("\nSystem:");
            println!("{:<20} {:<15} {:?}", "TMUX", *IS_TMUX, tmux_version);
            println!("{:<20} {tmux_passthrough}", "TMUX passthrough");
            println!("{:<20} {term}", "$TERM");
            println!("{:<20} {term_program}", "$TERM_PROGRAM");
            println!("{:<20} {}", "Emulator", TERMINAL.emulator());
            println!(
                "{:<20} {}",
                "Kitty Keyboard",
                TERMINAL.keyboard_protocol_kitty()
            );
            println!("{:<20} {}", "ZELLIJ", TERMINAL.zellij());

            println!("\nVisualizer:");
            println!("{}", CAVA.display());
        }
        Some(Command::Version) => {
            println!("{}", version());
        }
        Some(Command::Remote { command, pid }) => {
            let pid = pid.or_else(|| std::env::var("PID").ok()?.parse().ok());

            let exit_code: i32 = command.handle(pid)?.into();
            return Ok(ExitCode::from(u8::try_from(exit_code).unwrap_or(1)));
        }
        Some(cmd) => {
            let _logger = logging::init_console().context("Failed to initialize console logger")?;
            let config = cli_config(args.config.as_deref(), args.address, args.password);

            let result = cmd.execute(&config)?;
            let mut client = Client::init(
                config.address.clone(),
                config.password.clone(),
                "main",
                args.partition.partition,
                args.partition.autocreate,
                (config.mpd_read_timeout, config.mpd_write_timeout),
            )?;
            client.set_read_timeout(None)?;
            if let Err(err) = result(&mut client) {
                if let Some(no_result) = err.downcast_ref::<NoResult>() {
                    return Ok(ExitCode::from(
                        u8::try_from(no_result.exit_code).unwrap_or(1),
                    ));
                }
                return Err(err);
            }
        }
        None => {
            let (worker_tx, worker_rx) = unbounded::<WorkRequest>();
            let (client_tx, client_rx) = unbounded::<ClientRequest>();
            let (event_tx, event_rx) = unbounded::<AppEvent>();
            let _logger = logging::init(event_tx.clone()).context("Failed to initialize logger")?;

            log::debug!(rev = env!("VERGEN_GIT_DESCRIBE"); "rspc started");
            std::thread::Builder::new()
                .name("dependency_check".to_string())
                .spawn(|| DEPENDENCIES.iter().for_each(|d| d.log()))?;

            let ConfigResult {
                config,
                config_path,
            } = read_config_and_theme(&args).unwrap_or_else(|err| {
                if let ConfigReadError::ConfigNotFound = err {
                    // Config not being found is not considered an error. But the user should
                    // still be warned to setup their config file.
                    status_warn!("No config file was found. Using default values.",);
                } else {
                    eprintln!("Error: Failed to read config");
                    eprintln!("Caused by:");
                    eprintln!("  {err}");
                    eprintln!("Using the default values");
                    try_skip!(
                        event_tx.send(AppEvent::InfoModal {
                            message: vec![
                                "Error: Failed to read config".to_string(),
                                "Caused by:".to_string(),
                                format!("  {err}"),
                                String::from("\n"),
                                "Using the default values".to_string(),
                            ],
                            replacement_id: Some(ERROR_CONFIG_MODAL_ID.into()),
                            title: None,
                            size: None
                        }),
                        "Failed to send info modal request"
                    );
                }

                ConfigResult {
                    config: Config::default_cli(&mut args),
                    config_path: None,
                }
            });

            config.validate()?;

            if let Some(lyrics_dir) = &config.lyrics_dir
                && config.enable_lyrics_index
            {
                worker_tx
                    .send(WorkRequest::IndexLyrics {
                        lyrics_dir: lyrics_dir.clone(),
                    })
                    .context("Failed to request lyrics indexing")?;
            }
            event_tx
                .send(AppEvent::RequestRender)
                .context("Failed to render first frame")?;

            let mut client = Client::init(
                config.address.clone(),
                config.password.clone(),
                "command",
                args.partition.partition,
                args.partition.autocreate,
                (config.mpd_read_timeout, config.mpd_write_timeout),
            )
            .context("Failed to connect to MPD")?;

            let ctx = Ctx::try_new(
                &mut client,
                config,
                event_tx.clone(),
                worker_tx.clone(),
                client_tx.clone(),
                Scheduler::new((event_tx.clone(), client_tx.clone())),
            )
            .context("Failed to create app context")?;

            core::client::init(client_rx, event_tx.clone(), client, Arc::clone(&ctx.config))?;
            core::work::init(
                worker_rx,
                client_tx,
                event_tx.clone(),
                Arc::clone(&ctx.config),
            )?;
            let _sock_guard = core::socket::init(event_tx.clone(), worker_tx)
                .context("Failed to initialize socket listener")?;

            let _config_watcher_guard = if ctx.config.enable_config_hot_reload
                && let Some(path) = config_path
            {
                core::config_watcher::init(
                    path,
                    args.theme,
                    args.address,
                    args.password,
                    ctx.config.theme_name.as_deref(),
                    event_tx.clone(),
                )
                .inspect_err(|e| log::warn!("Failed to initialize config watcher: {e}"))
                .ok()
            } else {
                None
            };

            let enable_mouse = ctx.config.enable_mouse;
            let (_terminal_guard, terminal) =
                Terminal::setup(enable_mouse).context("Failed to setup terminal")?;
            core::input::init(event_tx)?;

            let event_loop_handle = core::event_loop::init(ctx, event_rx, terminal)?;

            info!("Application initialized successfully");

            event_loop_handle
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
        }
    }

    Ok(ExitCode::SUCCESS)
}
