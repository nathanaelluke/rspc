//! Per-client MPD socket loop, command lists, and idle handling.
use super::{ClientState, Command, reply::fields, words};
use crate::{
    daemon::{
        Subsystem,
        command_error::{Code, code},
        engine::Engine,
    },
    fields::on_one_line,
};
use anyhow::{Result, ensure};
use std::{collections::HashMap, sync::Arc};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::watch,
};

pub(super) const MAX_COMMAND_BYTES: usize = 65_536;
pub(super) const MAX_COMMAND_LIST_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_COMMAND_LIST_LENGTH: usize = 10_000;

pub(super) fn failure(command: &str, index: usize, error: &anyhow::Error) -> String {
    let code = code(error) as u8;
    let message = on_one_line(&format!("{error:#}"));
    format!("ACK [{code}@{index}] {{{command}}} {message}\n")
}

pub(super) fn unparsable(index: usize, error: &anyhow::Error) -> String {
    let code = Code::Argument as u8;
    let message = on_one_line(&error.to_string());
    format!("ACK [{code}@{index}] {{}} {message}\n")
}

pub(super) struct CommandList {
    pub(super) separators: bool,
    pub(super) bytes: usize,
    /// A line that cannot be parsed fails only when its turn comes.
    pub(super) commands: Vec<Result<Vec<String>>>,
}

impl CommandList {
    pub(super) fn push(&mut self, args: Result<Vec<String>>, bytes: usize) -> Result<()> {
        ensure!(
            self.commands.len() < MAX_COMMAND_LIST_LENGTH
                && self.bytes + bytes <= MAX_COMMAND_LIST_BYTES,
            "command list too large"
        );
        self.bytes += bytes;
        self.commands.push(args);
        Ok(())
    }
}

/// Read one line. Returns false at the end of the stream, where an unfinished
/// line must not run: `delete 1` may have been the start of `delete 12`.
pub(super) async fn read_command(
    read: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> Result<bool> {
    // Keep partial bytes in `line` when an idle event cancels the read. Limit
    // the read itself so a missing newline cannot grow the buffer indefinitely.
    let remaining = MAX_COMMAND_BYTES.saturating_sub(line.len()) + 1;
    read.take(remaining as u64).read_until(b'\n', line).await?;
    ensure!(line.len() <= MAX_COMMAND_BYTES, "command too long");
    Ok(line.ends_with(b"\n"))
}

/// Run `idle`: wait for a change that the client asked about, or for `noidle`.
/// Returns false at the end of the stream.
pub(super) async fn idle(
    read: &mut (impl AsyncBufRead + Unpin),
    write: &mut (impl AsyncWriteExt + Unpin),
    events: &mut Events,
    line: &mut Vec<u8>,
    subsystems: &[String],
) -> Result<bool> {
    loop {
        let changed = events.news(subsystems);
        if !changed.is_empty() {
            write
                .write_all(fields("changed: ", changed.into_iter().map(Subsystem::name)).as_bytes())
                .await?;
            write.write_all(b"OK\n").await?;
            return Ok(true);
        }
        tokio::select! {
            result = events.latest.changed() => {
                if result.is_err() {
                    return Ok(false);
                }
            }
            complete = read_command(read, line) => {
                if !complete? {
                    return Ok(false);
                }
                let cancel = std::str::from_utf8(line)?.trim() == "noidle";
                line.clear();
                let reply: &[u8] = if cancel {
                    b"OK\n"
                } else {
                    b"ACK [2@0] {idle} expected noidle\n"
                };
                write.write_all(reply).await?;
                return Ok(true);
            }
        }
    }
}

/// How often each subsystem has changed, and what the client knows of it.
pub(super) struct Events {
    latest: watch::Receiver<HashMap<Subsystem, u64>>,
    seen: HashMap<Subsystem, u64>,
}
impl Events {
    fn new(engine: &Engine) -> Self {
        let mut latest = engine.events.subscribe();
        let seen = latest.borrow_and_update().clone();
        Self { latest, seen }
    }
    /// The changes since the last call. Without names, all that MPD has as well.
    fn news(&mut self, names: &[String]) -> Vec<Subsystem> {
        let latest = self.latest.borrow_and_update();
        let mut changed = Vec::new();
        for (&subsystem, &count) in latest.iter() {
            let wanted = if names.is_empty() {
                subsystem.is_mpds()
            } else {
                names.iter().any(|wanted| wanted == subsystem.name())
            };
            if wanted && self.seen.insert(subsystem, count).unwrap_or(0) != count {
                changed.push(subsystem);
            }
        }
        changed
    }
}

/// Run the commands of a list until one fails. Returns false if the client closed
/// the connection.
pub(super) async fn run_list(
    list: CommandList,
    client: &mut ClientState,
    engine: &Engine,
    write: &mut (impl AsyncWriteExt + Unpin),
) -> Result<bool> {
    for (index, args) in list.commands.iter().enumerate() {
        let args = match args {
            Ok(args) => args,
            Err(error) => {
                write.write_all(unparsable(index, error).as_bytes()).await?;
                return Ok(true);
            }
        };
        match super::Command::parse(&args[0]) {
            Ok(super::Command::Close) => return Ok(false),
            Ok(super::Command::Idle | super::Command::NoIdle | super::Command::Shutdown) => {
                let error = anyhow::Error::from(super::CommandError::argument(
                    "command cannot be used inside a command list",
                ));
                write
                    .write_all(failure(&args[0], index, &error).as_bytes())
                    .await?;
                return Ok(true);
            }
            _ => {}
        }
        match client.execute(engine, args).await {
            Ok(reply) => {
                write.write_all(&reply).await?;
                if list.separators {
                    write.write_all(b"list_OK\n").await?;
                }
            }
            Err(error) => {
                let reply = failure(&args[0], index, &error);
                write.write_all(reply.as_bytes()).await?;
                return Ok(true);
            }
        }
    }
    write.write_all(b"OK\n").await?;
    Ok(true)
}

pub async fn serve(stream: UnixStream, engine: Arc<Engine>) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    write.write_all(b"OK MPD 0.24.0\n").await?;
    // A rejected list still owns the stream through its terminator. Report
    // only the first error, when the client expects the list's reply.
    let mut pending: Option<Result<CommandList>> = None;
    let mut client = ClientState::new();
    let mut events = Events::new(&engine);
    // Shared with the idle wait so a cancelled read keeps any partial command.
    let mut line = Vec::new();
    while read_command(&mut read, &mut line).await? {
        let command_bytes = line.len();
        let text = match std::str::from_utf8(&line) {
            Ok(text) => text,
            Err(error) => {
                line.clear();
                if let Some(list) = &mut pending {
                    if list.is_ok() {
                        *list = Err(error.into());
                    }
                    continue;
                }
                write
                    .write_all(unparsable(0, &error.into()).as_bytes())
                    .await?;
                continue;
            }
        };
        let args = words(text);
        line.clear();
        if args.as_ref().is_ok_and(Vec::is_empty) {
            continue;
        }
        let name = args.as_ref().map_or("", |args| args[0].as_str());
        if name == "command_list_end" {
            let Some(list) = pending.take() else {
                write
                    .write_all(unparsable(0, &anyhow::anyhow!("no active command list")).as_bytes())
                    .await?;
                continue;
            };
            let list = match list {
                Ok(list) => list,
                Err(error) => {
                    write.write_all(unparsable(0, &error).as_bytes()).await?;
                    continue;
                }
            };
            if !run_list(list, &mut client, &engine, &mut write).await? {
                return Ok(());
            }
            continue;
        }
        let begin = matches!(name, "command_list_begin" | "command_list_ok_begin");
        if let Some(state) = &mut pending {
            if let Ok(list) = state {
                if begin {
                    *state = Err(anyhow::anyhow!("nested command list"));
                } else if let Err(error) = list.push(args, command_bytes) {
                    *state = Err(error);
                }
            }
            continue;
        }
        if begin {
            pending = Some(Ok(CommandList {
                separators: name == "command_list_ok_begin",
                bytes: 0,
                commands: Vec::new(),
            }));
            continue;
        }
        let args = match args {
            Ok(args) => args,
            Err(error) => {
                write.write_all(unparsable(0, &error).as_bytes()).await?;
                continue;
            }
        };
        match Command::parse(&args[0]) {
            Ok(Command::Close) => return Ok(()),
            // A change may have completed idle before its cancellation arrives.
            // MPD ignores noidle in that case; another OK would answer the
            // client's next command.
            Ok(Command::NoIdle) => continue,
            Ok(Command::Shutdown) => {
                write.write_all(b"OK\n").await?;
                engine.shutdown.send_replace(true);
                return Ok(());
            }
            Ok(Command::Idle) => {
                let subsystems = &args[1..];
                if !idle(&mut read, &mut write, &mut events, &mut line, subsystems).await? {
                    return Ok(());
                }
                continue;
            }
            _ => {}
        }
        match client.execute(&engine, &args).await {
            Ok(reply) => {
                write.write_all(&reply).await?;
                write.write_all(b"OK\n").await?;
            }
            Err(error) => {
                let reply = failure(&args[0], 0, &error);
                write.write_all(reply.as_bytes()).await?;
            }
        }
    }
    Ok(())
}
