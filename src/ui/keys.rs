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
    #[serde(rename = "SwitchToTab", deserialize_with = "tab_with_name")]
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
    Undo,
    Redo,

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

fn tab_with_name<'de, D: Deserializer<'de>>(from: D) -> Result<usize, D::Error> {
    let name = String::deserialize(from)?;
    let tab = super::TABS.iter().position(|tab| *tab == name);
    tab.ok_or_else(|| D::Error::custom(format!("there is no tab {name:?}")))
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
            ("7", Tab(6), "Switch to the People tab"),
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
            ("u", Undo, "Undo a change on the GX or Search tab"),
            ("<C-r>", Redo, "Redo a change on the GX or Search tab"),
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

/// Returns nothing if there is no such key.
fn parse(text: &str) -> Option<Vec<Key>> {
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
        for (prefix, modifier) in [
            ("C-", KeyModifiers::CONTROL),
            ("A-", KeyModifiers::ALT),
            ("S-", KeyModifiers::SHIFT),
        ] {
            if let Some(rest) = name.strip_prefix(prefix) {
                name = rest;
                modifiers |= modifier;
            }
        }
        let code = match name {
            "Tab" if modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
            "Tab" => KeyCode::Tab,
            "Esc" => KeyCode::Esc,
            "CR" | "Enter" => KeyCode::Enter,
            "Space" => KeyCode::Char(' '),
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
                    (letter, "") => KeyCode::Char(letter),
                    ('F', number) => KeyCode::F(number.parse().ok()?),
                    _ => return None,
                }
            }
        };
        keys.push((code, modifiers - KeyModifiers::SHIFT));
        rest = after;
    }
    (!keys.is_empty()).then_some(keys)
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
    /// In the order of the sections.
    pub shortcuts: Vec<Shortcut>,
    pending: Vec<Key>,
    /// When to stop waiting for another key.
    pub deadline: Option<Instant>,
}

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
            for action in actions {
                let usual = SECTIONS.iter().enumerate().find_map(|(section, of)| {
                    let found = of.keys.iter().find(|(_, other, _)| *other == action)?;
                    Some((section, found.2))
                });
                let (section, description) = usual.expect("every action has a key");
                self.shortcuts.push(Shortcut {
                    section,
                    text: text.clone(),
                    keys: keys.clone(),
                    action,
                    description,
                });
            }
        }
        self.shortcuts.sort_by_key(|shortcut| shortcut.section);
        result
    }

    fn matches(&self, scope: Scope) -> Vec<Action> {
        let shortcuts = self.shortcuts.iter().rev();
        let found = shortcuts.filter(|shortcut| {
            let of = SECTIONS[shortcut.section].scope;
            shortcut.keys == self.pending && (of == Scope::Everywhere || of == scope)
        });
        found.map(|shortcut| shortcut.action).collect()
    }

    /// What this key means, most specific meaning first.
    pub fn press(&mut self, event: KeyEvent, scope: Scope) -> Vec<Action> {
        self.deadline = None;
        self.pending.push(normalize(event));
        let longer = self
            .shortcuts
            .iter()
            .map(|shortcut| &shortcut.keys)
            .any(|keys| keys.len() > self.pending.len() && keys.starts_with(&self.pending));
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
                for (code, modifiers) in parse(text).unwrap() {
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

    #[test]
    fn the_config_changes_keys() {
        let customized = |config: &str| {
            let mut keys = Keys::new();
            let result = keys.customize(RawValue::from_ron(config).unwrap());
            (keys, result)
        };
        let press = |keys: &mut Keys, code, modifiers, scope| {
            keys.press(KeyEvent::new(code, modifiers), scope)
        };
        let none = KeyModifiers::NONE;
        let (mut keys, result) = customized(
            r#"{"<Space>": TogglePause, "D": QueueShuffle, "<Del>": [QueueDelete, Delete],
                "q": [], "<A-l>": SwitchToTab("Liked Songs"), "<F5>": Sort(Title)}"#,
        );
        assert_eq!(result, Ok(()));
        let space = KeyCode::Char(' ');
        assert_eq!(press(&mut keys, space, none, Scope::Gx), [TogglePause]);
        let (shuffle, quit) = (KeyCode::Char('D'), KeyCode::Char('q'));
        assert_eq!(
            press(&mut keys, shuffle, none, Scope::Queue),
            [QueueShuffle]
        );
        assert_eq!(press(&mut keys, shuffle, none, Scope::Gx), []);
        assert_eq!(press(&mut keys, quit, none, Scope::Queue), []);
        let delete = press(&mut keys, KeyCode::Delete, none, Scope::Queue);
        assert_eq!(delete, [QueueDelete, Delete]);
        let letter = KeyCode::Char('l');
        let liked = press(&mut keys, letter, KeyModifiers::ALT, Scope::Queue);
        assert_eq!(liked, [Tab(3)]);
        let sort = press(&mut keys, KeyCode::F(5), none, Scope::Queue);
        assert_eq!(sort, [Sort(SortKey::Title)]);
        assert_eq!(
            press(&mut keys, KeyCode::Char('p'), none, Scope::Gx),
            [TogglePause]
        );

        // One mistake leaves the other keys alone.
        for wrong in ["\"<Foo>\": Quit", "\"y\": Fly", "\"\": Quit"] {
            let (mut keys, result) = customized(&format!("{{{wrong}, \"w\": Quit}}"));
            assert!(result.is_err(), "{wrong}");
            assert_eq!(
                press(&mut keys, KeyCode::Char('w'), none, Scope::Gx),
                [Quit]
            );
        }
        // This is how versions before 0.3.0 had it.
        assert!(
            customized("(global: {\"q\": Quit})")
                .1
                .unwrap_err()
                .contains("0.2")
        );
    }
}
