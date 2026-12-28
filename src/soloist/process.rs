//! Keep Soloist's lifetime tied to the daemon that started it. A force-killed
//! daemon cannot clean up, so its player would keep running without control.
use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// A process ID plus its start time, which no later process can share.
fn identity(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        static BOOT_ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name may contain spaces, so count from its closing
        // parenthesis: state is the first field, the start time the 20th.
        let mut fields = stat.rsplit_once(") ")?.1.split_whitespace();
        if fields.next()? == "Z" {
            return None;
        }
        let started = fields.nth(18)?;
        let boot = BOOT_ID
            .get_or_init(|| {
                std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                    .ok()
                    .map(|text| text.trim().to_owned())
            })
            .as_deref()?;
        Some(format!("{pid} {started} {boot}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Never ask for the arguments: older players have the key among them.
        let output = std::process::Command::new("/bin/ps")
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .args(["-o", "stat=", "-o", "lstart=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        let (state, started) = text.trim().split_once(char::is_whitespace)?;
        (output.status.success() && !state.starts_with('Z'))
            .then(|| format!("{pid} {}", started.trim()))
    }
}

fn record_file(data: &Path) -> PathBuf {
    data.join("rspc-owner")
}

/// Remember which daemon started which player.
pub(super) fn record(data: &Path, player: u32) -> Result<()> {
    let owner = identity(std::process::id()).context("cannot identify the daemon")?;
    let player = identity(player).context("cannot identify the player")?;
    crate::paths::write_private_file_atomic(
        &record_file(data),
        format!("{owner}\n{player}\n").as_bytes(),
    )
}

/// Stop a recorded player whose daemon no longer exists. Players started by the
/// user or by a running daemon are left alone.
pub(super) fn stop_orphan(data: &Path) {
    let Ok(bytes) = crate::paths::read_private_file(&record_file(data), 4096) else {
        return;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return;
    };
    let mut lines = text.lines();
    let (Some(owner), Some(player)) = (lines.next(), lines.next()) else {
        return;
    };
    let pid = |line: &str| line.split(' ').next()?.parse::<u32>().ok();
    let alive = |line: &str| pid(line).and_then(identity).as_deref() == Some(line);
    let Some(player_pid) = pid(player).and_then(|pid| i32::try_from(pid).ok()) else {
        return;
    };
    if pid(owner).is_none_or(|pid| pid <= 1 || pid > i32::MAX as u32)
        || !owner.contains(' ')
        || lines.next().is_some()
        || player_pid <= 1
        || alive(owner)
        || !alive(player)
    {
        return;
    }
    log::warn!("stopping a Soloist left behind by an earlier rspc daemon");
    let Some(pid) = rustix::process::Pid::from_raw(player_pid) else {
        return;
    };
    let poll = if cfg!(target_os = "linux") {
        Duration::from_millis(25)
    } else {
        Duration::from_millis(100)
    };
    for (signal, wait) in [
        (rustix::process::Signal::TERM, 3),
        (rustix::process::Signal::KILL, 2),
    ] {
        let _ = rustix::process::kill_process(pid, signal);
        let deadline = Instant::now() + Duration::from_secs(wait);
        while Instant::now() < deadline {
            if !alive(player) {
                return;
            }
            std::thread::sleep(poll);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) async fn start(
    mut command: tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    command.spawn()
}

/// Linux sends the parent-death signal when the spawning thread exits.
/// Keep that thread alive even if Tokio retires the worker that requested playback.
#[cfg(target_os = "linux")]
pub(super) async fn start(
    mut command: tokio::process::Command,
) -> std::io::Result<tokio::process::Child> {
    use std::sync::LazyLock;
    type Job = Box<dyn FnOnce() + Send>;
    static STARTER: LazyLock<std::sync::mpsc::Sender<Job>> = LazyLock::new(|| {
        let (jobs, waiting) = std::sync::mpsc::channel::<Job>();
        std::thread::spawn(move || waiting.into_iter().for_each(|job| job()));
        jobs
    });
    die_with_daemon(&mut command);
    let runtime = tokio::runtime::Handle::current();
    let (done, child) = tokio::sync::oneshot::channel();
    let job = move || {
        let _runtime = runtime.enter();
        let _ = done.send(command.spawn());
    };
    let gone = || std::io::Error::other("the thread that starts the player is gone");
    STARTER.send(Box::new(job)).map_err(|_| gone())?;
    child.await.map_err(|_| gone())?
}

#[cfg(target_os = "linux")]
fn die_with_daemon(command: &mut tokio::process::Command) {
    let daemon = std::process::id();
    // SAFETY: The hook captures only the PID and uses no locks or allocations after fork.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The daemon may have died before the request took effect.
            if libc::getppid() as u32 != daemon {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    fn sleeper() -> Child {
        Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .spawn()
            .unwrap()
    }
    fn write(data: &Path, owner: &str, player: &str) {
        std::fs::write(record_file(data), format!("{owner}\n{player}\n")).unwrap();
    }

    #[tokio::test]
    async fn player_outlives_the_thread_that_started_it() {
        let runtime = tokio::runtime::Handle::current();
        let asked = tokio::task::spawn_blocking(move || {
            let asking = std::thread::spawn(move || {
                let mut command = tokio::process::Command::new("sleep");
                command.arg("30").kill_on_drop(true);
                runtime.block_on(start(command)).unwrap()
            });
            asking.join().unwrap()
        });
        let mut player = asked.await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(player.try_wait().unwrap().is_none());
    }

    #[test]
    fn only_a_recorded_player_without_its_daemon_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = sleeper();
        let player = identity(child.id()).unwrap();
        assert_eq!(identity(child.id()).unwrap(), player);

        // Its daemon (this process) is alive.
        record(dir.path(), child.id()).unwrap();
        stop_orphan(dir.path());
        assert!(child.try_wait().unwrap().is_none());

        // The process ID was reused by something else.
        write(dir.path(), "999999999 0 gone", &format!("{player}x"));
        stop_orphan(dir.path());
        assert!(child.try_wait().unwrap().is_none());

        // Damaged or missing records never signal anything.
        for text in ["", "\n\n", "1\n1\n", "x\n-1 5\n", "x\n0 5\n"] {
            std::fs::write(record_file(dir.path()), text).unwrap();
            stop_orphan(dir.path());
        }
        assert!(child.try_wait().unwrap().is_none());

        for damaged in ["", "not a pid", "999999999"] {
            write(dir.path(), damaged, &player);
            stop_orphan(dir.path());
            assert!(child.try_wait().unwrap().is_none());
        }
        write(dir.path(), "999999999 0 gone", &player);
        stop_orphan(dir.path());
        assert!(!child.wait().unwrap().success());
        assert_eq!(identity(child.id()), None);
    }
}
