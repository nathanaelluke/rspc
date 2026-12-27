use std::{
    io::{ErrorKind, Write},
    os::unix::{fs::FileTypeExt, net::UnixStream},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
pub(crate) use commands::SocketCommand;
use in_flight_ipc::{IpcCommandError, read_response};

use super::exit_code::ExitCode;
use crate::config::cli::RemoteCmd;

mod commands;
mod in_flight_ipc;
pub mod ipc_stream;

pub fn get_socket_path(pid: u32) -> PathBuf {
    super::paths::runtime_dir().join(format!("rspc-ui-{pid}.sock"))
}

/// Connects to every running instance. A killed one leaves a socket behind that
/// refuses connections.
fn connect_to_all(directory: &Path) -> Result<Vec<(PathBuf, UnixStream)>> {
    let mut streams = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let filename = entry.file_name();
        let filename = filename.to_string_lossy();
        if filename.starts_with("rspc-ui-")
            && filename.ends_with(".sock")
            && entry.file_type()?.is_socket()
        {
            let path = entry.path();
            match UnixStream::connect(&path) {
                Ok(stream) => streams.push((path, stream)),
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::NotFound
                    ) =>
                {
                    log::debug!(path:?; "Skipping the socket of an instance that has ended");
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("Failed to connect to {}", path.display()));
                }
            }
        }
    }
    Ok(streams)
}

/// Only a query needs somebody to answer. Scripts and hooks may broadcast
/// without any instance running.
fn ensure_single(instances: usize) -> Result<()> {
    ensure!(instances > 0, "No running rspc TUI instances found");
    ensure!(instances == 1, "A query requires a PID to be specified");
    Ok(())
}

impl RemoteCmd {
    pub(crate) fn handle(self, pid: Option<u32>) -> Result<ExitCode> {
        let is_query = matches!(self, Self::Query { .. });
        // A broadcast must only read a config or theme from stdin once. Instances
        // do not wait for long, so this comes before the connections.
        let mut command = serde_json::to_vec(&SocketCommand::try_from(self)?)?;
        command.push(b'\n');

        let streams = if let Some(pid) = pid {
            let path = get_socket_path(pid);
            let stream = UnixStream::connect(&path)
                .with_context(|| format!("Failed to connect to {}", path.display()))?;
            vec![(path, stream)]
        } else {
            connect_to_all(&super::paths::create_runtime_dir()?)
                .context("Failed to find running instances")?
        };
        if is_query {
            ensure_single(streams.len())?;
        }

        // An instance only waits a few seconds for its command, so one that
        // hangs must not hold up the others.
        let sent: Vec<_> = streams
            .into_iter()
            .map(|(path, stream)| (path, send_command(&stream, &command).map(|()| stream)))
            .collect();
        let mut exit_code = ExitCode::from(0);
        for (path, stream) in sent {
            match stream.and_then(|stream| read_response(&stream)) {
                Ok(Some(resp)) => println!("{resp}"),
                Ok(None) => {}
                Err(err) => {
                    eprintln!("{}: {err}", path.display());
                    exit_code |= ExitCode::from(1);
                }
            }
        }
        Ok(exit_code)
    }
}

fn send_command(mut stream: &UnixStream, command: &[u8]) -> Result<(), IpcCommandError> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(command)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn sockets_of_killed_instances_are_skipped() {
        let directory = tempfile::tempdir().expect("socket directory");
        let dead = directory.path().join("rspc-ui-1.sock");
        drop(UnixListener::bind(&dead).expect("dead instance"));
        assert!(dead.exists());
        let live = directory.path().join("rspc-ui-2.sock");
        let _listener = UnixListener::bind(&live).expect("live instance");
        let _other = UnixListener::bind(directory.path().join("other.sock")).expect("other");

        let found: Vec<_> = connect_to_all(directory.path())
            .expect("list instances")
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(found, [live]);
    }

    #[test]
    fn a_query_needs_exactly_one_instance() {
        assert!(ensure_single(0).is_err());
        assert!(ensure_single(1).is_ok());
        assert!(ensure_single(2).is_err());
    }
}
