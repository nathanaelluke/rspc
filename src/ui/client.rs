//! The connection to the daemon, which speaks MPD's protocol with extra commands.
use crate::daemon::options::Mode;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use std::{
    collections::{BTreeMap, VecDeque},
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{Receiver, Sender, TryRecvError, channel},
    },
    time::Duration,
};

use super::Event;

type Pairs = Vec<(String, String)>;

/// The daemon understood a command but refuses it.
#[derive(Debug)]
pub struct Refused(pub String);
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Refused {}

/// Write a command with quoted arguments.
pub fn command<S: AsRef<str>>(name: &str, args: impl IntoIterator<Item = S>) -> String {
    let mut line = name.to_owned();
    for arg in args {
        line.push_str(" \"");
        for ch in arg.as_ref().chars() {
            match ch {
                '"' | '\\' => line.extend(['\\', ch]),
                '\n' | '\r' | '\0' => line.push(' '),
                _ => line.push(ch),
            }
        }
        line.push('"');
    }
    line
}

pub struct Client(BufReader<UnixStream>);

impl Client {
    /// Give up on a reply after `limit`.
    pub fn connect(socket: &Path, limit: Option<Duration>) -> Result<Self> {
        let stream = UnixStream::connect(socket).context("rspc is not running")?;
        stream.set_read_timeout(limit)?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut client = Self(BufReader::new(stream));
        let greeting = client.line()?;
        anyhow::ensure!(greeting.starts_with("OK MPD "), "This is not rspc");
        Ok(client)
    }

    /// The daemon can have been restarted since the last command.
    fn is_open(&mut self) -> bool {
        let socket = |client: &Self, wait: bool| client.0.get_ref().set_nonblocking(!wait).is_ok();
        let waiting = |error: &std::io::Error| error.kind() == std::io::ErrorKind::WouldBlock;
        socket(self, false)
            && self.0.fill_buf().is_err_and(|error| waiting(&error))
            && socket(self, true)
    }

    fn line(&mut self) -> Result<String> {
        let mut line = String::new();
        let read = self.0.read_line(&mut line);
        read.context("rspc does not answer")?;
        anyhow::ensure!(line.pop() == Some('\n'), "The connection was closed");
        Ok(line)
    }

    fn reply_line(&mut self) -> Result<Option<String>> {
        let line = self.line()?;
        if let Some(error) = line.strip_prefix("ACK ") {
            let text = error.split_once("} ").map_or(error, |(_, text)| text);
            bail!(Refused(text.to_owned()));
        }
        Ok((line != "OK").then_some(line))
    }

    pub fn run(&mut self, command: &str) -> Result<Pairs> {
        self.0
            .get_mut()
            .write_all(format!("{command}\n").as_bytes())?;
        let mut pairs = Vec::new();
        while let Some(line) = self.reply_line()? {
            if let Some((key, value)) = line.split_once(": ") {
                pairs.push((key.to_owned(), value.to_owned()));
            }
        }
        Ok(pairs)
    }

    /// Run all of these commands, or none after the first that fails.
    pub fn run_list(&mut self, commands: impl IntoIterator<Item = String>) -> Result<()> {
        let commands: Vec<_> = commands.into_iter().collect();
        if !commands.is_empty() {
            let commands = commands.join("\n");
            self.run(&format!("command_list_begin\n{commands}\ncommand_list_end"))?;
        }
        Ok(())
    }

    pub fn json<T: DeserializeOwned>(&mut self, command: &str) -> Result<T> {
        let reply = self.run(command)?;
        let (_, json) = reply.first().context("The reply is empty")?;
        Ok(serde_json::from_str(json)?)
    }

    /// What is in a folder.
    pub fn entries(&mut self, command: &str) -> Result<Vec<Entry>> {
        let mut entries: Vec<Entry> = Vec::new();
        for (key, value) in self.run(command)? {
            match (key.as_str(), entries.last_mut()) {
                ("file", _) => entries.push(Entry::Song(Song {
                    file: value,
                    ..Song::default()
                })),
                ("directory", _) => {
                    let name = value.rsplit('/').next().unwrap_or_default().to_owned();
                    entries.push(Entry::Folder(Folder {
                        name,
                        paths: vec![value],
                        playlist: false,
                    }));
                }
                (_, Some(Entry::Song(song))) => song.set(&key, value),
                _ => {}
            }
        }
        Ok(entries)
    }

    pub fn songs(&mut self, command: &str) -> Result<Vec<Song>> {
        let entries = self.entries(command)?.into_iter();
        let songs = entries.filter_map(|entry| match entry {
            Entry::Song(song) => Some(song),
            Entry::Folder(_) => None,
        });
        Ok(songs.collect())
    }

    /// The values of a list, such as the names of all artists.
    pub fn values(&mut self, command: &str) -> Result<Vec<String>> {
        Ok(self
            .run(command)?
            .into_iter()
            .map(|(_, value)| value)
            .collect())
    }

    pub fn cover(&mut self, uri: &str) -> Result<Vec<u8>> {
        let mut image = Vec::new();
        loop {
            let offset = image.len().to_string();
            let command = command("albumart", [uri, &offset]);
            self.0
                .get_mut()
                .write_all(format!("{command}\n").as_bytes())?;
            let mut size = 0;
            let mut count = 0;
            while let Some(line) = self.reply_line()? {
                if let Some(value) = line.strip_prefix("size: ") {
                    size = value.parse()?;
                } else if let Some(value) = line.strip_prefix("binary: ") {
                    count = value.parse()?;
                    let read = (&mut self.0).take(count).read_to_end(&mut image)?;
                    anyhow::ensure!(read as u64 == count, "The connection was closed");
                    self.line()?;
                }
            }
            if count == 0 || image.len() >= size {
                return Ok(image);
            }
        }
    }
}

/// Something that can be opened, or added to the queue.
#[derive(Clone, Debug, PartialEq)]
pub enum Entry {
    Song(Song),
    Folder(Folder),
}

impl Entry {
    pub fn paths(&self) -> &[String] {
        match self {
            Self::Song(song) => std::slice::from_ref(&song.file),
            Self::Folder(folder) => &folder.paths,
        }
    }

    pub fn song(&self) -> Option<&Song> {
        match self {
            Self::Song(song) => Some(song),
            Self::Folder(_) => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Folder {
    pub name: String,
    /// Several if they look the same, such as two albums with one name.
    pub paths: Vec<String>,
    pub playlist: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Song {
    pub id: u32,
    pub file: String,
    pub duration: Option<Duration>,
    pub modified: Option<DateTime<Utc>>,
    pub added: Option<DateTime<Utc>>,
    /// By lowercase name.
    pub tags: BTreeMap<String, Vec<String>>,
}

impl Song {
    fn set(&mut self, key: &str, value: String) {
        match key {
            "Id" => self.id = value.parse().unwrap_or_default(),
            "duration" => self.duration = seconds(&value),
            "Last-Modified" => self.modified = value.parse().ok(),
            "Added" => self.added = value.parse().ok(),
            "Time" => {}
            _ => self.tags.entry(key.to_lowercase()).or_default().push(value),
        }
    }

    /// What there is to tell about the song: the main things with these rows about its
    /// plays, and all other tags.
    pub fn details(&self, plays: Vec<[String; 2]>) -> [Vec<[String; 2]>; 2] {
        const MAIN: [(&str, &str); 3] =
            [("title", "Title"), ("artist", "Artist"), ("album", "Album")];
        let row = |name: &str, value: &str| [name.to_owned(), value.to_owned()];
        let mut main = vec![row("File", &self.file), row("Filename", self.file_name())];
        for (tag, name) in MAIN {
            let values = self.tags.get(tag).into_iter().flatten();
            main.extend(values.map(|value| row(name, value)));
        }
        let duration = self.duration.map(super::widgets::clock);
        main.extend(duration.map(|duration| row("Duration", &duration)));
        main.extend(plays);
        let mut others = Vec::new();
        for (tag, values) in &self.tags {
            if !MAIN.iter().any(|(main, _)| main == tag) {
                others.extend(values.iter().map(|value| row(tag, value)));
            }
        }
        [main, others]
    }

    pub fn tag(&self, name: &str) -> Option<String> {
        self.tags.get(name).map(|values| values.join(" | "))
    }

    /// Without the folder and the extension.
    pub fn file_name(&self) -> &str {
        let name = self.file.rsplit('/').next().unwrap_or_default();
        name.rsplit_once('.').map_or(name, |(name, _)| name)
    }

    pub fn is_spotify(&self) -> bool {
        self.file.starts_with("spotify:")
    }
}

fn seconds(text: &str) -> Option<Duration> {
    Duration::try_from_secs_f64(text.parse().ok()?).ok()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Stop,
    Play,
    Pause,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub state: State,
    pub volume: u8,
    pub repeat: Mode,
    pub random: Mode,
    pub single: Mode,
    pub consume: Mode,
    pub song: Option<u32>,
    pub elapsed: Duration,
    pub duration: Duration,
    pub error: Option<String>,
}
impl Status {
    pub fn read(client: &mut Client) -> Result<Self> {
        let mut status = Self::default();
        for (key, value) in client.run("status")? {
            match key.as_str() {
                "state" => {
                    status.state = match value.as_str() {
                        "play" => State::Play,
                        "pause" => State::Pause,
                        _ => State::Stop,
                    }
                }
                "volume" => status.volume = value.parse().unwrap_or_default(),
                "repeat" => status.repeat = value.parse()?,
                "random" => status.random = value.parse()?,
                "single" => status.single = value.parse()?,
                "consume" => status.consume = value.parse()?,
                "songid" => status.song = value.parse().ok(),
                "elapsed" => status.elapsed = seconds(&value).unwrap_or_default(),
                "duration" => status.duration = seconds(&value).unwrap_or_default(),
                "error" => status.error = Some(value),
                _ => {}
            }
        }
        Ok(status)
    }
}

/// What a request results in, as soon as it is done.
pub struct Pending<T>(Receiver<Result<T>>);

impl<T> Pending<T> {
    /// Take the result once it is there. Leaves `None` behind.
    pub fn take(pending: &mut Option<Self>) -> Option<Result<T>> {
        let result = match pending.as_ref()?.0.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("rspc is not running")),
        };
        *pending = None;
        Some(result)
    }
}

/// Sends a result, and tells the interface that it is there. That happens in any
/// case, so nothing waits forever for a request that never ran.
struct Reply<T> {
    sender: Option<Sender<Result<T>>>,
    events: Sender<Event>,
}

impl<T> Reply<T> {
    fn new(events: &Sender<Event>) -> (Self, Pending<T>) {
        let (sender, receiver) = channel();
        let reply = Self {
            sender: Some(sender),
            events: events.clone(),
        };
        (reply, Pending(receiver))
    }

    fn send(&self, result: Result<T>) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(result);
        }
    }
}

impl<T> Drop for Reply<T> {
    fn drop(&mut self) {
        self.sender = None;
        let _ = self.events.send(Event::Done);
    }
}

/// Run something slow that needs no connection.
pub fn in_background<T: Send + 'static>(
    events: &Sender<Event>,
    run: impl FnOnce() -> Result<T> + Send + 'static,
) -> Pending<T> {
    let (reply, pending) = Reply::new(events);
    std::thread::spawn(move || reply.send(run()));
    pending
}

/// Returns whether the connection still works.
type Job = Box<dyn FnOnce(&mut Client) -> bool + Send>;
type Jobs = VecDeque<(Option<&'static str>, Job)>;

/// Runs requests on connections of its own, in order if there is only one.
#[derive(Clone)]
pub struct Worker {
    jobs: Arc<(Mutex<Jobs>, Condvar)>,
    events: Sender<Event>,
}

impl Worker {
    pub fn start(socket: &Path, events: Sender<Event>, connections: usize) -> Self {
        let jobs = Arc::new((Mutex::new(Jobs::new()), Condvar::new()));
        let worker = Self {
            jobs: jobs.clone(),
            events,
        };
        for _ in 0..connections {
            let (jobs, socket) = (jobs.clone(), socket.to_owned());
            std::thread::spawn(move || {
                let mut connection = None;
                loop {
                    let queue = jobs
                        .0
                        .lock()
                        .expect("no job panics while it holds the lock");
                    let mut queue = (jobs.1)
                        .wait_while(queue, |jobs| jobs.is_empty())
                        .expect("no job panics while it holds the lock");
                    let (_, job) = queue.pop_front().expect("waited for it");
                    drop(queue);
                    if !connection.as_mut().is_some_and(Client::is_open) {
                        connection = Client::connect(&socket, None).ok();
                    }
                    // Dropping a job without a connection reports its failure.
                    if let Some(client) = &mut connection
                        && !job(client)
                    {
                        connection = None;
                    }
                }
            });
        }
        worker
    }

    /// A request replaces an older one with the same key that has not started yet.
    pub fn request<T: Send + 'static>(
        &self,
        key: Option<&'static str>,
        run: impl FnOnce(&mut Client) -> Result<T> + Send + 'static,
    ) -> Pending<T> {
        let (reply, pending) = Reply::new(&self.events);
        let job: Job = Box::new(move |client| match run(client) {
            Ok(value) => {
                reply.send(Ok(value));
                true
            }
            Err(error) => {
                let refused = error.is::<Refused>();
                reply.send(Err(error));
                refused
            }
        });
        let mut jobs = (self.jobs.0)
            .lock()
            .expect("no job panics while it holds the lock");
        if key.is_some() {
            jobs.retain(|(other, _)| *other != key);
        }
        jobs.push_back((key, job));
        self.jobs.1.notify_one();
        pending
    }
}

/// Report what changes in the daemon, and whether it can be reached.
pub fn watch(socket: PathBuf, events: Sender<Event>) {
    std::thread::spawn(move || {
        // Only a command that names GX hears about it.
        let idle = "idle database stored_playlist playlist player mixer options rspc_gx";
        let mut connected = false;
        loop {
            let watched = Client::connect(&socket, None).and_then(|mut client| {
                connected = true;
                events.send(Event::Connected)?;
                loop {
                    for name in client.values(idle)? {
                        events.send(Event::Changed(name))?;
                    }
                }
            });
            let _: Result<()> = watched;
            if std::mem::take(&mut connected) && events.send(Event::Disconnected).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}
