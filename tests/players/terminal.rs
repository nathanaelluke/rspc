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

const ROWS: u16 = 35;
const COLUMNS: u16 = 120;
/// The interface has to finish the script in this time, and then to close.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(12);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// Time for the interface to handle a key or a new size before the next step.
const KEY_PAUSE: Duration = Duration::from_millis(150);
const RESIZE_PAUSE: Duration = Duration::from_millis(200);
const MAX_OUTPUT: usize = 4 * 1024 * 1024;

pub enum TuiStep<'a> {
    Key(&'a [u8]),
    WaitFor(&'a [u8]),
    WaitUntilGone(&'a [u8]),
    Resize { rows: u16, columns: u16 },
}

pub fn contains(bytes: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || bytes.windows(needle.len()).any(|window| window == needle)
}

/// Turn the -1 of a failed libc call into an error.
fn check(result: libc::c_int, action: &'static str) -> Result<libc::c_int> {
    if result < 0 {
        return Err(std::io::Error::last_os_error()).context(action);
    }
    Ok(result)
}

/// The test's side of a pseudoterminal, and what the interface has drawn on it.
struct Terminal {
    master: File,
    parser: vt100::Parser,
    screen: String,
    /// Every different screen so far.
    frames: Vec<u8>,
    output_bytes: usize,
    /// Trailing bytes from the previous PTY read so split ANSI queries still match.
    query_tail: Vec<u8>,
}

impl Terminal {
    /// Open a pseudoterminal. Also returns the side for the interface.
    fn open() -> Result<(Self, File)> {
        let (mut master, mut slave) = (-1, -1);
        let mut size = window_size(ROWS, COLUMNS);
        // openpty returns two owned descriptors. No pointers escape the call.
        // macOS requires writable settings and size pointers.
        let opened = unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        };
        check(opened, "Cannot open test terminal")?;
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        for file in [&master, &slave] {
            let set = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
            check(set, "Cannot keep the terminal from other processes")?;
        }
        // Keep terminal I/O nonblocking so hangups cannot bypass the deadline.
        let flags = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_GETFL) };
        let flags = check(flags, "Cannot read terminal flags")? | libc::O_NONBLOCK;
        let set = unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, flags) };
        check(set, "Cannot make test terminal nonblocking")?;
        let terminal = Self {
            master,
            parser: vt100::Parser::new(ROWS, COLUMNS, 0),
            screen: String::new(),
            frames: Vec::new(),
            output_bytes: 0,
            query_tail: Vec::new(),
        };
        Ok((terminal, slave))
    }

    fn shows(&self, text: &[u8]) -> bool {
        contains(self.screen.as_bytes(), text)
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
            Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(true),
            // Linux reports a closed terminal like this.
            Err(error) if error.raw_os_error() == Some(libc::EIO) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let output = &buffer[..count];
        self.output_bytes += count;
        self.parser.process(output);
        let screen = self.parser.screen().contents();
        if screen != self.screen {
            self.screen = screen;
            self.frames.extend_from_slice(self.screen.as_bytes());
            self.frames.push(b'\n');
        }
        ensure!(
            self.output_bytes < MAX_OUTPUT && self.frames.len() < MAX_OUTPUT,
            "Terminal fixture output exceeds limit"
        );
        self.answer_queries(output)?;
        Ok(true)
    }

    fn write_all_nonblocking(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            match self.master.write(bytes) {
                Ok(0) => anyhow::bail!("Test terminal closed while writing"),
                Ok(n) => bytes = &bytes[n..],
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    let mut fd = libc::pollfd {
                        fd: self.master.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let ready = unsafe { libc::poll(&raw mut fd, 1, 500) };
                    if ready < 0 && std::io::Error::last_os_error().kind() != ErrorKind::Interrupted
                    {
                        return Err(std::io::Error::last_os_error().into());
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Answer like xterm when the interface asks what the terminal can do.
    fn answer_queries(&mut self, output: &[u8]) -> Result<()> {
        let mut window = std::mem::take(&mut self.query_tail);
        window.extend_from_slice(output);
        let mut consumed = 0usize;
        let find_end = |needle: &[u8]| {
            window
                .windows(needle.len())
                .rposition(|slice| slice == needle)
                .map(|pos| pos + needle.len())
        };
        // Name and version.
        if let Some(end) = find_end(b"\x1b[>q") {
            self.write_all_nonblocking(b"\x1bP>|XTerm(390)\x1b\\")?;
            consumed = consumed.max(end);
        }
        // Keyboard protocol and device attributes.
        if let Some(end) = find_end(b"\x1b[?u") {
            self.write_all_nonblocking(b"\x1b[?0u")?;
            consumed = consumed.max(end);
        }
        if let Some(end) = find_end(b"\x1b[c")
            .into_iter()
            .chain(find_end(b"\x1b[0c"))
            .max()
        {
            self.write_all_nonblocking(b"\x1b[?1;2c")?;
            consumed = consumed.max(end);
        }
        // Cursor position.
        if let Some(end) = find_end(b"\x1b[6n") {
            self.write_all_nonblocking(b"\x1b[1;1R")?;
            consumed = consumed.max(end);
        }
        let rest = &window[consumed..];
        let keep = rest.len().min(7);
        self.query_tail
            .extend_from_slice(&rest[rest.len() - keep..]);
        Ok(())
    }

    fn resize(&mut self, rows: u16, columns: u16) -> Result<()> {
        let size = window_size(rows, columns);
        let set = unsafe {
            libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                &raw const size,
            )
        };
        check(set, "Resize test terminal")?;
        self.parser.screen_mut().set_size(rows, columns);
        Ok(())
    }

    /// Try to do one step. Returns the pause after it, or nothing if it has to
    /// be tried again.
    fn perform(&mut self, step: &TuiStep<'_>) -> Result<Option<Duration>> {
        Ok(match step {
            TuiStep::Key(key) => {
                self.write_all_nonblocking(key)?;
                Some(KEY_PAUSE)
            }
            TuiStep::WaitFor(text) => self.shows(text).then_some(Duration::ZERO),
            TuiStep::WaitUntilGone(text) => (!self.shows(text)).then_some(Duration::ZERO),
            TuiStep::Resize { rows, columns } => {
                self.resize(*rows, *columns)?;
                Some(RESIZE_PAUSE)
            }
        })
    }
}

fn window_size(rows: u16, columns: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// Start the command in a session of its own that is controlled by the terminal.
fn spawn(mut command: Command, terminal: File) -> Result<Process> {
    command
        .stdin(Stdio::from(terminal.try_clone()?))
        .stdout(Stdio::from(terminal.try_clone()?))
        .stderr(Stdio::from(terminal));
    // Only async-signal-safe libc operations run between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Test runners launched under nohup or headless harnesses may ignore SIGHUP.
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
            Ok(())
        });
    }
    // The command is dropped here, so only the child keeps the terminal open.
    Ok(Process(command.spawn()?))
}

fn wait_for_exit(process: &mut Process) -> Result<ExitStatus> {
    let deadline = Instant::now() + CLOSE_TIMEOUT;
    loop {
        if let Some(status) = process.0.try_wait()? {
            return Ok(status);
        }
        ensure!(Instant::now() < deadline, "TUI did not close");
        thread::sleep(Duration::from_millis(10));
    }
}

impl Harness {
    /// Press these keys one after the other. Returns everything that was drawn.
    pub fn tui(&self, keys: &[&[u8]]) -> Result<Vec<u8>> {
        let steps: Vec<_> = keys.iter().map(|key| TuiStep::Key(key)).collect();
        self.tui_steps(&steps)
    }

    /// Follow the steps once the interface shows its queue, and quit. Returns
    /// everything that was drawn.
    pub fn tui_steps(&self, steps: &[TuiStep<'_>]) -> Result<Vec<u8>> {
        let (mut terminal, slave) = Terminal::open()?;
        let mut process = spawn(self.command(), slave)?;
        let deadline = Instant::now() + SCRIPT_TIMEOUT;
        self.wait_until_ready(&mut terminal, deadline)?;

        let mut next = Instant::now() + KEY_PAUSE;
        let mut left = steps.iter().chain([&TuiStep::Key(b"q")]).peekable();
        while Instant::now() < deadline && process.0.try_wait()?.is_none() {
            if !terminal.update()? {
                break;
            }
            if Instant::now() >= next
                && let Some(step) = left.peek()
                && let Some(pause) = terminal.perform(step)?
            {
                left.next();
                next = Instant::now() + pause;
            }
        }
        let Terminal {
            master,
            screen,
            frames,
            ..
        } = terminal;
        // macOS can defer a hung-up child's exit until the PTY master closes.
        drop(master);
        match left.peek() {
            Some(TuiStep::WaitFor(text)) => bail!(
                "TUI did not display {}. Last screen:\n{screen}",
                String::from_utf8_lossy(text)
            ),
            Some(TuiStep::WaitUntilGone(text)) => bail!(
                "TUI did not hide {}. Last screen:\n{screen}",
                String::from_utf8_lossy(text)
            ),
            _ => {}
        }
        let status = wait_for_exit(&mut process)?;
        ensure!(
            status.success(),
            "TUI exited unsuccessfully ({status}) with {} steps left: {screen}",
            left.count()
        );
        ensure!(
            !contains(&frames, b"unsupported command"),
            "TUI used an unsupported command"
        );
        Ok(frames)
    }

    /// Close the terminal window while the interface runs.
    pub fn hang_up_tui(&self) -> Result<()> {
        let (mut terminal, slave) = Terminal::open()?;
        let mut process = spawn(self.command(), slave)?;
        self.wait_until_ready(&mut terminal, Instant::now() + SCRIPT_TIMEOUT)?;
        // The negative number stands for the whole process group.
        let group = -(process.0.id() as i32);
        check(
            unsafe { libc::kill(group, libc::SIGHUP) },
            "Hang up test terminal",
        )?;
        drop(terminal);
        let status = wait_for_exit(&mut process)?;
        ensure!(
            status.signal() == Some(libc::SIGHUP),
            "TUI survived the end of its terminal ({status})"
        );
        Ok(())
    }

    /// Wait for the queue, or for the first-launch sign-in prompt.
    fn wait_until_ready(&self, terminal: &mut Terminal, deadline: Instant) -> Result<()> {
        let start = Instant::now();
        while Instant::now() < deadline && terminal.update()? {
            if terminal.shows(self.ready.as_bytes())
                || terminal.shows(b"Sign in to Spotify in your browser?")
            {
                println!(
                    "TUI first populated frame: {} ms",
                    start.elapsed().as_millis()
                );
                return Ok(());
            }
        }
        bail!(
            "TUI never produced its first populated frame. Last screen:\n{}",
            terminal.screen
        )
    }
}
