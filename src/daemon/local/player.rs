//! Single-track MPD playback controller on the `rspc` partition.
use super::{
    PARTITION, Settings, quote,
    wire::{
        Wire, disconnected, fields, mixer_unavailable, not_seekable, output_missing, outputs,
        status_volume, tracks,
    },
};
use crate::fields::Fields;
use crate::paths::read_json_or_default;
use crate::playback::{AudioEvent, AudioUpdate, Backend};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, mpsc, watch};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Lease {
    pub(super) name: String,
    pub(super) origin: String,
    pub(super) enabled: bool,
    pub(super) volume: Option<u8>,
}
pub(super) struct PlayerState {
    pub(super) wire: Wire,
    pub(super) lease: Option<Lease>,
    pub(super) current: Option<String>,
    pub(super) observed: bool,
    pub(super) ended: bool,
}
pub struct Player {
    pub(super) settings: Settings,
    pub(super) state: Mutex<PlayerState>,
    pub(super) generation: AtomicU64,
    pub(super) closed: AtomicBool,
    pub(super) tx: mpsc::UnboundedSender<AudioUpdate>,
    pub(super) done: watch::Sender<bool>,
    pub(super) lease_path: PathBuf,
    /// Bitrate and format of what plays, as fields of a status reply.
    pub(super) format: parking_lot::Mutex<String>,
    /// Currently leased MPD output name, if borrowed from another partition.
    pub(super) leased_output: parking_lot::Mutex<Option<String>>,
}
impl Player {
    /// Return a leased output left behind by an earlier crashed daemon.
    pub async fn recover_stale_lease(settings: Settings) {
        if settings.address.is_empty() {
            return;
        }
        let lease_path = crate::paths::state().join("mpd-output-lease.json");
        let lease: Option<Lease> = read_json_or_default(&lease_path);
        let Some(lease) = lease else {
            return;
        };
        let Ok(mut wire) = Wire::open(&settings).await else {
            return;
        };
        if let Err(error) = Self::return_output(&mut wire, &lease).await {
            log::warn!("recovering stale MPD output lease: {error:#}");
            return;
        }
        if let Err(error) = tokio::fs::remove_file(&lease_path).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("removing {}: {error}", lease_path.display());
        }
    }

    pub async fn connect(
        settings: Settings,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Arc<Self>> {
        let mut wire = Wire::open(&settings).await?;
        if !wire.has_player_partition().await? {
            wire.command(&format!("newpartition {}", quote(PARTITION)?))
                .await?;
        }
        wire.enter(PARTITION).await?;
        let mut monitor = Wire::open_player(&settings).await?;
        let lease_path = crate::paths::state().join("mpd-output-lease.json");
        let lease: Option<Lease> = read_json_or_default(&lease_path);
        let leased_name = lease.as_ref().map(|l| l.name.clone());
        let (done, _) = watch::channel(false);
        let player = Arc::new(Self {
            settings,
            state: Mutex::new(PlayerState {
                wire,
                lease,
                current: None,
                observed: false,
                ended: false,
            }),
            generation: AtomicU64::new(0),
            format: parking_lot::Mutex::default(),
            leased_output: parking_lot::Mutex::new(leased_name),
            closed: AtomicBool::new(false),
            tx,
            done,
            lease_path,
        });
        let weak = Arc::downgrade(&player);
        let mut stop = player.done.subscribe();
        tokio::spawn(async move {
            loop {
                // idle has no timeout: MPD pushes state changes. Progress is
                // interpolated by Engine between these anchors.
                let result = async {
                    monitor.stream.write_all(b"idle player mixer\n").await?;
                    monitor.stream.flush().await?;
                    monitor.response().await
                };
                let reply = tokio::select! {
                    _ = stop.changed() => break,
                    reply = result => reply,
                };
                let Some(player) = weak.upgrade() else { break };
                let result = match reply {
                    // The idle connection and command connection have separate
                    // lifetimes. Reattach the watcher before interrupting audio.
                    Err(error) if disconnected(&error) => {
                        let connection = tokio::select! {
                            _ = stop.changed() => break,
                            connection = Wire::open_player(&player.settings) => connection,
                        };
                        match connection {
                            Ok(wire) => {
                                monitor = wire;
                                player.observe().await
                            }
                            Err(_) => Err(error),
                        }
                    }
                    Err(error) => Err(error),
                    Ok(_) => player.observe().await,
                };
                if let Err(error) = result {
                    player.closed.store(true, Ordering::Relaxed);
                    player.emit(
                        player.generation.load(Ordering::Relaxed),
                        if disconnected(&error) {
                            AudioEvent::ConnectionLost(error.to_string())
                        } else {
                            AudioEvent::Error(error.to_string())
                        },
                    );
                    break;
                }
            }
        });
        Ok(player)
    }
    pub(super) fn emit(&self, epoch: u64, event: AudioEvent) {
        let _ = self.tx.send(AudioUpdate {
            backend: Backend::Mpd,
            epoch,
            event,
        });
    }
    pub fn invalid(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
    pub(super) async fn ensure_connected(&self, p: &mut PlayerState) -> Result<()> {
        match p.wire.command("ping").await {
            Err(error) if disconnected(&error) => {
                p.wire = Wire::open_player(&self.settings).await?;
                Ok(())
            }
            result => result.map(|_| ()),
        }
    }
    /// Move an output into the wire's current partition. This is a no-op when
    /// it is already there. Returns false if MPD no longer has the output.
    ///
    /// Ownership cannot be read from `outputs`: MPD 0.24 reports an output held
    /// by another partition as a "dummy", but 0.25 reports its real plugin.
    pub(super) async fn move_output(wire: &mut Wire, name: &str) -> Result<bool> {
        match wire.command(&format!("moveoutput {}", quote(name)?)).await {
            Ok(_) => Ok(true),
            Err(error) if output_missing(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }
    /// Move an output into rspc's partition and switch it on.
    pub(super) async fn take_output(wire: &mut Wire, name: &str) -> Result<bool> {
        wire.enter(PARTITION).await?;
        if !Self::move_output(wire, name).await? {
            return Ok(false);
        }
        let reply = wire.command("outputs").await?;
        let id = outputs(&reply)
            .into_iter()
            .find(|output| output.get("outputname").is_some_and(|other| other == name))
            .and_then(|mut output| output.remove("outputid"))
            .context("MPD's output is gone")?;
        wire.command(&format!("enableoutput {id}")).await?;
        Ok(true)
    }
    pub(super) async fn forget_lease(&self, p: &mut PlayerState) {
        p.lease = None;
        *self.leased_output.lock() = None;
        if let Err(error) = tokio::fs::remove_file(&self.lease_path).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("removing {}: {error}", self.lease_path.display());
        }
    }
    pub(super) async fn claim(&self, p: &mut PlayerState) -> Result<()> {
        if !self.settings.takeover_output {
            // Never touch MPD's `default` partition: rely on an output already
            // assigned to the `rspc` partition.
            p.wire.enter(PARTITION).await?;
            let reply = p.wire.command("outputs").await?;
            let wanted = &self.settings.output;
            let output = outputs(&reply)
                .into_iter()
                .find(|r| {
                    r.get("plugin").is_none_or(|p| p != "dummy")
                        && match wanted {
                            Some(name) => r.get("outputname") == Some(name),
                            None => r.get("outputenabled").is_some_and(|v| v == "1"),
                        }
                })
                .context(
                    "No usable MPD output in the `rspc` partition while `mpd.takeover_output` is false",
                )?;
            if let Some(id) = output.get("outputid")
                && output.get("outputenabled").is_some_and(|v| v != "1")
            {
                p.wire.command(&format!("enableoutput {id}")).await?;
            }
            return Ok(());
        }
        if let Some(lease) = p.lease.clone() {
            // A saved lease can survive a crash or an MPD restart. Reclaim
            // the recorded output if it has returned to the default partition.
            if Self::take_output(&mut p.wire, &lease.name).await? {
                return Ok(());
            }
            log::warn!(
                "MPD output {:?} no longer exists; selecting another output",
                lease.name
            );
            self.forget_lease(p).await;
        }
        p.wire.enter("default").await?;
        let status = fields(&p.wire.command("status").await?);
        let reply = p.wire.command("outputs").await?;
        let wanted = &self.settings.output;
        let output = outputs(&reply)
            .into_iter()
            .find(|r| {
                r.get("plugin").is_none_or(|p| p != "dummy")
                    && match wanted {
                        Some(name) => r.get("outputname") == Some(name),
                        None => r.get("outputenabled").is_some_and(|v| v == "1"),
                    }
            })
            .context("There is no enabled MPD output in the `default` partition. Enable one or check mpd.output in rspc's config")?;
        let lease = Lease {
            name: output
                .get("outputname")
                .context("MPD output has no name")?
                .clone(),
            origin: "default".into(),
            enabled: output.get("outputenabled").is_some_and(|v| v == "1"),
            volume: status_volume(&status),
        };
        if status.get("state").is_some_and(|s| s == "play") {
            p.wire.command("pause 1").await?;
        }
        let bytes = serde_json::to_vec(&lease)?;
        let path = self.lease_path.clone();
        tokio::task::spawn_blocking(move || crate::paths::write_private_file_atomic(&path, &bytes))
            .await??;
        let name = lease.name.clone();
        p.lease = Some(lease);
        *self.leased_output.lock() = Some(name.clone());
        ensure!(
            Self::take_output(&mut p.wire, &name).await?,
            "MPD could not hand its output to rspc"
        );
        Ok(())
    }
    /// Start a track. Without a requested volume, MPD keeps its own.
    pub async fn load(
        &self,
        uri: &str,
        request: u64,
        volume: Option<u8>,
        position_ms: u64,
    ) -> Result<()> {
        let mut p = self.state.lock().await;
        let result = match self
            .load_inner(&mut p, uri, request, volume, position_ms)
            .await
        {
            Err(error) if disconnected(&error) => {
                // The owned partition is rebuilt from scratch, so replaying
                // this whole transaction cannot append a duplicate queue item.
                self.load_inner(&mut p, uri, request, volume, position_ms)
                    .await
            }
            result => result,
        };
        drop(p);
        result?;
        self.observe().await
    }
    pub(super) async fn load_inner(
        &self,
        p: &mut PlayerState,
        uri: &str,
        request: u64,
        volume: Option<u8>,
        position_ms: u64,
    ) -> Result<()> {
        let file = uri.strip_prefix("mpd:").context("expected an MPD URI")?;
        self.ensure_connected(p).await?;
        // Some hardware mixers do not send idle mixer events for changes
        // made through the desktop. Read their live volume before stop closes
        // the mixer, rather than reapplying the engine's last observed value.
        let volume = if p.current.is_some() {
            status_volume(&fields(&p.wire.command("status").await?))
        } else {
            volume
        };
        self.claim(p).await?;
        let setup = [
            "stop".to_string(),
            "clear".into(),
            "repeat 0".into(),
            "random 0".into(),
            "single 1".into(),
            "consume 0".into(),
            format!("addid {}", quote(file)?),
        ];
        p.wire.command_list(&setup).await?;
        // At natural track end a hardware mixer may already be closed. Leave
        // its volume alone when status has no value; the engine's cached value
        // can predate a desktop volume change.
        let deferred_volume = if let Some(volume) = volume {
            match p.wire.volume(volume, false).await {
                Ok(()) => None,
                Err(error) if mixer_unavailable(&error) => Some(volume),
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        // Start at the requested offset in one command. Starting at zero
        // then seeking can race decoder startup for short files on MPD.
        let start = if position_ms == 0 {
            "play 0".into()
        } else {
            format!("seek 0 {:.3}", position_ms as f64 / 1000.0)
        };
        p.wire.command(&start).await?;
        if let Some(volume) = deferred_volume {
            p.wire.volume(volume, true).await?;
        }
        if let Some(volume) = volume {
            p.wire.confirm_start_volume(volume).await?;
        }
        self.generation.store(request, Ordering::Relaxed);
        p.current = Some(format!("mpd:{file}"));
        p.observed = false;
        p.ended = false;
        Ok(())
    }
    pub(super) async fn observe(&self) -> Result<()> {
        let mut p = self.state.lock().await;
        let request = self.generation.load(Ordering::Relaxed);
        if request == 0 || p.current.is_none() {
            return Ok(());
        }
        self.ensure_connected(&mut p).await?;
        let observed_at = Instant::now();
        let status = fields(&p.wire.command("status").await?);
        if let Some(error) = status.get("error").filter(|e| !e.is_empty()) {
            self.emit(request, AudioEvent::Error(error.clone()));
            return Ok(());
        }
        let reply = p.wire.command("currentsong").await?;
        let song = tracks(&reply).into_iter().next();
        if let Some(mut track) = song {
            // MPD shortens the path of a file in its music directory.
            let path = track.tag("RealUri").next().map(|uri| format!("mpd:{uri}"));
            if track.uri != p.current && path != p.current {
                bail!("another MPD client changed what rspc is playing");
            }
            if track.uri != p.current {
                track.uri = p.current.clone();
            }
            self.emit(request, AudioEvent::Metadata { request, track });
        }
        if let Some(value) = status_volume(&status) {
            self.emit(request, AudioEvent::Volume { value, observed_at });
        }
        *self.format.lock() = ["bitrate", "audio"]
            .iter()
            .filter_map(|&name| Some(format!("{name}: {}\n", status.get(name)?)))
            .collect();
        let state = status.get("state").map(String::as_str).unwrap_or("stop");
        let position = status
            .get("elapsed")
            .and_then(|n| n.parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map_or(0, |n| (n * 1000.0) as u64);
        if state == "play" || state == "pause" {
            p.observed = true;
            self.emit(
                request,
                AudioEvent::State {
                    request,
                    position,
                    playing: state == "play",
                },
            );
        } else if p.observed && !p.ended {
            p.ended = true;
            self.emit(request, AudioEvent::Ended { request });
        }
        Ok(())
    }
    /// Empty while no local file plays.
    pub fn format(&self) -> String {
        if self.generation.load(Ordering::Relaxed) == 0 {
            return String::new();
        }
        self.format.lock().clone()
    }
    pub async fn pause(&self, paused: bool) -> Result<()> {
        let mut p = self.state.lock().await;
        self.control(&mut p, if paused { "pause 1" } else { "pause 0" })
            .await?;
        drop(p);
        self.observe().await
    }
    pub async fn seek(&self, position: u64) -> Result<()> {
        let mut p = self.state.lock().await;
        let command = format!("seekcur {:.3}", position as f64 / 1000.0);
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            match self.control(&mut p, &command).await {
                Ok(()) => break,
                Err(error) if not_seekable(&error) && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Err(error) => return Err(error),
            }
        }
        drop(p);
        self.observe().await
    }
    pub async fn volume(&self, volume: u8) -> Result<()> {
        let mut p = self.state.lock().await;
        self.control(&mut p, &format!("setvol {volume}")).await?;
        Ok(())
    }
    pub async fn mixer_volume(&self) -> Option<u8> {
        let mut p = self.state.lock().await;
        p.current.as_ref()?;
        status_volume(&fields(&p.wire.command("status").await.ok()?))
    }
    pub(super) async fn control(&self, p: &mut PlayerState, command: &str) -> Result<()> {
        self.ensure_connected(p).await?;
        match p.wire.command(command).await {
            Err(error) if disconnected(&error) => {
                self.ensure_connected(p).await?;
                p.wire.command(command).await?;
                Ok(())
            }
            result => result.map(|_| ()),
        }
    }
    pub async fn stop(&self) -> Result<()> {
        let mut p = self.state.lock().await;
        self.generation.store(0, Ordering::Relaxed);
        let needs_stop = p.current.take().is_some() || p.lease.is_some();
        p.observed = false;
        p.ended = true;
        // A previously released local player must not make Spotify playback
        // depend on an idle MPD connection that is no longer needed.
        if !needs_stop {
            return Ok(());
        }
        match self.stop_inner(&mut p).await {
            Err(error) if disconnected(&error) => {
                p.wire = Wire::open(&self.settings)
                    .await
                    .context("MPD does not answer, so its music could not be stopped")?;
                // Cleanup is idempotent: check output ownership again in case
                // the first attempt moved it before the connection was lost.
                self.stop_inner(&mut p).await
            }
            result => result,
        }
    }
    async fn return_output(wire: &mut Wire, lease: &Lease) -> Result<()> {
        wire.enter(&lease.origin).await?;
        if Self::move_output(wire, &lease.name).await? {
            let reply = wire.command("outputs").await?;
            let output = outputs(&reply)
                .into_iter()
                .find(|o| o.get("outputname") == Some(&lease.name))
                .context("MPD could not take its output back")?;
            if !lease.enabled
                && let Some(id) = output.get("outputid")
            {
                wire.command(&format!("disableoutput {id}")).await?;
            }
            if let Some(volume) = lease.volume
                && let Err(error) = wire.command(&format!("setvol {volume}")).await
                && !mixer_unavailable(&error)
            {
                return Err(error);
            }
        } else {
            // There is nothing left to return. Keeping the lease would block
            // both players until its file was deleted by hand.
            log::warn!("MPD output {:?} no longer exists", lease.name);
        }
        Ok(())
    }
    pub(super) async fn release(&self, p: &mut PlayerState, lease: &Lease) -> Result<()> {
        Self::return_output(&mut p.wire, lease).await?;
        self.forget_lease(p).await;
        Ok(())
    }
    pub(super) async fn stop_inner(&self, p: &mut PlayerState) -> Result<()> {
        let exists = p.wire.has_player_partition().await?;
        if exists {
            p.wire.enter(PARTITION).await?;
            p.wire.command("stop").await?;
        }
        if let Some(lease) = p.lease.clone() {
            self.release(p, &lease).await?;
        }
        if exists {
            p.wire.enter(PARTITION).await?;
        }
        Ok(())
    }
    pub async fn shutdown(&self) {
        if let Err(error) = self.stop().await {
            log::warn!("returning the MPD output: {error:#}");
        }
        self.done.send_replace(true);
    }
    pub fn diagnostics(&self, fields: &mut Fields) {
        fields.add("mpd_connected", u8::from(!self.invalid()));
        fields.add("mpd_partition", PARTITION);
        let leased = self.leased_output.lock().clone();
        fields.add("mpd_output_leased", u8::from(leased.is_some()));
        if let Some(name) = leased {
            fields.add("mpd_output_name", name);
        }
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        self.done.send_replace(true);
    }
}
