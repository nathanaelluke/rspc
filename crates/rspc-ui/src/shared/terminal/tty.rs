use std::{
    io::{BufWriter, Stdout, Write},
    sync::Arc,
};

use anyhow::Result;
use parking_lot::{Mutex, MutexGuard};

use crate::shared::tmux::IS_TMUX;

/// Buffered stdout, shared by all clones.
#[derive(Clone)]
pub struct TtyWriter {
    stdout: Arc<Mutex<BufWriter<Stdout>>>,
}

impl TtyWriter {
    pub(super) fn new() -> Self {
        Self {
            stdout: Arc::new(Mutex::new(BufWriter::new(std::io::stdout()))),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, BufWriter<Stdout>> {
        self.stdout.lock()
    }
}

impl Write for TtyWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stdout.lock().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stdout.lock().flush()
    }
}

/// Sends a query and returns everything up to the device attributes (`ESC [?
/// ... c`), or what has arrived once the terminal stays silent.
pub(super) fn query_device_attrs(query: &str) -> Result<String> {
    let query = if *IS_TMUX {
        format!("\x1bPtmux;{}\x1b\\", query.replace('\x1b', "\x1b\x1b"))
    } else {
        query.to_string()
    };

    let stdin = rustix::stdio::stdin();
    let termios_orig = rustix::termios::tcgetattr(stdin)?;
    let mut termios = termios_orig.clone();

    termios.local_modes &= !rustix::termios::LocalModes::ICANON;
    termios.local_modes &= !rustix::termios::LocalModes::ECHO;
    termios.special_codes[rustix::termios::SpecialCodeIndex::VTIME] = 1;
    termios.special_codes[rustix::termios::SpecialCodeIndex::VMIN] = 0;

    rustix::termios::tcsetattr(stdin, rustix::termios::OptionalActions::Drain, &termios)?;

    let result = read_reply(&query);
    rustix::termios::tcsetattr(stdin, rustix::termios::OptionalActions::Now, &termios_orig)?;
    log::debug!(result:?; "devattr response");

    result
}

fn read_reply(query: &str) -> Result<String> {
    let mut output = std::io::stdout().lock();
    output.write_all(query.as_bytes())?;
    output.flush()?;
    let mut buf = String::new();
    let mut byte = [0];
    while rustix::io::read(rustix::stdio::stdin(), &mut byte)? != 0 {
        buf.push(byte[0].into());
        let last_sequence = buf.rsplit_once('\x1b').map(|(_, sequence)| sequence);
        if byte[0] == b'c' && last_sequence.is_some_and(|s| s.starts_with("[?")) {
            break;
        }
    }
    Ok(buf)
}
