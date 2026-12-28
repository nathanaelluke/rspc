//! One guided sign-in: the user's own Soloist key, then a single approval in
//! the browser. The catalog and the audio player both use that approval.
//! Everything entered or received here is stored on this computer only.
use crate::{soloist, spotify};
use anyhow::{Context, Result, ensure};
use rustix::termios::{self, LocalModes, OptionalActions, SpecialCodeIndex, Termios};
use std::{
    io::{BufRead, IsTerminal, Read, Write},
    os::unix::process::CommandExt,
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

struct SetupState {
    has_player: bool,
    has_audio_login: bool,
    has_catalog_login: bool,
    has_api_key: bool,
    declined: bool,
}

impl SetupState {
    fn needs_sign_in(&self) -> bool {
        // A catalog login without a key is a finished `rspc login --catalog`. With
        // a key, only the player's authorization is left, and that asks nothing.
        self.has_player
            && !self.has_audio_login
            && !self.declined
            && (self.has_api_key || !self.has_catalog_login)
    }
}

/// Whether opening rspc should offer the sign-in first.
pub fn needed() -> bool {
    SetupState {
        has_player: soloist::binary().is_file(),
        has_audio_login: spotify::login::audio_available(),
        has_catalog_login: spotify::login::catalog_available().unwrap_or(true),
        has_api_key: soloist::api_key().is_ok(),
        declined: declined().exists(),
    }
    .needs_sign_in()
}

/// Returned when the user cancels a hidden prompt with Ctrl-C or Ctrl-D.
#[derive(Debug)]
pub struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cancelled.")
    }
}
impl std::error::Error for Cancelled {}

/// Options for prompting for the user's Soloist API key.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyPrompt {
    pub replace: bool,
    pub optional: bool,
}

/// Collect whatever is missing. Returns false if the user continues without
/// Spotify, which is offered only when `prompt.optional`.
pub async fn sign_in(prompt: KeyPrompt) -> Result<bool> {
    if !player_key(prompt)? {
        return Ok(false);
    }
    if !spotify::login::catalog_available()? {
        catalog().await.context(
            "The login in the browser failed. You can also run rspc pair and select rspc in Spotify's device menu",
        )?;
    }
    Ok(true)
}

/// Phone pairing needs only the player's key, even on a new installation.
pub fn ensure_player_key() -> Result<()> {
    let _ = player_key(KeyPrompt::default())?;
    Ok(())
}

pub fn player_key(prompt: KeyPrompt) -> Result<bool> {
    ensure!(soloist::binary().is_file(), soloist::MISSING_MESSAGE);
    ensure!(
        !prompt.replace || std::env::var_os("RSPC_SOLOIST_API_KEY").is_none(),
        "RSPC_SOLOIST_API_KEY overrides the saved key; unset it to use --new-key"
    );
    if prompt.replace || soloist::api_key().is_err() {
        let Some(key) = ask_for_key(prompt.optional)? else {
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
struct HiddenInput(Termios);
impl HiddenInput {
    fn new() -> Result<Self> {
        let stdin = std::io::stdin();
        let saved = termios::tcgetattr(&stdin).context("Cannot read terminal settings")?;
        let mut hidden = saved.clone();
        hidden.local_modes &= !(LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG);
        hidden.special_codes[SpecialCodeIndex::VMIN] = 1;
        hidden.special_codes[SpecialCodeIndex::VTIME] = 0;
        termios::tcsetattr(&stdin, OptionalActions::Flush, &hidden)
            .context("Cannot hide terminal input")?;
        Ok(Self(saved))
    }
}
impl Drop for HiddenInput {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(std::io::stdin(), OptionalActions::Flush, &self.0);
    }
}

struct RawStdin;

impl Read for RawStdin {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match rustix::io::read(std::io::stdin(), &mut *buf) {
                Ok(n) => return Ok(n),
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn read_hidden() -> Result<Zeroizing<String>> {
    let terminal = HiddenInput::new()?;
    let mut text = Zeroizing::new(Vec::new());
    let complete = edit_line(&mut RawStdin, &mut text)?;
    drop(terminal);
    if !complete {
        // Signal keys are off while typing, so Ctrl-C has to be honoured here.
        println!("\nCancelled.");
        return Err(Cancelled.into());
    }
    Ok(Zeroizing::new(String::from_utf8_lossy(&text).into_owned()))
}

/// Read one line of raw input. Returns false on Ctrl-C, Ctrl-D or end of input.
fn edit_line(input: &mut impl Read, text: &mut Vec<u8>) -> Result<bool> {
    let mut byte = [0u8; 1];
    loop {
        if input.read(&mut byte).context("Cannot read the key")? == 0 {
            return Ok(false);
        }
        match byte[0] {
            b'\r' | b'\n' => return Ok(true),
            3 | 4 => return Ok(false),
            8 | 127 => {
                while text.last().is_some_and(|b| (b & 0xC0) == 0x80) {
                    text.pop();
                }
                text.pop();
            }
            21 => text.clear(),
            byte if (text.len() as u64) < KEY_LIMIT => text.push(byte),
            _ => {}
        }
    }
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
    fn sign_in_offered_only_when_incomplete() {
        let state =
            |has_player, has_audio_login, has_catalog_login, has_api_key, declined| SetupState {
                has_player,
                has_audio_login,
                has_catalog_login,
                has_api_key,
                declined,
            };
        assert!(state(true, false, false, false, false).needs_sign_in());
        assert!(state(true, false, false, true, false).needs_sign_in());
        assert!(state(true, false, true, true, false).needs_sign_in());
        for (reason, setup) in [
            ("signed in", state(true, true, true, true, false)),
            ("paired from a phone", state(true, true, false, true, false)),
            ("catalog only", state(true, false, true, false, false)),
            ("declined", state(true, false, false, false, true)),
            (
                "no Spotify player",
                state(false, false, false, false, false),
            ),
        ] {
            assert!(!setup.needs_sign_in(), "{reason}");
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
    fn pasted_keys_are_trimmed_and_unquoted() {
        assert_eq!(clean("  key-1_a \r\n").as_str(), "key-1_a");
        assert_eq!(clean("\x1b[200~key\x1b[201~").as_str(), "key");
        assert!(clean(" \n").is_empty());
    }
}
