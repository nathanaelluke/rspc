use super::{
    catalog::Catalog,
    options::{self, Options},
    queue::{Entry, POSITION_OUT_OF_RANGE, Queue},
};
use crate::{
    playback::{AudioEvent, AudioUpdate, Backend},
    soloist::Soloist,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, RwLock, mpsc, watch};
#[derive(Clone, Debug)]
pub struct Playback {
    pub entry: Option<Entry>,
    pub position_ms: u64,
    pub playing: bool,
    pub stopped: bool,
    pub volume: u8,
    pub error: String,
}
pub struct Player {
    pub queue: Queue,
    pub repeat: bool,
    pub random: bool,
    pub single: u8,
    pub stopped: bool,
    pub playing: bool,
    pub volume: u8,
    pub position_ms: u64,
    pub last_tick: Instant,
    pub pending_ids: Vec<u32>,
    pub error: String,
    pub backend: Option<Backend>,
    pub(super) request: Option<u64>,
    pub(super) external: bool,
    pub(super) loading: Option<Instant>,
    setup_time: Duration,
    /// Preparation and time to the first playing event for the last Spotify load.
    last_spotify_start: Option<(Duration, Duration)>,
    /// The song that was stopped. Its player may report it once more.
    dismissed: Option<String>,
    shuffle: Option<Shuffle>,
    volume_source: VolumeSource,
    /// The user asked for the next song.
    skipping: bool,
}
/// Where `Player::volume` comes from decides whether a player may receive it. A
/// guess must never raise the volume of a player that is set lower.
#[derive(Clone, Copy, Debug, PartialEq)]
enum VolumeSource {
    /// Nothing is known yet.
    Unknown,
    /// Read from a player that is not in use. Good enough to show.
    Idle,
    /// Used in the previous run, with this kind of player. Soloist receives it
    /// when playback starts. MPD does too, unless it is set lower by now.
    Restored { level: u8, mpd: bool },
    /// Set by the user or reported by the player in use.
    Current { at: Instant, mpd: bool },
}
#[derive(Default)]
struct Shuffle {
    played: HashSet<u32>,
    remaining: Vec<u32>,
    next_cycle: Vec<u32>,
    /// Tracks in the order they played, ending with the current one.
    history: VecDeque<u32>,
    queue_version: Option<u32>,
}
const MAX_SHUFFLE_HISTORY: usize = 1000;
/// Soloist sometimes does nothing for 20 seconds when a song ends, and then plays
/// what it was asked for. Giving up at that moment would stop the music.
const START_TIMEOUT: Duration = Duration::from_secs(30);
impl Shuffle {
    fn sync(&mut self, queue: &Queue, repeat: bool) {
        use rand::seq::SliceRandom;

        if self.queue_version != Some(queue.version) {
            let live: HashSet<_> = queue.entries.iter().map(|entry| entry.id).collect();
            self.played.retain(|id| live.contains(id));
            self.history.retain(|id| live.contains(id));
            self.played.extend(queue.current);
            self.remaining
                .retain(|id| live.contains(id) && !self.played.contains(id));
            let known: HashSet<_> = self.played.iter().chain(&self.remaining).copied().collect();
            let mut added: Vec<_> = queue
                .entries
                .iter()
                .map(|entry| entry.id)
                .filter(|id| !known.contains(id))
                .collect();
            added.shuffle(&mut rand::rng());
            self.remaining.extend(added);
            self.queue_version = Some(queue.version);
        } else if let Some(id) = queue.current
            && self.played.insert(id)
        {
            if self.remaining.first() == Some(&id) {
                self.remaining.remove(0);
            } else {
                self.remaining.retain(|candidate| *candidate != id);
            }
        }
        if let Some(id) = queue.current
            && self.history.back() != Some(&id)
        {
            self.history.push_back(id);
            if self.history.len() > MAX_SHUFFLE_HISTORY {
                self.history.pop_front();
            }
        }
        if repeat && self.remaining.is_empty() {
            let live: HashSet<_> = queue.entries.iter().map(|entry| entry.id).collect();
            let eligible =
                |id: &u32| live.contains(id) && (!queue.consume || Some(*id) != queue.current);
            self.next_cycle.retain(eligible);
            let scheduled: HashSet<_> = self.next_cycle.iter().copied().collect();
            let mut added: Vec<_> = queue
                .entries
                .iter()
                .map(|entry| entry.id)
                .filter(|id| eligible(id) && !scheduled.contains(id))
                .collect();
            added.shuffle(&mut rand::rng());
            self.next_cycle.extend(added);
        } else {
            self.next_cycle.clear();
        }
    }
    fn pending(&self) -> &[u32] {
        if self.remaining.is_empty() {
            &self.next_cycle
        } else {
            &self.remaining
        }
    }
    /// Go back to the track that played before the current one, which becomes
    /// the next one again. Returns nothing at the start of the history.
    fn step_back(&mut self) -> Option<u32> {
        let previous = *self.history.iter().nth_back(1)?;
        let current = self.history.pop_back()?;
        self.played.remove(&current);
        self.remaining.retain(|id| *id != current);
        self.remaining.insert(0, current);
        Some(previous)
    }
    fn advance_cycle(&mut self) {
        if self.remaining.is_empty() {
            self.played.clear();
            self.remaining = std::mem::take(&mut self.next_cycle);
        }
    }
}
impl Player {
    fn next_target(&self, index: usize) -> Option<PlayTarget> {
        if self.random && self.single == 0 && !self.stopped {
            self.pending_ids.first().copied().map(PlayTarget::Shuffled)
        } else if index + 1 < self.queue.entries.len() {
            Some(PlayTarget::Position(index + 1))
        } else if self.repeat && !self.queue.entries.is_empty() {
            Some(PlayTarget::Position(0))
        } else {
            None
        }
    }

    /// The entries that are still to come, in the order of the queue.
    pub(super) fn unplayed(&self) -> impl Iterator<Item = &super::queue::Entry> {
        let start = self.queue.cursor().map_or(0, |index| index + 1);
        let shuffle = self.shuffle.as_ref().filter(|_| self.random);
        let entries = self.queue.entries.iter().enumerate();
        entries.filter_map(move |(index, entry)| {
            match shuffle {
                Some(shuffle) => {
                    Some(entry.id) != self.queue.current && !shuffle.played.contains(&entry.id)
                }
                None => index >= start,
            }
            .then_some(entry)
        })
    }

    fn previous_target(&mut self, index: usize) -> PlayTarget {
        match &mut self.shuffle {
            Some(shuffle) if self.random && !self.stopped => shuffle
                .step_back()
                .map_or(PlayTarget::Position(index), PlayTarget::Id),
            _ => PlayTarget::Position(index.saturating_sub(1)),
        }
    }

    /// What plays once the current track has been removed from the queue.
    fn replacement(&self) -> Option<PlayTarget> {
        // `Queue::delete` already selected the next row, if there is one.
        if let Some(id) = self.queue.current {
            return Some(PlayTarget::Id(id));
        }
        if self.random
            && let Some(shuffle) = &self.shuffle
        {
            return shuffle
                .pending()
                .iter()
                .copied()
                .find(|id| self.queue.index(*id).is_ok())
                .map(PlayTarget::Shuffled);
        }
        let first = self.queue.entries.first().filter(|_| self.repeat)?;
        Some(PlayTarget::Id(first.id))
    }

    fn options(&self) -> Options {
        Options {
            repeat: self.repeat,
            random: self.random,
            single: self.single,
            volume: (!matches!(
                self.volume_source,
                VolumeSource::Unknown | VolumeSource::Idle
            ))
            .then_some(match self.volume_source {
                VolumeSource::Restored { level, .. } => level,
                _ => self.volume,
            }),
            mpd_volume: matches!(
                self.volume_source,
                VolumeSource::Restored { mpd: true, .. } | VolumeSource::Current { mpd: true, .. }
            ),
        }
    }

    fn set_volume(&mut self, volume: u8, at: Instant) {
        self.volume = volume;
        self.volume_source = VolumeSource::Current {
            at,
            mpd: self.backend == Some(Backend::Mpd),
        };
    }

    /// The volume to start a player with, if it should not keep its own.
    fn start_volume(&self) -> Option<u8> {
        match self.volume_source {
            VolumeSource::Current { .. } => Some(self.volume),
            VolumeSource::Restored { level, .. } => Some(level),
            VolumeSource::Unknown | VolumeSource::Idle => None,
        }
    }

    /// The current song and how far it got, when it is about to end.
    fn leaving(&mut self) -> Option<(crate::model::TrackInfo, u64, bool)> {
        let skipped = std::mem::take(&mut self.skipping);
        if self.stopped || self.loading.is_some() {
            return None;
        }
        let playback = self.playback();
        Some((playback.entry?.track, playback.position_ms, skipped))
    }

    pub(super) fn next_song_position(&self, index: usize) -> Option<usize> {
        if self.single != 0 && !self.stopped {
            return self.repeat.then_some(index);
        }
        self.next_target(index)?.index(&self.queue).ok()
    }

    pub fn playback(&self) -> Playback {
        let entry = self
            .queue
            .cursor()
            .and_then(|i| self.queue.entries.get(i).cloned());
        let position = self
            .position_ms
            .saturating_add(if self.playing && !self.stopped {
                self.last_tick.elapsed().as_millis() as u64
            } else {
                0
            });
        Playback {
            position_ms: if self.stopped {
                0
            } else {
                match entry.as_ref().map_or(0, |e| e.track.duration_ms) {
                    0 => position,
                    duration => position.min(duration),
                }
            },
            entry,
            playing: self.playing && !self.stopped,
            stopped: self.stopped,
            volume: self.volume,
            error: self.error.clone(),
        }
    }
}

pub struct Engine {
    pub catalog: Arc<Catalog>,
    pub player: Mutex<Player>,
    pub events: watch::Sender<HashMap<&'static str, u64>>,
    pub shutdown: watch::Sender<bool>,
    /// Connected frontends.
    pub clients: watch::Sender<usize>,
    announced_notice: std::sync::Mutex<Option<String>>,
    pub queue_path: PathBuf,
    saved_options: std::sync::Mutex<Options>,
    pub(super) soloist: RwLock<Option<Arc<Soloist>>>,
    soloist_init: Mutex<()>,
    soloist_epoch: AtomicU64,
    local_audio: RwLock<Option<Arc<super::local::Player>>>,
    local_request: AtomicU64,
    pub(super) control: Mutex<()>,
    pub gx: super::gx::Gx,
    tx: mpsc::UnboundedSender<AudioUpdate>,
    dirty: AtomicBool,
    pub(super) crossfade: super::crossfade::Crossfade,
}

pub(super) enum PlayTarget {
    Position(usize),
    Id(u32),
    Shuffled(u32),
}

impl PlayTarget {
    fn index(&self, queue: &Queue) -> Result<usize> {
        match *self {
            Self::Position(index) => Ok(index),
            Self::Id(id) | Self::Shuffled(id) => queue.index(id),
        }
    }
}

fn seek_position_ms(seconds: f64, start_ms: u64, duration_ms: u64) -> Result<u64> {
    ensure!(seconds.is_finite(), "invalid seek position");
    ensure!(
        duration_ms > 0,
        "this source has no known seekable duration"
    );
    Ok((seconds * 1000.0 + start_ms as f64).clamp(0.0, duration_ms as f64) as u64)
}

impl Engine {
    pub async fn new(
        demo: bool,
        queue_path: PathBuf,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Arc<Self>> {
        let mut queue = Queue::load(&queue_path)?;
        let options = Options::load(&options::path(&queue_path));
        let catalog = Arc::new(Catalog::new(demo));
        catalog
            .remember(queue.entries.iter().map(|e| e.track.clone()).collect())
            .await;
        if demo && queue.entries.is_empty() {
            queue.add(super::catalog::demo_tracks(), 0)?;
        }
        let gx = super::gx::Gx::new(demo, &queue_path);
        let (events, _) = watch::channel(HashMap::new());
        let (shutdown, _) = watch::channel(false);
        Ok(Arc::new(Self {
            catalog,
            player: Mutex::new(Player {
                queue,
                repeat: options.repeat,
                random: options.random,
                single: options.single,
                stopped: true,
                playing: false,
                volume: options.volume.unwrap_or(100),
                position_ms: 0,
                last_tick: Instant::now(),
                pending_ids: Vec::new(),
                error: String::new(),
                backend: None,
                request: None,
                external: false,
                loading: None,
                setup_time: Duration::ZERO,
                last_spotify_start: None,
                dismissed: None,
                shuffle: None,
                skipping: false,
                volume_source: match options.volume {
                    Some(level) => VolumeSource::Restored {
                        level,
                        mpd: options.mpd_volume,
                    },
                    None => VolumeSource::Unknown,
                },
            }),
            events,
            shutdown,
            clients: watch::Sender::new(0),
            announced_notice: std::sync::Mutex::new(None),
            queue_path,
            saved_options: std::sync::Mutex::new(options),
            soloist: RwLock::new(None),
            soloist_init: Mutex::new(()),
            soloist_epoch: AtomicU64::new(0),
            local_audio: RwLock::new(None),
            local_request: AtomicU64::new(0),
            control: Mutex::new(()),
            gx,
            tx,
            dirty: AtomicBool::new(false),
            crossfade: Default::default(),
        }))
    }
    #[cfg(test)]
    pub(super) fn expect_soloist(&self, epoch: u64) {
        self.soloist_epoch.store(epoch, Ordering::Relaxed);
    }
    pub fn changed(&self, subs: Vec<&'static str>) {
        self.events.send_modify(|v| {
            for s in subs {
                let n = v.entry(s).or_default();
                *n = n.wrapping_add(1);
            }
        });
    }
    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }
    pub async fn flush(&self) -> Result<()> {
        // The queue has to be saved even if this fails.
        let gx = self.gx.flush().await;
        if self.dirty.swap(false, Ordering::Relaxed) {
            let queue = self.player.lock().await.queue.clone();
            let path = self.queue_path.clone();
            let result = tokio::task::spawn_blocking(move || queue.save(&path))
                .await
                .context("queue persistence task failed")
                .and_then(|result| result);
            if result.is_err() {
                self.dirty.store(true, Ordering::Relaxed);
            }
            result?;
        }
        let options = self.player.lock().await.options();
        if *self.saved_options.lock().unwrap() != options {
            let path = options::path(&self.queue_path);
            let latest = options.clone();
            tokio::task::spawn_blocking(move || latest.save(&path))
                .await
                .context("settings persistence task failed")??;
            *self.saved_options.lock().unwrap() = options;
        }
        gx
    }
    pub async fn clear_error(&self) {
        self.player.lock().await.error.clear();
        self.catalog.clear_notice();
        crate::spotify::official::clear_notice();
        self.changed(vec!["player"]);
    }
    /// Bitrate and format of a local file, as fields of a status reply.
    pub fn local_format(&self) -> String {
        // Connecting or releasing an MPD output must not hold up status replies.
        self.local_audio
            .try_read()
            .ok()
            .and_then(|local| local.as_ref().map(|l| l.format()))
            .unwrap_or_default()
    }
    pub async fn playback(&self) -> Playback {
        self.player.lock().await.playback()
    }
    async fn soloist(&self) -> Result<Arc<Soloist>> {
        if let Some(n) = self.soloist.read().await.as_ref().filter(|n| !n.invalid()) {
            return Ok(Arc::clone(n));
        }
        let _guard = self.soloist_init.lock().await;
        if let Some(n) = self.soloist.read().await.as_ref().filter(|n| !n.invalid()) {
            return Ok(Arc::clone(n));
        }
        // Its files stay locked until it has exited.
        let old = self.soloist.write().await.take();
        if let Some(old) = old {
            old.shutdown().await;
        }
        let epoch = self.soloist_epoch.fetch_add(1, Ordering::Relaxed) + 1;
        let options = self.catalog.settings.lock().unwrap().player.clone();
        let n = Arc::new(Soloist::connect(epoch, &options, self.tx.clone()).await?);
        *self.soloist.write().await = Some(Arc::clone(&n));
        Ok(n)
    }
    async fn local(&self) -> Result<Arc<super::local::Player>> {
        if let Some(player) = self
            .local_audio
            .read()
            .await
            .as_ref()
            .filter(|p| !p.invalid())
        {
            return Ok(Arc::clone(player));
        }
        let mut slot = self.local_audio.write().await;
        if let Some(player) = slot.as_ref().filter(|p| !p.invalid()) {
            return Ok(Arc::clone(player));
        }
        if let Some(old) = slot.take() {
            old.shutdown().await;
        }
        let player =
            super::local::Player::connect(self.catalog.local.settings(), self.tx.clone()).await?;
        *slot = Some(Arc::clone(&player));
        Ok(player)
    }
    pub async fn sync_pending(&self) {
        let mut player = self.player.lock().await;
        let p = &mut *player;
        if p.random && !p.stopped && !p.external && p.queue.cursor().is_some() {
            let shuffle = p.shuffle.get_or_insert_with(Shuffle::default);
            shuffle.sync(&p.queue, p.repeat);
            if p.single == 0 {
                p.pending_ids = shuffle.pending().to_vec();
                return;
            }
        } else {
            p.shuffle = None;
        }
        let ids = match p.queue.cursor().filter(|_| !p.stopped) {
            None => Vec::new(),
            Some(index) if p.single != 0 => {
                if p.repeat {
                    vec![p.queue.entries[index].id]
                } else {
                    Vec::new()
                }
            }
            Some(index) => {
                let mut ids: Vec<_> = p.queue.entries[index + 1..]
                    .iter()
                    .map(|entry| entry.id)
                    .collect();
                if p.repeat {
                    ids.extend(p.queue.entries[..=index].iter().map(|entry| entry.id));
                }
                ids
            }
        };
        p.pending_ids = ids;
    }
    pub async fn prepare_audio(&self) -> Result<String> {
        Ok(self.soloist().await?.diagnostics())
    }
    pub async fn login_spotify(&self) -> Result<String> {
        let _control = self.control.lock().await;
        ensure!(
            !self.catalog.demo,
            "Spotify login is unavailable in demo mode"
        );
        let session = crate::spotify::connection::catalog_for_pairing().await?;
        self.soloist().await?.authenticate(&session).await?;
        crate::spotify::connection::check_pairing().await?;
        Ok("spotify_login: verified\n".into())
    }
    pub async fn play(&self, index: usize) -> Result<()> {
        self.play_target(PlayTarget::Position(index)).await
    }

    pub async fn play_id(&self, id: u32) -> Result<()> {
        self.play_target(PlayTarget::Id(id)).await
    }

    async fn play_target(&self, target: PlayTarget) -> Result<()> {
        let _control = self.control.lock().await;
        let result = self.play_inner(target).await;
        self.report_control_result(result).await
    }

    async fn report_control_result(&self, result: Result<()>) -> Result<()> {
        if let Err(error) = &result {
            self.player.lock().await.error = format!("{error:#}");
            self.changed(vec!["player"]);
        }
        result
    }
    // Playback and queue mutations share the control lock. State reads only
    // need the short-lived player lock, even while a backend is connecting.
    pub(super) async fn play_inner(&self, target: PlayTarget) -> Result<()> {
        self.play_inner_at(target, 0).await
    }

    pub(super) async fn play_inner_at(&self, target: PlayTarget, position_ms: u64) -> Result<()> {
        let started = Instant::now();
        let (entry, previous_backend, backend, mut volume, restored) = {
            let p = self.player.lock().await;
            let entry = p
                .queue
                .entries
                .get(target.index(&p.queue)?)
                .context(POSITION_OUT_OF_RANGE)?
                .clone();
            let uri = entry.track.uri.as_deref().context("track has no URI")?;
            let backend = Backend::for_uri(uri)?;
            let restored = matches!(p.volume_source, VolumeSource::Restored { .. });
            (entry, p.backend, backend, p.start_volume(), restored)
        };
        let uri = entry.track.uri.as_deref().context("track has no URI")?;
        let mut soloist = None;
        let mut local = None;
        let request = if self.catalog.demo {
            None
        } else {
            Some(match backend {
                Backend::Spotify => {
                    let player = self.soloist().await?;
                    let request = player.reserve(uri, entry.track.duration_ms)?;
                    let local = self.local_audio.read().await.clone();
                    if let Some(local) = local {
                        if previous_backend == Some(Backend::Mpd)
                            && let Some(latest) = local.mixer_volume().await
                        {
                            volume = Some(latest);
                        }
                        if let Err(error) = local.stop().await {
                            self.stop_inner().await;
                            return Err(error);
                        }
                    }
                    soloist = Some(player);
                    request
                }
                Backend::Mpd => {
                    let player = self.local().await?;
                    if restored && let Some(latest) = self.catalog.local.volume().await {
                        volume = volume.map(|level| level.min(latest));
                    }
                    let _setup = self.soloist_init.lock().await;
                    let spotify = self.soloist.read().await.clone();
                    if let Some(spotify) = spotify
                        && let Err(error) = spotify.suspend().await
                    {
                        // It ignores the song that it still plays by now, so
                        // nothing would notice the end of that song.
                        self.stop_inner().await;
                        return Err(error);
                    }
                    local = Some(player);
                    self.local_request.fetch_add(1, Ordering::Relaxed) + 1
                }
            })
        };
        let mut left = None;
        self.gx_dry(false);
        {
            let mut p = self.player.lock().await;
            if p.stopped || p.external {
                p.shuffle = None;
            } else if matches!(target, PlayTarget::Shuffled(_))
                && let Some(shuffle) = &mut p.shuffle
            {
                shuffle.advance_cycle();
            }
            // Resuming at a position continues the same play.
            if position_ms == 0 || p.queue.current != Some(entry.id) {
                left = p.leaving();
            }
            p.queue.current = Some(entry.id);
            p.stopped = false;
            p.playing = self.catalog.demo;
            p.position_ms = position_ms;
            p.last_tick = Instant::now();
            p.loading = (!self.catalog.demo).then(Instant::now);
            p.setup_time = started.elapsed();
            p.error.clear();
            p.external = false;
            p.backend = Some(backend);
            p.request = request;
            if let Some(volume) = volume {
                p.set_volume(volume, Instant::now());
            }
        }
        // The selection has changed even if its player fails from here on.
        self.mark_dirty();
        // Get the next Spotify song loading before writing history to disk.
        let result = if let Some(soloist) = soloist {
            async {
                soloist.load(uri, volume).await?;
                if position_ms > 0 {
                    soloist
                        .seek(position_ms.min(u32::MAX as u64) as u32)
                        .await?;
                }
                Ok::<_, anyhow::Error>(())
            }
            .await
        } else {
            Ok(())
        };
        self.record_listening(left);
        if let Err(error) = result {
            self.fail_inner(error.to_string()).await;
            return Err(error);
        }
        if let Some(local) = local {
            let request = request.context("missing local playback request")?;
            if let Err(error) = local.load(uri, request, volume, position_ms).await {
                self.fail_inner(error.to_string()).await;
                return Err(error);
            }
        }
        self.sync_pending().await;
        self.changed(vec!["player"]);
        Ok(())
    }
    pub async fn pause(&self, paused: Option<bool>) -> Result<()> {
        let _control = self.control.lock().await;
        let result = self.pause_inner(paused).await;
        self.report_control_result(result).await
    }

    async fn pause_inner(&self, paused: Option<bool>) -> Result<()> {
        let (state, index, backend, request) = {
            let p = self.player.lock().await;
            (p.playback(), p.queue.cursor(), p.backend, p.request)
        };
        let pause = paused.unwrap_or(state.playing);
        if state.stopped || backend.is_none() {
            if pause {
                return Ok(());
            }
            // Stopped playback has the position zero.
            return self
                .play_inner_at(PlayTarget::Position(index.unwrap_or(0)), state.position_ms)
                .await;
        }
        match backend {
            Some(Backend::Mpd) => {
                let local = self.local_audio.read().await.clone();
                if let Some(local) = local {
                    local.pause(pause).await?;
                }
            }
            _ => {
                let soloist = self.soloist.read().await.clone();
                if let Some(n) = soloist {
                    if pause {
                        n.pause().await?
                    } else {
                        n.play().await?
                    }
                }
            }
        }
        let latest = self.playback().await;
        let mut p = self.player.lock().await;
        if p.backend == backend
            && p.request == request
            && p.queue.current == state.entry.as_ref().map(|entry| entry.id)
        {
            p.position_ms = latest.position_ms;
            p.last_tick = Instant::now();
            p.playing = !pause;
        }
        drop(p);
        self.changed(vec!["player"]);
        Ok(())
    }
    pub async fn stop(&self) {
        let _control = self.control.lock().await;
        self.stop_inner().await;
        self.gx_dry(false);
    }
    // The caller serializes playback transitions with the control lock.
    async fn stop_inner(&self) {
        let left = {
            let mut p = self.player.lock().await;
            let left = p.leaving();
            if let Some(at) = p.queue.cursor() {
                p.dismissed = p.queue.entries[at].track.uri.clone();
            }
            p.stopped = true;
            p.playing = false;
            p.loading = None;
            p.request = None;
            p.external = false;
            p.backend = None;
            p.position_ms = 0;
            p.pending_ids.clear();
            left
        };
        self.record_listening(left);
        let soloist = self.soloist.read().await.clone();
        if let Some(n) = soloist {
            n.stop().await;
        }
        let local = self.local_audio.read().await.clone();
        if let Some(local) = local
            && let Err(error) = local.stop().await
        {
            log::warn!("stopping local MPD: {error}");
        }
        self.changed(vec!["player"]);
    }
    async fn fail_inner(&self, error: String) {
        self.stop_inner().await;
        let current = {
            let mut p = self.player.lock().await;
            p.error = error;
            p.queue.current
        };
        self.gx_failed(current);
        self.changed(vec!["player"]);
    }
    pub async fn seek(&self, seconds: f64, relative: bool) -> Result<()> {
        let _control = self.control.lock().await;
        self.seek_inner(seconds, relative).await
    }

    pub async fn seek_id(&self, id: u32, seconds: f64) -> Result<()> {
        self.seek_target(PlayTarget::Id(id), seconds).await
    }

    pub async fn seek_position(&self, index: usize, seconds: f64) -> Result<()> {
        self.seek_target(PlayTarget::Position(index), seconds).await
    }

    async fn seek_target(&self, target: PlayTarget, seconds: f64) -> Result<()> {
        let _control = self.control.lock().await;
        let (id, position_ms, start_playback) = {
            let p = self.player.lock().await;
            let entry = p
                .queue
                .entries
                .get(target.index(&p.queue)?)
                .context(POSITION_OUT_OF_RANGE)?;
            (
                entry.id,
                seek_position_ms(seconds, 0, entry.track.duration_ms)?,
                p.stopped || p.queue.current != Some(entry.id),
            )
        };
        if start_playback {
            return self.play_inner_at(PlayTarget::Id(id), position_ms).await;
        }
        self.seek_inner(seconds, false).await
    }

    async fn seek_inner(&self, seconds: f64, relative: bool) -> Result<()> {
        let (state, backend, request) = {
            let p = self.player.lock().await;
            (p.playback(), p.backend, p.request)
        };
        let duration = state.entry.as_ref().map_or(0, |e| e.track.duration_ms);
        let ms = seek_position_ms(
            seconds,
            if relative { state.position_ms } else { 0 },
            duration,
        )?;
        match backend {
            Some(Backend::Mpd) => {
                let local = self.local_audio.read().await.clone();
                if let Some(local) = local {
                    local.seek(ms).await?;
                }
            }
            Some(Backend::Spotify) => {
                let soloist = self.soloist.read().await.clone();
                if let Some(n) = soloist {
                    n.seek(ms.min(u32::MAX as u64) as u32).await?;
                }
            }
            // A paused replacement has no backend until resume. Keep its seek
            // position without sending commands to the previously used player.
            None => {}
        }
        let mut p = self.player.lock().await;
        if p.backend == backend
            && p.request == request
            && p.queue.current == state.entry.as_ref().map(|entry| entry.id)
        {
            p.position_ms = ms;
            p.last_tick = Instant::now();
        }
        drop(p);
        self.changed(vec!["player"]);
        Ok(())
    }
    /// Show the volume MPD would start with until a player in use reports one,
    /// unless the previous run used Spotify. Returns whether a volume is known.
    pub async fn seed_volume(&self) -> bool {
        let settled = |source| {
            matches!(
                source,
                VolumeSource::Current { .. } | VolumeSource::Restored { mpd: false, .. }
            )
        };
        if self.catalog.demo || settled(self.player.lock().await.volume_source) {
            return true;
        }
        let latest = self.catalog.local.volume().await;
        let mut p = self.player.lock().await;
        if let Some(volume) = latest
            && !settled(p.volume_source)
        {
            if p.volume_source == VolumeSource::Unknown {
                p.volume_source = VolumeSource::Idle;
            }
            let volume = p.start_volume().map_or(volume, |level| level.min(volume));
            if p.volume != volume {
                p.volume = volume;
                drop(p);
                self.changed(vec!["mixer"]);
            }
            return true;
        }
        p.volume_source != VolumeSource::Unknown
    }
    pub async fn volume(&self, value: i64, relative: bool) {
        let _control = self.control.lock().await;
        if relative && !self.seed_volume().await {
            self.player.lock().await.error =
                "Volume is unknown until playback starts; set an exact volume instead".into();
            self.changed(vec!["player"]);
            return;
        }
        let (volume, backend) = {
            let p = self.player.lock().await;
            let volume = value
                .saturating_add(if relative { i64::from(p.volume) } else { 0 })
                .clamp(0, 100) as u8;
            (volume, p.backend)
        };
        let result = if backend == Some(Backend::Mpd) {
            let local = self.local_audio.read().await.clone();
            match local {
                Some(local) => local.volume(volume).await,
                None => Ok(()),
            }
        } else {
            let soloist = self.soloist.read().await.clone();
            match soloist {
                Some(soloist) if soloist.logged_in() => soloist.volume(volume).await,
                _ => Ok(()),
            }
        };
        let mut p = self.player.lock().await;
        p.set_volume(volume, Instant::now());
        if let Err(error) = result {
            p.error = error.to_string();
        }
        drop(p);
        self.changed(vec!["mixer"]);
    }
    pub async fn next(&self, previous: bool) -> Result<()> {
        let _control = self.control.lock().await;
        if !previous {
            self.player.lock().await.skipping = true;
        }
        let result = self.next_inner(previous).await;
        self.player.lock().await.skipping = false;
        self.report_control_result(result).await
    }

    async fn next_inner(&self, previous: bool) -> Result<()> {
        if self.player.lock().await.external {
            // Spotify owns a context started from a phone or restored session.
            // Keep its next/previous controls until the user selects an rspc entry.
            self.soloist().await?.skip(previous).await?;
            return Ok(());
        }
        let (next, old) = {
            let mut p = self.player.lock().await;
            let next = match p.queue.cursor() {
                Some(index) if !previous => p.next_target(index),
                // Nothing was selected yet, so begin with the first song.
                None if !previous => p.queue.entries.first().map(|_| PlayTarget::Position(0)),
                cursor => Some(p.previous_target(cursor.unwrap_or(0))),
            };
            (next, p.queue.current)
        };
        if let Some(target) = next {
            self.play_inner(target).await?;
        } else {
            self.stop_inner().await;
            self.gx_dry(true);
        }
        if !previous {
            self.finish_transition(old, false).await;
        }
        Ok(())
    }

    async fn finish_transition(&self, old: Option<u32>, reset_single: bool) {
        let (consumed, options_changed) = {
            let mut p = self.player.lock().await;
            let was_oneshot = p.queue.consume_oneshot;
            let consumed = (p.stopped || p.queue.current != old) && p.queue.consume_finished(old);
            if reset_single {
                p.single = 0;
            }
            (
                consumed,
                reset_single || was_oneshot != p.queue.consume_oneshot,
            )
        };
        if consumed {
            self.queue_changed().await;
        }
        if options_changed {
            self.mark_dirty();
            self.changed(vec!["options"]);
        }
    }

    pub async fn clear_queue(&self) {
        let _control = self.control.lock().await;
        self.gx_abandon();
        self.stop_inner().await;
        {
            let mut player = self.player.lock().await;
            player.queue.entries.clear();
            player.queue.current = None;
            player.queue.changed();
        }
        self.queue_changed().await;
    }

    pub async fn edit_queue<T>(&self, edit: impl FnOnce(&mut Queue) -> Result<T>) -> Result<T> {
        let _control = self.control.lock().await;
        let (value, replaced, replacement, paused) = {
            let mut p = self.player.lock().await;
            let old = p.queue.current;
            let value = edit(&mut p.queue)?;
            let selected = old != p.queue.current;
            if selected {
                self.changed(vec!["player"]);
            }
            // Editing a stopped queue must not start anything.
            let replaced = selected && !p.stopped;
            let replacement = if replaced {
                let target = p.replacement();
                p.queue.current = target
                    .as_ref()
                    .and_then(|target| target.index(&p.queue).ok())
                    .map(|index| p.queue.entries[index].id);
                target
            } else {
                None
            };
            (
                value,
                replaced,
                replacement,
                !p.playing && p.loading.is_none(),
            )
        };
        let transition = if replaced {
            match replacement {
                Some(_) if paused => {
                    // Selecting a replacement must not briefly start audio.
                    // Resume will load it and apply any seek made while paused.
                    self.stop_inner().await;
                    self.player.lock().await.stopped = false;
                    self.changed(vec!["player"]);
                    Ok(())
                }
                Some(target) => self.play_inner(target).await,
                None => {
                    self.stop_inner().await;
                    self.gx_dry(true);
                    Ok(())
                }
            }
        } else {
            Ok(())
        };
        if let Err(error) = &transition {
            self.fail_inner(format!("{error:#}")).await;
        }
        // Persist edits even when the replacement track cannot start.
        self.queue_changed().await;
        transition?;
        Ok(value)
    }
    pub async fn queue_changed(&self) {
        self.sync_pending().await;
        self.mark_dirty();
        self.changed(vec!["playlist"]);
    }
    async fn finish_queue(&self) -> Result<()> {
        let (single, repeat, index, current) = {
            let p = self.player.lock().await;
            (
                p.single,
                p.repeat,
                p.queue.cursor().unwrap_or(0),
                p.queue.current,
            )
        };
        if single != 0 {
            if repeat {
                self.play_inner(PlayTarget::Position(index)).await?;
            } else {
                self.stop_inner().await;
                self.finish_transition(current, single == 2).await;
            }
        } else {
            self.next_inner(false).await?;
        }
        Ok(())
    }
    pub async fn audio_event(&self, backend: Backend, epoch: u64, event: AudioEvent) -> Result<()> {
        if let AudioEvent::LibraryChanged { files } = event {
            self.changed(if files {
                vec!["database", "stored_playlist", "update"]
            } else {
                vec!["stored_playlist"]
            });
            return Ok(());
        }
        if backend == Backend::Spotify && self.soloist_epoch.load(Ordering::Relaxed) != epoch {
            return Ok(());
        }
        if matches!(event, AudioEvent::Inactive) {
            let player = self.player.lock().await;
            if player.stopped || player.loading.is_some() || player.backend == Some(Backend::Mpd) {
                return Ok(());
            }
        }
        let _control = if matches!(
            event,
            AudioEvent::Ended { .. }
                | AudioEvent::Error(_)
                | AudioEvent::ConnectionLost(_)
                | AudioEvent::Inactive
        ) || backend == Backend::Spotify
            && matches!(event, AudioEvent::ExternalState { playing: true, .. })
        {
            Some(self.control.lock().await)
        } else {
            None
        };
        // Check after acquiring control: a replacement player may have started
        // while this event was waiting behind another transition.
        if backend == Backend::Spotify && self.soloist_epoch.load(Ordering::Relaxed) != epoch {
            return Ok(());
        }
        let mut p = self.player.lock().await;
        if backend == Backend::Mpd && (p.backend != Some(Backend::Mpd) || p.request != Some(epoch))
        {
            return Ok(());
        }
        if backend == Backend::Spotify && p.backend == Some(Backend::Mpd) {
            if matches!(event, AudioEvent::ExternalState { playing: true, .. }) {
                drop(p);
                if !self
                    .soloist
                    .read()
                    .await
                    .as_ref()
                    .is_some_and(|n| n.is_playing())
                {
                    return Ok(());
                }
                if let Some(local) = self.local_audio.read().await.as_ref() {
                    local.stop().await?;
                }
                p = self.player.lock().await;
            } else {
                return Ok(());
            }
        }
        match event {
            AudioEvent::Metadata { request, track } if p.request == Some(request) => {
                let Some(index) = p.queue.cursor() else {
                    return Ok(());
                };
                if p.queue.entries[index].track.uri == track.uri
                    && p.queue.entries[index].track != track
                {
                    p.queue.entries[index].track = track.clone();
                    p.queue.changed();
                    drop(p);
                    self.catalog.remember(vec![track]).await;
                    self.mark_dirty();
                    self.changed(vec!["playlist", "player"]);
                }
            }
            AudioEvent::ExternalState {
                track,
                position,
                playing,
                stopped,
            } if p.loading.is_none() => {
                let index = p
                    .queue
                    .cursor()
                    .filter(|&i| p.queue.entries[i].track.uri == track.uri)
                    .or_else(|| {
                        p.queue
                            .entries
                            .iter()
                            .position(|e| e.track.uri == track.uri)
                    });
                let (index, added) = match index {
                    Some(i) => (i, false),
                    // The queue was cleared since.
                    None if p.stopped && !playing && p.dismissed == track.uri => return Ok(()),
                    None => {
                        let end = p.queue.entries.len();
                        p.queue.add(vec![track.clone()], end)?;
                        (end, true)
                    }
                };
                let mut queue_changed = added;
                // Keep richer catalog tags and duplicate entry IDs when possible.
                let entry = &mut p.queue.entries[index];
                if track.duration_ms > 0 && entry.track.duration_ms != track.duration_ms {
                    entry.track.duration_ms = track.duration_ms;
                    queue_changed = true;
                }
                let entry = entry.clone();
                let selected = p.queue.current != Some(entry.id);
                let first = !p.external || selected;
                let left = if selected { p.leaving() } else { None };
                p.queue.current = Some(entry.id);
                p.request = None;
                p.external = true;
                p.backend = Some(Backend::Spotify);
                p.pending_ids.clear();
                p.stopped = stopped;
                p.playing = playing && !stopped;
                p.position_ms = position;
                p.last_tick = Instant::now();
                p.error.clear();
                if queue_changed && !added {
                    p.queue.changed();
                }
                drop(p);
                self.record_listening(left);
                self.catalog.remember(vec![entry.track.clone()]).await;
                if first && playing && !self.catalog.demo {
                    Self::record_play(entry.track);
                }
                if selected || queue_changed {
                    self.mark_dirty();
                }
                let mut subs = vec!["player"];
                if queue_changed {
                    subs.push("playlist");
                }
                self.changed(subs);
            }
            AudioEvent::Authenticated => {
                p.error.clear();
                drop(p);
                self.changed(vec!["player"]);
            }
            AudioEvent::State {
                request,
                position,
                playing,
            } if p.request == Some(request) => {
                let first = playing && p.loading.is_some();
                p.position_ms = position;
                p.last_tick = Instant::now();
                p.playing = playing;
                if playing
                    && let Some(start) = p.loading.take()
                    && backend == Backend::Spotify
                {
                    p.last_spotify_start = Some((p.setup_time, start.elapsed()));
                }
                let track = if first {
                    p.queue
                        .cursor()
                        .and_then(|i| p.queue.entries.get(i))
                        .map(|e| e.track.clone())
                } else {
                    None
                };
                drop(p);
                if let Some(track) = track.filter(|_| !self.catalog.demo) {
                    Self::record_play(track);
                }
                self.changed(vec!["player"]);
            }
            AudioEvent::Position { request, position }
                if p.request == Some(request) || (request == 0 && p.external && !p.stopped) =>
            {
                p.position_ms = position;
                p.last_tick = Instant::now();
            }
            AudioEvent::Ended { request }
                if p.request == Some(request) && !p.stopped && p.loading.is_none() =>
            {
                drop(p);
                if let Err(error) = self.finish_queue().await {
                    self.fail_inner(format!("{error:#}")).await;
                    return Err(error);
                }
            }
            AudioEvent::ConnectionLost(mut error) if backend == Backend::Mpd => {
                let state = p.playback();
                let Some(entry) = state.entry else {
                    return Ok(());
                };
                // A restart must not look like the end of a song or discard
                // its position. Paused tracks stay paused until resumed.
                p.position_ms = state.position_ms;
                p.last_tick = Instant::now();
                p.playing = false;
                p.stopped = false;
                p.backend = None;
                p.request = None;
                p.loading = None;
                drop(p);
                if state.playing {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    for attempt in 0..4 {
                        if Instant::now() >= deadline {
                            break;
                        }
                        if attempt > 0 {
                            tokio::time::sleep(Duration::from_millis(250 << (attempt - 1))).await;
                        }
                        match self
                            .play_inner_at(PlayTarget::Id(entry.id), state.position_ms)
                            .await
                        {
                            Ok(()) => return Ok(()),
                            Err(latest) => error = format!("{latest:#}"),
                        }
                    }
                } else {
                    // Retain the paused selection in the engine, but release
                    // dead MPD resources so switching to Spotify stays usable.
                    let local = self.local_audio.write().await.take();
                    if let Some(local) = local {
                        local.shutdown().await;
                    }
                }
                let mut p = self.player.lock().await;
                p.queue.current = Some(entry.id);
                p.position_ms = state.position_ms;
                p.last_tick = Instant::now();
                p.playing = false;
                p.stopped = false;
                p.backend = None;
                p.request = None;
                p.loading = None;
                p.error = if state.playing {
                    format!(
                        "Local MPD could not reconnect; playback is paused at its last position. Resume to retry. {error}"
                    )
                } else {
                    String::new()
                };
                drop(p);
                self.changed(vec!["player"]);
            }
            AudioEvent::Error(error) => {
                let playback = p.playback();
                drop(p);
                let died = backend == Backend::Spotify && playback.playing && {
                    let soloist = self.soloist.read().await;
                    soloist.as_ref().is_some_and(|n| n.invalid())
                };
                if let Some(entry) = playback.entry.filter(|_| died) {
                    // That is not the fault of the song.
                    self.gx_interrupted(entry.id, playback.position_ms);
                }
                self.fail_inner(format!(
                    "{}: {error}",
                    if backend == Backend::Spotify {
                        "Soloist"
                    } else {
                        "MPD"
                    }
                ))
                .await;
                if backend != Backend::Spotify {
                    return Ok(());
                }
                // A new player may be starting without the control lock.
                let _setup = self.soloist_init.lock().await;
                let dead = self.soloist.write().await.take_if(|n| n.invalid());
                if let Some(dead) = dead {
                    dead.shutdown().await;
                }
            }
            AudioEvent::Inactive if p.loading.is_none() => {
                p.stopped = true;
                p.playing = false;
                p.loading = None;
                p.request = None;
                p.external = false;
                p.backend = None;
                drop(p);
                self.changed(vec!["player"]);
            }
            AudioEvent::Volume { value, observed_at } => {
                let changed = p.volume != value;
                match p.volume_source {
                    VolumeSource::Current { at, .. } if observed_at < at => return Ok(()),
                    _ if p.backend == Some(backend) => p.set_volume(value, observed_at),
                    // Soloist reports its own level as soon as it connects.
                    VolumeSource::Unknown | VolumeSource::Idle => {
                        p.volume = value;
                        p.volume_source = VolumeSource::Idle;
                    }
                    _ => return Ok(()),
                }
                if changed {
                    drop(p);
                    self.changed(vec!["mixer"]);
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn record_listening(&self, left: Option<(crate::model::TrackInfo, u64, bool)>) {
        if let Some((track, ms, skipped)) = left {
            self.gx.listened(&track, ms, skipped);
        }
    }
    fn record_play(track: crate::model::TrackInfo) {
        tokio::task::spawn_blocking(move || crate::spotify::record(&track));
    }
    /// Status includes the catalog's notice, so tell listeners when it changes.
    fn announce_notice(&self) {
        let notice = self.catalog.notice();
        let mut announced = self.announced_notice.lock().unwrap();
        if *announced != notice {
            *announced = notice;
            self.changed(vec!["player"]);
        }
    }
    pub async fn tick(&self) -> Result<()> {
        self.announce_notice();
        let crossfade = self.crossfade();
        match self.catalog.reload_settings().await {
            Ok(true) => self.changed(vec!["stored_playlist"]),
            Err(error) => log::warn!("{error:#}"),
            _ => {}
        }
        if self.crossfade() != crossfade {
            self.changed(vec!["options"]);
        }
        self.gx.configure(self.catalog.settings.lock().unwrap().gx);
        if self.catalog.demo {
            let _control = self.control.lock().await;
            let s = self.playback().await;
            if s.playing
                && s.entry
                    .is_some_and(|e| s.position_ms >= e.track.duration_ms)
                && let Err(error) = self.finish_queue().await
            {
                self.fail_inner(format!("{error:#}")).await;
                return Err(error);
            }
        } else {
            let _control = self.control.lock().await;
            let loading = self.player.lock().await.loading;
            if loading.is_some_and(|at| at.elapsed() > START_TIMEOUT) {
                self.fail_inner(format!(
                    "Audio did not start within {} seconds. Check rspc doctor; retry play to reconnect.",
                    START_TIMEOUT.as_secs()
                ))
                .await;
            } else if loading.is_some() {
                let soloist = self.soloist.read().await.clone();
                if let Some(soloist) = soloist
                    && let Err(error) = soloist.ask_again().await
                {
                    log::debug!("asking for a song again: {error:#}");
                }
            }
        }
        Ok(())
    }
    pub async fn shutdown_audio(&self) {
        let local = self.local_audio.write().await.take();
        if let Some(local) = local {
            local.shutdown().await;
        }
        let soloist = self.soloist.write().await.take();
        if let Some(soloist) = soloist {
            soloist.shutdown().await;
        }
    }
    pub fn watch_local(&self) {
        self.catalog.local.watch(self.tx.clone());
    }
    pub async fn diagnostics(&self) -> String {
        let library_api = crate::spotify::official::description().await;
        let p = self.player.lock().await;
        let loading = p.loading.is_some();
        let error = super::protocol::clean(&p.error);
        let active = match p.backend {
            Some(Backend::Spotify) => "spotify",
            Some(Backend::Mpd) => "mpd",
            None => "none",
        };
        let queue_control = if p.external { "spotify" } else { "rspc" };
        let catalog_auth = crate::spotify::connection::description();
        let request = p.request.unwrap_or(0);
        let timing = p
            .last_spotify_start
            .map_or_else(String::new, |(setup, load)| {
                format!(
                    "last_spotify_setup_ms: {}\nlast_spotify_load_ms: {}\n",
                    setup.as_millis(),
                    load.as_millis()
                )
            });
        drop(p);
        let n = self.soloist.read().await;
        let detail = n
            .as_ref()
            .map(|n| n.diagnostics())
            .unwrap_or_else(|| "audio_engine: soloist\nlogged_in: 0\n".into());
        let local = self
            .local_audio
            .read()
            .await
            .as_ref()
            .map(|p| p.diagnostics())
            .unwrap_or_else(|| "mpd_connected: 0\n".into());
        let requests = crate::spotify::client::diagnostics();
        let gx = self.gx.diagnostics();
        format!(
            "engine: rspc\nactive_source: {active}\nqueue_control: {queue_control}\ncatalog_auth: {catalog_auth}\nlibrary_api: {library_api}\nplayer_request: {request}\nloading: {}\n{timing}{}{local}{requests}{gx}error: {error}\n",
            u8::from(loading),
            detail
        )
    }
}

#[cfg(test)]
mod tests;
