//! Local player fixture. It never contacts Spotify or opens an audio device.
use anyhow::{Context, Result, ensure};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

struct Player {
    uri: String,
    status: String,
    position: f64,
    at: Instant,
    duration: u64,
    volume: u64,
    active: bool,
    /// The volume Spotify last saw this device play with. It puts it back once
    /// the device is active again.
    remembered: u64,
    replaces_volume: bool,
}
impl Player {
    fn snapshot(&self) -> Value {
        json!({"type":"playback_state","status":self.status,"is_active":self.active,"volume":self.volume,
            "item":{"uri":self.uri,"decorations":{"identity":{"name":if self.uri.ends_with("first") {"Morning Light"} else {"Last Spotify Song"}},"playback":{"duration_ms":self.duration}}},
            "position":{"position_ms":self.position as u64,"timestamp_ms":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,"speed":if self.status == "playing" {1} else {0}}})
    }
}
fn read(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}
fn write(path: PathBuf, value: Value) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(&value)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

async fn send(socket: &mut WebSocketStream<TcpStream>, value: Value) -> Result<()> {
    Ok(socket.send(Message::Text(value.to_string().into())).await?)
}

/// Take what a test changed on another device.
fn apply_remote(state: &mut Player, data: &Path) -> bool {
    let path = data.join("fixture-playback.json");
    let Some(remote) = read(&path) else {
        return false;
    };
    let _ = std::fs::remove_file(path);
    if let Some(value) = remote["active"].as_bool() {
        state.active = value;
    }
    if let Some(value) = remote["uri"].as_str() {
        state.uri = value.into();
    }
    if let Some(value) = remote["status"].as_str() {
        state.status = value.into();
    }
    if let Some(value) = remote["position"].as_f64() {
        state.position = value;
    }
    if let Some(value) = remote["duration"].as_u64() {
        state.duration = value;
    }
    state.at = Instant::now();
    true
}

/// Carry out a command and return the events that Soloist sends for it.
fn carry_out(state: &mut Player, name: &str, request: &Value) -> Vec<Value> {
    match name {
        // Soloist can replay its restored context while it is set up.
        "set_shuffle" => {
            return vec![
                json!({"type":"playback_state","status":"playing","is_active":true,
                "item":{"uri":"spotify:track:first","decorations":{"playback":{"duration_ms":state.duration}}}}),
            ];
        }
        "set_repeat_context" => {
            return vec![
                json!({"type":"track_changed","item":{"uri":"spotify:track:restored-context"}}),
            ];
        }
        "activate" => {
            state.active = true;
            state.replaces_volume = true;
            return vec![json!({"type":"device_changed","is_active":true})];
        }
        "set_volume" => {
            state.volume = request["volume"].as_u64().unwrap_or(0);
            if state.active && !state.replaces_volume {
                state.remembered = state.volume;
            }
            return vec![json!({"type":"volume_changed","volume":state.volume})];
        }
        "pause" => {
            state.status = "paused".into();
            return vec![json!({"type":"playback_changed","status":"paused"})];
        }
        "play" => {
            if let Some(uri) = request["uri"].as_str() {
                state.uri = uri.into();
                state.position = 0.0;
            }
            state.status = "playing".into();
            if std::mem::take(&mut state.replaces_volume) {
                state.volume = state.remembered;
                return vec![
                    json!({"type":"volume_changed","volume":state.volume}),
                    state.snapshot(),
                ];
            }
        }
        "seek" => state.position = request["position_ms"].as_f64().unwrap_or(0.0),
        "get_state" => {}
        _ => return Vec::new(),
    }
    vec![state.snapshot()]
}

/// Serve one connection until it closes.
async fn serve(stream: TcpStream, state: &mut Player, data: &Path) -> Result<()> {
    let mut socket = tokio_tungstenite::accept_async(stream).await?;
    let auth = json!({"type":"auth_state","logged_in":true,"is_active":state.active});
    send(&mut socket, auth).await?;
    let mut clock = tokio::time::interval(Duration::from_millis(10));
    let mut last_state: Option<(String, String, bool, u64)> = None;
    let mut last_position_write = Instant::now();
    loop {
        let request = tokio::select! {
            _ = clock.tick() => None,
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => serde_json::from_str::<Value>(&text).ok(),
                Some(Ok(Message::Close(_))) | None => return Ok(()),
                Some(Err(error)) => return Err(error.into()),
                _ => continue,
            },
        };
        if apply_remote(state, data) {
            let device = json!({"type":"device_changed","is_active":state.active});
            send(&mut socket, device).await?;
            send(&mut socket, state.snapshot()).await?;
        }
        if state.status == "playing" {
            state.position += state.at.elapsed().as_secs_f64() * 1000.0;
        }
        state.at = Instant::now();
        if state.status == "playing" && state.position >= state.duration as f64 {
            state.status = "idle".into();
            state.position = state.duration as f64;
            send(&mut socket, state.snapshot()).await?;
        }
        let key = (
            state.uri.clone(),
            state.status.clone(),
            state.active,
            state.volume,
        );
        let state_changed = last_state.as_ref() != Some(&key);
        let position_due =
            state.status == "playing" && last_position_write.elapsed() >= Duration::from_millis(50);
        if state_changed || position_due {
            let state_json = json!({
                "uri": state.uri,
                "status": state.status,
                "position": state.position,
                "active": state.active,
                "volume": state.volume,
            });
            write(data.join("fixture-state.json"), state_json)?;
            last_state = Some(key);
            last_position_write = Instant::now();
        }
        let Some(request) = request else { continue };
        let Some(name) = request["command"].as_str() else {
            continue;
        };
        for event in carry_out(state, name, &request) {
            send(&mut socket, event).await?;
        }
        if name == "get_state" {
            continue;
        }
        let delays = read(&data.join("fixture-delays.json")).unwrap_or_default();
        let delay = delays[format!("{name}:{}", request["uri"].as_str().unwrap_or(""))]
            .as_f64()
            .or_else(|| delays[name].as_f64())
            .unwrap_or(0.0);
        if delay > 0.0 {
            write(
                data.join("fixture-pending.json"),
                json!({"command":name,"uri":request["uri"]}),
            )?;
            tokio::time::sleep(Duration::from_secs_f64(delay)).await;
        }
        send(&mut socket, json!({"type":"command_result","command":name})).await?;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    // Soloist before 1.4 can only take its key as an argument.
    let legacy = std::env::var_os("RSPC_FIXTURE_LEGACY_SOLOIST").is_some();
    if args.iter().any(|a| a == "--version") {
        println!(
            "soloist {} fixture",
            if legacy { "1.3.10.0" } else { "2.1.1.4" }
        );
        return Ok(());
    }
    let data = PathBuf::from(
        args.windows(2)
            .find(|pair| pair[0] == "-D")
            .context("Missing fixture directory")?[1]
            .clone(),
    );
    std::fs::create_dir_all(&data)?;
    let key = data.join("fixture-key");
    if args.get(1).map(String::as_str) == Some("setup-api-key") {
        ensure!(!legacy, "Unknown command");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        std::fs::write(key, line.trim_end())?;
        return Ok(());
    }
    ensure!(
        args.iter().any(|arg| arg == "-k") == legacy && (legacy || key.exists()),
        "The API key arrived the wrong way"
    );
    std::fs::write(data.join("soloist.pid"), std::process::id().to_string())?;
    if let Some(delay) = read(&data.join("fixture-startup-delay.json")).and_then(|v| v.as_f64()) {
        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    std::fs::write(
        data.join("ws.port"),
        listener.local_addr()?.port().to_string(),
    )?;
    let mut state = Player {
        uri: String::new(),
        status: "idle".into(),
        position: 0.0,
        at: Instant::now(),
        duration: 1200,
        volume: 37,
        active: false,
        remembered: 37,
        replaces_volume: false,
    };
    loop {
        let (stream, _) = listener.accept().await?;
        if let Err(error) = serve(stream, &mut state, &data).await {
            eprintln!("Fixture connection ended: {error}");
        }
    }
}
