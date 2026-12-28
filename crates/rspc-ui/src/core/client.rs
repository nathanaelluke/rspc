use std::{
    collections::VecDeque,
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::Builder,
    time::Duration,
};

use anyhow::Result;
use crossbeam::{
    channel::{Receiver, Sender, bounded},
    select,
};
use drop_guard::ClientDropGuard;

use crate::{
    config::Config,
    mpd::{
        client::Client, commands::idle::IdleEvent, errors::MpdError, mpd_client::MpdClient,
        proto_client::ProtoClient,
    },
    shared::{
        events::{AppEvent, ClientRequest, WorkDone},
        macros::{status_error, try_break, try_skip},
    },
};

pub fn init(
    client_rx: Receiver<ClientRequest>,
    event_tx: Sender<AppEvent>,
    client: Client<'static>,
    config: Arc<Config>,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("client".to_owned())
        .spawn(move || client_task(&client_rx, &event_tx, client, &config))
}

fn should_skip_request(newer: &VecDeque<ClientRequest>, request: &ClientRequest) -> bool {
    let ClientRequest::Query(query) = request else {
        return false;
    };
    newer
        .iter()
        .any(|newer| matches!(newer, ClientRequest::Query(newer) if query.should_be_skipped(newer)))
}

fn client_task(
    request_rx: &Receiver<ClientRequest>,
    event_tx: &Sender<AppEvent>,
    client: Client<'_>,
    config: &Config,
) {
    let healthy = &AtomicBool::new(true);
    macro_rules! health {
        ($e:expr, $msg:literal) => {
            {
                if !healthy.load(Ordering::Relaxed) {
                    log::error!("MPD connection failed, stopping worker");
                    break;
                }

                match $e {
                    Ok(v) => v,
                    Err(e) => {
                        log::error!(error:? = e; $msg);
                        healthy.store(false, Ordering::Relaxed);
                        break;
                    }
                }
            }
        };
    }

    let mut first_loop = true;
    let (client_received_tx, client_received_rx) = &bounded::<()>(0);
    let (client_return_tx, client_return_rx) = &bounded::<Client<'_>>(1);

    std::thread::scope(|s| {
        client_return_tx
            .send(client)
            .expect("Client init to succeed");

        loop {
            log::trace!(first_loop; "Starting worker threads");

            healthy.store(true, Ordering::Relaxed);

            log::trace!(first_loop; "Trying to get returned client");
            let mut client = match client_return_rx.recv() {
                Ok(client) => client,
                Err(err) => {
                    log::error!(err:?; "Did not receive client from the return channel");
                    break;
                }
            };
            let is_client_ok =
                check_connection(first_loop, &mut client, request_rx, event_tx, config);
            first_loop = false;

            if is_client_ok {
                let mut client_write = client
                    .stream
                    .try_clone()
                    .expect("Client write clone to succeed");

                // The idle thread owns the only sender until startup completes.
                // If setting the timeout or entering idle fails, recv unblocks.
                let (started_tx, started_rx) = bounded(0);
                let idle = Builder::new()
                    .name("idle".to_string())
                    .spawn_scoped(s, move || {
                        let mut startup = Some(started_tx);
                        'outer: loop {
                            log::trace!("Waiting to acquire client");
                            let client = health!(client_return_rx.recv(), "Failed to receive client from request thread");
                            let mut client = ClientDropGuard::new(client_return_tx, client);
                            let timeout = config.mpd_idle_read_timeout_ms;
                            log::trace!(timeout:?; "Successfully acquired client, setting read timeout");

                            health!(client.set_read_timeout(config.mpd_idle_read_timeout_ms), "Failed to set read timeout for idle client");

                            log::trace!("Read timeout set, entering idle state");
                            health!(client.enter_idle(None), "Failed to enter idle state");

                            log::trace!("Sending client received confirmation");
                            if let Some(started) = startup.take() {
                                health!(started.send(()), "Failed to signal idle startup");
                            } else {
                                health!(client_received_tx.send_timeout((), Duration::from_secs(3)), "Failed to send client received confirmation");
                            }

                            log::trace!("Idle confirmation sent, waiting for events");
                            let events: Vec<IdleEvent> = loop {
                                match client.read_response() {
                                    Ok(events) => break events,
                                    Err(MpdError::TimedOut(err)) => {
                                        if !healthy.load(Ordering::Relaxed) {
                                            log::warn!(err:?; "Not healthy. Reading idle events timed out");
                                            break 'outer;
                                        }
                                    }
                                    Err(err) => {
                                        log::error!(err:?; "Encountered error while reading idle events");
                                        healthy.store(false, Ordering::Relaxed);
                                        break 'outer
                                    }
                                }
                            };

                            log::trace!(events:?; "Got idle events");
                            for ev in events {
                                if let Err(err) = event_tx.send(AppEvent::IdleEvent(ev)) {
                                    log::error!(err:?; "Failed to send idle event");
                                    break 'outer;
                                }
                            }

                            log::trace!("Stopping idle, dropping client");
                            drop(client);
                            log::trace!("Client dropped, waiting for confirmation");
                            health!(client_received_rx.recv_timeout(Duration::from_secs(3)), "Did not receive confirmation from worker thread");
                            log::trace!("Confirmation received");
                        }
                        log::trace!("idle loop ended");
                    })
                    .expect("failed to spawn thread");

                try_skip!(
                    client_return_tx.send(client),
                    "Failed to request for client idle"
                );
                let work = Builder::new()
                    .name("request".to_string())
                    .spawn_scoped(s, move || {
                        if started_rx.recv().is_err() {
                            return;
                        }
                        let mut buffer = VecDeque::new();

                        loop {
                            log::trace!("Waiting for client requests");
                            let msg = select! {
                                recv(request_rx) -> msg => {
                                    health!(msg, "Failed to receive client request")
                                }
                                recv(client_return_rx) -> client => {
                                    let client = match client {
                                        Ok(client) => ClientDropGuard::new(client_return_tx, client),
                                        Err(err) => {
                                            log::error!(err:?; "Failed to receive client from idle thread");
                                            healthy.store(false, Ordering::Relaxed);
                                            break;
                                        }
                                    };

                                    if !healthy.load(Ordering::Relaxed) {
                                        log::error!("Received client from idle thread while not healthy. Breaking the loop.");
                                        break;
                                    }

                                    log::trace!(client:?; "Received client from idle. No work to do. Sending it back.");
                                    health!(client_received_tx.send_timeout((), Duration::from_secs(3)), "Failed to send client received confirmation");
                                    drop(client);
                                    log::trace!("Waiting for confirmation from idle thread");
                                    health!(client_received_rx.recv_timeout(Duration::from_secs(3)), "Did not receive confirmation from idle thread");
                                    continue;
                                }
                            };
                            buffer.push_back(msg);

                            log::trace!(buffer:?; "Got requests. Trying to receive client from idle thread");
                            health!(client_write.write_all(b"noidle\n"), "Failed to write noidle command to MPD");
                            log::trace!("Sent noidle command to MPD");

                            let client = health!(client_return_rx.recv(), "Failed to receive client from idle thread");
                            let mut client = ClientDropGuard::new(client_return_tx, client);
                            log::trace!("Successfully received client from idle thread. Sending confirmation.");

                            health!(client_received_tx.send_timeout((), Duration::from_secs(3)), "Failed to send client received confirmation");

                            log::trace!(timeout:? = config.mpd_read_timeout; "Setting read timeout");
                            health!(client.set_read_timeout(Some(config.mpd_read_timeout)), "Failed to set read timeout");

                            while let Some(request) = buffer.pop_front() {
                                while let Ok(request) = request_rx.try_recv() {
                                    log::trace!(count = buffer.len(), buffer:?; "Got more requests");
                                    buffer.push_back(request);
                                }

                                if should_skip_request(&buffer, &request) {
                                    log::trace!(request:?; "Skipping duplicated request");
                                    continue;
                                }

                                match handle_client_request(&mut client, request) {
                                    Ok(result) => {
                                        health!(
                                            event_tx.send(AppEvent::WorkDone(Ok(result))),
                                            "Failed to send work done success event"
                                        );
                                    }
                                    Err(err) => {
                                        if let Some(MpdError::TimedOut(err)) = err.downcast_ref::<MpdError>() {
                                            status_error!(err:?; "Reading response from MPD timed out, will try to reconnect");
                                            health!(reconnect(&mut client, config), "Failed to reconnect");
                                            client_write = health!(client.stream.try_clone(), "Failed to clone the MPD stream");
                                            buffer.clear();
                                            request_rx.try_iter().for_each(drop);
                                            health!(notify_reconnected(&client, event_tx), "Failed to send reconnected event");
                                        } else {
                                            log::error!(error:? = err; "Failed to handle client request");
                                            health!(
                                                event_tx.send(AppEvent::WorkDone(Err(err))),
                                                "Failed to send work done error event"
                                            );
                                        }
                                    }
                                }
                            }

                            log::trace!("All requests processed, returning client to idle thread");
                            drop(client);
                            log::trace!("Client returned to idle thread. Waiting for confirmation");
                            health!(client_received_rx.recv_timeout(Duration::from_secs(3)), "Did not receive confirmation from idle thread");
                        }

                        log::error!("Work loop ended. Shutting down MPD client.");
                        healthy.store(false, Ordering::Relaxed);
                        try_skip!(client_write.shutdown_both(), "Failed to shutdown MPD client");
                    })
                    .expect("failed to spawn thread");

                idle.join().expect("idle thread not to panic");
                work.join().expect("work thread not to panic");
            } else {
                client_return_tx
                    .send(client)
                    .expect("To be able to return the client");
            }

            let wait_time = Duration::from_secs(1);
            log::debug!(wait_time:?; "Lost connection to MPD, waiting before trying again");
            try_break!(
                event_tx.send(AppEvent::LostConnection),
                "Failed to send lost connection event"
            );
            std::thread::sleep(wait_time);
        }
    });
}

mod drop_guard {
    use std::ops::DerefMut;

    use crossbeam::channel::Sender;

    use crate::mpd::client::Client;

    #[derive(Debug)]
    pub struct ClientDropGuard<'sender, 'client> {
        tx: &'sender Sender<Client<'client>>,
        client: Option<Client<'client>>,
    }

    impl<'sender, 'client> ClientDropGuard<'sender, 'client> {
        pub fn new(tx: &'sender Sender<Client<'client>>, client: Client<'client>) -> Self {
            Self {
                tx,
                client: Some(client),
            }
        }
    }

    impl Drop for ClientDropGuard<'_, '_> {
        fn drop(&mut self) {
            if let Some(client) = self.client.take() {
                log::trace!("Sending back client on drop");
                if let Err(err) = self.tx.send(client) {
                    log::error!(error:? = err; "Failed to send client back on drop");
                }
            }
        }
    }

    impl<'client> std::ops::Deref for ClientDropGuard<'_, 'client> {
        type Target = Client<'client>;

        fn deref(&self) -> &Self::Target {
            self.client
                .as_ref()
                .expect("Cannot deref because client was None")
        }
    }

    impl DerefMut for ClientDropGuard<'_, '_> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            self.client
                .as_mut()
                .expect("Cannot deref_mut because client was None")
        }
    }
}

fn reconnect(client: &mut Client<'_>, config: &Config) -> Result<()> {
    client.reconnect(config.mpd_read_timeout, config.mpd_write_timeout)?;
    Ok(())
}

fn notify_reconnected(client: &Client<'_>, event_tx: &Sender<AppEvent>) -> Result<()> {
    event_tx.send(AppEvent::Reconnected {
        version: client.version,
        commands: client.supported_commands.clone(),
    })?;
    Ok(())
}

fn check_connection(
    first_loop: bool,
    client: &mut Client<'_>,
    client_rx: &Receiver<ClientRequest>,
    event_tx: &Sender<AppEvent>,
    config: &Config,
) -> bool {
    if first_loop {
        true
    } else if reconnect(client, config).is_ok() {
        // empty the work queue after reconnect as they might no longer be
        // relevant
        client_rx.try_iter().for_each(drop);
        try_skip!(
            notify_reconnected(client, event_tx),
            "Failed to send reconnected event"
        );
        true
    } else {
        false
    }
}

fn handle_client_request(client: &mut Client<'_>, request: ClientRequest) -> Result<WorkDone> {
    match request {
        ClientRequest::Query(query) => Ok(WorkDone::MpdCommandFinished {
            id: query.id,
            target: query.target,
            data: (query.callback)(client)?,
        }),
        ClientRequest::Command(command) => {
            (command.callback)(client)?;
            Ok(WorkDone::None)
        }
        ClientRequest::QueryThen(query) => Ok(WorkDone::Continue((query.callback)(client)?)),
    }
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;
    use crate::{config::address::MpdAddress, mpd::client::TcpOrUnixStream};
    use rstest::rstest;
    use std::{
        io::{BufRead, BufReader},
        os::unix::net::UnixListener,
    };

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn reconnect_times_out_during_initialization(#[case] after_greeting: bool) {
        let directory = tempfile::tempdir().expect("socket directory");
        let path = directory.path().join("mpd.sock");
        let listener = UnixListener::bind(&path).expect("listen");
        let (done_tx, done_rx) = bounded(0);
        let server = std::thread::spawn(move || {
            let (mut initial, _) = listener.accept().expect("initial client");
            initial.write_all(b"OK MPD 0.24.0\n").expect("greeting");
            let mut reader = BufReader::new(initial.try_clone().expect("initial read stream"));
            for _ in 0..2 {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).expect("initial command") > 0);
                if line.trim() == "commands" {
                    initial
                        .write_all(b"command: getvol\nOK\n")
                        .expect("capabilities");
                } else {
                    assert!(line.starts_with("binarylimit "));
                    initial.write_all(b"OK\n").expect("binary limit");
                }
            }
            let (mut stalled, _) = listener.accept().expect("reconnecting client");
            if after_greeting {
                stalled.write_all(b"OK MPD 0.24.0\n").expect("new greeting");
                let mut line = String::new();
                BufReader::new(stalled.try_clone().expect("new read stream"))
                    .read_line(&mut line)
                    .expect("initialization request");
                assert_eq!(line.trim(), "commands");
            }
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
            drop(stalled);
        });
        let mut client = Client::init(
            MpdAddress::SocketPath(path.to_string_lossy().into_owned()),
            None,
            "stalled-reconnect-test",
            None,
            false,
            (Duration::from_secs(2), Duration::from_secs(2)),
        )
        .expect("initial connection");
        let config = Config {
            mpd_read_timeout: Duration::from_millis(30),
            mpd_write_timeout: Duration::from_millis(30),
            ..Config::default()
        };
        let started = std::time::Instant::now();
        let error = reconnect(&mut client, &config).expect_err("stalled initialization");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(matches!(
            error.downcast_ref::<MpdError>(),
            Some(MpdError::TimedOut(_))
        ));
        done_tx.send(()).expect("release stalled connection");
        server.join().expect("server completed");
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn reconnect_restores_timeouts_and_reports_capabilities(#[case] after_timeout: bool) {
        let directory = tempfile::tempdir().expect("socket directory");
        let path = directory.path().join("mpd.sock");
        let listener = UnixListener::bind(&path).expect("listen");
        let (done_tx, done_rx) = bounded(0);
        let server = std::thread::spawn(move || {
            let mut connections = Vec::new();
            for (version, commands) in [
                ("0.23.5", "command: getvol\n"),
                (
                    "0.24.0",
                    "command: getvol\ncommand: rspc_library_add\ncommand: sticker\n",
                ),
            ] {
                let (mut stream, _) = listener.accept().expect("client");
                writeln!(stream, "OK MPD {version}").expect("greeting");
                let mut reader = BufReader::new(stream.try_clone().expect("read stream"));
                for _ in 0..2 {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).expect("command") > 0);
                    if line.trim() == "commands" {
                        writeln!(stream, "{commands}OK").expect("capabilities");
                    } else {
                        assert!(
                            line.starts_with("binarylimit "),
                            "unexpected request: {line}"
                        );
                        stream.write_all(b"OK\n").expect("command accepted");
                    }
                }
                connections.push(reader);
            }
            // Keep the peer connected while the client restores socket timeouts.
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("client checks completed");
            drop(connections);
        });
        let mut client = Client::init(
            MpdAddress::SocketPath(path.to_string_lossy().into_owned()),
            None,
            "reconnect-test",
            None,
            false,
            (Duration::from_secs(2), Duration::from_secs(2)),
        )
        .expect("initial connection");
        assert_eq!(client.version.minor, 23);
        assert!(!client.supported_commands.contains("rspc_library_add"));
        let (_request_tx, request_rx) = crossbeam::channel::unbounded();
        let (event_tx, event_rx) = crossbeam::channel::unbounded();
        let config = Config {
            mpd_read_timeout: Duration::from_secs(1),
            mpd_write_timeout: Duration::from_secs(1),
            ..Config::default()
        };
        if after_timeout {
            reconnect(&mut client, &config).expect("recover timed out request");
            notify_reconnected(&client, &event_tx).expect("notify waiting UI queries");
        } else {
            assert!(check_connection(
                false,
                &mut client,
                &request_rx,
                &event_tx,
                &config
            ));
        }
        let TcpOrUnixStream::Unix(stream) = &client.stream else {
            panic!("expected Unix connection");
        };
        assert_eq!(
            stream.read_timeout().expect("read timeout"),
            Some(config.mpd_read_timeout)
        );
        assert_eq!(
            stream.write_timeout().expect("write timeout"),
            Some(config.mpd_write_timeout)
        );
        match event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("reconnected event")
        {
            AppEvent::Reconnected { version, commands } => {
                assert_eq!(version.minor, 24);
                assert!(commands.contains("rspc_library_add"));
                assert!(commands.contains("sticker"));
            }
            event => panic!("expected refreshed server capabilities, got {event:?}"),
        }
        done_tx.send(()).expect("release server connections");
        server.join().expect("server completed");
    }
}
