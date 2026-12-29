//! The connection to Soloist, which speaks JSON over a local WebSocket.
use super::{COMMAND_TIMEOUT, SharedState, state::Phase};
use crate::playback::{AudioEvent, Updates};
use anyhow::{Result, anyhow, bail};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A command, and where to report how it went.
pub type Request = (Value, oneshot::Sender<Result<()>>);

pub fn command(name: &str, mut fields: Value) -> Value {
    fields["type"] = "command".into();
    fields["command"] = name.into();
    fields
}

pub async fn connect(address: &str) -> Option<Socket> {
    let connected = timeout(Duration::from_secs(1), connect_async(address));
    Some(connected.await.ok()?.ok()?.0)
}

pub struct Connection {
    pub socket: Socket,
    pub address: String,
    pub state: SharedState,
    pub updates: Updates,
    pub waiting: Vec<Request>,
}

impl Connection {
    /// Runs until Soloist cannot be reached any more.
    pub async fn run(mut self, mut requests: mpsc::Receiver<Request>) {
        while let Err(error) = self.exchange(&mut requests).await {
            for (_, done) in self.waiting.drain(..) {
                let _ = done.send(Err(anyhow!("{error:#}")));
            }
            let mut again = None;
            for delay in [100, 300, 1000] {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                again = connect(&self.address).await;
                if again.is_some() {
                    break;
                }
            }
            match again {
                Some(socket) => self.socket = socket,
                None => return,
            }
        }
    }

    async fn exchange(&mut self, requests: &mut mpsc::Receiver<Request>) -> Result<()> {
        let mut check = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                request = requests.recv() => {
                    let Some((command, done)) = request else { return Ok(()) };
                    if !done.is_closed() {
                        self.waiting.push((command.clone(), done));
                        self.send(command).await?;
                    }
                }
                message = self.socket.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(event) = serde_json::from_str(&text) {
                            self.receive(&event).await?;
                        }
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => bail!("Soloist disconnected"),
                    Some(Ok(_)) => {}
                },
                _ = check.tick() => {
                    // Whoever waits for a reply gives up after a while.
                    if self.waiting.iter().any(|(_, done)| done.is_closed()) {
                        bail!("Soloist did not respond");
                    }
                    if self.state.borrow().is_ending() {
                        self.send(command("get_state", json!({}))).await?;
                    }
                }
            }
        }
    }

    async fn send(&mut self, command: Value) -> Result<()> {
        let message = Message::Text(command.to_string().into());
        Ok(timeout(COMMAND_TIMEOUT, self.socket.send(message)).await??)
    }

    async fn receive(&mut self, event: &Value) -> Result<()> {
        let kind = event["type"].as_str().unwrap_or_default();
        let problem = || {
            let message = event["message"].as_str().unwrap_or("command failed");
            anyhow!("Soloist: {message}")
        };
        let request = match kind {
            "command_result" => {
                let mut waiting = self.waiting.iter();
                waiting.position(|(command, _)| command["command"] == event["command"])
            }
            "error" if !self.waiting.is_empty() => Some(0),
            _ => None,
        };
        if let Some(index) = request {
            let (_, done) = self.waiting.remove(index);
            let failed = kind == "error" || event["success"] == false || event["ok"] == false;
            let _ = done.send(if failed { Err(problem()) } else { Ok(()) });
            return Ok(());
        }
        if kind == "error" {
            fail(&self.state, &self.updates, format!("{:#}", problem()));
            return Ok(());
        }
        let mut restore = None;
        let mut events = Vec::new();
        self.state.send_modify(|state| {
            restore = state.volume_to_restore(event);
            if restore.is_none() {
                events = state.receive(event);
            }
        });
        let request = self.state.borrow().request;
        for event in events {
            let _ = self.updates.send((request, event));
        }
        // This is the only reply to `get_state`.
        let mut waiting = self.waiting.iter();
        if kind == "playback_state"
            && let Some(index) = waiting.position(|(command, _)| command["command"] == "get_state")
        {
            let _ = self.waiting.remove(index).1.send(Ok(()));
        }
        if let Some(volume) = restore {
            self.send(command("set_volume", json!({"volume": volume})))
                .await?;
        }
        if kind == "auth_state" && event["logged_in"] == true
            || kind == "device_changed" && event["is_active"] == true
        {
            self.send(command("get_state", json!({}))).await?;
        }
        Ok(())
    }
}

/// Report a problem if it stops one of our songs.
pub fn fail(state: &SharedState, updates: &Updates, problem: String) {
    let state = state.borrow();
    if matches!(state.phase, Phase::Requested | Phase::Confirmed) {
        let _ = updates.send((state.request, AudioEvent::Error(problem)));
    }
}
