//! What can be done with songs and folders everywhere.
use crate::{model::LibraryItem, spotify::CollectionEdit};
use anyhow::Result;
use std::collections::HashSet;

use super::{
    Ctx,
    client::{Client, Entry, Pending, Refused, Song, command},
    keys::Action,
    modal::{Confirm, Info, Item, Menu, Prompt, open_folder},
    widgets::count,
};

/// Do what works the same for all songs and folders. Returns false if it is
/// something else.
pub fn act(
    ctx: &mut Ctx,
    action: Action,
    chosen: impl Fn(bool) -> Vec<Entry>,
    name: impl Fn(bool) -> String,
) -> bool {
    match action {
        Action::Add => enqueue(ctx, &chosen(false), false, None),
        Action::AddAll => enqueue(ctx, &chosen(true), false, None),
        Action::ToggleLiked => edit_liked(ctx, CollectionEdit::Toggle, chosen(false)),
        Action::Save => save(ctx, chosen(false), &name(false)),
        Action::SaveAll => save(ctx, chosen(true), &name(true)),
        Action::ShowInfo => show_info(ctx, chosen(false)),
        Action::Copy => {
            let entries = chosen(false);
            if !entries.is_empty() {
                ctx.copied(entries);
            }
        }
        Action::OpenAlbum | Action::OpenArtist | Action::OpenLink => {
            match chosen(false).into_iter().next() {
                Some(Entry::Song(song)) => open(ctx, action, &song),
                _ => ctx.warn("Go to a song first"),
            }
        }
        Action::Sort(_) | Action::SortDescending(_) | Action::ReverseSort => {
            ctx.warn("Open a playlist or album to sort its songs");
        }
        _ => return false,
    }
    true
}

/// Open the album or artist of a song, or its page in the browser.
pub fn open(ctx: &mut Ctx, action: Action, song: &Song) {
    if action == Action::OpenLink {
        match super::registers::link(song) {
            Some(link) if crate::setup::open_browser(&link) => {}
            Some(link) => ctx.info(link),
            None => ctx.warn("Only songs from Spotify have a page"),
        }
        return;
    }
    let tag = if action == Action::OpenAlbum {
        "album"
    } else {
        "artist"
    };
    match song.tags.get(tag).and_then(|names| names.first()) {
        Some(name) => open_folder(ctx, action, &song.file, name),
        None => ctx.warn(format!("The song has no {tag}")),
    }
}

/// Undo or redo changes of the queue or of playlists.
pub fn undo(ctx: &mut Ctx, what: &'static str, back: bool) {
    let name = if back { "rspc_undo" } else { "rspc_redo" };
    let lines = vec![command(name, [what]); ctx.times().min(200)];
    ctx.change(move |client| {
        for (index, line) in lines.iter().enumerate() {
            match client.run(line) {
                // There were not that many changes.
                Err(error) if index > 0 && error.is::<Refused>() => break,
                result => _ = result?,
            }
        }
        let done = if back { "Undid" } else { "Redid" };
        let place = if what == "queue" {
            "the queue"
        } else {
            "a playlist"
        };
        Ok(format!("{done} a change to {place}"))
    });
}

/// Menu items for a playlist and Liked Songs. The latter are loaded later.
pub fn save_item(entries: Vec<Entry>) -> Item {
    Item::new("Add to playlist", move |ctx| save(ctx, entries, ""))
}

pub fn create_item(label: &'static str, entries: Vec<Entry>, name: String) -> Item {
    Item::new(label, move |ctx| {
        ctx.open(name_prompt(&name, move |ctx, name| {
            create_playlist(ctx, &name, &entries)
        }));
    })
}

pub fn name_prompt(name: &str, run: impl FnOnce(&mut Ctx, String) + 'static) -> Prompt {
    Prompt::new("Create new playlist", "Playlist name:", "Save", name, run)
}

pub fn songs_of(client: &mut Client, entries: &[Entry]) -> Result<Vec<Song>> {
    let mut songs = Vec::new();
    for entry in entries {
        match entry {
            Entry::Song(song) => songs.push(song.clone()),
            Entry::Folder(folder) => {
                for path in &folder.paths {
                    songs.extend(client.songs(&command("listallinfo", [path]))?);
                }
            }
        }
    }
    Ok(songs)
}

pub fn files_of(client: &mut Client, entries: &[Entry]) -> Result<Vec<String>> {
    let songs = songs_of(client, entries)?;
    Ok(songs.into_iter().map(|song| song.file).collect())
}

/// Add songs to the queue, or replace it, and play the song with this index.
pub fn enqueue(ctx: &mut Ctx, entries: &[Entry], replace: bool, play: Option<usize>) {
    if entries.is_empty() {
        return;
    }
    let mut commands: Vec<_> = replace.then(|| "clear".to_owned()).into_iter().collect();
    let paths = entries.iter().flat_map(Entry::paths);
    commands.extend(paths.map(|path| command("add", [path])));
    let added = count(entries.len(), "item");
    ctx.change(move |client| {
        client.run_list(commands)?;
        if let Some(index) = play {
            match client.run(&format!("play {index}")) {
                // Something else changed the queue at the same time.
                Err(error) if error.is::<Refused>() => {}
                result => _ = result?,
            }
        }
        Ok(format!("Added {added} to the queue"))
    });
}

fn show_info(ctx: &mut Ctx, entries: Vec<Entry>) {
    if entries.is_empty() {
        ctx.warn("No song selected");
    } else if let [Entry::Song(song)] = entries.as_slice() {
        ctx.open(Info::song(song));
    } else if entries.iter().all(|entry| entry.song().is_some()) {
        let songs: Vec<_> = entries.iter().filter_map(Entry::song).cloned().collect();
        ctx.open(Info::songs(&songs));
    } else {
        ctx.open(Info::loading(ctx.library.request(None, move |client| {
            if let [Entry::Folder(folder)] = entries.as_slice()
                && let [path] = folder.paths.as_slice()
            {
                // Folders with songs have nothing to tell but what their songs do.
                let info: Vec<[String; 2]> =
                    client.json(&command("rspc_selection_info", [path]))?;
                if !info.is_empty() {
                    return Ok(info);
                }
            }
            Ok(Info::summary(&songs_of(client, &entries)?))
        })));
    }
}

pub fn edit_liked(ctx: &mut Ctx, edit: CollectionEdit, entries: Vec<Entry>) {
    ctx.change(move |client| {
        let mut files = files_of(client, &entries)?;
        if files.is_empty() {
            return Ok("No songs selected".into());
        }
        let mut known = HashSet::new();
        files.retain(|file| file.starts_with("spotify:track:") && known.insert(file.clone()));
        anyhow::ensure!(!files.is_empty(), "Liked Songs accepts Spotify tracks only");
        let args = std::iter::once(edit.into()).chain(files.iter().map(String::as_str));
        let (mut added, mut removed) = (0, 0);
        for (key, value) in client.run(&command("rspc_library", args))? {
            match key.as_str() {
                "library_added" => added = value.parse()?,
                "library_removed" => removed = value.parse()?,
                _ => {}
            }
        }
        Ok(match (added, removed) {
            (0, 0) if edit == CollectionEdit::Remove => "Not in Liked Songs".into(),
            (0, 0) => "Already in Liked Songs".into(),
            (added, 0) => format!("Added {} to Liked Songs", count(added, "song")),
            (0, removed) => format!("Removed {} from Liked Songs", count(removed, "song")),
            _ => format!("Liked {added} and unliked {removed} in Liked Songs"),
        })
    });
}

/// Remove songs from Liked Songs after asking.
pub fn unlike(ctx: &mut Ctx, songs: Vec<Entry>) {
    if songs.is_empty() {
        ctx.warn("No songs selected");
        return;
    }
    let question = format!(
        "Remove {} from Spotify Liked Songs?",
        count(songs.len(), "song")
    );
    let register = ctx.register;
    let confirm = Confirm::ask(&question, "Remove", move |ctx| {
        ctx.registers.store(register, songs.clone(), true);
        edit_liked(ctx, CollectionEdit::Remove, songs)
    });
    ctx.open(confirm.size(60, 6));
}

fn create_playlist(ctx: &mut Ctx, name: &str, entries: &[Entry]) {
    let paths = entries.iter().flat_map(Entry::paths).map(String::as_str);
    let line = command("rspc_playlist_create", [name].into_iter().chain(paths));
    let done = format!(
        "Created playlist {name} with {}",
        count(entries.len(), "item")
    );
    ctx.change(move |client| client.run(&line).map(|_| done));
}

/// Let the user choose a playlist to add songs to.
pub fn save(ctx: &mut Ctx, entries: Vec<Entry>, new_name: &str) {
    let new_name = new_name.to_owned();
    let request = ctx.library.request(None, move |client| {
        let songs: Vec<_> = songs_of(client, &entries)?
            .into_iter()
            .map(Entry::Song)
            .collect();
        let mut playlists = client.values("listplaylists")?;
        playlists.sort_by_key(|name| name.to_lowercase());
        Ok((songs, playlists))
    });
    ctx.then(request, move |ctx, (songs, playlists)| {
        if songs.is_empty() {
            ctx.warn("No songs selected to save");
            return;
        }
        let playlists = playlists.into_iter().map(|name| {
            let songs = songs.clone();
            Item::new(name.clone(), move |ctx| add_to_playlist(ctx, name, &songs))
        });
        let playlists = playlists.collect();
        let new = Item::input("New playlist", &new_name, move |ctx, name| {
            if !name.is_empty() {
                create_playlist(ctx, &name, &songs);
            }
        });
        ctx.open(Menu::new(vec![vec![new], playlists, vec![Item::cancel()]]).wide());
    });
}

pub fn add_to_playlist(ctx: &mut Ctx, playlist: String, songs: &[Entry]) {
    let files: Vec<_> = songs.iter().flat_map(Entry::paths).cloned().collect();
    let line = command("listplaylist", [&playlist]);
    let request = ctx
        .library
        .request(None, move |client| client.values(&line));
    ctx.then(request, move |ctx, present| {
        let present: HashSet<_> = present.into_iter().collect();
        let (old, new): (Vec<_>, Vec<_>) = files
            .iter()
            .cloned()
            .partition(|file| present.contains(file));
        let add = |files: Vec<String>| {
            let playlist = playlist.clone();
            move |ctx: &mut Ctx| {
                ctx.change(move |client| {
                    let commands = files
                        .iter()
                        .map(|file| command("playlistadd", [&playlist, file]));
                    client.run_list(commands)?;
                    let added = count(files.len(), "song");
                    Ok(format!("Added {added} to playlist {playlist}"))
                });
            }
        };
        if old.is_empty() {
            return add(files)(ctx);
        }
        let mut message = vec![
            format!("You are trying to add songs that are already in the playlist '{playlist}':"),
            String::new(),
        ];
        message.extend(old.iter().take(5).map(|file| format!("  - {file}")));
        match old.len().saturating_sub(5) {
            0 => {}
            1 => message.push("  ... and 1 other".into()),
            more => message.push(format!("  ... and {more} others")),
        }
        ctx.open(Confirm::new(
            message,
            vec![
                ("Add anyway", Box::new(add(files))),
                ("Add non duplicates", Box::new(add(new))),
            ],
        ));
    });
}

struct State {
    like: Vec<Entry>,
    unlike: Vec<Entry>,
    saved: Vec<LibraryItem>,
    problem: Option<String>,
}

/// What a menu offers for Liked Songs, albums and artists.
pub struct Library {
    entries: Vec<Entry>,
    pending: Option<Pending<State>>,
}

impl Library {
    pub fn new(ctx: &Ctx, entries: Vec<Entry>) -> Self {
        let mut library = Self {
            entries,
            pending: None,
        };
        library.load(ctx);
        library
    }

    pub fn load(&mut self, ctx: &Ctx) {
        let entries = self.entries.clone();
        self.pending = Some(
            ctx.library
                .request(Some("library"), move |client| read_state(client, &entries)),
        );
    }

    pub fn poll(&mut self, ctx: &mut Ctx) -> Option<Vec<Item>> {
        let state = match Pending::take(&mut self.pending)? {
            Ok(state) => state,
            Err(error) => {
                ctx.warn(format!("{error:#}"));
                return Some(Vec::new());
            }
        };
        if let Some(problem) = state.problem {
            ctx.warn(problem);
        }
        let mut items = Vec::new();
        if !state.like.is_empty() {
            items.push(Item::new("Add to Liked Songs", |ctx| {
                edit_liked(ctx, CollectionEdit::Add, state.like);
            }));
        }
        if !state.unlike.is_empty() {
            items.push(Item::new("Remove from Liked Songs", |ctx| {
                unlike(ctx, state.unlike)
            }));
        }
        items.extend(state.saved.into_iter().map(saved_item));
        Some(items)
    }
}

fn read_state(client: &mut Client, entries: &[Entry]) -> Result<State> {
    let mut state = State {
        like: Vec::new(),
        unlike: Vec::new(),
        saved: Vec::new(),
        problem: None,
    };
    let mut sort = |client: &mut Client| -> Result<()> {
        let mut known = HashSet::new();
        let mut songs = songs_of(client, entries)?;
        songs.retain(|song| song.is_spotify() && known.insert(song.file.clone()));
        if songs.is_empty() {
            return Ok(());
        }
        let liked = client.songs(&command("listallinfo", ["Liked Songs"]))?;
        let liked: HashSet<_> = liked.into_iter().map(|song| song.file).collect();
        let songs = songs.into_iter();
        let (unlike, like): (Vec<_>, _) = songs.partition(|song| liked.contains(&song.file));
        state.unlike = unlike.into_iter().map(Entry::Song).collect();
        state.like = like.into_iter().map(Entry::Song).collect();
        Ok(())
    };
    // One failure should not hide what the other request found.
    let refused = |error: anyhow::Error, what| {
        anyhow::ensure!(error.is::<Refused>(), error);
        Ok(Some(format!("Could not check {what}: {error}")))
    };
    if let Err(error) = sort(client) {
        state.problem = refused(error, "Liked Songs")?;
    }
    let mut asked = HashSet::new();
    let mut found = HashSet::new();
    for entry in entries {
        for path in entry.paths().iter().filter(|path| asked.insert(*path)) {
            match client.json::<Vec<LibraryItem>>(&command("rspc_library_items", [path])) {
                Ok(items) => {
                    let new = items
                        .into_iter()
                        .filter(|item| found.insert(item.uri.clone()));
                    state.saved.extend(new);
                }
                Err(error) => state.problem = refused(error, "saved albums and artists")?,
            }
        }
    }
    Ok(state)
}

fn saved_item(item: LibraryItem) -> Item {
    let (label, done) = match (item.uri.starts_with("spotify:album:"), item.saved) {
        (true, false) => ("Save album", "Saved album"),
        (true, true) => ("Remove album", "Removed album"),
        (false, false) => ("Follow artist", "Following artist"),
        (false, true) => ("Unfollow artist", "Unfollowed artist"),
    };
    let LibraryItem { uri, name, saved } = item;
    let question = format!("{label} \"{name}\"?");
    Item::new(format!("{label}: {name}"), move |ctx| {
        let update = move |ctx: &mut Ctx| {
            let edit = if saved { "remove" } else { "add" };
            let line = command("rspc_library", [edit, &uri]);
            ctx.change(move |client| client.run(&line).map(|_| format!("{done}: {name}")));
        };
        if saved {
            ctx.open(Confirm::ask(&question, label, update));
        } else {
            update(ctx);
        }
    })
}
