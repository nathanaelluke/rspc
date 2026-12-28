use std::{process::Command, sync::LazyLock};

use anyhow::{Context, Result, bail, ensure};

use crate::try_skip;

pub static IS_TMUX: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("TMUX").is_ok_and(|v| !v.is_empty())
        && std::env::var("TMUX_PANE").is_ok_and(|v| !v.is_empty())
});

static TMUX_PANE: LazyLock<String> = LazyLock::new(|| {
    std::env::var("TMUX_PANE")
        .expect("TMUX_PANE environment variable to be defined when ran inside tmux")
});

pub fn is_inside_tmux() -> bool {
    *IS_TMUX
}

fn run(args: &[&str]) -> Result<String> {
    let output = Command::new("tmux")
        .args(args)
        .output()
        .context("Failed to run tmux")?;
    ensure!(
        output.status.success(),
        "tmux {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let stdout = String::from_utf8(output.stdout)?.trim().to_owned();
    log::trace!(args:?, stdout; "tmux");

    Ok(stdout)
}

/// Expands a tmux format for the pane rspc runs in.
fn query(format: &str) -> Result<String> {
    run(&["display-message", "-p", "-t", &TMUX_PANE, "-F", format])
}

const HOOKS: [&str; 4] = [
    "session-window-changed",
    "client-attached",
    "client-detached",
    "client-session-changed",
];

/// Hooks that tell rspc about changes of its visibility. They are removed on
/// drop.
#[must_use]
#[derive(Debug)]
pub(crate) struct TmuxHooks {
    pid: u32,
    pub(crate) visible: bool,
}

impl Drop for TmuxHooks {
    fn drop(&mut self) {
        let pid = self.pid;
        for hook in HOOKS {
            try_skip!(
                run(&[
                    "set-hook",
                    "-u",
                    "-t",
                    &TMUX_PANE,
                    &format!("{hook}[{pid}]")
                ]),
                "Failed to uninstall tmux hook"
            );
        }
        try_skip!(
            run(&["set-hook", "-gu", &format!("client-session-changed[{pid}]")]),
            "Failed to uninstall tmux hook"
        );
    }
}

impl TmuxHooks {
    pub fn new() -> Result<Option<TmuxHooks>> {
        if !*IS_TMUX {
            return Ok(None);
        }

        let current_exe = std::env::current_exe()?;
        let current_exe = current_exe.to_string_lossy();
        // Exists before the first hook does, so that a failure removes them all
        let hooks = TmuxHooks {
            pid: std::process::id(),
            visible: true,
        };
        let pid = hooks.pid;

        for hook in HOOKS {
            run(&[
                "set-hook",
                "-a",
                "-t",
                &TMUX_PANE,
                &format!("{hook}[{pid}]"),
                &hook_command(&current_exe, pid, hook),
            ])?;
        }
        run(&[
            "set-hook",
            "-a",
            "-g",
            &format!("client-session-changed[{pid}]"),
            &hook_command(&current_exe, pid, "client-session-changed"),
        ])?;

        Ok(Some(hooks))
    }

    pub fn update_visible(&mut self) -> Result<()> {
        self.visible = !is_in_tmux_and_hidden()?;
        Ok(())
    }
}

/// The command goes through the parser of tmux, its format expansion and then a
/// shell. Shells and tmux share the rules for single quotes.
fn hook_command(exe: &str, pid: u32, hook: &str) -> String {
    let quote = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let command = format!("{} -- remote --pid {pid} tmux {hook}", quote(exe));

    format!("run-shell {}", quote(&command.replace('#', "##")))
}

pub fn environment() -> Result<Vec<(String, String)>> {
    if !*IS_TMUX {
        return Ok(Vec::new());
    }

    Ok(run(&["show-environment", "-g"])?
        .lines()
        .filter_map(|line| line.trim().split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect())
}

pub fn version() -> Result<Option<String>> {
    if !*IS_TMUX {
        return Ok(None);
    }

    query("#{version}").map(Some)
}

pub fn is_passthrough_enabled() -> Result<bool> {
    if !*IS_TMUX {
        return Ok(false);
    }

    let value = run(&["show", "-Apv", "-t", &TMUX_PANE, "allow-passthrough"])?;
    Ok(matches!(value.as_str(), "on" | "all"))
}

/// Images do not work without passthrough, but everything else does. So failing
/// to enable it is not an error.
pub fn enable_passthrough() {
    if *IS_TMUX {
        try_skip!(
            run(&["set", "-p", "-t", &TMUX_PANE, "allow-passthrough", "on"]),
            "Failed to enable tmux passthrough"
        );
    }
}

/// Returns the (x, y) position of the top-left corner of the current tmux pane,
/// adjusted for the status bar if it's enabled.
pub fn pane_position() -> Result<(u16, u16)> {
    parse_pane_position(&query(
        "#{pane_left}|#{pane_top}|#{status}|#{status-position}",
    )?)
}

fn parse_pane_position(geometry: &str) -> Result<(u16, u16)> {
    let parts = geometry.split('|').collect::<Vec<_>>();
    let [x, y, status, position] = parts[..] else {
        bail!("Unexpected pane geometry from tmux: '{geometry}'");
    };
    let status_rows = match status {
        "off" => 0,
        "on" => 1,
        rows => rows
            .parse::<u16>()
            .with_context(|| format!("Unknown tmux status bar state '{rows}'"))?,
    };
    let above = match position {
        "top" => status_rows,
        "bottom" => 0,
        _ => bail!("Unknown tmux status bar position '{position}'"),
    };
    let context = || format!("Invalid pane position from tmux: '{geometry}'");

    Ok((
        x.parse().with_context(context)?,
        y.parse::<u16>()
            .with_context(context)?
            .saturating_add(above),
    ))
}

/// Returns true when rspc is ran inside Tmux but its pane is not in a visible
/// window or the session has no attached clients.
pub fn is_in_tmux_and_hidden() -> Result<bool> {
    if !*IS_TMUX {
        return Ok(false);
    }

    let state = query("#{window_active}|#{session_attached}")?;
    let (window_active, attached_clients) = state
        .split_once('|')
        .with_context(|| format!("Unexpected pane visibility from tmux: '{state}'"))?;

    Ok(window_active != "1" || attached_clients == "0")
}

/// [write!] except it wraps the given sequence in TMUX's pass through if tmux
/// is detected
macro_rules! tmux_write {
    ( $w:ident, $($t:tt)* ) => {{
        if *crate::tmux::IS_TMUX {
            write!($w, "\x1bPtmux;")
                .and_then(|()| {
                    write!($w, "{}", format!($($t)*).replace('\x1b', "\x1b\x1b"))
                        .and_then(|()| write!($w, "\x1b\\"))
            })
        } else {
            write!($w, $($t)*)
        }
    }}
}
macro_rules! tmux_write_bytes {
    ( $w:ident, $data:expr ) => {{
        if *crate::tmux::IS_TMUX {
            $w.write_all(b"\x1bPtmux;")?;

            for b in $data {
                let b = *b;
                if b == b'\x1b' {
                    $w.write_all(b"\x1b\x1b")?;
                } else {
                    $w.write_all(&[b])?;
                }
            }

            $w.write_all(b"\x1b\\")?
        } else {
            $w.write_all(&$data)?
        }
    }};
}

pub(crate) use tmux_write;
pub(crate) use tmux_write_bytes;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use test_case::test_case;

    use super::*;

    #[test_case("10|5|off|top", (10, 5); "no status bar")]
    #[test_case("10|5|on|bottom", (10, 5); "status bar below")]
    #[test_case("10|5|on|top", (10, 6); "status bar above")]
    #[test_case("10|5|3|top", (10, 8); "status bar with several rows")]
    fn pane_position_is_below_the_status_bar(geometry: &str, expected: (u16, u16)) {
        assert_eq!(parse_pane_position(geometry).unwrap(), expected);
    }

    #[test_case(""; "empty")]
    #[test_case("10|5|on"; "missing part")]
    #[test_case("x|5|on|top"; "not a number")]
    #[test_case("10|5|maybe|top"; "unknown state")]
    fn unexpected_geometry_is_an_error(geometry: &str) {
        assert!(parse_pane_position(geometry).is_err());
    }

    #[test]
    fn hook_command_quotes_the_executable() {
        assert_eq!(
            hook_command("/usr/bin/rspc", 7, "client-attached"),
            r"run-shell ''\''/usr/bin/rspc'\'' -- remote --pid 7 tmux client-attached'"
        );
        assert_eq!(
            hook_command("/a b/#1", 7, "client-attached"),
            r"run-shell ''\''/a b/##1'\'' -- remote --pid 7 tmux client-attached'"
        );
    }
}
