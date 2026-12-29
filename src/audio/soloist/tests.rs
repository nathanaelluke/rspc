use super::*;
use crate::playback::AudioEvent;
use rustix::process::{Pid, test_kill_process};

fn sleeper() -> tokio::process::Child {
    Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn assert_reaped(pid: Pid) {
    assert_eq!(test_kill_process(pid), Err(rustix::io::Errno::SRCH));
}

#[tokio::test]
async fn supervisor_reaps_crash_and_terminal_websocket_failure_without_shutdown() {
    for crash in [true, false] {
        let child = if crash {
            Command::new("sh").args(["-c", "exit 7"]).spawn().unwrap()
        } else {
            sleeper()
        };
        let pid = Pid::from_raw(child.id().unwrap() as i32).unwrap();
        let shared = Arc::new(Shared::default());
        shared.update(|s| s.begin_request("spotify:track:a", 43));
        let (events, mut updates) = mpsc::unbounded_channel();
        let transport = async move {
            if crash {
                std::future::pending::<()>().await;
            }
        };
        let shutdown = supervisor::supervise(child, transport, shared.clone(), events);
        timeout(Duration::from_secs(3), shutdown.closed())
            .await
            .unwrap();
        assert_reaped(pid);
        assert!(shared.closed.load(Ordering::Acquire));
        let update = updates.try_recv().unwrap();
        assert_eq!(update.epoch, 43);
        assert!(matches!(update.event, AudioEvent::Error(_)));
        assert!(updates.try_recv().is_err());
    }
}

#[tokio::test]
async fn shutdown_reaps_child_even_when_it_ignores_sigterm() {
    use tokio::io::AsyncReadExt;
    let mut child = Command::new("sh")
        .args(["-c", "trap '' TERM; printf x; exec sleep 60"])
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = Pid::from_raw(child.id().unwrap() as i32).unwrap();
    child.stdout.take().unwrap().read_u8().await.unwrap();
    let (events, mut updates) = mpsc::unbounded_channel();
    let shutdown = supervisor::supervise(child, std::future::pending(), Arc::default(), events);
    shutdown.send(()).unwrap();
    timeout(Duration::from_secs(3), shutdown.closed())
        .await
        .unwrap();
    assert_reaped(pid);
    assert!(updates.try_recv().is_err());
}

impl SoloistPlayback {
    /// A supervised stand-in that accepts track startup and rejects controls.
    pub(in crate::audio) fn test_player() -> Self {
        let shared = Arc::new(Shared::default());
        shared.update(|s| {
            s.logged_in = true;
            s.active = true;
            s.volume = Some(100);
        });
        let (tx, mut rx) = mpsc::channel::<WsRequest>(8);
        let transport = async move {
            while let Some(req) = rx.recv().await {
                let result = if req.value["command"] == "play" && req.value.get("uri").is_some() {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("control rejected"))
                };
                let _ = req.done.send(result);
            }
        };
        let shutdown = supervisor::supervise(
            sleeper(),
            transport,
            shared.clone(),
            mpsc::unbounded_channel().0,
        );
        Self {
            tx,
            shared,
            configured: AtomicBool::new(true),
            shutdown,
        }
    }

    pub(crate) fn simulate_takeover(&self) -> AudioEvent {
        self.shared.update(|state| {
            state.on_event(&json!({
                "type":"playback_state", "is_active":true, "status":"playing",
                "item":{"uri":state.requested}, "position":{"position_ms":1234, "speed":0}
            }));
            state
                .on_event(&json!({"type":"device_changed", "is_active":false}))
                .pop()
                .unwrap()
                .1
        })
    }

    pub(in crate::audio) fn assert_shutdown(&self) {
        assert!(self.shutdown.is_closed());
        assert!(self.is_invalid());
    }
}

#[tokio::test]
async fn failed_controls_restore_manual_pause() {
    let player = SoloistPlayback::test_player();
    player.load("spotify:track:one", 1, 0, 100).await.unwrap();
    assert!(player.pause().await.is_err());
    assert!(!player.shared.state.lock().manual_pause);
    player.shared.state.lock().manual_pause = true;
    assert!(player.resume().await.is_err());
    assert!(player.shared.state.lock().manual_pause);
    player.shutdown().await;
    player.assert_shutdown();
}

#[tokio::test]
async fn pause_and_resume_send_soloist_wire_commands() {
    let shared = Arc::new(Shared::default());
    shared.update(|s| {
        s.logged_in = true;
        s.active = true;
    });
    let (tx, mut rx) = mpsc::channel::<WsRequest>(8);
    let sent = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
    let sent_task = Arc::clone(&sent);
    let transport = async move {
        while let Some(req) = rx.recv().await {
            sent_task.lock().push(req.value);
            let _ = req.done.send(Ok(()));
        }
    };
    let shutdown = supervisor::supervise(
        sleeper(),
        transport,
        shared.clone(),
        mpsc::unbounded_channel().0,
    );
    let player = SoloistPlayback {
        tx,
        shared,
        configured: AtomicBool::new(true),
        shutdown,
    };
    player.pause().await.unwrap();
    player.resume().await.unwrap();
    player.shutdown().await;
    assert_eq!(
        *sent.lock(),
        vec![
            json!({"type": "command", "command": "pause"}),
            json!({"type": "command", "command": "play"}),
        ]
    );
}
