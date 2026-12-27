use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail};
use crossbeam::channel::Sender;
use notify_debouncer_full::{
    DebounceEventResult, Debouncer, RecommendedCache, new_debouncer,
    notify::{
        EventKind, RecommendedWatcher, RecursiveMode,
        event::{AccessKind, AccessMode},
    },
};

use crate::{
    AppEvent,
    config::theme::UiConfig,
    shared::{
        config_read::{ConfigReadError, read_config_file, read_theme},
        macros::try_skip,
    },
};

pub const ERROR_CONFIG_MODAL_ID: &str = "config_error_modal";

#[must_use = "Returns a drop guard for the config directory watcher"]
pub(crate) fn init(
    config_path: PathBuf,
    cli_arg_theme: Option<PathBuf>,
    mut theme_name: Option<String>,
    event_tx: Sender<AppEvent>,
) -> Result<Debouncer<RecommendedWatcher, RecommendedCache>> {
    if !config_path.exists() {
        bail!("Config path {} does not exist", config_path.display());
    }

    let config_file_name = config_path
        .file_name()
        .with_context(|| format!("Invalid config path {}", config_path.display()))?
        .to_owned();
    let config_directory = config_path
        .parent()
        .with_context(|| format!("Invalid config directory {}", config_path.display()))?
        .to_owned();

    let mut watcher = new_debouncer(
        Duration::from_millis(500),
        None,
        move |event: DebounceEventResult| {
            let events = match event {
                Ok(events) => events,
                Err(err) => {
                    log::error!(err:?, config_file_name:?; "Encountered error while watching config file");
                    return;
                }
            };

            for event in events {
                if !event.paths.iter().any(|path| {
                    path.ends_with(&config_file_name)
                        || theme_name
                            .as_ref()
                            .is_some_and(|theme| path.ends_with(theme))
                }) {
                    continue;
                }
                if !matches!(
                    event.kind,
                    EventKind::Access(AccessKind::Close(AccessMode::Write))
                ) {
                    continue;
                }

                log::debug!(event:?; "File event");

                let config = match read_config_file(&config_path) {
                    Ok(cfg) => cfg,
                    Err(err) => {
                        show_error(&event_tx, "Failed to read config file", &err);
                        continue;
                    }
                };

                let theme = read_theme(
                    cli_arg_theme.as_deref(),
                    config.theme.as_deref(),
                    &config_path,
                )
                .and_then(|theme| UiConfig::try_from(theme).map_err(ConfigReadError::Conversion));
                let theme = match theme {
                    Ok(theme) => theme,
                    Err(err) => {
                        show_error(&event_tx, "Failed to read theme file", &err);
                        continue;
                    }
                };

                let Ok(config) = config
                    .into_config(theme, None, None, true)
                    .inspect_err(|err| {
                        show_error(&event_tx, "Failed to convert config file", &err);
                    })
                else {
                    continue;
                };

                // Persist the current theme name for future file events to only trigger when
                // the currently active theme changes
                theme_name = config.theme_name.as_ref().map(|c| format!("{c}.ron"));

                try_skip!(
                    event_tx.send(AppEvent::UiEvent(
                        crate::ui::UiAppEvent::PopConfigErrorModal
                    )),
                    "Failed to pop config error modal"
                );

                try_skip!(
                    event_tx.send(AppEvent::ConfigChanged {
                        config: Box::new(config),
                        keep_old_theme: false
                    }),
                    "Failed to send config changed event"
                );
            }
        },
    )?;

    watcher.watch(&config_directory, RecursiveMode::Recursive)?;
    log::info!(config_directory:? = config_directory.to_str(); "Watching for changes");

    Ok(watcher)
}

fn show_error(event_tx: &Sender<AppEvent>, problem: &str, cause: &impl std::fmt::Display) {
    try_skip!(
        event_tx.send(AppEvent::InfoModal {
            message: vec![
                format!("Error: {problem}"),
                "Caused by:".to_string(),
                format!("  {cause:#}"),
            ],
            replacement_id: Some(ERROR_CONFIG_MODAL_ID.into()),
            title: None,
            size: None,
        }),
        "Failed to send info modal request"
    );
}
