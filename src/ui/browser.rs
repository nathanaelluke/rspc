//! Folders in three columns: the one above, the open one, and what is in the
//! selected one.
use anyhow::Result;
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Margin, Position, Rect},
    style::Style,
};
use std::collections::HashMap;

use super::{
    Change, Click, Ctx, View, actions,
    client::{Client, Entry, Folder, Pending, command},
    entries::{Placed, placed, preview_list, preview_song},
    input::{TextInput, Typed},
    keys::Action,
    list::{List, Rows},
    modal::{Confirm, Item, Menu, Prompt},
    sort::{SongSort, SortKey, compare_in_album},
    widgets::{LINE, count, draw_column_line, popup, shorten},
};
use crate::{
    model::{ArtistAlbum, ArtistAlbumPage},
    spotify::CollectionEdit,
    text::form_encoded,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Artists,
    Liked,
    Albums,
    Playlists,
    /// People that the user follows, and their public playlists.
    People,
    /// A single folder that does not have to be in the library.
    Catalog,
}

/// How many requests of a tab run at the same time.
const MAX_LOADING: usize = 4;
/// How many folders above and below the cursor are loaded in advance.
const AHEAD: usize = 20;

/// Names of folders inside each other.
type Path = Vec<String>;

#[derive(Default)]
struct Level {
    list: List<Placed>,
    /// Where the entries came from.
    paths: Vec<String>,
    /// Has to be loaded again.
    stale: bool,
    sort: SongSort,
    /// The cursor stays on its entry from when it was seen there.
    entered: bool,
    /// Where the cursor goes when changes that were just made are loaded.
    follow: Option<usize>,
}

impl Level {
    fn only_songs(&self) -> bool {
        self.list
            .items
            .iter()
            .all(|item| item.entry.song().is_some())
    }

    fn load(&mut self, entries: Vec<Entry>, paths: Vec<String>) {
        self.list
            .replace(placed(entries), |a, b| match (&a.entry, &b.entry) {
                (Entry::Song(a), Entry::Song(b)) => a.file == b.file && a.added == b.added,
                (Entry::Folder(a), Entry::Folder(b)) => a.name == b.name,
                _ => false,
            });
        self.paths = paths;
        self.stale = false;
        self.sort = SongSort::default();
        if !self.entered {
            self.list.select(0);
        }
    }

    fn sort(&mut self, sort: SongSort) {
        if self.sort == sort {
            return;
        }
        self.sort = sort;
        let mut items = self.list.items.clone();
        items.sort_by(|a, b| {
            let by_place = a.place.cmp(&b.place);
            let order = match (&a.entry, &b.entry) {
                (Entry::Song(a), Entry::Song(b)) => sort.compare(a, b),
                (a, b) => a.song().is_some().cmp(&b.song().is_some()),
            };
            match sort.by {
                SortKey::Original if sort.reverse => by_place.reverse(),
                _ => order.then(by_place),
            }
        });
        self.list.replace(items, |a, b| a.place == b.place);
        if !self.entered {
            self.list.select(0);
        }
    }
}

#[derive(Clone, PartialEq)]
enum Request {
    Folder(Path, Vec<String>),
    /// Albums of an artist, from this one on.
    Page(String, usize),
}

enum Reply {
    Entries(Vec<Entry>),
    Page(ArtistAlbumPage),
}

#[derive(Default)]
struct Pages {
    albums: Vec<ArtistAlbum>,
    next: Option<usize>,
}

pub struct Browser {
    kind: Kind,
    levels: HashMap<Path, Level>,
    path: Path,
    pages: HashMap<String, Pages>,
    loading: Vec<(Request, Option<Pending<Reply>>)>,
    /// Not tried again until something changes.
    failed: Option<Request>,
    /// The same for what nobody waited for.
    skipped: Vec<Request>,
    /// Another tab only loads what it shows first.
    shown: bool,
    /// An artist or album to open.
    goto: Option<String>,
    moves: Vec<Option<Pending<()>>>,
    /// The last thing that was changed from here is the queue, for undoing it.
    queued: bool,
    columns: [Rect; 3],
}

/// A folder with everything of this name in the library.
fn library_folder(kind: &str, name: String) -> Entry {
    let path = format!("rspc://library/{kind}/{}", form_encoded(&name));
    Entry::Folder(Folder {
        name,
        paths: vec![path],
        playlist: false,
    })
}

fn load_root(client: &mut Client, kind: Kind) -> Result<Vec<Entry>> {
    let mut names = |command: &str| -> Result<Vec<String>> {
        let mut names = client.values(command)?;
        names.sort_by_key(|name| name.to_lowercase());
        Ok(names)
    };
    Ok(match kind {
        Kind::Artists => {
            let names = names("list Artist")?.into_iter();
            names.map(|name| library_folder("artist", name)).collect()
        }
        Kind::Albums => {
            let names = names("list Album")?.into_iter();
            names.map(|name| library_folder("album", name)).collect()
        }
        Kind::Playlists => {
            let names = names("listplaylists")?.into_iter();
            let playlists = names.map(|name| {
                let local = name.starts_with("Local Playlists/");
                let path = if local {
                    name.clone()
                } else {
                    format!("Playlists/{name}")
                };
                Entry::Folder(Folder {
                    name,
                    paths: vec![path],
                    playlist: true,
                })
            });
            playlists.collect()
        }
        Kind::Liked => load_folder(client, &["Liked Songs".into()])?,
        Kind::People => load_folder(client, &["People".into()])?,
        // It is opened with its folder.
        Kind::Catalog => Vec::new(),
    })
}

fn load_folder(client: &mut Client, paths: &[String]) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for path in paths {
        entries.extend(client.entries(&command("lsinfo", [path]))?);
    }
    // The songs of playlists, and the releases of an artist, have an order already.
    let is_album = |path: &str| {
        path.starts_with("rspc://library/") || path.starts_with("rspc://artist-album/")
    };
    if paths.iter().all(|path| is_album(path)) {
        entries.sort_by(|a, b| match (a, b) {
            (Entry::Song(a), Entry::Song(b)) => compare_in_album(a, b),
            _ => std::cmp::Ordering::Equal,
        });
    }
    Ok(entries)
}

impl Browser {
    pub fn new(kind: Kind) -> Self {
        let root = Level {
            stale: true,
            ..Level::default()
        };
        Self {
            kind,
            levels: HashMap::from([(Path::new(), root)]),
            path: Path::new(),
            pages: HashMap::new(),
            loading: Vec::new(),
            failed: None,
            skipped: Vec::new(),
            shown: kind == Kind::Catalog,
            goto: None,
            moves: Vec::new(),
            queued: kind != Kind::Playlists,
            columns: [Rect::default(); 3],
        }
    }

    /// Browse a single folder in a popup.
    pub fn catalog(path: String, name: &str) -> Self {
        let mut browser = Self::new(Kind::Catalog);
        let folder = Folder {
            name: name.to_owned(),
            paths: vec![path],
            playlist: false,
        };
        let root = browser
            .levels
            .get_mut(&Path::new())
            .expect("inserted above");
        root.load(vec![Entry::Folder(folder)], Vec::new());
        browser.path = vec![name.to_owned()];
        browser
    }

    /// The open list. It stays empty until it is loaded.
    fn level(&mut self) -> &mut Level {
        self.levels.entry(self.path.clone()).or_default()
    }

    fn list(&mut self) -> &mut List<Placed> {
        &mut self.level().list
    }

    fn selected(&self) -> Option<&Entry> {
        Some(&self.levels.get(&self.path)?.list.selected()?.entry)
    }

    /// The path of the folder under the cursor.
    fn preview_path(&self) -> Option<Path> {
        match self.selected()? {
            Entry::Folder(folder) => {
                Some(self.path.iter().chain([&folder.name]).cloned().collect())
            }
            Entry::Song(_) => None,
        }
    }

    fn folder(&self, path: &[String]) -> Option<&Folder> {
        let (name, parent) = path.split_last()?;
        let mut items = self.levels.get(parent)?.list.items.iter();
        items.find_map(|item| match &item.entry {
            Entry::Folder(folder) if folder.name == *name => Some(folder),
            _ => None,
        })
    }

    /// What has to be loaded for this list, if it is not up to date.
    fn missing(&self, path: &[String]) -> Option<Request> {
        let paths = self
            .folder(path)
            .map(|folder| folder.paths.clone())
            .unwrap_or_default();
        let level = self.levels.get(path);
        if level.is_some_and(|level| !level.stale && level.paths == paths) {
            return None;
        }
        Some(match path {
            [artist] if self.kind == Kind::Artists => Request::Page(artist.clone(), 0),
            _ => Request::Folder(path.to_owned(), paths),
        })
    }

    fn wanted(&self) -> Option<Request> {
        let mut open = (0..=self.path.len()).map(|depth| &self.path[..depth]);
        let missing = open.find_map(|path| self.missing(path));
        let preview = self.preview_path();
        let missing = missing.or_else(|| self.missing(preview.as_ref()?));
        missing.or_else(|| {
            let artist = self.path.first().or(preview.as_ref()?.first())?;
            let next = self.pages.get(artist)?.next?;
            Some(Request::Page(artist.clone(), next))
        })
    }

    /// What may be shown next: the first folder of the one under the cursor, and
    /// the neighbors of that one.
    fn ahead(&self) -> Option<Request> {
        let is_new =
            |request: &Request| !self.skipped.contains(request) && !self.is_loading(request);
        let inside = self.preview_path().and_then(|mut path| {
            let list = &self.levels.get(&path)?.list;
            let Entry::Folder(folder) = &list.selected()?.entry else {
                return None;
            };
            path.push(folder.name.clone());
            self.missing(&path)
        });
        let list = &self.levels.get(&self.path)?.list;
        let near = (1..=AHEAD).flat_map(|distance| {
            [
                list.cursor.checked_add(distance),
                list.cursor.checked_sub(distance),
            ]
        });
        let near = near.flatten().filter_map(|index| {
            let Entry::Folder(folder) = &list.items.get(index)?.entry else {
                return None;
            };
            let path: Path = self.path.iter().chain([&folder.name]).cloned().collect();
            self.missing(&path)
        });
        inside.into_iter().chain(near).find(is_new)
    }

    fn is_loading(&self, request: &Request) -> bool {
        self.loading.iter().any(|(other, _)| other == request)
    }

    /// Load what is missing, and then what may be needed next.
    fn fetch(&mut self, ctx: &Ctx) {
        // Older answers would undo moves that were not sent yet.
        if !self.moves.is_empty() {
            return;
        }
        if self.loading.len() < MAX_LOADING
            && let Some(request) = self.wanted()
            && self.failed.as_ref() != Some(&request)
            && !self.is_loading(&request)
        {
            self.load(request, ctx);
        }
        // One place stays free for what is needed at once.
        while self.shown
            && self.loading.len() < MAX_LOADING - 1
            && let Some(request) = self.ahead()
        {
            self.load(request, ctx);
        }
    }

    fn load(&mut self, request: Request, ctx: &Ctx) {
        let kind = self.kind;
        let job = request.clone();
        let pending = ctx.library.request(None, move |client| {
            Ok(match job {
                Request::Folder(path, _) if path.is_empty() => {
                    Reply::Entries(load_root(client, kind)?)
                }
                Request::Folder(_, paths) => Reply::Entries(load_folder(client, &paths)?),
                Request::Page(artist, offset) => {
                    let args = [artist, offset.to_string()];
                    Reply::Page(client.json(&command("rspc_artist_albums", args))?)
                }
            })
        });
        self.loading.push((request, Some(pending)));
    }

    fn receive(&mut self, request: Request, reply: Reply, ctx: &mut Ctx) {
        let (path, paths, entries) = match (request, reply) {
            (Request::Folder(path, paths), Reply::Entries(entries)) => (path, paths, entries),
            (Request::Page(artist, offset), Reply::Page(page)) => {
                let entries = self.add_page(&artist, offset, page);
                let path = vec![artist];
                let folder = self.folder(&path);
                let paths = folder
                    .map(|folder| folder.paths.clone())
                    .unwrap_or_default();
                (path, paths, entries)
            }
            _ => return,
        };
        let depth = path.len();
        let is_open = self.path.starts_with(&path);
        let level = self.levels.entry(path.clone()).or_default();
        level.load(entries, paths);
        self.sort_level(&path, ctx);
        let level = self.levels.get_mut(&path).expect("level exists");
        if let Some(row) = level.follow.take() {
            level.list.select(row);
        }
        if let Some(name) = self.goto.take_if(|_| depth == 0) {
            let mut items = level.list.items.iter();
            let found = items.position(
                |item| matches!(&item.entry, Entry::Folder(folder) if folder.name == name),
            );
            if let Some(index) = found {
                level.list.select(index);
                self.enter();
            } else {
                let kind = match self.kind {
                    Kind::Artists => "Artist",
                    Kind::Albums => "Album",
                    _ => "Playlist",
                };
                ctx.warn(format!("{kind} is not in your library: {name}"));
            }
        }
        // The open folder can be gone.
        if is_open && self.path.len() > depth && self.folder(&self.path[..=depth]).is_none() {
            self.path.truncate(depth);
        }
    }

    /// Returns all albums that are known so far.
    fn add_page(&mut self, artist: &str, offset: usize, page: ArtistAlbumPage) -> Vec<Entry> {
        let pages = self.pages.entry(artist.to_owned()).or_default();
        if offset == 0 {
            pages.albums.clear();
        }
        pages.next = page.next.filter(|next| *next > offset);
        for album in page.albums {
            if !pages.albums.iter().any(|other| other.uri == album.uri) {
                pages.albums.push(album);
            }
        }
        fn date(album: &ArtistAlbum) -> &str {
            if album.date.is_empty() {
                "<no date>"
            } else {
                &album.date
            }
        }
        pages
            .albums
            .sort_by(|a, b| (date(a), &a.name).cmp(&(date(b), &b.name)));
        let mut folders: Vec<Folder> = Vec::new();
        for album in &pages.albums {
            let name = format!("({}) {}", date(album), album.name);
            match folders.last_mut() {
                Some(folder) if folder.name == name => folder.paths.push(album.uri.clone()),
                _ => folders.push(Folder {
                    name,
                    paths: vec![album.uri.clone()],
                    playlist: false,
                }),
            }
        }
        folders.into_iter().map(Entry::Folder).collect()
    }

    /// Under which name the order of these songs is saved.
    fn sort_context(&self, path: &[String]) -> Option<String> {
        let path: Vec<_> = path.iter().map(String::as_str).collect();
        match (self.kind, path.as_slice()) {
            (Kind::Liked, []) => Some("library:liked".into()),
            (Kind::Playlists, [name]) => Some(format!("playlist:{name}")),
            (Kind::Albums, [name]) => Some(format!("album:{name}")),
            (Kind::Artists, [artist, album]) => {
                let level = self
                    .levels
                    .get([(*artist).to_owned(), (*album).to_owned()].as_slice());
                let mut songs = level?
                    .list
                    .items
                    .iter()
                    .filter_map(|item| item.entry.song());
                Some(format!(
                    "album:{}",
                    songs.next()?.tags.get("album")?.last()?
                ))
            }
            _ => None,
        }
    }

    fn sort_level(&mut self, path: &Path, ctx: &Ctx) {
        if let Some(context) = self.sort_context(path)
            && let Some(level) = self.levels.get_mut(path)
        {
            level.sort(ctx.sorts.get(&context));
        }
    }

    fn change_sort(&mut self, by: Option<SortKey>, reverse: bool, ctx: &mut Ctx) {
        let Some(context) = self.sort_context(&self.path) else {
            ctx.warn("Open a playlist or album to sort its songs");
            return;
        };
        change_sort(&context, by, reverse, self.has_dates(), ctx);
        self.sort_level(&self.path.clone(), ctx);
    }

    fn has_dates(&mut self) -> bool {
        let items = &self.list().items;
        let mut songs = items.iter().filter_map(|item| item.entry.song());
        items.is_empty() || songs.any(|song| song.added.is_some())
    }

    /// The chosen songs and folders. Folders that were opened before become songs, in
    /// the order in which they are shown.
    fn chosen(&self, all: bool) -> Vec<Entry> {
        let Some(level) = self.levels.get(&self.path) else {
            return Vec::new();
        };
        let entries = level.list.entries(all).into_iter().flat_map(|entry| {
            if let Entry::Folder(folder) = &entry {
                let path: Path = self.path.iter().chain([&folder.name]).cloned().collect();
                let songs = self.levels.get(&path).filter(|level| {
                    !level.stale && !level.list.items.is_empty() && level.only_songs()
                });
                if let Some(songs) = songs {
                    return songs.list.entries(true);
                }
            }
            vec![entry]
        });
        entries.collect()
    }

    /// A name for a playlist with the chosen songs.
    fn name(&self, all: bool) -> String {
        if all {
            return self.path.last().cloned().unwrap_or_default();
        }
        let picked = self
            .levels
            .get(&self.path)
            .is_some_and(|level| !level.list.picked.is_empty());
        match self.selected() {
            Some(Entry::Folder(folder)) if !picked => folder.name.clone(),
            _ => String::new(),
        }
    }

    fn enter(&mut self) {
        if let Some(path) = self.preview_path() {
            self.list().unpick();
            self.path = path;
        }
    }

    /// Open a folder. For a song, add all songs of the list to the queue, or play them
    /// from this one on.
    fn open(&mut self, play: bool, ctx: &mut Ctx) {
        if self.preview_path().is_some() {
            self.enter();
            return;
        }
        self.queued = true;
        let list = &self.list();
        let songs = list.items.iter().enumerate();
        let songs = songs.filter(|(_, item)| item.entry.song().is_some());
        let selected = songs.clone().position(|(index, _)| index == list.cursor);
        let songs: Vec<_> = songs.map(|(_, item)| item.entry.clone()).collect();
        actions::enqueue(ctx, &songs, play, selected.filter(|_| play));
    }

    /// Remove songs from the open playlist. They can be put somewhere else.
    fn cut(&mut self, playlist: &str, ctx: &mut Ctx) {
        let list = &self.level().list;
        let mut places: Vec<_> = (list.chosen(false).into_iter())
            .map(|(_, item)| item.place)
            .collect();
        if places.is_empty() {
            return;
        }
        let number = places.len();
        ctx.removed(list.entries(false));
        places.sort_unstable();
        // From last to first, so the other places stay the same.
        let ranges = places.chunk_by(|a, b| a + 1 == *b).rev();
        let commands = ranges.map(|places| {
            let range = format!("{}:{}", places[0], places[0] + places.len());
            command("playlistdelete", [playlist, &range])
        });
        ctx.send_all(commands);
        ctx.info(format!("Removed {}", count(number, "song")));
        self.queued = false;
        let level = self.level();
        level.follow = Some(level.list.row_after_removal());
    }

    /// Put songs into the open playlist, in front of this row.
    fn insert(&mut self, entries: Vec<Entry>, row: usize, ctx: &mut Ctx) {
        let level = self.level();
        if level.sort != SongSort::default() {
            ctx.warn("Restore the playlist's original order before putting songs into it");
            return;
        }
        if entries.is_empty() {
            return;
        }
        let row = row.min(level.list.items.len());
        level.follow = Some(row);
        self.queued = false;
        let playlist = self.path[0].clone();
        ctx.change(move |client| {
            let files = actions::files_of(client, &entries)?;
            anyhow::ensure!(!files.is_empty(), "No songs to put");
            let number = count(files.len(), "song");
            let args = [playlist.clone(), row.to_string()].into_iter().chain(files);
            client.run(&command("rspc_playlist_insert", args))?;
            Ok(format!("Put {number} into playlist {playlist}"))
        });
    }

    /// Returns false if nothing can be put here.
    fn put(&mut self, before: bool, ctx: &mut Ctx) -> bool {
        if self.kind == Kind::Liked {
            let entries = ctx.songs_to_put();
            if !entries.is_empty() {
                actions::edit_liked(ctx, CollectionEdit::Add, entries);
            }
        } else if self.in_playlist() {
            let entries = ctx.songs_to_put();
            let row = self.list().cursor + usize::from(!before);
            self.insert(entries, row, ctx);
        } else if self.kind == Kind::Playlists
            && let Some(playlist) = self.playlist()
        {
            let entries = ctx.songs_to_put();
            if entries.is_empty() {
                return true;
            }
            self.queued = false;
            let request = (ctx.library).request(None, move |client| {
                let songs = actions::songs_of(client, &entries)?;
                Ok(songs.into_iter().map(Entry::Song).collect::<Vec<_>>())
            });
            ctx.then(request, move |ctx, songs| {
                actions::add_to_playlist(ctx, playlist, &songs);
            });
        } else {
            return false;
        }
        true
    }

    /// Returns false if nothing can be removed here.
    fn delete(&mut self, ctx: &mut Ctx) -> bool {
        if self.kind == Kind::Liked {
            let songs = self.chosen(false);
            actions::unlike(ctx, songs);
            return true;
        }
        if self.in_playlist() {
            let playlist = self.path[0].clone();
            self.cut(&playlist, ctx);
            return true;
        }
        if self.kind != Kind::Playlists || !self.path.is_empty() {
            return false;
        }
        let chosen = self.list().chosen(false).into_iter();
        let commands = chosen.filter_map(|(_, item)| match &item.entry {
            Entry::Folder(folder) if folder.playlist => Some(command("rm", [&folder.name])),
            _ => None,
        });
        let commands: Vec<_> = commands.collect();
        if commands.is_empty() {
            return false;
        }
        self.queued = false;
        let number = commands.len();
        let question = format!(
            "Are you sure you want to delete {}?\nThis action cannot be undone.",
            count(number, "playlist")
        );
        let confirm = Confirm::ask(&question, "Delete", move |ctx| {
            ctx.change(move |client| {
                client.run_list(commands)?;
                Ok(format!("Deleted {}", count(number, "playlist")))
            });
        });
        ctx.open(confirm.size(50, 6));
        true
    }

    fn move_songs(&mut self, action: Action, ctx: &mut Ctx) {
        let (Kind::Playlists, [playlist]) = (self.kind, self.path.as_slice()) else {
            return;
        };
        if !self.in_playlist() {
            return;
        }
        let playlist = playlist.clone();
        let level = self.level();
        if level.sort != SongSort::default() {
            ctx.warn("Restore the playlist's original order before moving songs");
            return;
        }
        let mut moves = Vec::new();
        if let Action::MoveTo(row) = action {
            moves = level.list.move_to(row);
        } else {
            for _ in 0..ctx.times().min(level.list.items.len()) {
                moves.extend(level.list.move_chosen(action == Action::MoveDown));
            }
        }
        let moves = moves.into_iter().map(|(range, to)| {
            let range = format!("{}:{}", range.start(), range.end() + 1);
            command("playlistmove", [&playlist, &range, &to.to_string()])
        });
        let moves: Vec<_> = moves.collect();
        for (place, item) in level.list.items.iter_mut().enumerate() {
            item.place = place;
        }
        if !moves.is_empty() {
            // The new order is already visible. It is loaded again afterwards.
            level.stale = true;
            self.queued = false;
            self.loading.clear();
            // One after the other, as all changes.
            self.moves.push(Some(
                ctx.changes
                    .request(None, move |client| client.run_list(moves)),
            ));
        }
    }

    fn in_playlist(&self) -> bool {
        self.folder(&self.path).is_some_and(|open| open.playlist)
    }

    /// The playlist under the cursor.
    fn playlist(&self) -> Option<String> {
        match self.selected()? {
            Entry::Folder(folder) if folder.playlist => Some(folder.name.clone()),
            _ => None,
        }
    }

    fn open_menu(&mut self, ctx: &mut Ctx) {
        let entries = self.chosen(false);
        if entries.is_empty() {
            return;
        }
        let add = |label, replace| {
            let entries = entries.clone();
            Item::new(label, move |ctx| {
                actions::enqueue(ctx, &entries, replace, None)
            })
        };
        let songs = vec![
            add("Add to queue", false),
            add("Replace queue", true),
            actions::create_item("Create playlist", entries.clone(), self.name(false)),
            actions::save_item(entries.clone()),
        ];
        let library_at = songs.len();
        let mut change = Vec::new();
        if let Some(playlist) = self.playlist() {
            change.push(Item::new("Rename", |ctx| rename(playlist, ctx)));
        }
        let mut sort = Vec::new();
        if let Some(context) = self.sort_context(&self.path) {
            let has_dates = self.has_dates();
            let by = context.clone();
            sort.push(Item::new("Sort songs", move |ctx| {
                let items = SortKey::ALL.iter().map(|&(key, label)| {
                    let context = by.clone();
                    Item::new(label, move |ctx| {
                        change_sort(&context, Some(key), false, has_dates, ctx)
                    })
                });
                ctx.open(Menu::new(vec![items.collect()]));
            }));
            sort.push(Item::new("Reverse sort", move |ctx| {
                change_sort(&context, None, false, has_dates, ctx)
            }));
        }
        // The library knows folders better than all of their songs.
        let library = actions::Library::new(ctx, self.list().entries(false));
        let menu = Menu::new(vec![songs, change, sort, vec![Item::cancel()]]);
        ctx.open(menu.library(library, library_at));
    }
}

fn rename(playlist: String, ctx: &mut Ctx) {
    let name = playlist.clone();
    ctx.open(Prompt::new(
        "Rename playlist",
        "New name:",
        "Rename",
        &name,
        move |ctx, new| {
            let line = command("rename", [&playlist, &new]);
            let done = format!("Playlist '{playlist}' renamed to '{new}'");
            ctx.change(move |client| client.run(&line).map(|_| done));
        },
    ));
}

/// Sort by something else, or reverse the order.
fn change_sort(context: &str, by: Option<SortKey>, reverse: bool, has_dates: bool, ctx: &mut Ctx) {
    if by == Some(SortKey::Recent) && !has_dates {
        ctx.warn("Addition dates are unavailable for these songs");
        return;
    }
    let mut sort = ctx.sorts.get(context);
    if let Some(by) = by {
        sort = SongSort::new(by);
        if reverse {
            sort.reverse = !sort.reverse;
        }
        ctx.info(format!("Songs sorted by {}", by.name()));
    } else {
        sort.reverse = !sort.reverse;
        ctx.info("Song sort direction reversed");
    }
    ctx.sorts.set(context, sort);
}

/// Three columns with a line between them, but none next to an empty first one.
pub fn columns(buf: &mut Buffer, area: Rect, first: bool) -> [Rect; 3] {
    let widths = [20, 38, 42].map(Constraint::Percentage);
    let mut columns: [Rect; 3] = Layout::horizontal(widths).areas(area);
    for (column, line) in columns.iter_mut().zip([first, true]) {
        column.width = column.width.saturating_sub(1);
        if line {
            draw_column_line(buf, column.right(), *column);
        }
    }
    columns[2] = columns[2].inner(Margin::new(1, 0));
    columns
}

impl View for Browser {
    fn render(&mut self, buf: &mut Buffer, mut area: Rect, ctx: &mut Ctx) {
        if self.kind == Kind::Catalog {
            let frame = area.inner(Margin::new(2, 1));
            area = popup(buf, frame, "");
            let name = self.path.first().map_or("", String::as_str);
            let title = format!(" {name} · Spotify catalog ");
            let title = shorten(&title, area.width.into());
            buf.set_string(area.x, frame.y, title, Style::new().fg(LINE));
        }
        self.fetch(ctx);
        self.sort_level(&self.path.clone(), ctx);
        let columns = columns(buf, area, !self.path.is_empty());
        self.columns = columns;
        if let Some((_, parent)) = self.path.split_last()
            && let Some(level) = self.levels.get_mut(parent)
        {
            self.columns[0] = level.list.render(buf, columns[0], false);
        }
        self.columns[1] = self.list().render(buf, columns[1], true);
        let level = self.level();
        level.entered |= !level.list.items.is_empty();
        if let Some(path) = self.preview_path() {
            self.sort_level(&path, ctx);
            if let Some(level) = self.levels.get(&path) {
                preview_list(buf, columns[2], &level.list.items);
                ctx.load_plays(level.list.songs_around_cursor());
            }
        } else if let Some(Entry::Song(song)) = self.selected() {
            let songs = self.levels.get(&self.path).into_iter();
            ctx.load_plays(songs.flat_map(|level| level.list.songs_around_cursor()));
            preview_song(buf, columns[2], song, &ctx.plays);
        }
    }

    fn poll(&mut self, ctx: &mut Ctx) {
        for moved in &mut self.moves {
            if let Some(Err(error)) = Pending::take(moved) {
                ctx.warn(format!("Cannot move songs: {error:#}"));
            }
        }
        self.moves.retain(Option::is_some);
        for (request, mut pending) in std::mem::take(&mut self.loading) {
            match Pending::take(&mut pending) {
                Some(Ok(reply)) => self.receive(request, reply, ctx),
                Some(Err(error)) if self.wanted().as_ref() == Some(&request) => {
                    self.failed = Some(request);
                    if self.shown {
                        ctx.warn(format!("{error:#}"));
                    }
                }
                Some(Err(_)) => self.skipped.push(request),
                None => self.loading.push((request, pending)),
            }
        }
        self.fetch(ctx);
    }

    fn changed(&mut self, change: Change<'_>, ctx: &mut Ctx) {
        if matches!(change, Change::Shown | Change::Hidden) {
            self.shown = change == Change::Shown;
            self.failed = None;
        }
        match change {
            Change::Connected | Change::Library => {}
            Change::Playlists if self.kind == Kind::Playlists => {}
            Change::Open(name) => {
                self.goto = Some(name.to_owned());
                self.path.clear();
            }
            _ => return,
        }
        self.failed = None;
        self.skipped.clear();
        self.loading.clear();
        self.pages.clear();
        for (path, level) in &mut self.levels {
            level.stale = self.kind != Kind::Catalog || !path.is_empty();
        }
        self.fetch(ctx);
    }

    fn input(&mut self) -> Option<&mut TextInput> {
        self.list().input()
    }

    fn typed(&mut self, typed: Typed, _ctx: &mut Ctx) {
        self.list().typed(typed);
    }

    fn rows(&mut self) -> Option<&mut dyn Rows> {
        Some(self.list())
    }

    fn path(&self) -> Vec<String> {
        self.path.clone()
    }

    fn open_path(&mut self, path: &[String]) {
        self.list().unpick();
        let mut parents = (0..=path.len()).rev().map(|depth| &path[..depth]);
        let known = parents.find(|path| self.levels.contains_key(*path));
        self.path = known.unwrap_or_default().to_vec();
    }

    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        self.failed = None;
        match action {
            Action::Right => self.open(false, ctx),
            Action::Confirm if self.list().picked.is_empty() => self.open(true, ctx),
            Action::Confirm => {}
            Action::Left if self.kind == Kind::Catalog && self.path.len() <= 1 => ctx.close(),
            Action::Left => {
                self.list().unpick();
                self.path.pop();
            }
            Action::MoveDown | Action::MoveUp if self.in_playlist() => {
                self.move_songs(action, ctx);
            }
            Action::MoveDown | Action::MoveUp => return false,
            Action::MoveTo(_) if self.in_playlist() => self.move_songs(action, ctx),
            Action::CopyTo(row) if self.in_playlist() => {
                let entries = self.list().entries(false);
                self.insert(entries, row, ctx);
            }
            Action::Delete | Action::Cut => {
                if !self.delete(ctx) {
                    ctx.warn("Nothing can be removed here");
                }
            }
            Action::Put | Action::PutBefore => return self.put(action == Action::PutBefore, ctx),
            Action::Undo | Action::Redo => {
                let what = if self.queued { "queue" } else { "playlists" };
                actions::undo(ctx, what, action == Action::Undo);
            }
            Action::Rename => {
                if let Some(playlist) = self.playlist() {
                    self.queued = false;
                    rename(playlist, ctx);
                }
            }
            Action::Sort(by) => self.change_sort(Some(by), false, ctx),
            Action::SortDescending(by) => self.change_sort(Some(by), true, ctx),
            Action::ReverseSort => self.change_sort(None, false, ctx),
            Action::ContextMenu => self.open_menu(ctx),
            Action::ShowInfo => {
                let entries = self.list().entries(false);
                return actions::act(ctx, action, |_| entries.clone(), |_| String::new());
            }
            _ => {
                if matches!(action, Action::Add | Action::AddAll) {
                    self.queued = true;
                } else if matches!(action, Action::Save | Action::SaveAll) {
                    self.queued = false;
                }
                let done = self.list().navigate(action, ctx.count)
                    || actions::act(ctx, action, |all| self.chosen(all), |all| self.name(all));
                if !done && action == Action::Close && self.kind == Kind::Catalog {
                    ctx.close();
                    return true;
                }
                return done;
            }
        }
        true
    }

    fn mouse(&mut self, at: Position, click: Click, ctx: &mut Ctx) {
        self.failed = None;
        let [parent, current, preview] = self.columns;
        if parent.contains(at) && matches!(click, Click::Left | Click::Double) {
            self.list().unpick();
            if self.kind == Kind::Catalog && self.path.len() <= 1 {
                ctx.close();
                return;
            }
            self.path.pop();
            if let Some(row) = self.list().row_at(parent, at.y) {
                self.list().select(row);
            }
        } else if preview.contains(at) && matches!(click, Click::Left | Click::Double) {
            let folder = self.preview_path().is_some();
            self.open(false, ctx);
            if folder {
                let row = usize::from(at.y - preview.y);
                let list = self.list();
                list.select(if row < list.items.len() { row } else { 0 });
            }
        } else if current.contains(at) {
            let row = self.list().row_at(current, at.y);
            match click {
                Click::Scroll(down) => self.list().scroll(down),
                Click::Double if row.is_some() => self.open(false, ctx),
                Click::Double => {}
                Click::Left | Click::Middle | Click::Right => {
                    if let Some(row) = row {
                        self.list().select(row);
                        if click == Click::Middle {
                            let picked = std::mem::take(&mut self.list().picked);
                            actions::enqueue(ctx, &self.chosen(false), false, None);
                            self.list().picked = picked;
                        }
                    }
                }
            }
        }
        if click == Click::Right {
            self.open_menu(ctx);
        }
    }
}
