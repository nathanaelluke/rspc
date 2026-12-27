use std::{io::Read, os::unix::net::UnixStream};

use crossbeam::channel::{self, Receiver};
use crossterm::event::KeyCode;

use crate::{AppEvent, config::cli::RemoteCmd, shared::ipc::SocketCommand};

fn execute(cmd: RemoteCmd, expected_json: &str) -> Receiver<AppEvent> {
    let (event_tx, event_rx) = channel::unbounded();
    let (work_tx, _work_rx) = channel::unbounded();
    let (stream, mut peer) = UnixStream::pair().expect("socket pair");
    let cmd = SocketCommand::try_from(cmd).expect("remote command");
    assert_eq!(
        serde_json::to_string(&cmd).expect("wire format"),
        expected_json
    );
    cmd.execute(&event_tx, &work_tx, stream.into())
        .expect("dispatch");
    let mut response = String::new();
    peer.read_to_string(&mut response).expect("ack");
    assert_eq!(response, "ok\n");
    event_rx
}

#[test]
fn keybind_delivers_each_key() {
    let events = execute(
        RemoteCmd::Keybind { key: "pq".into() },
        r#"{"Keybind":{"key":"pq"}}"#,
    );
    for key in ['p', 'q'] {
        assert!(
            matches!(events.try_recv(), Ok(AppEvent::UserKeyInput(event)) if event.code == KeyCode::Char(key))
        );
    }
}

#[test]
fn switch_tab_delivers_name() {
    let events = execute(
        RemoteCmd::SwitchTab {
            tab: "Queue".into(),
        },
        r#"{"SwitchTab":{"tab":"Queue"}}"#,
    );
    assert!(
        matches!(events.try_recv(), Ok(AppEvent::RemoteSwitchTab { tab_name }) if tab_name == "Queue")
    );
}

#[test]
fn disconnected_worker_does_not_report_success() {
    let (stream, mut peer) = UnixStream::pair().expect("socket pair");
    let (work_tx, work_rx) = channel::unbounded();
    drop(work_rx);
    let cmd = SocketCommand::IndexLrc {
        path: "track.lrc".into(),
    };
    assert!(
        cmd.execute(&channel::unbounded().0, &work_tx, stream.into())
            .is_err()
    );
    let mut response = String::new();
    peer.read_to_string(&mut response).expect("error");
    assert!(response.starts_with("error: "));
}
