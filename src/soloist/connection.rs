//! The task that talks to Soloist's local API.
use super::{COMMAND_TIMEOUT, Shared};
use crate::playback::{AudioEvent, AudioUpdate};
use anyhow::{Result, anyhow};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
/// Why the connection cannot go on.
type Broken = &'static str;

pub(super) struct Request {
    pub value: Value,
    pub expects_ack: bool,
    pub deadline: Instant,
    pub done: Option<oneshot::Sender<Result<()>>>,
}
impl Request {
    fn finish(self, result: Result<()>) {
        if let Some(done) = self.done {
            let _ = done.send(result);
        }
    }
    fn is_cancelled(&self) -> bool {
        self.done.as_ref().is_some_and(oneshot::Sender::is_closed)
    }
}

pub(super) fn command_value(command: &str, extra: Value) -> Value {
    let mut fields = extra.as_object().cloned().unwrap_or_default();
    fields.insert("type".into(), json!("command"));
    fields.insert("command".into(), json!(command));
    Value::Object(fields)
}

pub(super) fn frame(value: &Value) -> Message {
    Message::Text(value.to_string().into())
}

pub(super) struct Connection {
    pub epoch: u64,
    pub socket: Socket,
    /// Where to connect again. Without it, the first problem is final.
    pub endpoint: Option<String>,
    pub shared: Arc<Shared>,
    pub events: mpsc::UnboundedSender<AudioUpdate>,
    /// Commands without a result so far, oldest first.
    pub pending: VecDeque<Request>,
}

impl Connection {
    /// Pass on commands and events until nobody sends commands any more or
    /// Soloist is gone.
    pub async fn run(mut self, mut requests: mpsc::Receiver<Request>) {
        let mut check = tokio::time::interval(Duration::from_secs(1));
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let deadline = self.pending.front().map(|request| request.deadline);
            let result = tokio::select! {
                request = requests.recv() => match request {
                    Some(request) => self.forward(request).await,
                    None => return,
                },
                message = self.socket.next() => match message {
                    Some(Ok(message)) => self.receive(message).await,
                    Some(Err(_)) | None => Err("Soloist disconnected"),
                },
                () = until(deadline) => Err("Soloist does not react"),
                _ = check.tick() => self.check_the_end().await,
            };
            if let Err(reason) = result
                && !self.recover(reason).await
            {
                return;
            }
        }
    }

    async fn forward(&mut self, request: Request) -> Result<(), Broken> {
        if request.is_cancelled() || request.deadline <= Instant::now() {
            let error = anyhow!("Soloist was too busy to react");
            request.finish(Err(error));
            return Ok(());
        }
        let sending = self.socket.send(frame(&request.value));
        match tokio::time::timeout_at(request.deadline.into(), sending).await {
            Ok(Ok(())) => {}
            _ => {
                let reason = "Soloist does not take commands";
                request.finish(Err(anyhow!(reason)));
                return Err(reason);
            }
        }
        if !request.expects_ack {
            // Its answer is a snapshot instead of a result.
            request.finish(Ok(()));
        } else {
            self.pending.push_back(request);
        }
        Ok(())
    }

    async fn receive(&mut self, message: Message) -> Result<(), Broken> {
        match message {
            Message::Text(text) => match serde_json::from_str::<Value>(&text) {
                Ok(value) => self.answer(&value).await,
                Err(_) => Ok(()),
            },
            Message::Ping(data) => {
                match timeout(COMMAND_TIMEOUT, self.socket.send(Message::Pong(data))).await {
                    Ok(Ok(())) => Ok(()),
                    _ => Err("Soloist does not take answers"),
                }
            }
            Message::Close(_) => Err("Soloist disconnected"),
            _ => Ok(()),
        }
    }

    async fn answer(&mut self, value: &Value) -> Result<(), Broken> {
        match value["type"].as_str() {
            Some("command_result") => {
                let command = value["command"].as_str();
                let sent = |request: &Request| request.value["command"].as_str() == command;
                let index = self.pending.iter().position(sent);
                if let Some(request) = index.and_then(|index| self.pending.remove(index)) {
                    request.finish(Ok(()));
                }
                Ok(())
            }
            Some("error") => {
                let message = value["message"].as_str().unwrap_or("command failed");
                let request = match value["command"].as_str() {
                    Some(command) => self
                        .pending
                        .iter()
                        .position(|request| request.value["command"].as_str() == Some(command))
                        .and_then(|index| self.pending.remove(index)),
                    None => self.pending.pop_front(),
                };
                match request {
                    Some(request) => request.finish(Err(anyhow!("Soloist: {message}"))),
                    None => self.emit(AudioEvent::Error(message.into())),
                }
                Ok(())
            }
            _ => self.event(value).await,
        }
    }

    async fn event(&mut self, value: &Value) -> Result<(), Broken> {
        let (updates, replaced) = self
            .shared
            .update(|state| match state.replaced_volume(value) {
                Some(volume) => (Vec::new(), Some(volume)),
                None => (state.event(value), None),
            });
        updates.into_iter().for_each(|update| self.emit(update));
        if let Some(volume) = replaced {
            // Track set_volume in `pending` so its command_result/error is
            // consumed instead of stealing or failing a caller's command.
            let request = Request {
                value: command_value("set_volume", json!({"volume": volume})),
                expects_ack: true,
                deadline: Instant::now() + COMMAND_TIMEOUT,
                done: None,
            };
            self.forward(request).await?;
        }
        // These events can leave out what is playing.
        let signed_in = value["type"] == "auth_state" && value["logged_in"] == true;
        let activated = value["type"] == "device_changed" && value["is_active"] == true;
        if signed_in || activated {
            self.write("get_state", json!({})).await?;
        }
        Ok(())
    }

    /// Soloist does not report every end of a song.
    async fn check_the_end(&mut self) -> Result<(), Broken> {
        let near_end = self.shared.state.lock().is_ending_soon();
        if near_end {
            self.write("get_state", json!({})).await?;
        }
        Ok(())
    }

    /// Send a command without waiting for its result.
    async fn write(&mut self, command: &str, fields: Value) -> Result<(), Broken> {
        let value = command_value(command, fields);
        match timeout(COMMAND_TIMEOUT, self.socket.send(frame(&value))).await {
            Ok(Ok(())) => Ok(()),
            _ => Err("Soloist does not take commands"),
        }
    }

    fn emit(&self, event: AudioEvent) {
        let _ = self.events.send(AudioUpdate::spotify(self.epoch, event));
    }

    /// Connect again. Results only name the command, so a late one could be
    /// mistaken for the result of the next command with that name. Returns
    /// false if Soloist is gone.
    async fn recover(&mut self, reason: Broken) -> bool {
        for request in self.pending.drain(..) {
            request.finish(Err(anyhow!("{reason}; try again")));
        }
        if let Some(socket) = reconnect(self.endpoint.as_deref()).await {
            self.socket = socket;
            let _ = self.write("get_state", json!({})).await;
            return true;
        }
        self.shared.close();
        let message = "Soloist stopped. Play the song again to restart it";
        self.emit(AudioEvent::Error(message.into()));
        false
    }
}

async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

async fn reconnect(endpoint: Option<&str>) -> Option<Socket> {
    let endpoint = endpoint?;
    for delay in [100, 300, 1000] {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        let connecting = tokio_tungstenite::connect_async(endpoint);
        if let Ok(Ok((socket, _))) = timeout(Duration::from_secs(1), connecting).await {
            return Some(socket);
        }
    }
    None
}
