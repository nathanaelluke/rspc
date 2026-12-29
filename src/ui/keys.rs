//! The keyboard shortcuts.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::time::{Duration, Instant};

use super::sort::SortKey;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Quit,
    ShowHelp,
    ShowCurrentSongInfo,
    NextTrack,
    PreviousTrack,
    Stop,
    ToggleRepeat,
    ToggleSingle,
    ToggleRandom,
    ToggleConsume,
    TogglePause,
    VolumeUp,
    VolumeDown,
    SeekForward,
    SeekBack,
    Update,
    Rescan,
    CommandMode,
    NextTab,
    PreviousTab,
    Tab(usize),
    LikeCurrentSong,

    Down,
    Up,
    Right,
    Left,
    DownHalf,
    UpHalf,
    PageUp,
    PageDown,
    Top,
    Bottom,
    Search,
    NextResult,
    PreviousResult,
    Close,
    Confirm,
    FocusInput,

    MoveDown,
    MoveUp,
    Select,
    SelectRange,
    InvertSelection,
    Add,
    AddAll,
    Delete,
    Rename,
    ShowInfo,
    ContextMenu,
    Sort(SortKey),
    ReverseSort,
    ToggleLiked,
    Save,
    SaveAll,

    QueueDelete,
    QueueClear,
    QueuePlay,
    QueueJumpToCurrent,
    QueueShuffle,

    GxNextView,
    GxPreviousView,
    GxReset,
}

/// Keys with a meaning of their own in one tab.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Everywhere,
    Queue,
    Gx,
}

pub struct Section {
    pub name: &'static str,
    scope: Scope,
    pub keys: &'static [(&'static str, Action, &'static str)],
}

use Action::*;

/// Sections and shortcuts in the order of the help. Later sections are asked first
/// what a key does.
pub const SECTIONS: &[Section] = &[
    Section {
        name: "Global",
        scope: Scope::Everywhere,
        keys: &[
            ("q", Quit, "Exit rspc"),
            ("?", ShowHelp, "Show keybinds"),
            (
                "oI",
                ShowCurrentSongInfo,
                "Show info about the current song",
            ),
            (">", NextTrack, "Play the next song in the queue"),
            ("<", PreviousTrack, "Play the previous song in the queue"),
            ("S", Stop, "Stop playback"),
            ("z", ToggleRepeat, "Toggle repeat"),
            (
                "v",
                ToggleSingle,
                "Stop after one song, or repeat it when repeat is on",
            ),
            ("x", ToggleRandom, "Toggle random playback"),
            (
                "c",
                ToggleConsume,
                "Remove songs from the queue after playing",
            ),
            ("p", TogglePause, "Pause or continue playback"),
            (".", VolumeUp, "Raise volume"),
            (",", VolumeDown, "Lower volume"),
            ("f", SeekForward, "Seek the current song forwards"),
            ("b", SeekBack, "Seek the current song backwards"),
            ("<C-u>", Update, "Update the music library"),
            (
                "<C-U>",
                Rescan,
                "Rescan the music library, including unmodified files",
            ),
            (":", CommandMode, "Enter a command"),
            ("<Tab>", NextTab, "Switch to the next tab"),
            ("gt", NextTab, "Switch to the next tab"),
            ("<S-Tab>", PreviousTab, "Switch to the previous tab"),
            ("gT", PreviousTab, "Switch to the previous tab"),
            ("1", Tab(0), "Switch to the Queue tab"),
            ("2", Tab(1), "Switch to the GX tab"),
            ("3", Tab(2), "Switch to the Artists tab"),
            ("4", Tab(3), "Switch to the Liked Songs tab"),
            ("5", Tab(4), "Switch to the Albums tab"),
            ("6", Tab(5), "Switch to the Playlists tab"),
            ("7", Tab(6), "Switch to the Directories tab"),
            ("8", Tab(7), "Switch to the Search tab"),
        ],
    },
    Section {
        name: "Navigation",
        scope: Scope::Everywhere,
        keys: &[
            ("<Down>", Down, "Go down"),
            ("j", Down, "Go down"),
            ("<Up>", Up, "Go up"),
            ("k", Up, "Go up"),
            ("<Right>", Right, "Go right"),
            ("l", Right, "Go right"),
            ("<Left>", Left, "Go left"),
            ("h", Left, "Go left"),
            ("<C-d>", DownHalf, "Jump half a screen down"),
            ("<C-u>", UpHalf, "Jump half a screen up"),
            ("<C-b>", PageUp, "Jump a screen up"),
            ("<PageUp>", PageUp, "Jump a screen up"),
            ("<C-f>", PageDown, "Jump a screen down"),
            ("<PageDown>", PageDown, "Jump a screen down"),
            ("gg", Top, "Jump all the way to the top"),
            ("G", Bottom, "Jump all the way to the bottom"),
            ("/", Search, "Filter the list"),
            ("n", NextResult, "Jump to the next match of the filter"),
            (
                "N",
                PreviousResult,
                "Jump to the previous match of the filter",
            ),
            ("<C-c>", Close, "Close a popup, or clear the selection"),
            ("<Esc>", Close, "Close a popup, or clear the selection"),
            (
                "<CR>",
                Confirm,
                "Open a folder, or replace the queue with the songs in the list and play the one under the cursor",
            ),
            ("i", FocusInput, "Type into the text box under the cursor"),
        ],
    },
    Section {
        name: "Selection",
        scope: Scope::Everywhere,
        keys: &[
            ("a", Add, "Add the item to the end of the queue"),
            ("A", AddAll, "Add all items to the end of the queue"),
            (
                "J",
                MoveDown,
                "Move the item down, for example a song in the queue",
            ),
            (
                "K",
                MoveUp,
                "Move the item up, for example a song in the queue",
            ),
            (
                "m",
                Select,
                "Mark the item, for example to add several songs to a playlist",
            ),
            (
                "V",
                SelectRange,
                "Start or finish marking a range; move the cursor to extend it",
            ),
            (
                "<C-Space>",
                InvertSelection,
                "Mark what is not marked, and the other way around",
            ),
            (
                "D",
                Delete,
                "Delete marked items, or remove them from Spotify Liked Songs",
            ),
            ("<C-r>", Rename, "Rename a playlist"),
            ("oi", ShowInfo, "Show info about the item"),
            ("<C-z>", ContextMenu, "Show the menu"),
        ],
    },
    Section {
        name: "Sorting",
        scope: Scope::Everywhere,
        keys: &[
            ("sA", Sort(SortKey::Album), "Sort songs by album"),
            ("sa", Sort(SortKey::Artist), "Sort songs by artist"),
            ("sd", Sort(SortKey::Duration), "Sort songs by duration"),
            (
                "so",
                Sort(SortKey::Original),
                "Sort songs by original order",
            ),
            ("sr", Sort(SortKey::Recent), "Sort songs by date added"),
            ("st", Sort(SortKey::Title), "Sort songs by title"),
            ("ss", ReverseSort, "Reverse the order"),
        ],
    },
    Section {
        name: "Library",
        scope: Scope::Everywhere,
        keys: &[
            (
                "<C-s>l",
                ToggleLiked,
                "Add songs to Spotify Liked Songs, or remove them",
            ),
            (
                "<C-s>L",
                LikeCurrentSong,
                "Add the current song to Spotify Liked Songs",
            ),
            ("<C-s>a", SaveAll, "Add all songs to a playlist"),
            (
                "<C-s>s",
                Save,
                "Add the song under the cursor or marked songs to a playlist",
            ),
        ],
    },
    Section {
        name: "Queue",
        scope: Scope::Queue,
        keys: &[
            ("d", QueueDelete, "Remove the song from the queue"),
            ("D", QueueClear, "Clear the queue"),
            ("<CR>", QueuePlay, "Play the song"),
            ("C", QueueJumpToCurrent, "Jump to the current song"),
            ("X", QueueShuffle, "Shuffle the queue"),
        ],
    },
    Section {
        name: "GX",
        scope: Scope::Gx,
        keys: &[
            ("d", GxNextView, "Arrange the galaxy by something else"),
            ("m", GxNextView, "Arrange the galaxy by something else"),
            (
                "M",
                GxPreviousView,
                "Arrange the galaxy by the previous thing",
            ),
            ("D", GxReset, "Clear all GX boxes"),
        ],
    },
];

type Key = (KeyCode, KeyModifiers);

fn parse(text: &str) -> Vec<Key> {
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let named = rest.strip_prefix('<').and_then(|rest| rest.split_once('>'));
        let Some((mut name, after)) = named else {
            keys.push((KeyCode::Char(first), KeyModifiers::NONE));
            rest = &rest[first.len_utf8()..];
            continue;
        };
        let mut modifiers = KeyModifiers::NONE;
        for (prefix, modifier) in [("C-", KeyModifiers::CONTROL), ("S-", KeyModifiers::SHIFT)] {
            if let Some(rest) = name.strip_prefix(prefix) {
                name = rest;
                modifiers |= modifier;
            }
        }
        let code = match name {
            "Tab" if modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
            "Tab" => KeyCode::Tab,
            "Esc" => KeyCode::Esc,
            "CR" => KeyCode::Enter,
            "Space" => KeyCode::Char(' '),
            "Up" => KeyCode::Up,
            "Down" => KeyCode::Down,
            "Left" => KeyCode::Left,
            "Right" => KeyCode::Right,
            "PageUp" => KeyCode::PageUp,
            "PageDown" => KeyCode::PageDown,
            _ => KeyCode::Char(name.chars().next().unwrap_or_default()),
        };
        keys.push((code, modifiers - KeyModifiers::SHIFT));
        rest = after;
    }
    keys
}

/// Terminals differ in whether they report Shift next to an uppercase letter.
fn normalize(event: KeyEvent) -> Key {
    let mut modifiers = event.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT);
    let code = match event.code {
        KeyCode::Char(ch) if event.modifiers.contains(KeyModifiers::SHIFT) => {
            KeyCode::Char(ch.to_uppercase().next().unwrap_or(ch))
        }
        // This is how some terminals send Ctrl-Space.
        KeyCode::Null => {
            modifiers |= KeyModifiers::CONTROL;
            KeyCode::Char(' ')
        }
        code => code,
    };
    (code, modifiers)
}

/// Collects keys until they form a shortcut.
pub struct Keys {
    bindings: Vec<(Vec<Key>, Scope, Action)>,
    pending: Vec<Key>,
    /// When to stop waiting for another key.
    pub deadline: Option<Instant>,
}

impl Keys {
    pub fn new() -> Self {
        let bindings = SECTIONS.iter().rev().flat_map(|section| {
            let keys = section.keys.iter();
            keys.map(|(keys, action, _)| (parse(keys), section.scope, *action))
        });
        Self {
            bindings: bindings.collect(),
            pending: Vec::new(),
            deadline: None,
        }
    }

    fn matches(&self, scope: Scope) -> Vec<Action> {
        let bindings = self.bindings.iter();
        bindings
            .filter(|(keys, of, _)| {
                *keys == self.pending && (*of == Scope::Everywhere || *of == scope)
            })
            .map(|(_, _, action)| *action)
            .collect()
    }

    /// What this key means, most specific meaning first.
    pub fn press(&mut self, event: KeyEvent, scope: Scope) -> Vec<Action> {
        self.deadline = None;
        self.pending.push(normalize(event));
        let longer = self
            .bindings
            .iter()
            .any(|(keys, _, _)| keys.len() > self.pending.len() && keys.starts_with(&self.pending));
        if longer {
            self.deadline = Some(Instant::now() + Duration::from_secs(1));
            return Vec::new();
        }
        self.finish(scope)
    }

    /// No other key follows.
    pub fn finish(&mut self, scope: Scope) -> Vec<Action> {
        let actions = self.matches(scope);
        self.pending.clear();
        self.deadline = None;
        actions
    }

    pub fn pending(&self) -> String {
        let keys = self.pending.iter().map(|(code, modifiers)| {
            let control = modifiers.contains(KeyModifiers::CONTROL);
            match code {
                KeyCode::Char(ch) if control => format!("<C-{ch}>"),
                KeyCode::Char(ch) => ch.to_string(),
                _ => String::new(),
            }
        });
        keys.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_mean_what_the_help_says() {
        let mut keys = Keys::new();
        for section in SECTIONS {
            for (text, action, _) in section.keys {
                let mut found = Vec::new();
                for (code, modifiers) in parse(text) {
                    found = keys.press(KeyEvent::new(code, modifiers), section.scope);
                }
                assert!(found.contains(action), "{text}: {found:?}");
            }
        }
        let shifted = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::SHIFT);
        assert_eq!(keys.press(shifted, Scope::Everywhere), [Bottom]);
        let mut press =
            |ch, scope| keys.press(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), scope);
        assert_eq!(press('D', Scope::Queue), [QueueClear, Delete]);
        assert_eq!(press('D', Scope::Everywhere), [Delete]);
        assert_eq!(press('g', Scope::Everywhere), []);
        assert_eq!(press('x', Scope::Everywhere), []);
        assert_eq!(press('x', Scope::Everywhere), [ToggleRandom]);
    }
}
