//! Guided single-step Spotify browser sign-in. Credentials stay on this computer.
use crate::spotify;
use anyhow::Result;
use std::{
    io::{BufRead, IsTerminal, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
};

/// The user chose to use rspc without Spotify; do not ask again on launch.
fn declined() -> PathBuf {
    crate::paths::state().join("spotify-setup-declined")
}

/// Whether opening rspc should offer sign-in first.
pub fn needed() -> bool {
    !spotify::login::available().unwrap_or(true) && !declined().exists()
}

/// Returned when the user cancels sign-in.
#[derive(Debug)]
pub struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cancelled.")
    }
}
impl std::error::Error for Cancelled {}

/// Run browser OAuth sign-in. When `optional` is true (first launch), the user
/// may press `s` or Enter to skip Spotify and keep using local music.
pub async fn sign_in(optional: bool) -> Result<bool> {
    if optional {
        let input = std::io::stdin();
        if input.is_terminal() {
            print!("Sign in to Spotify in your browser? [y/N]: ");
            std::io::stdout().flush()?;
            let mut line = String::new();
            let n = input.lock().read_line(&mut line)?;
            if n == 0 {
                return Err(Cancelled.into());
            }
            let answer = line.trim().to_ascii_lowercase();
            if !matches!(answer.as_str(), "y" | "yes") {
                crate::paths::write_private_file_atomic(&declined(), b"")?;
                println!("Continuing without Spotify. Run `rspc login` anytime to sign in.\n");
                return Ok(false);
            }
        } else {
            return Ok(false);
        }
    }
    let _ = std::fs::remove_file(declined());
    oauth_login().await?;
    setup_soloist_if_installed().await?;
    Ok(true)
}

/// If Spotify Soloist is installed on this machine and not yet paired, offer
/// to configure its API key and pair via Soloist's native `--pair` command.
async fn setup_soloist_if_installed() -> Result<()> {
    use crate::audio::soloist;
    if soloist::binary().is_none() || soloist::has_credentials() {
        return Ok(());
    }
    let input = std::io::stdin();
    if !input.is_terminal() {
        return Ok(());
    }
    if soloist::api_key().is_none() {
        print!("Soloist is installed. Paste your Soloist API key (or press Enter to skip): ");
        std::io::stdout().flush()?;
        let mut key = String::new();
        let n = input.lock().read_line(&mut key)?;
        if n == 0 || key.trim().is_empty() {
            return Ok(());
        }
        soloist::save_api_key(key.trim())?;
    }
    soloist::pair_interactive("rspc").await?;
    println!("Soloist paired with Spotify.");
    Ok(())
}

/// Approve rspc in the browser and save the resulting login.
pub async fn oauth_login() -> Result<()> {
    let login = spotify::login::begin_login().await?;
    println!(
        "{} to approve rspc:\n  {}",
        open_page(login.url(), "Use the page that just opened in your browser"),
        login.url()
    );
    println!("If it asks for a code, enter {}", login.code());
    println!("Waiting for your approval...");
    let credentials = login.finish().await?;
    spotify::connection::log_in(credentials)
        .await
        .map_err(anyhow::Error::from)?;
    println!("Spotify login saved on this computer.");
    Ok(())
}

/// Remove the saved Spotify login before asking the daemon to reload.
pub fn logout() -> Result<()> {
    spotify::login::forget()
}

/// Older daemons can persist a reconnect during logout, and Soloist writes
/// session data as it exits. Remove both after the daemon reset.
pub fn finish_logout() -> Result<()> {
    spotify::login::forget()?;
    crate::audio::soloist::forget_session()
}

fn open_page(url: &str, opened: &'static str) -> &'static str {
    if open_browser(url) {
        opened
    } else {
        "Open this page"
    }
}

fn open_browser(url: &str) -> bool {
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let desktop = cfg!(target_os = "macos") || set("DISPLAY") || set("WAYLAND_DISPLAY");
    if !desktop || set("SSH_CONNECTION") || !std::io::stdout().is_terminal() {
        return false;
    }
    let opener = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let child = Command::new(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    match child {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
            true
        }
        Err(_) => false,
    }
}
