use std::{
    io::{ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use ratatui::layout::Rect;
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use serde::Serialize;

use crate::shared::{
    macros::try_skip,
    paths::{create_runtime_dir, runtime_dir},
    tmux,
};

#[derive(Debug)]
pub struct Ueberzug {
    daemon: UeberzugDaemon,
}

#[derive(Debug)]
struct UeberzugDaemon {
    pid: Option<Pid>,
    pid_file: PathBuf,
    ueberzug_process: Option<Child>,
    layer: Layer,
}

const PID_FILE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum Layer {
    Wayland,
    X11,
}

/// The image as a file for ueberzugpp. Every image has its own file, because
/// the one before it can be shown again while this one is being prepared.
#[derive(Debug)]
pub struct Data {
    area: Rect,
    path: PathBuf,
}

impl Data {
    pub fn new(image_data: &[u8], area: Rect) -> Result<Self> {
        create_runtime_dir()?;
        Self::in_dir(&runtime_dir(), image_data, area)
    }

    fn in_dir(dir: &Path, image_data: &[u8], area: Rect) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let path = dir.join(format!(
            "albumart-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        // Exists before the write so that a failed one leaves no file behind
        let data = Self { area, path };
        file.write_all(image_data)?;

        Ok(data)
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        try_skip!(
            std::fs::remove_file(&self.path),
            "Failed to remove an album art file"
        );
    }
}

impl Layer {
    fn as_str(&self) -> &'static str {
        match self {
            Layer::Wayland => "wayland",
            Layer::X11 => "x11",
        }
    }
}

impl Ueberzug {
    pub fn new(layer: Layer) -> Self {
        let pid_file = runtime_dir().join(format!("ueberzug-{}.pid", std::process::id()));
        Self {
            daemon: UeberzugDaemon {
                pid: None,
                pid_file,
                ueberzug_process: None,
                layer,
            },
        }
    }

    pub fn hide(&self) -> Result<()> {
        self.daemon.remove_image()
    }

    pub fn display(&mut self, data: &Data) -> Result<()> {
        if tmux::is_in_tmux_and_hidden()? {
            // We should not command ueberzugpp to rerender when rspc is inside
            // TMUX session without any attached clients or the pane which rspc
            // resides in is not visible because it might make ueberzugpp popup
            // in windows/panes/sessions that do not belong to rspc
            return Ok(());
        }
        let Rect {
            x,
            y,
            width,
            height,
        } = data.area;

        let pid = self.daemon.running_pid()?;
        UeberzugSocket::connect(pid)?.add_image(
            pid,
            CreateData {
                path: &data.path.to_string_lossy(),
                width,
                height,
                x,
                y,
            },
        )
    }
}

impl Drop for UeberzugDaemon {
    fn drop(&mut self) {
        let Some(pid) = self.pid else {
            return;
        };
        try_skip!(
            self.remove_image(),
            "Failed to send remove request to ueberzugpp"
        );

        if self.ueberzug_process.as_ref().map(Pid::from_child) != Some(pid) {
            try_skip!(
                kill_process(pid, Signal::TERM),
                "Failed to send SIGTERM to ueberzugpp pid file"
            );
        }
        if let Some(mut child) = self.ueberzug_process.take() {
            stop(&mut child);
        }

        try_skip!(
            std::fs::remove_file(&self.pid_file),
            "Failed to remove ueberzugpp's pid file"
        );
    }
}

fn stop(child: &mut Child) {
    try_skip!(child.kill(), "Failed to kill ueberzugpp process");
    try_skip!(child.wait(), "Ueberzugpp process failed to die");
}

impl UeberzugDaemon {
    fn remove_image(&self) -> Result<()> {
        let Some(pid) = self.pid else {
            return Ok(());
        };

        UeberzugSocket::connect(pid)?.remove_image(pid)
    }

    fn spawn_daemon(&self) -> Result<(Pid, Child)> {
        create_runtime_dir()?;
        if let Err(err) = std::fs::remove_file(&self.pid_file)
            && err.kind() != ErrorKind::NotFound
        {
            log::warn!(err:?; "Failed to delete pid file");
        }
        let mut child = Command::new("ueberzugpp")
            .args([
                "layer",
                "-so",
                self.layer.as_str(),
                "--no-stdin",
                "--pid-file",
            ])
            .arg(&self.pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to start ueberzugpp")?;

        match read_pid(&self.pid_file, &mut child, PID_FILE_TIMEOUT) {
            Ok(pid) => Ok((pid, child)),
            Err(error) => {
                stop(&mut child);
                Err(error)
            }
        }
    }

    /// The process ID of the daemon, which is started if it is not running.
    fn running_pid(&mut self) -> Result<Pid> {
        if let Some(child) = &mut self.ueberzug_process {
            // A dead child looks alive until somebody waits for it.
            child.try_wait()?;
        }
        if let Some(pid) = self.pid
            && test_kill_process(pid).is_ok()
        {
            return Ok(pid);
        }
        self.pid = None;
        if let Some(mut child) = self.ueberzug_process.take() {
            stop(&mut child);
        }
        let (pid, child) = self.spawn_daemon()?;
        self.ueberzug_process = Some(child);
        self.pid = Some(pid);
        Ok(pid)
    }
}

/// Wait for the daemon to write its process ID. The file exists for a moment
/// before it has any content.
fn read_pid(pid_file: &Path, child: &mut Child, timeout: Duration) -> Result<Pid> {
    let start = Instant::now();
    loop {
        match std::fs::read_to_string(pid_file) {
            Ok(content) if content.trim().is_empty() => {}
            Ok(content) => {
                return content
                    .trim()
                    .parse()
                    .ok()
                    .filter(|pid| *pid > 0)
                    .and_then(Pid::from_raw)
                    .context("ueberzugpp returned an invalid process ID");
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        if let Some(status) = child.try_wait()?
            && !status.success()
        {
            bail!("ueberzugpp failed to start: {status}");
        }
        if start.elapsed() >= timeout {
            bail!("ueberzugpp did not write its process ID in time");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn identifier(pid: Pid) -> String {
    format!("rspc-albumart-{}", pid.as_raw_pid())
}

struct UeberzugSocket(UnixStream);

impl UeberzugSocket {
    fn connect(pid: Pid) -> Result<UeberzugSocket> {
        let path = format!("/tmp/ueberzugpp-{}.socket", pid.as_raw_pid());
        let stream = UnixStream::connect(&path)
            .with_context(|| format!("Cannot connect to ueberzug socket: '{path}'"))?;
        Ok(Self(stream))
    }

    fn remove_image(&mut self, pid: Pid) -> Result<()> {
        let identifier = identifier(pid);
        writeln!(
            self.0,
            r#"{{"action":"remove","identifier":"{identifier}"}}"#
        )?;
        Ok(())
    }

    fn add_image(&mut self, pid: Pid, data: CreateData<'_>) -> Result<()> {
        #[derive(Serialize)]
        struct AddImage<'a> {
            action: &'static str,
            identifier: String,
            #[serde(flatten)]
            data: CreateData<'a>,
        }
        serde_json::to_writer(
            &mut self.0,
            &AddImage {
                action: "add",
                identifier: identifier(pid),
                data,
            },
        )?;
        self.0.write_all(b"\n")?;
        Ok(())
    }
}

#[derive(Serialize)]
struct CreateData<'a> {
    path: &'a str,
    #[serde(rename = "max_width")]
    width: u16,
    #[serde(rename = "max_height")]
    height: u16,
    x: u16,
    y: u16,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    #[test]
    fn image_commands_escape_paths_without_changing_geometry() {
        let (writer, reader) = UnixStream::pair().expect("socket pair");
        let mut socket = UeberzugSocket(writer);
        let path = "art/album \"cover\".png";
        socket
            .add_image(
                Pid::from_raw(42).expect("pid"),
                CreateData {
                    path,
                    x: 2,
                    y: 3,
                    width: 24,
                    height: 12,
                },
            )
            .expect("image command");
        let mut line = String::new();
        BufReader::new(reader)
            .read_line(&mut line)
            .expect("read command");
        let value: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
        assert_eq!(value["path"], path);
        assert_eq!(value["max_width"], 24);
        assert_eq!(value["max_height"], 12);
        assert_eq!(value["identifier"], "rspc-albumart-42");
    }

    #[test]
    fn an_older_image_keeps_its_content_while_the_next_one_is_prepared() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let first = Data::in_dir(dir.path(), b"first", Rect::default()).expect("first image");
        let second = Data::in_dir(dir.path(), b"second", Rect::default()).expect("second image");
        assert_eq!(std::fs::read(&first.path).expect("first file"), b"first");
        assert_eq!(std::fs::read(&second.path).expect("second file"), b"second");

        drop((first, second));
        assert_eq!(dir.path().read_dir().expect("directory").count(), 0);
    }

    #[test]
    fn waits_until_the_pid_file_has_content() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let pid_file = dir.path().join("pid");
        std::fs::write(&pid_file, "").expect("empty pid file");
        let mut child = Command::new("sleep").arg("5").spawn().expect("child");

        let pid = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                std::fs::write(&pid_file, "42\n").expect("pid file");
            });
            read_pid(&pid_file, &mut child, Duration::from_secs(5))
        });
        stop(&mut child);

        assert_eq!(pid.expect("pid").as_raw_pid(), 42);
    }

    #[test]
    fn does_not_wait_for_a_daemon_that_failed() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let mut child = Command::new("false").spawn().expect("child");
        let error = read_pid(&dir.path().join("pid"), &mut child, Duration::from_secs(60))
            .expect_err("the daemon failed");
        assert!(error.to_string().contains("failed to start"), "{error}");
    }
}
