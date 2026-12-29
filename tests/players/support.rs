use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const RSPC: &str = env!("CARGO_BIN_EXE_rspc");

pub struct Process(pub Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Protocol {
    pub reader: BufReader<UnixStream>,
}
impl Protocol {
    pub fn connect(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut reader = BufReader::new(stream);
        let mut greeting = String::new();
        reader.read_line(&mut greeting)?;
        ensure!(greeting.starts_with("OK MPD "), "Invalid greeting");
        Ok(Self { reader })
    }
    pub fn send(&mut self, command: &str) -> Result<()> {
        writeln!(self.reader.get_mut(), "{command}")?;
        Ok(())
    }
    pub fn response(&mut self) -> Result<String> {
        let mut reply = String::new();
        loop {
            let mut line = String::new();
            ensure!(
                self.reader.read_line(&mut line)? > 0,
                "Daemon disconnected before replying"
            );
            if line == "OK\n" {
                return Ok(reply);
            }
            ensure!(!line.starts_with("ACK "), "Protocol error: {}", line.trim());
            reply.push_str(&line);
            ensure!(reply.len() < 2 * 1024 * 1024, "Fixture reply too large");
        }
    }
    pub fn command(&mut self, command: &str) -> Result<String> {
        self.send(command)?;
        self.response()
    }
}

pub struct Harness {
    pub temp: tempfile::TempDir,
    pub env: HashMap<OsString, OsString>,
    pub socket: PathBuf,
    pub demo: bool,
    pub daemon: Option<Process>,
    pub mpd: Option<Process>,
}

impl Harness {
    pub fn isolated(demo: bool) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let mut env: HashMap<OsString, OsString> = std::env::vars_os().collect();
        for key in ["TMUX", "RSPC_MPD_PASSWORD", "RSPC_MPD_ADDRESS"] {
            env.remove(std::ffi::OsStr::new(key));
        }
        env.insert("RSPC_AUDIO_BACKEND".into(), "null".into());
        env.insert("TERM".into(), "xterm-256color".into());
        // Tests must never open the developer's browser.
        env.insert("SSH_CONNECTION".into(), "fixture".into());
        for (key, dir) in [
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_RUNTIME_DIR", "runtime"),
        ] {
            let path = temp.path().join(dir);
            fs::create_dir(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            env.insert(key.into(), path.into_os_string());
        }
        let socket = temp.path().join("engine.sock");
        Ok(Self {
            temp,
            env,
            socket,
            demo,
            daemon: None,
            mpd: None,
        })
    }
    pub fn demo() -> Result<Self> {
        let mut harness = Self::isolated(true)?;
        harness.start()?;
        Ok(harness)
    }
    pub fn path(&self, path: &str) -> PathBuf {
        self.temp.path().join(path)
    }
    pub fn command(&self) -> Command {
        let mut command = Command::new(RSPC);
        command
            .env_clear()
            .envs(&self.env)
            .arg("--socket")
            .arg(&self.socket);
        if self.demo {
            command.arg("--demo");
        }
        command
    }
    pub fn start(&mut self) -> Result<()> {
        let log_path = self.path("daemon-stderr.log");
        let stderr = fs::File::create(&log_path)?;
        let mut child = self
            .command()
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()?;
        let socket = self.socket.clone();
        let ready = wait(|| {
            if let Some(status) = child.try_wait()? {
                let log = fs::read_to_string(&log_path).unwrap_or_default();
                anyhow::bail!("daemon exited early ({status}): {log}");
            }
            Ok(socket.exists() && Protocol::connect(&socket).is_ok())
        });
        self.daemon = Some(Process(child));
        ready?;
        Ok(())
    }
    pub fn cli(&self, args: &[&str]) -> Result<()> {
        let result = self.command().arg("--").args(args).output()?;
        let error = String::from_utf8_lossy(&result.stderr);
        ensure!(result.status.success(), "{args:?} failed: {error}");
        Ok(())
    }
    /// Stop the daemon.
    fn shut_down(&self) -> Result<()> {
        let status = self.command().arg("stop").stdout(Stdio::null()).status()?;
        ensure!(status.success(), "rspc does not stop");
        Ok(())
    }
    pub fn raw(&self, command: &str) -> Result<String> {
        Protocol::connect(&self.socket)?.command(command)
    }
    pub fn status(&self) -> Result<Value> {
        Ok(records(&self.raw("status")?, "").swap_remove(0))
    }
    pub fn queue(&self) -> Result<Vec<Value>> {
        Ok(records(&self.raw("playlistinfo")?, "file"))
    }
    pub fn doctor(&self) -> Result<String> {
        self.raw("rspc_diagnostics")
    }
    /// Save a queue of songs with a URI, name and length in milliseconds.
    pub fn write_queue(&self, songs: &[(&str, &str, u32)]) -> Result<()> {
        let songs = songs.iter().enumerate();
        let entry = |(index, (uri, name, duration)): (usize, &(_, _, _))| {
            let track = json!({"uri": uri, "name": name, "duration_ms": duration});
            json!({"id": index + 1, "track": track})
        };
        let entries: Vec<_> = songs.map(entry).collect();
        let queue =
            json!({"next_id": entries.len(), "entries": entries, "version": 1, "current": null});
        let file = if self.demo {
            "demo-queue.json"
        } else {
            "queue.json"
        };
        fs::create_dir_all(self.path("state/rspc"))?;
        fs::write(self.path("state/rspc").join(file), queue.to_string())?;
        Ok(())
    }
    /// The number of songs that a command lists.
    pub fn count(&self, command: &str) -> Result<usize> {
        Ok(self.raw(command)?.matches("file: ").count())
    }
    pub fn mpd(&self, command: &str, partition: &str) -> Result<String> {
        let mut protocol = Protocol::connect(&self.path("mpd.sock"))?;
        protocol.command(&format!("partition {}", quote(partition)))?;
        protocol.command(command)
    }
    pub fn stop(&mut self) -> Result<()> {
        self.shut_down()?;
        wait(|| Ok(!self.socket.exists()))?;
        self.daemon.take();
        Ok(())
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.shut_down();
        self.daemon.take();
        self.mpd.take();
    }
}
/// Objects from lines of `key: value`, where this key starts a new one.
fn records(text: &str, first: &str) -> Vec<Value> {
    let mut records = Vec::new();
    for (key, value) in text.lines().filter_map(|line| line.split_once(": ")) {
        if key == first || records.is_empty() {
            records.push(json!({}));
        }
        let value = serde_json::from_str(value).unwrap_or_else(|_| json!(value));
        records.last_mut().expect("one object at least")[key] = value;
    }
    records
}
pub fn quote(value: &str) -> String {
    serde_json::to_string(value).expect("string quoting")
}
pub fn wait(mut predicate: impl FnMut() -> Result<bool>) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(8);
    loop {
        if predicate()? {
            return Ok(());
        }
        ensure!(Instant::now() < end, "Timed out waiting for fixture state");
        thread::sleep(Duration::from_millis(20));
    }
}
pub fn state_is(value: &Value, state: &str) -> bool {
    value["state"] == state
}

/// Silence.
pub fn wav(path: &Path, seconds: f64) -> Result<()> {
    let size = (8000.0 * seconds) as u32 * 2;
    // PCM with one channel, 8000 samples and 16000 bytes a second, 2 bytes a sample.
    let format = b"\x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0";
    let mut data = [b"RIFF", &(36 + size).to_le_bytes()[..], b"WAVEfmt ", format].concat();
    data.extend([b"data", &size.to_le_bytes()[..]].concat());
    data.resize(data.len() + size as usize, 0);
    fs::write(path, data)?;
    Ok(())
}

impl Harness {
    pub fn restart_mpd(&mut self) -> Result<()> {
        self.mpd = None;
        let _ = fs::remove_file(self.path("mpd.sock"));
        let mut mpd = Command::new("mpd");
        mpd.arg("--no-daemon").arg(self.path("mpd.conf"));
        mpd.env_clear().envs(&self.env).stderr(Stdio::null());
        let mpd = mpd.spawn().context("these tests need MPD")?;
        self.mpd = Some(Process(mpd));
        wait(|| Ok(self.path("mpd.sock").exists() && self.mpd("ping", "default").is_ok()))
    }

    pub fn mixed() -> Result<Self> {
        let mut h = Self::isolated(false)?;
        h.env.insert(
            "RSPC_MPD_ADDRESS".into(),
            h.path("mpd.sock").into_os_string(),
        );
        fs::create_dir(h.path("music"))?;
        fs::create_dir(h.path("playlists"))?;
        for (name, seconds) in [
            ("short.wav", 0.45),
            ("long.wav", 30.0),
            ("sentinel.wav", 1.0),
        ] {
            wav(&h.path(&format!("music/{name}")), seconds)?;
        }
        let config = format!(
            "music_directory {}\ndb_file {}\nplaylist_directory {}\nbind_to_address {}\naudio_output {{\n type \"null\"\n name \"Isolated fixture\"\n mixer_type \"software\"\n}}\n",
            quote(h.path("music").to_str().unwrap()),
            quote(h.path("db").to_str().unwrap()),
            quote(h.path("playlists").to_str().unwrap()),
            quote(h.path("mpd.sock").to_str().unwrap())
        );
        fs::write(h.path("mpd.conf"), config)?;
        h.restart_mpd()?;
        h.mpd("update", "default")?;
        wait(|| Ok(h.mpd("stats", "default")?.contains("songs: 3")))?;
        h.mpd("addid \"sentinel.wav\"", "default")?;
        h.write_queue(&[
            ("spotify:track:first", "Morning Light", 1200),
            ("mpd:short.wav", "short.wav", 450),
            ("spotify:track:last", "Last Spotify Song", 1200),
            ("mpd:long.wav", "long.wav", 30000),
        ])?;
        fs::write(h.path("state/rspc/spotify-setup-declined"), "")?;
        h.start()?;
        Ok(h)
    }
}
