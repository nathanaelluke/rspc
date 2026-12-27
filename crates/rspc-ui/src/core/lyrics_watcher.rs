use std::{path::Path, time::Duration};

use anyhow::{Result, bail};
use crossbeam::channel::Sender;
use notify_debouncer_full::{
    DebounceEventResult, DebouncedEvent, Debouncer, RecommendedCache, new_debouncer,
    notify::{
        Event, EventKind, RecommendedWatcher, RecursiveMode,
        event::{AccessKind, AccessMode},
    },
};

use crate::shared::{events::WorkRequest, lrc::is_lrc_file, macros::try_skip};

#[must_use = "Returns a drop guard for the lyrics directory watcher"]
pub(crate) fn init(
    lyrics_directory: &Path,
    request_tx: Sender<WorkRequest>,
) -> Result<Debouncer<RecommendedWatcher, RecommendedCache>> {
    if !lyrics_directory.exists() {
        bail!("Lyrics path {} does not exist", lyrics_directory.display());
    }

    let mut watcher = {
        let lyrics_directory = lyrics_directory.to_path_buf(); // owned value required for error logging

        new_debouncer(
            Duration::from_millis(500),
            None,
            move |event: DebounceEventResult| {
                let events = match event {
                    Ok(events) => events,
                    Err(err) => {
                        log::error!(err:?, lyrics_directory:?; "Encountered error while watching lyrics dir");
                        return;
                    }
                };

                for event in events {
                    let DebouncedEvent {
                        event: Event { kind, paths, .. },
                        ..
                    } = event;

                    if !matches!(
                        kind,
                        EventKind::Access(AccessKind::Close(AccessMode::Write))
                    ) {
                        continue;
                    }

                    for path in paths.into_iter().filter(|path| is_lrc_file(path)) {
                        log::debug!(path:?; "File event");
                        try_skip!(
                            request_tx.send(WorkRequest::IndexSingleLrc { path }),
                            "Failed to send lyrics changed event"
                        );
                    }
                }
            },
        )?
    };

    watcher.watch(lyrics_directory, RecursiveMode::Recursive)?;
    log::info!(lyrics_dir:? = lyrics_directory.to_str(); "Watching for changes");

    Ok(watcher)
}
