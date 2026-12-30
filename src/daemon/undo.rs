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
    /// What undoes the commands that run now.
    unfinished: PlaylistEdits,
}

pub struct QueueBefore {
    entries: Vec<Entry>,
    current: Option<u32>,
}

fn ids(entries: &[Entry]) -> Vec<u32> {
    entries.iter().map(|entry| entry.id).collect()
}

impl Engine {
    /// The queue before commands that may change it.
    pub async fn before_edits(&self, commands: &[String]) -> Option<QueueBefore> {
        const EDITS: [&str; 7] = [
            "add", "clear", "delete", "deleteid", "move", "moveid", "shuffle",
        ];
        let edits = |command: &String| {
            let name = command.split_whitespace().next();
            name.is_some_and(|name| EDITS.contains(&name))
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
    pub async fn after_edits(&self, before: Option<QueueBefore>) {
        let after = match &before {
            Some(_) => ids(&self.player.lock().await.queue.entries),
            None => Vec::new(),
        };
        let mut undo = self.undo.lock();
        let edits = std::mem::take(&mut undo.unfinished);
        if !edits.is_empty() {
            undo.playlists.add(edits);
        }
        let Some(before) = before else { return };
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
        let restore = |queue: &mut super::queue::Queue| Ok(queue.restore(from, to, &gone, current));
        let removed = self.edit_queue(restore).await?;
        let mut undo = self.undo.lock();
        let removed = removed.into_iter().map(|entry| (entry.id, entry));
        undo.gone.extend(removed);
        undo.queue.push(back, step);
        Ok(())
    }

    /// Make edits in order, and return what undoes them.
    async fn make(&self, edits: PlaylistEdits, inverse: &mut PlaylistEdits) -> Result<()> {
        for (name, edit, expected) in edits {
            if let PlaylistEdit::Remove(range) = &edit
                && !expected.is_empty()
            {
                let songs = self.catalog.playlist_tracks(&name).await?;
                let songs = songs.get(range.clone()).unwrap_or_default().iter();
                let same = songs
                    .map(|song| song.uri.as_ref())
                    .eq(expected.iter().map(Some));
                ensure!(same, "{name} was changed somewhere else in the meantime");
            }
            let before = self.catalog.inverse(&name, &edit).await;
            let mut before = before.unwrap_or_else(|_| {
                // A playlist in MPD can be new. Older steps no longer fit after this.
                self.undo.lock().playlists = Steps::default();
                Vec::new()
            });
            self.catalog.edit_playlist(&name, edit).await?;
            before.append(inverse);
            *inverse = before;
        }
        Ok(())
    }

    pub async fn edit_playlist(&self, name: &str, edits: Vec<PlaylistEdit>) -> Result<()> {
        let edits = edits
            .into_iter()
            .map(|edit| (name.to_owned(), edit, Vec::new()));
        let mut inverse = PlaylistEdits::new();
        let result = self.make(edits.collect(), &mut inverse).await;
        self.changed([Subsystem::StoredPlaylist]);
        let unfinished = &mut self.undo.lock().unfinished;
        inverse.append(unfinished);
        *unfinished = inverse;
        result
    }

    pub async fn step_playlists(&self, back: bool) -> Result<()> {
        let edits = self.undo.lock().playlists.pop(back)?;
        let mut inverse = PlaylistEdits::new();
        let result = self.make(edits, &mut inverse).await;
        self.changed([Subsystem::StoredPlaylist]);
        if !inverse.is_empty() {
            self.undo.lock().playlists.push(back, inverse);
        }
        result
    }
}
