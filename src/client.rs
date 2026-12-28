//! Unix-socket client for the rspc daemon.
use anyhow::{Context, Result, bail, ensure};
use std::{collections::HashMap, path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

const MAX_REPLY: usize = 1024 * 1024;

/// Lines of `name: value`.
#[derive(Debug)]
pub struct Reply {
    text: String,
    fields: HashMap<String, String>,
}
impl Reply {
    fn from_text(text: String) -> Self {
        let mut fields = HashMap::new();
        for (key, value) in rspc::fields::parse(&text) {
            fields
                .entry(key.to_owned())
                .or_insert_with(|| value.to_owned());
        }
        Self { text, fields }
    }
    #[cfg(test)]
    pub fn new(text: &str) -> Self {
        Self::from_text(text.into())
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn get(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }
    pub fn is_set(&self, name: &str) -> bool {
        self.get(name) == Some("1")
    }
}

pub async fn request(socket: &Path, command: &str) -> Result<Reply> {
    tokio::time::timeout(Duration::from_secs(45), send(socket, command))
        .await
        .context("the rspc daemon does not answer")?
}
async fn send(socket: &Path, command: &str) -> Result<Reply> {
    ensure!(
        !command.contains(['\r', '\n', '\0']),
        "invalid daemon command"
    );
    let stream = UnixStream::connect(socket)
        .await
        .context("rspc is not running")?;
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let mut greeting = String::new();
    (&mut read).take(128).read_line(&mut greeting).await?;
    ensure!(
        greeting.starts_with("OK MPD ") && greeting.ends_with('\n'),
        "something else than rspc answers on {}",
        socket.display()
    );
    write.write_all(format!("{command}\n").as_bytes()).await?;
    let mut reply = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let limit = (MAX_REPLY - reply.len() + 4) as u64;
        let read = (&mut read).take(limit).read_line(&mut line).await?;
        ensure!(read > 0, "the rspc daemon closed the connection");
        if line == "OK\n" {
            return Ok(Reply::from_text(reply));
        }
        ensure!(
            line.ends_with('\n') || reply.len() + line.len() > MAX_REPLY,
            "the rspc daemon closed the connection"
        );
        ensure!(
            reply.len() + line.len() <= MAX_REPLY,
            "the reply of the rspc daemon is too long"
        );
        if let Some(error) = line.strip_prefix("ACK ") {
            // [code@index] {command} message
            let message = error.split_once("} ").map_or(error, |(_, message)| message);
            bail!("{}", message.trim());
        }
        reply.push_str(&line);
    }
}

/// What the daemon says about itself, if one is running.
pub async fn identity(socket: &Path) -> Option<Reply> {
    let reply = tokio::time::timeout(Duration::from_secs(1), send(socket, "rspc_identity")).await;
    reply
        .ok()?
        .ok()
        .filter(|reply| reply.get("name") == Some("rspc"))
}

/// A daemon keeps running during an upgrade.
pub fn ensure_same_version(identity: &Reply) -> Result<()> {
    let ours = env!("CARGO_PKG_VERSION");
    // Version 0.2.0 and earlier did not say.
    let theirs = identity.get("version").unwrap_or("an earlier version");
    ensure!(
        theirs == ours,
        "This is rspc {ours}, but {theirs} is still running in the background. Run `rspc stop`, which also stops the music, and open rspc again."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon that sends this to its first client.
    fn daemon(greeting: Vec<u8>, reply: Vec<u8>) -> (tempfile::TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(&greeting).await.unwrap();
            let mut read = BufReader::new(stream);
            read.read_line(&mut String::new()).await.unwrap();
            let _ = read.get_mut().write_all(&reply).await;
        });
        (directory, socket)
    }

    #[tokio::test]
    async fn too_long_replies_are_refused() {
        let greeting = b"OK MPD 0.24.0\n";
        for (greeting, reply) in [
            (vec![b'x'; 512], vec![]),
            (greeting.to_vec(), vec![b'x'; MAX_REPLY + 1]),
        ] {
            let (_directory, socket) = daemon(greeting, reply);
            assert!(request(&socket, "status").await.is_err());
        }
    }

    #[tokio::test]
    async fn errors_are_shown_without_the_protocol() {
        let error = b"ACK [52@0] {play} the song {x} is gone\n".to_vec();
        let (_directory, socket) = daemon(b"OK MPD 0.24.0\n".to_vec(), error);
        let error = request(&socket, "play").await.unwrap_err();
        assert_eq!(error.to_string(), "the song {x} is gone");
    }

    #[test]
    fn daemons_of_other_versions_are_noticed() {
        let ours = format!("name: rspc\nversion: {}\n", env!("CARGO_PKG_VERSION"));
        ensure_same_version(&Reply::new(&ours)).unwrap();
        for old in ["name: rspc\ndemo: 0\n", "name: rspc\nversion: 0.0.1\n"] {
            let error = ensure_same_version(&Reply::new(old)).unwrap_err();
            assert!(error.to_string().contains("rspc stop"));
        }
    }
}
