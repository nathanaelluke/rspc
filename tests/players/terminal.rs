//! Runs the terminal interface in a pseudoterminal and plays a script of keys.
use crate::support::{Harness, Process};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::{CommandExt, ExitStatusExt},
    },
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

/// What crossterm asks to find out how the terminal reports keys, and the answer
/// of xterm.
const QUERY: &[u8] = b"\x1b[?u\x1b[c";
const ANSWER: &[u8] = b"\x1b[?0u\x1b[?1;2c";

/// Turn the -1 of a failed libc call into an error.
fn check(result: libc::c_int) -> Result<()> {
    if result < 0 {
        return Err(std::io::Error::last_os_error()).context("test terminal");
    }
    Ok(())
}

fn window_size(rows: u16, columns: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// The interface, and what it has drawn.
struct Terminal {
    /// Closed before the process is awaited, which macOS needs.
    master: File,
    process: Process,
    parser: vt100::Parser,
    screen: String,
    /// Every different screen so far.
    frames: String,
    /// What was drawn since the last query, or the end of it.
    unanswered: Vec<u8>,
    deadline: Instant,
}

impl Terminal {
    /// Start the command and wait until it shows the queue or offers to sign in.
    fn open(mut command: Command) -> Result<Self> {
        let (mut master, mut slave) = (-1, -1);
        let mut size = window_size(35, 120);
        let opened = unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        check(opened)?;
        // The interfaces of other tests must not inherit these.
        for file in [master, slave] {
            check(unsafe { libc::fcntl(file, libc::F_SETFD, libc::FD_CLOEXEC) })?;
        }
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        command
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // Only async-signal-safe functions may run between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // Whoever runs the tests may ignore it.
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
                Ok(())
            });
        }
        let mut terminal = Self {
            master,
            process: Process(command.spawn()?),
            parser: vt100::Parser::new(35, 120, 0),
            screen: String::new(),
            frames: String::new(),
            unanswered: Vec::new(),
            deadline: Instant::now() + Duration::from_secs(12),
        };
        // Drop the other side of the terminal, so that only the child has it.
        drop(command);
        while Instant::now() < terminal.deadline && terminal.update()? {
            let ready = ["Morning Light", "Sign in to Spotify in your browser?"];
            if ready.iter().any(|text| terminal.screen.contains(text)) {
                return Ok(terminal);
            }
        }
        bail!("The interface never got ready:\n{}", terminal.screen)
    }

    /// Read what the interface draws, for a short time. Returns false once it has
    /// closed the terminal.
    fn update(&mut self) -> Result<bool> {
        let mut poll = libc::pollfd {
            fd: self.master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&raw mut poll, 1, 25) } <= 0 {
            return Ok(true);
        }
        let mut buffer = [0; 65536];
        let count = match self.master.read(&mut buffer) {
            Ok(0) => return Ok(false),
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => return Ok(true),
            // Linux reports a closed terminal like this.
            Err(error) if error.raw_os_error() == Some(libc::EIO) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        self.parser.process(&buffer[..count]);
        let screen = self.parser.screen().contents();
        if screen != self.screen {
            self.frames.extend([&screen, "\n"]);
            self.screen = screen;
        }
        self.unanswered.extend_from_slice(&buffer[..count]);
        if self.unanswered.windows(QUERY.len()).any(|w| w == QUERY) {
            self.unanswered.clear();
            self.master.write_all(ANSWER)?;
        }
        let old = self.unanswered.len().saturating_sub(QUERY.len());
        self.unanswered.drain(..old);
        Ok(true)
    }

    /// Try to do one step. Returns the pause after it, or nothing if it has to
    /// be tried again.
    fn perform(&mut self, step: &str) -> Result<Option<Duration>> {
        let shown = |is_shown: bool| Ok(is_shown.then_some(Duration::ZERO));
        if let Some(text) = step.strip_prefix('+') {
            return shown(self.screen.contains(text));
        } else if let Some(text) = step.strip_prefix('-') {
            return shown(!self.screen.contains(text));
        } else if let Some(size) = step.strip_prefix('=') {
            let (rows, columns) = size.split_once('x').context("no size")?;
            let (rows, columns) = (rows.parse()?, columns.parse()?);
            let size = window_size(rows, columns);
            let file = self.master.as_raw_fd();
            check(unsafe { libc::ioctl(file, libc::TIOCSWINSZ as _, &raw const size) })?;
            self.parser.screen_mut().set_size(rows, columns);
        } else {
            self.master.write_all(step.as_bytes())?;
        }
        Ok(Some(Duration::from_millis(150)))
    }

    /// Wait until the interface is gone. Returns everything that was drawn.
    fn close(self) -> Result<(ExitStatus, String)> {
        let Self {
            master,
            mut process,
            screen,
            frames,
            ..
        } = self;
        drop(master);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(status) = process.0.try_wait()? {
                return Ok((status, frames));
            }
            ensure!(Instant::now() < deadline, "It did not close:\n{screen}");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Harness {
    /// Play a script and quit. Returns everything that was drawn. Steps have `|`
    /// between them: `+text` and `-text` wait until a text is there or gone,
    /// `=20x64` changes the size, and anything else is typed.
    pub fn tui(&self, script: &str) -> Result<String> {
        self.run_tui(script, true)
    }

    /// Play a script whose own command exits the interface (e.g. `:wq`).
    pub fn tui_until_exit(&self, script: &str) -> Result<String> {
        self.run_tui(script, false)
    }

    fn run_tui(&self, script: &str, quit: bool) -> Result<String> {
        let mut terminal = Terminal::open(self.command())?;
        let steps = script.split('|').map(|step| step.trim_matches(' '));
        let trailing = quit.then_some("q");
        for step in steps.chain(trailing) {
            let pause = loop {
                if let Some(pause) = terminal.perform(step)? {
                    break pause;
                }
                ensure!(
                    Instant::now() < terminal.deadline && terminal.update()?,
                    "Stuck at {step:?}:\n{}",
                    terminal.screen
                );
            };
            let next = Instant::now() + pause;
            while Instant::now() < next && terminal.update()? {}
        }
        if !quit {
            while Instant::now() < terminal.deadline && terminal.update()? {}
        }
        let (status, frames) = terminal.close()?;
        ensure!(status.success(), "The interface failed: {status}");
        Ok(frames)
    }

    /// Close the terminal window while the interface runs.
    pub fn hang_up_tui(&self) -> Result<()> {
        let terminal = Terminal::open(self.command())?;
        // The negative number stands for the whole process group.
        let group = -(terminal.process.0.id() as i32);
        check(unsafe { libc::kill(group, libc::SIGHUP) })?;
        let (status, _) = terminal.close()?;
        ensure!(status.signal() == Some(libc::SIGHUP), "{status}");
        Ok(())
    }
}
