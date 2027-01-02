//! Signs in to Spotify in the browser. The login stays on this computer.
use crate::{audio::soloist, paths, spotify};
use anyhow::Result;
use std::{
    io::{IsTerminal, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
};

/// Exists if the user wants to use rspc without Spotify.
fn declined() -> PathBuf {
    paths::state().join("spotify-setup-declined")
}

pub fn ask(question: &str) -> Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().to_owned())
}

/// Ask a new user whether to sign in.
pub fn offer() -> Result<bool> {
    if spotify::login::credentials().is_some() || declined().exists() {
        return Ok(false);
    }
    let answer = ask("Sign in to Spotify in your browser? [y/N]: ")?;
    let wanted = ["y", "yes"].contains(&answer.to_lowercase().as_str());
    if !wanted {
        paths::save(&declined(), b"")?;
        println!("Continuing without Spotify. Run `rspc login` anytime to sign in.\n");
    }
    Ok(wanted)
}

pub async fn sign_in() -> Result<()> {
    let _ = std::fs::remove_file(declined());
    let login = spotify::login::begin_login().await?;
    let url = login.url();
    if open_browser(url) {
        println!("Use the page that just opened in your browser to approve rspc:\n  {url}");
    } else {
        println!("Open this page to approve rspc:\n  {url}");
    }
    println!("If it asks for a code, enter {}", login.code());
    println!("Waiting for your approval...");
    let session = spotify::connect(login.finish().await?, true).await?;
    session.shutdown();
    println!("Spotify login saved on this computer.");

    // Soloist has a login of its own.
    if soloist::binary().is_none() {
        println!("{}.", soloist::NOT_INSTALLED);
        return Ok(());
    }
    if soloist::has_credentials() || !std::io::stdin().is_terminal() {
        return Ok(());
    }
    if soloist::api_key().is_none() {
        let key = ask("Paste your Soloist API key to play Spotify (or press Enter to skip): ")?;
        if key.is_empty() {
            return Ok(());
        }
        soloist::save_api_key(&key)?;
    }
    soloist::pair_interactive("rspc").await?;
    println!("Soloist paired with Spotify.");
    Ok(())
}

pub fn sign_out() -> Result<()> {
    spotify::login::forget()?;
    soloist::forget_session()
}

/// Returns false if there is no browser on this screen.
pub fn open_browser(url: &str) -> bool {
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let desktop = cfg!(target_os = "macos") || set("DISPLAY") || set("WAYLAND_DISPLAY");
    if !desktop || set("SSH_CONNECTION") || !std::io::stdout().is_terminal() {
        return false;
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut command = Command::new(opener);
    command.arg(url).process_group(0);
    command.stdin(Stdio::null()).stdout(Stdio::null());
    match command.stderr(Stdio::null()).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(_) => false,
    }
}
