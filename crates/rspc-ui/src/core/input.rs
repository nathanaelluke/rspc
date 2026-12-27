use std::time::Duration;

use crossbeam::channel::Sender;
use crossterm::event::Event;

use crate::shared::{events::AppEvent, mouse_event::MouseEventTracker};

const POLL_INTERVAL: Duration = Duration::from_millis(250);

pub fn init(event_tx: Sender<AppEvent>) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("input".to_owned())
        .spawn(move || input_poll_task(&event_tx))
}

fn input_poll_task(event_tx: &Sender<AppEvent>) {
    // Answers to terminal queries may still be in the buffer and would be taken
    // for key presses.
    drain_crossterm_events();

    let mut mouse_event_tracker = MouseEventTracker::default();
    loop {
        // Polling releases crossterm's reader between the waits, which other
        // threads need for terminal queries.
        let event = match crossterm::event::poll(POLL_INTERVAL).and_then(|ready| {
            if ready {
                crossterm::event::read().map(Some)
            } else {
                Ok(None)
            }
        }) {
            Ok(Some(Event::Mouse(mouse))) => match mouse_event_tracker.track_and_get(mouse) {
                Some(event) => AppEvent::UserMouseInput(event),
                None => continue,
            },
            Ok(Some(Event::Key(key))) => AppEvent::UserKeyInput(key),
            Ok(Some(Event::Resize(columns, rows))) => AppEvent::Resized { columns, rows },
            Ok(None) => continue,
            Ok(Some(event)) => {
                log::warn!(event:?; "Unexpected event");
                continue;
            }
            Err(err) => {
                log::warn!(error:? = err; "Failed to read input event");
                // A lost terminal fails every time.
                std::thread::sleep(POLL_INTERVAL);
                continue;
            }
        };
        if event_tx.send(event).is_err() {
            log::debug!("The main loop has ended, stopping input");
            break;
        }
    }
}

fn drain_crossterm_events() {
    while crossterm::event::poll(Duration::ZERO).unwrap_or(false) {
        if let Err(err) = crossterm::event::read() {
            log::warn!(error:? = err; "Failed to drain input events");
            break;
        }
    }
}
