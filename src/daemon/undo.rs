//! Undo and redo for the queue and for playlists.
use super::{Subsystem, catalog::PlaylistEdit, engine::Engine, queue::Entry};
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, HashSet};

const MAX_STEPS: usize = 200;

/// Edits of playlists by name, in the order in which to make them. With a removal come
/// the songs that have to be there, because the playlist can change elsewhere.
type PlaylistEdits = Vec<(String, PlaylistEdit, Vec<String>)>;

struct Steps<T> {
    past: Vec<T>,
    future: Vec<T>,
}
impl<T> Default for Steps<T> {
    fn default() -> Self {
        Self {
            past: Vec::new(),
            future: Vec::new(),
        }
    }
}
impl<T> Steps<T> {
    fn add(&mut self, step: T) {
        self.future.clear();
        self.past.push(step);
        if self.past.len() > MAX_STEPS {
            self.past.remove(0);
        }
    }
    fn pop(&mut self, back: bool) -> Result<T> {
        let steps = if back {
            &mut self.past
        } else {
            &mut self.future
        };
        let what = if back { "undo" } else { "redo" };
        steps.pop().with_context(|| format!("Nothing to {what}"))
    }
    /// Keep a step that was undone or made again for the other direction.
    fn push(&mut self, back: bool, step: T) {
        if back {
            self.future.push(step);
        } else {
            self.past.push(step);
        }
    }
}

/// The IDs in the queue before and after a change.
struct QueueStep {
    before: Vec<u32>,
    after: Vec<u32>,
    /// The song that played before it.
    current: Option<u32>,
}

#[derive(Default)]
pub struct Undo {
    queue: Steps<QueueStep>,
    /// Songs that a step may bring back, by ID.
    gone: HashMap<u32, Entry>,
    playlists: Steps<PlaylistEdits>,
}

/// Playlist inverses gathered during one command or command list on a connection.
#[derive(Default)]
pub struct PlaylistBatch {
    inverse: PlaylistEdits,
    deleted: Vec<String>,
    changed: bool,
}

pub struct QueueBefore {
    entries: Vec<Entry>,
    current: Option<u32>,
}

fn ids(entries: &[Entry]) -> Vec<u32> {
    entries.iter().map(|entry| entry.id).collect()
}

impl Engine {
    /// Forget playlist undo history, e.g. when switching Spotify accounts.
    pub async fn clear_playlist_undo(&self) {
        let _lock = self.playlist_undo.lock().await;
        self.undo.lock().playlists = Steps::default();
    }

    /// The queue before commands that may change it.
    pub async fn before_edits(&self, commands: &[String]) -> Option<QueueBefore> {
        const EDITS: [&str; 8] = [
            "add",
            "clear",
            "delete",
            "deleteid",
            "move",
            "moveid",
            "shuffle",
            "rspc_gx_play",
        ];
        let edits = |command: &String| {
            let name = super::protocol::words(command)
                .ok()
                .and_then(|words| words.into_iter().next());
            name.as_deref().is_some_and(|name| EDITS.contains(&name))
        };
        if !commands.iter().any(edits) {
            return None;
        }
        let queue = &self.player.lock().await.queue;
        Some(QueueBefore {
            entries: queue.entries.clone(),
            current: queue.current,
        })
    }

    /// Remember what these commands have changed as one step.
    pub async fn after_edits(&self, before: Option<QueueBefore>, mut batch: PlaylistBatch) {
        if batch.changed {
            self.changed([Subsystem::StoredPlaylist]);
        }
        if !batch.deleted.is_empty() || !batch.inverse.is_empty() {
            let _playlist_lock = self.playlist_undo.lock().await;
            let mut undo = self.undo.lock();
            if !batch.deleted.is_empty() {
                // Follow rename chains in any direction so edits from before/after renames
                // are all pruned.
                let mut deleted: HashSet<String> = batch.deleted.iter().cloned().collect();
                loop {
                    let before_len = deleted.len();
                    for step in batch
                        .inverse
                        .iter()
                        .map(std::slice::from_ref)
                        .chain(undo.playlists.past.iter().map(Vec::as_slice))
                        .chain(undo.playlists.future.iter().map(Vec::as_slice))
                    {
                        for (name, edit, _) in step {
                            if let PlaylistEdit::Rename(old) = edit
                                && deleted.contains(name)
                            {
                                deleted.insert(old.clone());
                            }
                        }
                    }
                    if deleted.len() == before_len {
                        break;
                    }
                }
                let touches = |edits: &PlaylistEdits| {
                    edits.iter().any(|(name, edit, _)| {
                        deleted.contains(name)
                            || matches!(edit, PlaylistEdit::Rename(old) if deleted.contains(old))
                    })
                };
                undo.playlists.past.retain(|edits| !touches(edits));
                undo.playlists.future.retain(|edits| !touches(edits));
                batch.inverse.retain(|(name, edit, _)| {
                    !deleted.contains(name)
                        && !matches!(edit, PlaylistEdit::Rename(old) if deleted.contains(old))
                });
            }
            if !batch.inverse.is_empty() {
                undo.playlists.add(batch.inverse);
            }
        }
        let Some(before) = before else { return };
        let _queue_lock = self.queue_undo.lock().await;
        let after = ids(&self.player.lock().await.queue.entries);
        let mut undo = self.undo.lock();
        let step = QueueStep {
            before: ids(&before.entries),
            after,
            current: before.current,
        };
        if step.before == step.after {
            return;
        }
        let left: HashSet<u32> = step.after.iter().copied().collect();
        let gone = before.entries.into_iter();
        let gone = gone.filter(|entry| !left.contains(&entry.id));
        undo.gone.extend(gone.map(|entry| (entry.id, entry)));
        undo.queue.add(step);
        let Undo { queue, gone, .. } = &mut *undo;
        let steps = queue.past.iter().chain(&queue.future);
        let needed: HashSet<u32> = steps
            .flat_map(|step| step.before.iter().chain(&step.after))
            .copied()
            .collect();
        gone.retain(|id, _| needed.contains(id));
    }

    pub async fn step_queue(&self, back: bool) -> Result<()> {
        let _lock = self.queue_undo.lock().await;
        let (step, gone) = {
            let mut undo = self.undo.lock();
            (undo.queue.pop(back)?, undo.gone.clone())
        };
        let (from, to) = if back {
            (&step.after, &step.before)
        } else {
            (&step.before, &step.after)
        };
        let current = step.current.filter(|_| back);
        let mut removed = Vec::new();
        let mut applied = false;
        let restore = |queue: &mut super::queue::Queue| {
            removed = queue.restore(from, to, &gone, current);
            applied = true;
            Ok(())
        };
        let result = self.edit_queue(restore).await;
        let mut undo = self.undo.lock();
        if applied {
            let removed = removed.into_iter().map(|entry| (entry.id, entry));
            undo.gone.extend(removed);
            undo.queue.push(back, step);
        } else {
            undo.queue.push(!back, step);
        }
        result
    }

    /// Make edits in order, and return what undoes them.
    async fn make(&self, edits: PlaylistEdits, inverse: &mut PlaylistEdits) -> Result<()> {
        for (name, edit, expected) in edits {
            if !expected.is_empty()
                && let PlaylistEdit::Remove(range) | PlaylistEdit::Move { songs: range, .. } = &edit
            {
                let songs = self.catalog.playlist_tracks_fresh(&name).await?;
                let songs = songs.get(range.clone()).unwrap_or_default().iter();
                let same = songs
                    .map(|song| song.uri.as_ref())
                    .eq(expected.iter().map(Some));
                ensure!(same, "{name} was changed somewhere else in the meantime");
            }
            let mut before = self.catalog.inverse(&name, &edit).await?;
            self.catalog.edit_playlist(&name, edit).await?;
            before.append(inverse);
            *inverse = before;
        }
        Ok(())
    }

    pub async fn edit_playlist(
        &self,
        name: &str,
        edits: Vec<PlaylistEdit>,
        batch: &mut PlaylistBatch,
    ) -> Result<()> {
        let deleted = edits
            .iter()
            .any(|edit| matches!(edit, PlaylistEdit::Delete));
        let edits = edits
            .into_iter()
            .map(|edit| (name.to_owned(), edit, Vec::new()));
        let mut inverse = PlaylistEdits::new();
        let result = self.make(edits.collect(), &mut inverse).await;
        if result.is_ok() || !inverse.is_empty() {
            batch.changed = true;
        }
        if result.is_ok() && deleted {
            batch.deleted.push(name.to_owned());
        }
        inverse.append(&mut batch.inverse);
        batch.inverse = inverse;
        result
    }

    pub async fn step_playlists(&self, back: bool) -> Result<()> {
        let _lock = self.playlist_undo.lock().await;
        let edits = self.undo.lock().playlists.pop(back)?;
        let mut inverse = PlaylistEdits::new();
        let result = self.make(edits.clone(), &mut inverse).await;
        if !inverse.is_empty() {
            self.changed([Subsystem::StoredPlaylist]);
            self.undo.lock().playlists.push(back, inverse);
        } else if result.is_err() {
            self.undo.lock().playlists.push(!back, edits);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::protocol;
    use tokio::sync::mpsc;

    async fn demo_engine() -> (tempfile::TempDir, std::sync::Arc<Engine>) {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let engine = Engine::demo(dir.path().join("queue.json"), tx)
            .await
            .unwrap();
        (dir, engine)
    }

    #[tokio::test]
    async fn playlist_undo_survives_errors_and_checks_moves() {
        let (_dir, engine) = demo_engine().await;
        protocol::execute(&engine, "save Copy").await.unwrap();
        // Insert track 1 at position 0 (runs Add + Move).
        protocol::execute(&engine, "rspc_playlist_insert Copy 0 spotify:track:demo1")
            .await
            .unwrap();
        // An invalid edit must not wipe the undo history.
        assert!(
            protocol::execute(&engine, "playlistdelete Copy 99")
                .await
                .is_err()
        );
        // Out-of-bounds / overflowing Move must fail cleanly.
        assert!(
            protocol::execute(&engine, "playlistmove Copy 0 18446744073709551615")
                .await
                .is_err()
        );
        assert!(
            protocol::execute(&engine, "playlistmove Copy 0 99")
                .await
                .is_err()
        );
        // Unknown undo target is rejected.
        assert!(protocol::execute(&engine, "rspc_undo bogus").await.is_err());

        // External edit replaces pos 0 so undo Move must reject without scrambling.
        engine
            .catalog
            .edit_playlist("Copy", PlaylistEdit::Remove(0..1))
            .await
            .unwrap();
        let before = engine.catalog.playlist_tracks("Copy").await.unwrap();
        assert!(engine.step_playlists(true).await.is_err());
        let after = engine.catalog.playlist_tracks("Copy").await.unwrap();
        assert_eq!(
            before.iter().map(|t| &t.uri).collect::<Vec<_>>(),
            after.iter().map(|t| &t.uri).collect::<Vec<_>>()
        );
        // The rejected step remains on the stack for retry.
        assert!(!engine.undo.lock().playlists.past.is_empty());

        // Rename then delete must also prune pre-rename steps for that playlist.
        protocol::execute(&engine, "save PreRename").await.unwrap();
        protocol::execute(&engine, "playlistdelete PreRename 0")
            .await
            .unwrap();
        protocol::execute(&engine, "rename PreRename PostRename")
            .await
            .unwrap();
        protocol::execute(&engine, "rm PostRename").await.unwrap();
        assert!(!engine.undo.lock().playlists.past.iter().any(|edits| {
            edits
                .iter()
                .any(|(name, _, _)| name == "PreRename" || name == "PostRename")
        }));

        // Multi-hop undone rename chain in future is also pruned completely on delete.
        protocol::execute(&engine, "save ChainA").await.unwrap();
        protocol::execute(&engine, "rename ChainA ChainB")
            .await
            .unwrap();
        protocol::execute(&engine, "rename ChainB ChainC")
            .await
            .unwrap();
        protocol::execute(&engine, "playlistdelete ChainC 0")
            .await
            .unwrap();
        for _ in 0..3 {
            engine.step_playlists(true).await.unwrap();
        }
        protocol::execute(&engine, "rm ChainA").await.unwrap();
        assert!(engine.undo.lock().playlists.future.is_empty());
    }

    #[tokio::test]
    async fn queue_undo_restores_previous_current_track_after_replace() {
        let (_dir, engine) = demo_engine().await;
        let first_id = engine.player.lock().await.queue.entries[0].id;
        engine.player.lock().await.queue.current = Some(first_id);
        let commands = vec!["clear".to_owned(), "add spotify:track:demo3".to_owned()];
        let before = engine.before_edits(&commands).await;
        for cmd in &commands {
            protocol::execute(&engine, cmd).await.unwrap();
        }
        let new_id = engine.player.lock().await.queue.entries[0].id;
        engine.player.lock().await.queue.current = Some(new_id);
        engine.after_edits(before, PlaylistBatch::default()).await;

        engine.step_queue(true).await.unwrap();
        assert_eq!(engine.player.lock().await.queue.current, Some(first_id));
    }

    #[tokio::test]
    async fn before_edits_tracks_gx_play_and_quoted_commands() {
        let (_dir, engine) = demo_engine().await;
        assert!(
            engine
                .before_edits(&["rspc_gx_play 1 0".to_owned()])
                .await
                .is_some()
        );
        assert!(
            engine
                .before_edits(&["\"delete\" 0".to_owned()])
                .await
                .is_some()
        );
    }
}
