use std::{
    io::{BufRead, BufReader},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use crossbeam::channel::Sender;

use crate::{
    AppEvent, WorkRequest,
    shared::{
        ipc::{SocketCommand, get_socket_path},
        macros::try_cont,
    },
    try_skip,
};

// A command can carry a complete config or theme.
const MAX_COMMAND_BYTES: u64 = 8 * 1024 * 1024;

fn read_command(reader: impl BufRead) -> Result<SocketCommand> {
    let mut line = Vec::new();
    reader
        .take(MAX_COMMAND_BYTES + 1)
        .read_until(b'\n', &mut line)?;
    ensure!(
        line.len() as u64 <= MAX_COMMAND_BYTES,
        "IPC command too large"
    );
    ensure!(line.ends_with(b"\n"), "Incomplete IPC command");
    Ok(serde_json::from_slice(&line)?)
}

pub(crate) fn init(
    event_tx: Sender<AppEvent>,
    work_tx: Sender<WorkRequest>,
) -> Result<SocketGuard> {
    let pid = std::process::id();
    crate::shared::paths::create_runtime_dir()?;
    let addr = get_socket_path(pid);
    // No one answers at a socket that was left behind by a killed process.
    if UnixStream::connect(&addr).is_err() {
        let _ = std::fs::remove_file(&addr);
    }
    let listener = UnixListener::bind(&addr).context("Failed to bind to unix socket")?;
    let guard = SocketGuard(addr.clone());
    std::fs::set_permissions(&addr, std::fs::Permissions::from_mode(0o600))?;

    std::thread::Builder::new()
        .name("ipc".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let stream = try_cont!(stream, "Failed to connect to socket client");
                try_cont!(
                    stream.set_read_timeout(Some(Duration::from_secs(3))),
                    "Failed to set socket timeout"
                );
                let command = try_cont!(
                    read_command(BufReader::new(&stream)),
                    "Invalid socket command"
                );
                try_skip!(
                    command.execute(&event_tx, &work_tx, stream.into()),
                    "Socket command execution failed"
                );
            }
        })?;
    Ok(guard)
}

/// The guard handles deletion of the unix domain socket upon dropping
#[must_use]
pub struct SocketGuard(PathBuf);
impl Drop for SocketGuard {
    fn drop(&mut self) {
        _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_require_a_complete_bounded_line() {
        let command = br#"{"Keybind":{"key":"p"}}"#;
        assert!(read_command(command.as_slice()).is_err());
        assert!(read_command([command.as_slice(), b"\n"].concat().as_slice()).is_ok());
        let mut bytes = vec![b' '; MAX_COMMAND_BYTES as usize];
        bytes.extend_from_slice(command);
        bytes.push(b'\n');
        assert!(read_command(bytes.as_slice()).is_err());
    }
}
