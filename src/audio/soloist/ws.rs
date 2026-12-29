//! Localhost WebSocket transport loop for Spotify Soloist.
use super::{COMMAND_TIMEOUT, Shared, WsRequest, state::Phase};
use crate::playback::{AudioEvent, AudioUpdate, Backend};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, sync::mpsc, time::timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

pub(super) type WsSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) async fn ws_loop(
    mut socket: WsSocket,
    endpoint: String,
    shared: Arc<Shared>,
    events: mpsc::UnboundedSender<AudioUpdate>,
    mut requests: mpsc::Receiver<WsRequest>,
) {
    let mut pending: VecDeque<WsRequest> = VecDeque::new();
    let mut check = tokio::time::interval(Duration::from_secs(1));
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let next_deadline = pending.iter().map(|r| r.deadline).min();
        let step: Result<(), &'static str> = tokio::select! {
            req = requests.recv() => match req {
                Some(req) => forward_request(&mut socket, &mut pending, req).await,
                None => return,
            },
            msg = socket.next() => match msg {
                Some(Ok(msg)) => handle_message(&mut socket, &mut pending, &shared, &events, msg).await,
                Some(Err(_)) | None => Err("Soloist disconnected"),
            },
            () = sleep_until_opt(next_deadline) => Err("Soloist did not respond"),
            _ = check.tick() => {
                if shared.state.lock().is_near_end() {
                    write_cmd(&mut socket, "get_state", json!({})).await
                } else {
                    Ok(())
                }
            }
        };
        if let Err(reason) = step {
            for req in pending.drain(..) {
                let _ = req.done.send(Err(anyhow::anyhow!("{reason}")));
            }
            if let Some(reconnected) = reconnect(&endpoint).await {
                socket = reconnected;
                continue;
            }
            shared.close();
            let active_req = {
                let s = shared.state.lock();
                (s.phase == Phase::Confirmed || s.phase == Phase::Requested).then_some(s.request)
            };
            if let Some(req) = active_req {
                let _ = events.send(AudioUpdate {
                    backend: Backend::Spotify,
                    epoch: req,
                    event: AudioEvent::Error(
                        "Soloist stopped. Play the song again to restart it".into(),
                    ),
                });
            }
            return;
        }
    }
}

async fn forward_request(
    socket: &mut WsSocket,
    pending: &mut VecDeque<WsRequest>,
    req: WsRequest,
) -> Result<(), &'static str> {
    if req.done.is_closed() || req.deadline <= Instant::now() {
        let _ = req
            .done
            .send(Err(anyhow::anyhow!("Soloist command expired")));
        return Ok(());
    }
    let msg = Message::Text(req.value.to_string().into());
    match tokio::time::timeout_at(req.deadline.into(), socket.send(msg)).await {
        Ok(Ok(())) => {}
        _ => {
            let _ = req.done.send(Err(anyhow::anyhow!("Soloist socket error")));
            return Err("Soloist socket error");
        }
    }
    if req.value["command"] == "get_state" {
        let _ = req.done.send(Ok(()));
    } else {
        pending.push_back(req);
    }
    Ok(())
}

async fn handle_message(
    socket: &mut WsSocket,
    pending: &mut VecDeque<WsRequest>,
    shared: &Shared,
    events: &mpsc::UnboundedSender<AudioUpdate>,
    msg: Message,
) -> Result<(), &'static str> {
    match msg {
        Message::Text(text) => {
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                return Ok(());
            };
            match value["type"].as_str() {
                Some("command_result") => {
                    let cmd = value["command"].as_str();
                    if let Some(idx) = pending
                        .iter()
                        .position(|r| r.value["command"].as_str() == cmd)
                        && let Some(req) = pending.remove(idx)
                    {
                        let _ = req.done.send(Ok(()));
                    }
                }
                Some("error") => {
                    let message = value["message"].as_str().unwrap_or("command failed");
                    if let Some(req) = pending.pop_front() {
                        let _ = req.done.send(Err(anyhow::anyhow!("Soloist: {message}")));
                    } else {
                        let req_id = shared.state.lock().request;
                        if req_id != 0 {
                            let _ = events.send(AudioUpdate {
                                backend: Backend::Spotify,
                                epoch: req_id,
                                event: AudioEvent::Error(message.into()),
                            });
                        }
                    }
                }
                _ => {
                    let (updates, restore_vol) =
                        shared.update(|s| match s.replaced_volume(&value) {
                            Some(vol) => (Vec::new(), Some(vol)),
                            None => (s.on_event(&value), None),
                        });
                    for (epoch, event) in updates {
                        let _ = events.send(AudioUpdate {
                            backend: Backend::Spotify,
                            epoch,
                            event,
                        });
                    }
                    if let Some(vol) = restore_vol {
                        write_cmd(socket, "set_volume", json!({"volume": vol})).await?;
                    }
                    let signed_in = value["type"] == "auth_state" && value["logged_in"] == true;
                    let activated = value["type"] == "device_changed" && value["is_active"] == true;
                    if signed_in || activated {
                        write_cmd(socket, "get_state", json!({})).await?;
                    }
                }
            }
            Ok(())
        }
        Message::Ping(data) => {
            match timeout(COMMAND_TIMEOUT, socket.send(Message::Pong(data))).await {
                Ok(Ok(())) => Ok(()),
                _ => Err("Soloist ping failed"),
            }
        }
        Message::Close(_) => Err("Soloist disconnected"),
        _ => Ok(()),
    }
}

async fn write_cmd(
    socket: &mut WsSocket,
    command: &str,
    mut fields: Value,
) -> Result<(), &'static str> {
    fields["type"] = json!("command");
    fields["command"] = json!(command);
    let msg = Message::Text(fields.to_string().into());
    match timeout(COMMAND_TIMEOUT, socket.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        _ => Err("Soloist write failed"),
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

async fn reconnect(endpoint: &str) -> Option<WsSocket> {
    for delay_ms in [100, 300, 1000] {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        if let Ok(Ok((socket, _))) = timeout(
            Duration::from_secs(1),
            tokio_tungstenite::connect_async(endpoint),
        )
        .await
        {
            return Some(socket);
        }
    }
    None
}
