use anyhow::Result;

use crate::shared::{
    env::ENV,
    terminal::tty::query_device_attrs,
    tmux::{self, IS_TMUX},
};

#[derive(Debug, Default, Clone, Copy, strum::Display, Eq, PartialEq)]
pub enum Emulator {
    Konsole,
    Ghostty,
    Kitty,
    Foot,
    WezTerm,
    VSCode,
    Iterm2,
    Tabby,
    #[default]
    Unknown,
}

impl Emulator {
    pub fn detect() -> Result<Emulator> {
        // XTVERSION - https://invisible-island.net/xterm/ctlseqs/ctlseqs.html
        let response = query_device_attrs("\x1b[>q")?;
        let from_dev_attr = [
            ("ghostty", Emulator::Ghostty),
            ("Konsole", Emulator::Konsole),
            ("foot", Emulator::Foot),
            ("kitty", Emulator::Kitty),
            ("WezTerm", Emulator::WezTerm),
            ("iTerm2", Emulator::Iterm2),
        ]
        .into_iter()
        .find(|(name, _)| response.contains(name))
        .map(|(_, emulator)| emulator);

        if let Some(emul) = from_dev_attr {
            log::debug!(emul:?; "Detected terminal emulator from XTVERSION response");
            return Ok(emul);
        }

        let env = if *IS_TMUX {
            tmux::environment()?
                .into_iter()
                .find(|(k, _)| k == "TERM_PROGRAM")
                .map(|(_, v)| v)
                .unwrap_or_default()
        } else {
            ENV.var("TERM_PROGRAM").unwrap_or_default()
        };

        let term_program = match env.as_str() {
            "WezTerm" => Some(Emulator::WezTerm),
            "vscode" => Some(Emulator::VSCode),
            "Tabby" => Some(Emulator::Tabby),
            _ => None,
        };

        if let Some(emul) = term_program {
            log::debug!(emul:?, term_program:? = env; "Detected terminal emulator from TERM_PROGRAM");
            return Ok(emul);
        }

        let term_env = [
            ("WEZTERM_EXECUTABLE", Emulator::WezTerm),
            ("TABBY_CONFIG_DIRECTORY", Emulator::Tabby),
            ("VSCODE_INJECTION", Emulator::VSCode),
        ]
        .into_iter()
        .find(|(var, _)| ENV.var_os(var).is_some_and(|v| !v.is_empty()))
        .map(|(_, emulator)| emulator);

        if let Some(emul) = term_env {
            log::debug!(emul:?; "Detected terminal emulator from terminal specific env variable");
            return Ok(emul);
        }

        log::debug!("Unknown terminal emulator");
        Ok(Emulator::Unknown)
    }
}
