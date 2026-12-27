//! One guided sign-in: the user's own Soloist key, then a single approval in
//! the browser. The catalog and the audio player both use that approval.
//! Everything entered or received here is stored on this computer only.
use crate::{soloist, spotify};
use anyhow::{Context, Result, ensure};
use std::{
    io::{BufRead, IsTerminal, Read, Write},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::PathBuf,
    process::{Command, Stdio},
};
use zeroize::Zeroizing;

const KEY_PAGE: &str = "https://developer.spotify.com/dashboard/soloist";
const KEY_LIMIT: u64 = 8192;

/// The user chose to use rspc without Spotify; do not ask again on launch.
fn declined() -> PathBuf {
    crate::paths::state().join("spotify-setup-declined")
}

/// Whether opening rspc should offer the sign-in first.
pub fn needed() -> bool {
    pending(
        soloist::binary().is_file(),
        spotify::login::audio_available(),
        spotify::login::catalog_available().unwrap_or(true),
        soloist::api_key().is_ok(),
        declined().exists(),
    )
}

fn pending(player: bool, audio: bool, catalog: bool, key: bool, declined: bool) -> bool {
    // A catalog login without a key is a finished `rspc login --catalog`. With
    // a key, only the player's authorization is left, and that asks nothing.
    player && !audio && !declined && (key || !catalog)
}

/// Collect whatever is missing. Returns false if the user continues without
/// Spotify, which is offered only when `optional`.
pub async fn sign_in(replace_key: bool, optional: bool) -> Result<bool> {
    if !player_key(replace_key, optional)? {
        return Ok(false);
    }
    if !spotify::login::catalog_available()? {
        catalog().await.context(
            "Browser login failed. For playback, run rspc pair and select rspc in Spotify's device menu",
        )?;
    }
    Ok(true)
}

/// Phone pairing needs only the player's key, even on a new installation.
pub fn player_key(replace_key: bool, optional: bool) -> Result<bool> {
    ensure!(
        soloist::binary().is_file(),
        "Soloist is missing; install spotify-soloist-bin (AUR), spotify-soloist (Homebrew cask), or use the rspc Nix package. See README.md for source installs."
    );
    ensure!(
        !replace_key || std::env::var_os("RSPC_SOLOIST_API_KEY").is_none(),
        "RSPC_SOLOIST_API_KEY overrides the saved key; unset it to use --new-key"
    );
    if replace_key || soloist::api_key().is_err() {
        let Some(key) = ask_for_key(optional)? else {
            crate::paths::write_private_file_atomic(&declined(), b"")?;
            println!("Continuing without Spotify. Run `rspc login` to add it later.\n");
            return Ok(false);
        };
        soloist::save_api_key(&key)?;
        println!("Key saved on this computer.\n");
    }
    let _ = std::fs::remove_file(declined());
    Ok(true)
}

/// Approve rspc in the browser and save the resulting login.
pub async fn catalog() -> Result<()> {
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

fn ask_for_key(optional: bool) -> Result<Option<Zeroizing<String>>> {
    let input = std::io::stdin();
    if !input.is_terminal() {
        // Allows `rspc login < key-file` without a terminal.
        let mut line = Zeroizing::new(String::new());
        input.lock().take(KEY_LIMIT).read_line(&mut line)?;
        let key = clean(&line);
        ensure!(
            !key.is_empty(),
            "Soloist API key missing; run rspc login in a terminal"
        );
        return Ok(Some(key));
    }
    let invitation = open_page(KEY_PAGE, "Sign in on the page that just opened");
    println!("Spotify needs a personal Soloist key from your own Premium account.");
    println!("{invitation}, create a key and copy it:\n  {KEY_PAGE}");
    loop {
        print!(
            "Paste the key here (it stays hidden){}: ",
            if optional {
                ", or press Enter to use rspc without Spotify"
            } else {
                ""
            }
        );
        std::io::stdout().flush()?;
        let key = clean(&read_hidden()?);
        println!();
        if key.is_empty() {
            ensure!(optional, "No key entered; nothing was changed");
            return Ok(None);
        }
        match soloist::check_api_key(&key) {
            Ok(()) => return Ok(Some(key)),
            Err(error) => println!("{error}"),
        }
    }
}

fn clean(input: &str) -> Zeroizing<String> {
    // Some terminals wrap pasted text in these markers.
    let input = input.trim();
    let input = input.strip_prefix("\x1b[200~").unwrap_or(input);
    let input = input.strip_suffix("\x1b[201~").unwrap_or(input);
    Zeroizing::new(input.trim().to_owned())
}

/// Turns off echo and signal keys, and always restores the terminal.
struct HiddenInput(libc::termios);
impl HiddenInput {
    fn new() -> Result<Self> {
        let fd = std::io::stdin().as_raw_fd();
        // tcgetattr fills the zeroed struct or fails; no pointer escapes.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        ensure!(
            unsafe { libc::tcgetattr(fd, &mut saved) } == 0,
            "Cannot read terminal settings"
        );
        let mut hidden = saved;
        hidden.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG);
        hidden.c_cc[libc::VMIN] = 1;
        hidden.c_cc[libc::VTIME] = 0;
        ensure!(
            unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &hidden) } == 0,
            "Cannot hide terminal input"
        );
        Ok(Self(saved))
    }
}
impl Drop for HiddenInput {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(std::io::stdin().as_raw_fd(), libc::TCSANOW, &self.0);
        }
    }
}

fn read_hidden() -> Result<Zeroizing<String>> {
    let terminal = HiddenInput::new()?;
    let mut text = Zeroizing::new(Vec::new());
    let complete = edit_line(&mut std::io::stdin().lock(), &mut text)?;
    drop(terminal);
    if !complete {
        // Signal keys are off while typing, so Ctrl-C has to be honoured here.
        println!("\nCancelled.");
        std::process::exit(130);
    }
    Ok(Zeroizing::new(String::from_utf8_lossy(&text).into_owned()))
}

/// Read one line of raw input. Returns false on Ctrl-C, Ctrl-D or end of input.
fn edit_line(input: &mut impl BufRead, text: &mut Vec<u8>) -> Result<bool> {
    for byte in input.bytes() {
        match byte.context("Cannot read the key")? {
            b'\r' | b'\n' => return Ok(true),
            3 | 4 => return Ok(false),
            8 | 127 => {
                text.pop();
            }
            21 => text.clear(),
            byte if (text.len() as u64) < KEY_LIMIT => text.push(byte),
            _ => {}
        }
    }
    Ok(false)
}

/// How to invite the user to a page: `opened` if the browser could show it.
fn open_page(url: &str, opened: &'static str) -> &'static str {
    if open_browser(url) {
        opened
    } else {
        "Open this page"
    }
}

/// Best effort; the address is always printed as well.
fn open_browser(url: &str) -> bool {
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    // Over SSH, or without a desktop, this would open nothing or take over the
    // terminal with a text browser.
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
        // Ctrl-C in rspc must not close the browser.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_offers_sign_in_only_while_spotify_setup_is_unfinished() {
        // player, audio, catalog, key, declined
        assert!(pending(true, false, false, false, false));
        assert!(pending(true, false, false, true, false));
        assert!(pending(true, false, true, true, false));
        for (reason, state) in [
            ("signed in", (true, true, true, true, false)),
            ("paired from a phone", (true, true, false, true, false)),
            ("catalog only", (true, false, true, false, false)),
            ("declined", (true, false, false, false, true)),
            ("no Spotify player", (false, false, false, false, false)),
        ] {
            let (player, audio, catalog, key, declined) = state;
            assert!(!pending(player, audio, catalog, key, declined), "{reason}");
        }
    }

    #[test]
    fn hidden_input_supports_editing_and_cancelling() {
        for (input, text, complete) in [
            (&b"key\n"[..], "key", true),
            (b"kex\x7fy\r", "key", true),
            (b"wrong\x15key\nignored", "key", true),
            (b"key\x03", "key", false),
            (b"key", "key", false),
        ] {
            let mut line = Vec::new();
            assert_eq!(edit_line(&mut &input[..], &mut line).unwrap(), complete);
            assert_eq!(line, text.as_bytes());
        }
    }

    #[test]
    fn pasted_keys_lose_only_their_wrapping() {
        assert_eq!(clean("  key-1_a \r\n").as_str(), "key-1_a");
        assert_eq!(clean("\x1b[200~key\x1b[201~").as_str(), "key");
        assert!(clean(" \n").is_empty());
    }
}
