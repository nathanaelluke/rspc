//! Starting and stopping the daemon.
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn options(dir: &Path, socket: &str) -> DaemonOptions {
    DaemonOptions {
        config: Some(dir.join("config.ron")),
        socket: dir.join(socket),
        queue: dir.join(format!("{socket}.json")),
        demo: true,
    }
}

async fn wait_ready(path: &Path) {
    for _ in 0..100 {
        if tokio::net::UnixStream::connect(path).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("daemon did not start: {}", path.display());
}

async fn shutdown(path: &Path) {
    let stream = tokio::net::UnixStream::connect(path).await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    stream
        .get_mut()
        .write_all(b"rspc_shutdown\n")
        .await
        .unwrap();
    line.clear();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(line, "OK\n");
}

#[tokio::test]
async fn socket_bind_reuses_stale_refuses_live() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mpd.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let inode = std::fs::symlink_metadata(&path).unwrap().ino();
    let error = run_daemon(options(dir.path(), "mpd.sock"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("another program already uses"));
    assert_eq!(std::fs::symlink_metadata(&path).unwrap().ino(), inode);
    assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
    drop(listener);
    let daemon = tokio::spawn(run_daemon(options(dir.path(), "mpd.sock")));
    wait_ready(&path).await;
    shutdown(&path).await;
    daemon.await.unwrap().unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn startup_socket_guard_preserves_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mpd.sock");
    let daemon = tokio::spawn(run_daemon(options(dir.path(), "mpd.sock")));
    wait_ready(&path).await;
    let stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    std::fs::remove_file(&path).unwrap();
    let replacement = UnixListener::bind(&path).unwrap();
    stream
        .get_mut()
        .write_all(b"rspc_shutdown\n")
        .await
        .unwrap();
    daemon.await.unwrap().unwrap();
    assert!(tokio::net::UnixStream::connect(&path).await.is_ok());
    drop(replacement);
}

#[tokio::test]
async fn startup_socket_names_have_distinct_locks() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("player.sock");
    let second = dir.path().join("player.socket");
    assert_ne!(lock_path(&first), lock_path(&second));
    let a = tokio::spawn(run_daemon(options(dir.path(), "player.sock")));
    let b = tokio::spawn(run_daemon(options(dir.path(), "player.socket")));
    wait_ready(&first).await;
    wait_ready(&second).await;
    shutdown(&first).await;
    a.await.unwrap().unwrap();
    assert!(tokio::net::UnixStream::connect(&second).await.is_ok());
    shutdown(&second).await;
    b.await.unwrap().unwrap();
}

#[tokio::test]
async fn startup_socket_can_restart_after_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("player.sock");
    let a = tokio::spawn(run_daemon(options(dir.path(), "player.sock")));
    wait_ready(&path).await;
    shutdown(&path).await;
    a.await.unwrap().unwrap();
    let b = tokio::spawn(run_daemon(options(dir.path(), "player.sock")));
    wait_ready(&path).await;
    assert!(path.exists());
    shutdown(&path).await;
    b.await.unwrap().unwrap();
}
