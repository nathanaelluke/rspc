use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use crossbeam::channel::Sender;
use notify_debouncer_full::{
    DebounceEventResult, Debouncer, RecommendedCache, new_debouncer,
    notify::{
        EventKind, RecommendedWatcher, RecursiveMode,
        event::{AccessKind, AccessMode, ModifyKind},
    },
};
use parking_lot::Mutex;

use crate::{
    AppEvent,
    config::theme::UiConfig,
    shared::{
        config_read::{ConfigReadError, read_config_file, read_theme},
        macros::try_skip,
    },
};

pub const ERROR_CONFIG_MODAL_ID: &str = "config_error_modal";

pub(crate) struct ConfigWatcher {
    debouncer: Arc<Mutex<Option<Debouncer<RecommendedWatcher, RecommendedCache>>>>,
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        let debouncer = self.debouncer.lock().take();
        drop(debouncer);
    }
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn resolve_theme_path(
    cli_arg_theme: Option<&Path>,
    config_theme: Option<&str>,
    config_path: &Path,
) -> Option<PathBuf> {
    if let Some(path) = cli_arg_theme {
        return Some(canonical_or_raw(path));
    }
    let theme_name = config_theme?;
    let paths = crate::shared::paths::theme_paths(None, config_path, theme_name);
    paths
        .iter()
        .find(|path| path.exists())
        .or_else(|| paths.first())
        .map(|path| canonical_or_raw(path))
}

#[must_use = "Returns a drop guard for the config directory watcher"]
pub(crate) fn init(
    config_path: PathBuf,
    cli_arg_theme: Option<PathBuf>,
    cli_arg_address: Option<String>,
    cli_arg_password: Option<String>,
    config_theme_name: Option<&str>,
    event_tx: Sender<AppEvent>,
) -> Result<ConfigWatcher> {
    if !config_path.exists() {
        bail!("Config path {} does not exist", config_path.display());
    }

    let canonical_config_path = canonical_or_raw(&config_path);
    let config_file_name = canonical_config_path
        .file_name()
        .with_context(|| format!("Invalid config path {}", config_path.display()))?
        .to_owned();
    let config_directory = canonical_config_path
        .parent()
        .with_context(|| format!("Invalid config directory {}", config_path.display()))?
        .to_owned();

    let mut theme_path =
        resolve_theme_path(cli_arg_theme.as_deref(), config_theme_name, &config_path);
    let mut watched_dirs = HashSet::from([config_directory.clone()]);
    let extra_theme_dir = theme_path
        .as_ref()
        .and_then(|path| path.parent())
        .filter(|dir| !dir.starts_with(&config_directory) && dir.is_dir())
        .map(Path::to_path_buf);
    if let Some(dir) = &extra_theme_dir {
        watched_dirs.insert(dir.clone());
    }

    let debouncer_slot: Arc<Mutex<Option<Debouncer<RecommendedWatcher, RecommendedCache>>>> =
        Arc::new(Mutex::new(None));
    let watcher_ref = Arc::downgrade(&debouncer_slot);
    let config_dir_for_cb = config_directory.clone();
    let canonical_config_for_cb = canonical_config_path.clone();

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

            let relevant = events.into_iter().any(|event| {
                let is_write = matches!(
                    event.kind,
                    EventKind::Access(AccessKind::Close(AccessMode::Write))
                        | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Name(_))
                        | EventKind::Create(_)
                );
                if !is_write {
                    return false;
                }
                event.paths.iter().any(|path| {
                    let canonical = canonical_or_raw(path);
                    canonical == canonical_config_for_cb
                        || path == &config_path
                        || theme_path
                            .as_ref()
                            .is_some_and(|theme| canonical == *theme || path == theme)
                })
            });
            if !relevant {
                return;
            }

            let config = match read_config_file(&config_path) {
                Ok(cfg) => cfg,
                Err(err) => {
                    show_error(&event_tx, "Failed to read config file", &err);
                    return;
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
                    return;
                }
            };

            let Ok(config) = config
                .into_config(
                    theme,
                    cli_arg_address.clone(),
                    cli_arg_password.clone(),
                    true,
                )
                .inspect_err(|err| {
                    show_error(&event_tx, "Failed to convert config file", &err);
                })
            else {
                return;
            };

            // Persist the active theme path and watch any new external theme directory.
            theme_path = resolve_theme_path(
                cli_arg_theme.as_deref(),
                config.theme_name.as_deref(),
                &config_path,
            );
            if let Some(dir) = theme_path
                .as_ref()
                .and_then(|path| path.parent())
                .filter(|dir| !dir.starts_with(&config_dir_for_cb) && dir.is_dir())
                && watched_dirs.insert(dir.to_path_buf())
                && let Some(slot) = watcher_ref.upgrade()
                && let Some(debouncer) = slot.lock().as_mut()
            {
                let _ = debouncer.watch(dir, RecursiveMode::NonRecursive);
            }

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
        },
    )?;

    watcher.watch(&config_directory, RecursiveMode::Recursive)?;
    if let Some(dir) = extra_theme_dir {
        let _ = watcher.watch(&dir, RecursiveMode::NonRecursive);
    }
    log::info!(config_directory:? = config_directory.to_str(); "Watching for changes");

    *debouncer_slot.lock() = Some(watcher);
    Ok(ConfigWatcher {
        debouncer: debouncer_slot,
    })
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
