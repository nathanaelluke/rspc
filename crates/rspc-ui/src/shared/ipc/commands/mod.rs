use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use crossbeam::channel::Sender;
use crossterm::event::KeyEvent;
use serde::{Deserialize, Serialize};

use super::ipc_stream::IpcStream;
use crate::{
    AppEvent, WorkRequest,
    config::{
        ConfigFile,
        cli::{self, RemoteCmd, RemoteCommandQuery, SetCommand},
        keys::key::KeySequence,
        theme::{UiConfig, UiConfigFile},
    },
    shared::{
        config_read::{read_config_file, read_theme_file},
        events::Level,
    },
};

#[derive(Debug, Deserialize, Serialize)]
pub(crate) enum SocketCommand {
    IndexLrc {
        path: PathBuf,
    },
    StatusMessage {
        message: String,
        level: Level,
        timeout: Duration,
    },
    TmuxHook {
        hook: String,
    },
    Set(SetIpcCommand),
    Keybind {
        key: String,
    },
    SwitchTab {
        tab: String,
    },
    Query {
        targets: Vec<RemoteCommandQuery>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) enum SetIpcCommand {
    Config(Box<ConfigFile>),
    Theme(Box<UiConfigFile>),
}

impl TryFrom<RemoteCmd> for SocketCommand {
    type Error = anyhow::Error;

    fn try_from(command: RemoteCmd) -> Result<Self> {
        Ok(match command {
            RemoteCmd::IndexLrc { path } => Self::IndexLrc { path },
            RemoteCmd::Status {
                message,
                level,
                timeout,
            } => Self::StatusMessage {
                level: match level {
                    cli::Level::Info => Level::Info,
                    cli::Level::Error => Level::Error,
                    cli::Level::Warn => Level::Warn,
                },
                message,
                timeout: Duration::from_millis(timeout),
            },
            RemoteCmd::Tmux { hook } => Self::TmuxHook { hook },
            RemoteCmd::Set {
                command: SetCommand::Config { path },
            } => {
                let config = if path == "-" {
                    ron::de::from_reader(std::io::stdin())?
                } else {
                    read_config_file(Path::new(&path))
                        .with_context(|| format!("Failed to read config file {path}"))?
                };
                Self::Set(SetIpcCommand::Config(Box::new(config)))
            }
            RemoteCmd::Set {
                command: SetCommand::Theme { path },
            } => {
                let theme = if path == "-" {
                    ron::de::from_reader(std::io::stdin())?
                } else {
                    read_theme_file(Path::new(&path))
                        .with_context(|| format!("Failed to read theme file {path}"))?
                };
                Self::Set(SetIpcCommand::Theme(Box::new(theme)))
            }
            RemoteCmd::Keybind { key } => Self::Keybind { key },
            RemoteCmd::SwitchTab { tab } => Self::SwitchTab { tab },
            RemoteCmd::Query { targets } => Self::Query { targets },
        })
    }
}

impl SocketCommand {
    pub(crate) fn execute(
        self,
        event_tx: &Sender<AppEvent>,
        work_tx: &Sender<WorkRequest>,
        stream: IpcStream,
    ) -> Result<()> {
        let result = match self {
            Self::Query { targets } => {
                // Only the event loop has the current tab. It sends the response.
                event_tx.send(AppEvent::IpcQuery { stream, targets })?;
                return Ok(());
            }
            Self::IndexLrc { path } => work_tx
                .send(WorkRequest::IndexSingleLrc { path })
                .map_err(Into::into),
            Self::StatusMessage {
                message,
                level,
                timeout,
            } => event_tx
                .send(AppEvent::Status(message, level, timeout))
                .map_err(Into::into),
            Self::TmuxHook { hook } => event_tx
                .send(AppEvent::TmuxHook { hook })
                .map_err(Into::into),
            Self::SwitchTab { tab } => event_tx
                .send(AppEvent::RemoteSwitchTab { tab_name: tab })
                .map_err(Into::into),
            Self::Set(command) => command
                .into_event()
                .and_then(|event| Ok(event_tx.send(event)?)),
            Self::Keybind { key } => key
                .parse::<KeySequence>()
                .with_context(|| format!("Failed to parse key '{key}'"))
                .and_then(|keys| {
                    for key in keys {
                        event_tx.send(AppEvent::UserKeyInput(KeyEvent::new(
                            key.key,
                            key.modifiers,
                        )))?;
                    }
                    Ok(())
                }),
        };
        if let Err(err) = &result {
            stream.error(&format!("{err:#}"))?;
        } else {
            stream.success()?;
        }
        result
    }
}

impl SetIpcCommand {
    fn into_event(self) -> Result<AppEvent> {
        Ok(match self {
            Self::Config(config) => AppEvent::ConfigChanged {
                config: Box::new(config.into_config(UiConfig::default(), None, None, true)?),
                keep_old_theme: true,
            },
            Self::Theme(theme) => AppEvent::ThemeChanged {
                theme: Box::new((*theme).try_into()?),
            },
        })
    }
}
