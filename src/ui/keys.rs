//! The keyboard shortcuts.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ron::value::RawValue;
use serde::{Deserialize, Deserializer, de::Error};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use super::sort::SortKey;

/// These names are also used in the config.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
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
    LastTab,
    #[serde(rename = "SwitchToTab", deserialize_with = "tab_with_name")]
    Tab(usize),
    JumpBack,
    JumpForward,
    SetMark,
    GoToMark,
    RepeatCommand,
    RepeatChange,
    Redraw,
    Increase,
    Decrease,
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
    Percent,
    ScreenTop,
    ScreenMiddle,
    ScreenBottom,
    NextAlbum,
    PreviousAlbum,
    NextArtist,
    PreviousArtist,
    ScrollDown,
    ScrollUp,
    CursorToTop,
    CursorToMiddle,
    CursorToBottom,
    ShowPosition,
    Search,
    NextResult,
    PreviousResult,
    SearchArtist,
    SearchArtistBack,
    Close,
    Confirm,
    FocusInput,
    Undo,
    Redo,

    MoveDown,
    MoveUp,
    SelectRange,
    SelectAgain,
    OtherEnd,
    WholeAlbum,
    WholeArtist,
    Register,
    Copy,
    CopyMotion,
    #[serde(alias = "QueueDelete")]
    Cut,
    CutMotion,
    Put,
    PutBefore,
    Add,
    AddAll,
    Delete,
    Rename,
    ShowInfo,
    OpenAlbum,
    OpenArtist,
    OpenLink,
    ContextMenu,
    Sort(SortKey),
    ReverseSort,
    ToggleLiked,
    Save,
    SaveAll,

    QueueClear,
    QueuePlay,
    QueueJumpToCurrent,
    QueueShuffle,

    GxNextView,
    GxPreviousView,
    GxReset,

    /// Move or copy songs to this place, for `:move` and `:copy`.
    #[serde(skip)]
    MoveTo(usize),
    #[serde(skip)]
    CopyTo(usize),
    /// Reverse-sort by a key directly, for `:sort! <key>`.
    #[serde(skip)]
    SortDescending(SortKey),
}

fn tab_with_name<'de, D: Deserializer<'de>>(from: D) -> Result<usize, D::Error> {
    let name = String::deserialize(from)?;
    let tab = super::TABS.iter().position(|tab| *tab == name);
    tab.ok_or_else(|| D::Error::custom(format!("there is no tab {name:?}")))
}

/// Where keys have a meaning of their own.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Everywhere,
    Queue,
    Gx,
    /// While a range is selected.
    Visual,
    /// After a key like `d` that waits for a motion.
    Object,
}

pub struct Section {
    pub name: &'static str,
    scope: Scope,
    keys: &'static [(&'static str, Action, &'static str)],
}

#[derive(Clone)]
pub struct Shortcut {
    /// The place of its section.
    pub section: usize,
    pub text: String,
    keys: Vec<Key>,
    action: Action,
    pub description: &'static str,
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
            ("<Space>", TogglePause, "Pause or continue playback"),
            ("+", VolumeUp, "Raise volume"),
            ("=", VolumeUp, "Raise volume"),
            ("-", VolumeDown, "Lower volume"),
            (
                "<C-a>",
                Increase,
                "Raise the volume by one, or the number in a GX box",
            ),
            (
                "<C-x>",
                Decrease,
                "Lower the volume by one, or the number in a GX box",
            ),
            ("f", SeekForward, "Seek the current song forwards"),
            ("b", SeekBack, "Seek the current song backwards"),
            (
                "<C-U>",
                Rescan,
                "Rescan the music library, including unmodified files",
            ),
            (":", CommandMode, "Enter a command"),
            (
                "@",
                RepeatCommand,
                "Repeat the last command, with : or @ after it",
            ),
            ("<Tab>", NextTab, "Switch to the next tab"),
            ("<C-PageDown>", NextTab, "Switch to the next tab"),
            (
                "gt",
                NextTab,
                "Switch to the next tab, or to the third one with 3gt",
            ),
            ("<S-Tab>", PreviousTab, "Switch to the previous tab"),
            ("<C-PageUp>", PreviousTab, "Switch to the previous tab"),
            ("gT", PreviousTab, "Switch to the previous tab"),
            ("g<Tab>", LastTab, "Switch to the tab from before"),
            ("<C-^>", LastTab, "Switch to the tab from before"),
            ("<C-6>", LastTab, "Switch to the tab from before"),
            ("<C-o>", JumpBack, "Go back to where you were"),
            ("<C-i>", JumpForward, "Go forward again after <C-o>"),
            (
                "m",
                SetMark,
                "Mark this row with a letter, as in ma, to come back with 'a",
            ),
            (
                "'",
                GoToMark,
                "Go to a mark such as 'a, to the last change with ., or back with '",
            ),
            (
                "`",
                GoToMark,
                "Go to a mark such as `a, to the last change with ., or back with `",
            ),
            ("<C-l>", Redraw, "Draw the screen again"),
            ("ZZ", Quit, "Exit rspc"),
        ],
    },
    Section {
        name: "Navigation",
        scope: Scope::Everywhere,
        keys: &[
            ("<Down>", Down, "Go down"),
            ("j", Down, "Go down"),
            ("<C-n>", Down, "Go down"),
            ("<Up>", Up, "Go up"),
            ("k", Up, "Go up"),
            ("<C-p>", Up, "Go up"),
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
            ("gg", Top, "Jump to the top, or to the row with this number"),
            ("<Home>", Top, "Jump to the top"),
            (
                "G",
                Bottom,
                "Jump to the bottom, or to the row with this number",
            ),
            ("<End>", Bottom, "Jump to the bottom"),
            ("%", Percent, "Jump to this percentage of the list"),
            ("H", ScreenTop, "Jump to the first visible row"),
            ("M", ScreenMiddle, "Jump to the middle of the screen"),
            ("L", ScreenBottom, "Jump to the last visible row"),
            ("}", NextAlbum, "Jump to the next album"),
            ("{", PreviousAlbum, "Jump to the previous album"),
            (")", NextArtist, "Jump to the next artist"),
            ("(", PreviousArtist, "Jump to the previous artist"),
            ("<C-e>", ScrollDown, "Scroll down by a row"),
            ("<C-y>", ScrollUp, "Scroll up by a row"),
            ("zt", CursorToTop, "Scroll the cursor to the top"),
            ("zz", CursorToMiddle, "Scroll the cursor to the middle"),
            ("zb", CursorToBottom, "Scroll the cursor to the bottom"),
            (
                "<C-g>",
                ShowPosition,
                "Show where in the list the cursor is",
            ),
            ("/", Search, "Filter the list"),
            ("n", NextResult, "Jump to the next match of the filter"),
            (
                "N",
                PreviousResult,
                "Jump to the previous match of the filter",
            ),
            ("*", SearchArtist, "Search for the artist under the cursor"),
            (
                "#",
                SearchArtistBack,
                "Search backwards for the artist under the cursor",
            ),
            ("<C-[>", Close, "Close a popup, or clear the selection"),
            ("<C-c>", Close, "Close a popup, or clear the selection"),
            ("<Esc>", Close, "Close a popup, or clear the selection"),
            (
                "<CR>",
                Confirm,
                "Open a folder, or replace the queue with the songs in the list and play the one under the cursor",
            ),
            ("i", FocusInput, "Type into the text box under the cursor"),
            (
                "u",
                Undo,
                "Undo a change to the queue, a playlist, or the boxes on the GX and Search tabs",
            ),
            ("<C-r>", Redo, "Redo what was undone"),
            (".", RepeatChange, "Repeat the last change"),
        ],
    },
    Section {
        name: "Selection",
        scope: Scope::Everywhere,
        keys: &[
            (
                "d",
                CutMotion,
                "Remove what the next motion covers: dd a row, dG all from here, dip an album",
            ),
            ("<Del>", Cut, "Remove the item"),
            (
                "y",
                CopyMotion,
                "Copy what the next motion covers: yy a row, yG all from here, yip an album",
            ),
            ("Y", Copy, "Copy the item"),
            ("p", Put, "Put copied or removed songs below the cursor"),
            (
                "P",
                PutBefore,
                "Put copied or removed songs above the cursor",
            ),
            (
                "\"",
                Register,
                "Use the register with this letter for the next d, y or p",
            ),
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
                "V",
                SelectRange,
                "Select rows by moving the cursor, or stop selecting",
            ),
            (
                "<C-v>",
                SelectRange,
                "Select rows by moving the cursor, or stop selecting",
            ),
            ("gv", SelectAgain, "Select the last range again"),
            (
                "D",
                Delete,
                "Delete the item, or remove it from Spotify Liked Songs",
            ),
            ("R", Rename, "Rename a playlist"),
            ("oi", ShowInfo, "Show info about the item"),
            ("gf", OpenAlbum, "Open the album of the song"),
            ("gd", OpenArtist, "Open the artist of the song"),
            ("gx", OpenLink, "Open the song in the browser"),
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
                "~",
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
                "Add the song under the cursor or the selected songs to a playlist",
            ),
        ],
    },
    Section {
        name: "Queue",
        scope: Scope::Queue,
        keys: &[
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
            ("D", GxReset, "Clear GX boxes (except Songs)"),
        ],
    },
    Section {
        name: "While selecting",
        scope: Scope::Visual,
        keys: &[
            ("o", OtherEnd, "Go to the other end of the range"),
            ("x", Cut, "Remove the selected items"),
            ("ip", WholeAlbum, "Select the whole album"),
            ("is", WholeArtist, "Select all songs of the artist in a row"),
        ],
    },
    Section {
        name: "After d or y",
        scope: Scope::Object,
        keys: &[
            ("ip", WholeAlbum, "The whole album"),
            ("ap", WholeAlbum, "The whole album"),
            ("is", WholeArtist, "All songs of the artist in a row"),
            ("as", WholeArtist, "All songs of the artist in a row"),
        ],
    },
];

type Key = (KeyCode, KeyModifiers);

/// Returns nothing if there is no such key.
fn parse(text: &str) -> Option<Vec<Key>> {
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let named = rest.strip_prefix('<').and_then(|rest| rest.split_once('>'));
        let Some((mut name, after)) = named.filter(|(name, _)| !name.is_empty()) else {
            keys.push((KeyCode::Char(first), KeyModifiers::NONE));
            rest = &rest[first.len_utf8()..];
            continue;
        };
        let mut modifiers = KeyModifiers::NONE;
        loop {
            if let Some(next) = name.strip_prefix("C-") {
                name = next;
                modifiers |= KeyModifiers::CONTROL;
            } else if let Some(next) = name.strip_prefix("A-") {
                name = next;
                modifiers |= KeyModifiers::ALT;
            } else if let Some(next) = name.strip_prefix("S-") {
                name = next;
                modifiers |= KeyModifiers::SHIFT;
            } else {
                break;
            }
        }
        // Unmodified `<j>` is three literal characters `<`, `j`, `>`, not a named key.
        if modifiers.is_empty() && name.chars().count() == 1 {
            keys.push((KeyCode::Char('<'), KeyModifiers::NONE));
            rest = &rest[1..];
            continue;
        }
        let code = match name {
            "Tab" if modifiers.contains(KeyModifiers::SHIFT) => {
                modifiers.remove(KeyModifiers::SHIFT);
                KeyCode::BackTab
            }
            "Tab" => KeyCode::Tab,
            "Esc" => KeyCode::Esc,
            "CR" | "Enter" => KeyCode::Enter,
            "Space" => {
                modifiers.remove(KeyModifiers::SHIFT);
                KeyCode::Char(' ')
            }
            "lt" => {
                modifiers.remove(KeyModifiers::SHIFT);
                KeyCode::Char('<')
            }
            "gt" => {
                modifiers.remove(KeyModifiers::SHIFT);
                KeyCode::Char('>')
            }
            "Bar" | "bar" => {
                modifiers.remove(KeyModifiers::SHIFT);
                KeyCode::Char('|')
            }
            "BS" => KeyCode::Backspace,
            "Del" => KeyCode::Delete,
            "Insert" => KeyCode::Insert,
            "Home" => KeyCode::Home,
            "End" => KeyCode::End,
            "Up" => KeyCode::Up,
            "Down" => KeyCode::Down,
            "Left" => KeyCode::Left,
            "Right" => KeyCode::Right,
            "PageUp" => KeyCode::PageUp,
            "PageDown" => KeyCode::PageDown,
            _ => {
                let mut letters = name.chars();
                match (letters.next()?, letters.as_str()) {
                    (letter, "") => {
                        let letter = if modifiers.contains(KeyModifiers::SHIFT) {
                            modifiers.remove(KeyModifiers::SHIFT);
                            letter.to_uppercase().next().unwrap_or(letter)
                        } else {
                            letter
                        };
                        KeyCode::Char(letter)
                    }
                    ('F', number) => KeyCode::F(number.parse().ok()?),
                    _ => return None,
                }
            }
        };
        keys.push((code, modifiers));
        rest = after;
    }
    (!keys.is_empty()).then_some(keys)
}

/// Terminals differ in whether they report Shift next to an uppercase letter.
pub fn normalize(event: KeyEvent) -> Key {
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
        KeyCode::BackTab => KeyCode::BackTab,
        code => {
            if !matches!(code, KeyCode::Char(_)) && event.modifiers.contains(KeyModifiers::SHIFT) {
                modifiers |= KeyModifiers::SHIFT;
            }
            code
        }
    };
    (code, modifiers)
}

/// Collects keys until they form a shortcut.
pub struct Keys {
    /// In the order of the sections.
    pub shortcuts: Vec<Shortcut>,
    /// The number in front of a shortcut.
    count: Option<usize>,
    pending: Vec<Key>,
    /// When to stop waiting for another key.
    pub deadline: Option<Instant>,
}

/// What a shortcut means, most specific meaning first. There is nothing if no
/// shortcut has these keys.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Press {
    pub actions: Vec<Action>,
    pub count: Option<usize>,
}

/// The largest number that can be typed in front of a shortcut.
pub const MAX_COUNT: usize = 99_999;

impl Keys {
    pub fn new() -> Self {
        let mut shortcuts = Vec::new();
        for (section, of) in SECTIONS.iter().enumerate() {
            shortcuts.extend(of.keys.iter().map(|&(text, action, description)| Shortcut {
                section,
                text: text.into(),
                keys: parse(text).expect("these keys exist"),
                action,
                description,
            }));
        }
        Self {
            shortcuts,
            count: None,
            pending: Vec::new(),
            deadline: None,
        }
    }

    /// Change what keys do. Each of the user's keys has an action or a list of them.
    /// The rest still applies if one is wrong.
    pub fn customize(&mut self, config: &RawValue) -> Result<(), String> {
        if config.get_ron().trim_start().starts_with('(') {
            return Err("Your `keybinds` are from rspc 0.2 and have to be written anew".into());
        }
        let config: BTreeMap<String, Box<RawValue>> = config
            .into_rust()
            .map_err(|error| format!("`keybinds` in the config is wrong: {error}"))?;
        let mut result = Ok(());
        for (text, value) in config {
            let actions = value.into_rust::<Vec<Action>>();
            let actions = actions.or_else(|_| value.into_rust().map(|action| vec![action]));
            let (Some(keys), Ok(actions)) = (parse(&text), actions) else {
                let value = value.get_ron().trim();
                result = Err(format!("Unknown keybind in the config: {text:?}: {value}"));
                continue;
            };
            self.shortcuts.retain(|shortcut| shortcut.keys != keys);
            // The one that was added last is asked first.
            for action in actions.into_iter().rev() {
                let usual = SECTIONS.iter().enumerate().find_map(|(section, of)| {
                    let found = of.keys.iter().find(|(_, other, _)| *other == action)?;
                    Some((section, found.2))
                });
                let (section, description) = usual.unwrap_or(match action {
                    Update => (0, "Update the music library"),
                    _ => (0, "Switch to a certain tab"),
                });
                self.shortcuts.push(Shortcut {
                    section,
                    text: text.clone(),
                    keys: keys.clone(),
                    action,
                    description,
                });
            }
        }
        result
    }

    /// Map one key sequence to a list of actions, without re-parsing a full map.
    pub fn set_binding(&mut self, text: &str, actions: Vec<Action>) -> Result<(), String> {
        let keys = parse(text).ok_or_else(|| format!("Unknown keybind: {text:?}"))?;
        self.shortcuts.retain(|shortcut| shortcut.keys != keys);
        for action in actions.into_iter().rev() {
            let usual = SECTIONS.iter().enumerate().find_map(|(section, of)| {
                let found = of.keys.iter().find(|(_, other, _)| *other == action)?;
                Some((section, found.2))
            });
            let (section, description) = usual.unwrap_or(match action {
                Update => (0, "Update the music library"),
                _ => (0, "Switch to a certain tab"),
            });
            self.shortcuts.push(Shortcut {
                section,
                text: text.to_owned(),
                keys: keys.clone(),
                action,
                description,
            });
        }
        Ok(())
    }

    /// Discard any half-typed count or prefix keys.
    pub fn clear(&mut self) {
        self.count = None;
        self.pending.clear();
        self.deadline = None;
    }

    /// Restore a count that was typed before a register prefix such as `2"ap`.
    pub fn set_count(&mut self, count: Option<usize>) {
        self.count = count.map(|count| count.min(MAX_COUNT));
    }

    fn active<'a>(&'a self, scopes: &'a [Scope]) -> impl DoubleEndedIterator<Item = &'a Shortcut> {
        self.shortcuts.iter().filter(move |shortcut| {
            let of = SECTIONS[shortcut.section].scope;
            of == Scope::Everywhere || scopes.contains(&of)
        })
    }

    fn meanings(&self, keys: &[Key], scopes: &[Scope]) -> Vec<Action> {
        let found = self.active(scopes).rev();
        let found = found.filter(|shortcut| shortcut.keys == keys);
        found.map(|shortcut| shortcut.action).collect()
    }

    /// Returns nothing while more keys may follow.
    pub fn press(&mut self, event: KeyEvent, scopes: &[Scope]) -> Vec<Press> {
        self.enter(normalize(event), scopes)
    }

    fn enter(&mut self, key: Key, scopes: &[Scope]) -> Vec<Press> {
        self.deadline = None;
        if let (KeyCode::Char(ch), KeyModifiers::NONE) = key
            && let Some(digit) = ch.to_digit(10)
            && self.pending.is_empty()
            && (self.count.is_some()
                || digit > 0 && !self.active(scopes).any(|shortcut| shortcut.keys[0] == key))
        {
            let count = self.count.unwrap_or(0) * 10 + digit as usize;
            self.count = Some(count.min(MAX_COUNT));
            return Vec::new();
        }
        self.pending.push(key);
        // In visual mode, `o` and `x` do not wait for a longer shortcut.
        let at_once = self.shortcuts.iter().any(|shortcut| {
            SECTIONS[shortcut.section].scope == Scope::Visual
                && scopes.contains(&Scope::Visual)
                && shortcut.keys == self.pending
        });
        let longer = self
            .active(scopes)
            .map(|shortcut| &shortcut.keys)
            .any(|keys| keys.len() > self.pending.len() && keys.starts_with(&self.pending));
        if !longer || at_once {
            return self.finish(scopes);
        }
        // Without a meaning of its own, it can only be the start of something longer.
        if !scopes.contains(&Scope::Object) && !self.meanings(&self.pending, scopes).is_empty() {
            let timeout = super::options::get().timeout;
            self.deadline = Some(Instant::now() + Duration::from_millis(timeout));
        }
        Vec::new()
    }

    /// No other key follows. If all keys together mean nothing, the first ones can still
    /// be a shortcut, and the rest another one.
    pub fn finish(&mut self, scopes: &[Scope]) -> Vec<Press> {
        self.deadline = None;
        let keys = std::mem::take(&mut self.pending);
        let count = self.count.take();
        if (count.is_some() || keys.len() > 1) && keys.last().is_some_and(|key| is_cancel(*key)) {
            return Vec::new();
        }
        let object_prefix = scopes.contains(&Scope::Object)
            || (scopes.contains(&Scope::Visual)
                && keys.len() > 1
                && self.shortcuts.iter().any(|shortcut| {
                    SECTIONS[shortcut.section].scope == Scope::Visual
                        && shortcut.keys.len() > 1
                        && shortcut.keys[0] == keys[0]
                }));
        if object_prefix {
            let actions = self.meanings(&keys, scopes);
            return if actions.is_empty() {
                vec![Press::default()]
            } else {
                vec![Press { actions, count }]
            };
        }
        for length in (1..=keys.len()).rev() {
            let actions = self.meanings(&keys[..length], scopes);
            if !actions.is_empty() {
                let mut presses = vec![Press { actions, count }];
                for key in &keys[length..] {
                    presses.extend(self.enter(*key, scopes));
                }
                return presses;
            }
        }
        vec![Press::default()]
    }

    /// The keys that were typed so far.
    pub fn pending(&self) -> String {
        let count = self.count.map(|count| count.to_string());
        let keys = self.pending.iter().map(|(code, modifiers)| {
            let control = modifiers.contains(KeyModifiers::CONTROL);
            match code {
                KeyCode::Char(ch) if control => format!("^{ch}"),
                KeyCode::Char(ch) => ch.to_string(),
                _ => String::new(),
            }
        });
        count.into_iter().chain(keys).collect()
    }
}

/// Whether this key cancels what was started.
pub fn is_cancel(key: Key) -> bool {
    let (code, modifiers) = key;
    let control = modifiers.contains(KeyModifiers::CONTROL);
    code == KeyCode::Esc || control && matches!(code, KeyCode::Char('c' | '['))
}

/// The key presses that such a text stands for.
pub fn parse_events(text: &str) -> Result<Vec<KeyEvent>, String> {
    let keys = parse(text).ok_or_else(|| format!("Unknown keys: {text}"))?;
    Ok(keys
        .into_iter()
        .map(|(code, modifiers)| KeyEvent::new(code, modifiers))
        .collect())
}

/// The key presses that such a text stands for, ignoring invalid specs.
#[cfg(test)]
pub fn events(text: &str) -> Vec<KeyEvent> {
    parse_events(text).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The actions and counts of all shortcuts in a text.
    fn typed(keys: &mut Keys, text: &str, scopes: &[Scope]) -> Vec<(Vec<Action>, Option<usize>)> {
        let presses = events(text)
            .into_iter()
            .flat_map(|event| keys.press(event, scopes));
        presses
            .map(|press| (press.actions, press.count))
            .collect::<Vec<_>>()
    }

    fn actions(keys: &mut Keys, text: &str, scopes: &[Scope]) -> Vec<Action> {
        let mut found = typed(keys, text, scopes);
        found.extend((keys.finish(scopes).into_iter()).map(|press| (press.actions, press.count)));
        found.into_iter().flat_map(|(actions, _)| actions).collect()
    }

    #[test]
    fn keys_mean_what_the_help_says() {
        let mut keys = Keys::new();
        for section in SECTIONS {
            for (text, action, _) in section.keys {
                let found = actions(&mut keys, text, &[section.scope]);
                assert!(found.contains(action), "{text}: {found:?}");
            }
        }
        let shifted = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::SHIFT);
        assert_eq!(keys.press(shifted, &[])[0].actions, [Bottom]);
        assert_eq!(
            actions(&mut keys, "D", &[Scope::Queue]),
            [QueueClear, Delete]
        );
        assert_eq!(actions(&mut keys, "D", &[]), [Delete]);
        assert_eq!(actions(&mut keys, "gQx", &[]), [ToggleRandom]);
    }

    #[test]
    fn numbers_and_longer_shortcuts_work_as_in_vim() {
        let mut keys = Keys::new();
        let mut keys = |text: &str, scopes: &[Scope]| typed(&mut keys, text, scopes);
        assert_eq!(keys("10j", &[]), [(vec![Down], Some(10))]);
        assert_eq!(keys("3gt", &[]), [(vec![NextTab], Some(3))]);
        assert_eq!(keys("5<Esc>G", &[]), [(vec![Bottom], None)]);
        assert_eq!(keys("999999G", &[]), [(vec![Bottom], Some(MAX_COUNT))]);
        // `z` alone would be complete, but `zz` is as well.
        assert_eq!(keys("z", &[]), []);
        assert_eq!(keys("z", &[]), [(vec![CursorToMiddle], None)]);
        assert_eq!(
            keys("zx", &[]),
            [(vec![ToggleRepeat], None), (vec![ToggleRandom], None)]
        );
        assert_eq!(keys("gQ", &[]), [(vec![], None)]);
        assert_eq!(keys("o", &[Scope::Visual]), [(vec![OtherEnd], None)]);
        assert_eq!(keys("ap", &[Scope::Object]), [(vec![WholeAlbum], None)]);
        assert_eq!(keys("ap", &[]), [(vec![Add], None), (vec![Put], None)]);
        // Esc cancels pending prefix keys instead of running `z`.
        assert_eq!(keys("z<Esc>", &[]), []);
        // Aborting an object/visual prefix must not execute trailing keys.
        assert_eq!(keys("aq", &[Scope::Object]), [(vec![], None)]);
        assert_eq!(keys("iq", &[Scope::Visual]), [(vec![], None)]);
        // Modifier order, shifted letters/special keys, and literal `<>` / `<lt>`.
        assert_eq!(parse("<S-a>"), parse("A"));
        assert_eq!(parse("<C-S-u>"), parse("<C-U>"));
        assert_eq!(parse("<A-C-x>"), parse("<C-A-x>"));
        assert_ne!(parse("<S-Up>"), parse("<Up>"));
        assert_eq!(parse("<>").unwrap().len(), 2);
        assert_eq!(parse("<lt>"), parse("<"));
        assert!(parse_events("<BadKey>").is_err());
    }

    #[test]
    fn the_config_changes_keys() {
        let customized = |config: &str| {
            let mut keys = Keys::new();
            let result = keys.customize(RawValue::from_ron(config).unwrap());
            (keys, result)
        };
        let (mut keys, result) = customized(
            r#"{"w": TogglePause, "D": QueueShuffle, "<Del>": [QueueDelete, Delete],
                "q": [], "<A-l>": SwitchToTab("Liked Songs"), "<F5>": Sort(Title),
                "2": SwitchToTab("GX"), "x": [ToggleRandom, Cut]}"#,
        );
        assert_eq!(result, Ok(()));
        assert_eq!(actions(&mut keys, "x", &[]), [ToggleRandom, Cut]);
        let queue = &[Scope::Queue];
        assert_eq!(actions(&mut keys, "w", &[Scope::Gx]), [TogglePause]);
        assert_eq!(actions(&mut keys, "<Space>", queue), [TogglePause]);
        assert_eq!(actions(&mut keys, "D", queue), [QueueShuffle]);
        assert_eq!(actions(&mut keys, "D", &[Scope::Gx]), []);
        assert_eq!(actions(&mut keys, "q", queue), []);
        assert_eq!(actions(&mut keys, "<Del>", queue), [Cut, Delete]);
        assert_eq!(actions(&mut keys, "<A-l>", queue), [Tab(3)]);
        assert_eq!(actions(&mut keys, "<F5>", queue), [Sort(SortKey::Title)]);
        // A number can be a shortcut, but also a part of a larger number.
        assert_eq!(actions(&mut keys, "2", queue), [Tab(1)]);
        assert_eq!(typed(&mut keys, "12j", queue), [(vec![Down], Some(12))]);

        // One mistake leaves the other keys alone.
        for wrong in ["\"<Foo>\": Quit", "\"y\": Fly", "\"\": Quit"] {
            let (mut keys, result) = customized(&format!("{{{wrong}, \"w\": Quit}}"));
            assert!(result.is_err(), "{wrong}");
            assert_eq!(actions(&mut keys, "w", &[]), [Quit]);
        }
        // This is how versions before 0.3.0 had it.
        let old = customized("(global: {\"q\": Quit})").1;
        assert!(old.unwrap_err().contains("0.2"));
    }
}
