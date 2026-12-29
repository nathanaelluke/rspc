//! Keep the child and WebSocket alive together, and always reap the child.
use super::{Shared, state::Phase};
use crate::playback::{AudioEvent, AudioUpdate, Backend};
use std::{sync::Arc, time::Duration};
use tokio::{
    process::Child,
    sync::{mpsc, watch},
    time::timeout,
};

/// Dropping the sender also requests shutdown. Its receiver lives until reap.
pub(super) fn supervise(
    mut child: Child,
    transport: impl Future<Output = ()> + Send + 'static,
    shared: Arc<Shared>,
    events: mpsc::UnboundedSender<AudioUpdate>,
) -> watch::Sender<()> {
    let (shutdown, mut stop) = watch::channel(());
    tokio::spawn(async move {
        enum Exit {
            Shutdown,
            Reaped,
            Disconnected,
        }
        let reason = tokio::select! {
            biased;
            _ = stop.changed() => Exit::Shutdown,
            status = child.wait() => match status {
                Ok(_) => Exit::Reaped,
                Err(_) => Exit::Disconnected,
            },
            () = transport => Exit::Disconnected,
        };
        shared.close();
        if !matches!(reason, Exit::Shutdown) {
            let state = shared.state.lock();
            if matches!(state.phase, Phase::Confirmed | Phase::Requested) {
                let _ = events.send(AudioUpdate {
                    backend: Backend::Spotify,
                    epoch: state.request,
                    event: AudioEvent::Error(
                        "Soloist stopped. Play the song again to restart it".into(),
                    ),
                });
            }
        }
        if !matches!(reason, Exit::Reaped) {
            terminate(&mut child).await;
        }
        drop(stop);
    });
    shutdown
}

async fn terminate(child: &mut Child) {
    use rustix::process::{Pid, Signal, kill_process};

    if let Some(pid) = child.id().and_then(|id| Pid::from_raw(id as i32))
        && kill_process(pid, Signal::TERM).is_ok()
        && matches!(
            timeout(Duration::from_millis(500), child.wait()).await,
            Ok(Ok(_))
        )
    {
        return;
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}
