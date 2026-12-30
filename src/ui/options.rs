//! The options from Vim, which `:set` can change while the interface runs.
use std::cell::{Cell, RefCell};

use crate::config::VimSettings;

thread_local! {
    static OPTIONS: Cell<VimSettings> = Cell::new(VimSettings::default());
    static SEARCH: RefCell<String> = const { RefCell::new(String::new()) };
}

pub fn get() -> VimSettings {
    OPTIONS.get()
}
pub fn change(options: VimSettings) {
    OPTIONS.set(options);
}

/// What was searched for last, in any list.
pub fn last_search() -> String {
    SEARCH.with_borrow(Clone::clone)
}
pub fn remember_search(text: &str) {
    if !text.is_empty() {
        SEARCH.set(text.to_owned());
    }
}

/// Long and short names, and what they are in the config.
type Switch = (
    &'static str,
    &'static str,
    fn(&mut VimSettings) -> &mut bool,
);
const SWITCHES: [Switch; 9] = [
    ("number", "nu", |o| &mut o.number),
    ("relativenumber", "rnu", |o| &mut o.relative_number),
    ("wrapscan", "ws", |o| &mut o.wrap_scan),
    ("ignorecase", "ic", |o| &mut o.ignore_case),
    ("smartcase", "scs", |o| &mut o.smart_case),
    ("incsearch", "is", |o| &mut o.incremental_search),
    ("hlsearch", "hls", |o| &mut o.highlight_search),
    ("clipboard", "cb", |o| &mut o.clipboard),
    ("ruler", "ru", |o| &mut o.ruler),
];
const NUMBERS: [(&str, &str); 2] = [("scrolloff", "so"), ("timeoutlen", "tm")];

pub fn names() -> impl Iterator<Item = &'static str> {
    let switches = SWITCHES.iter().map(|(name, ..)| *name);
    switches.chain(NUMBERS.iter().map(|(name, _)| *name))
}

fn number(options: &VimSettings, name: &str) -> u64 {
    match name {
        "scrolloff" => options.scroll_off as u64,
        _ => options.timeout,
    }
}

/// All options with their values.
pub fn list() -> Vec<[String; 2]> {
    let mut options = get();
    let mut rows = Vec::new();
    for (name, _, field) in SWITCHES {
        let value = if *field(&mut options) { "on" } else { "off" };
        rows.push([name.to_owned(), value.to_owned()]);
    }
    for (name, _) in NUMBERS {
        rows.push([name.to_owned(), number(&options, name).to_string()]);
    }
    rows
}

/// Change an option as in `:set`, such as `rnu`, `nornu`, `rnu!`, `so=5` or `so&`.
/// Returns its value if that is all that was asked for.
pub fn set(text: &str) -> Result<Option<String>, String> {
    let unknown = || format!("Unknown option: {text}");
    let mut options = get();
    let end = text.find(|ch: char| !ch.is_ascii_alphabetic());
    let (name, rest) = text.split_at(end.unwrap_or(text.len()));
    let find = |name: &str| {
        let mut switches = SWITCHES.iter();
        switches.find(|(long, short, _)| name == *long || name == *short)
    };
    let without = |prefix| name.strip_prefix(prefix).and_then(find);
    if text == "all&" {
        options = VimSettings::default();
    } else if let Some((long, _, field)) = find(name) {
        let value = field(&mut options);
        match rest {
            "" => *value = true,
            "!" => *value = !*value,
            "&" => *value = *field(&mut VimSettings::default()),
            "?" => return Ok(Some(format!("{}{long}", if *value { "" } else { "no" }))),
            // As in `clipboard=unnamedplus`.
            _ if *long == "clipboard" && rest.starts_with(['=', '+', '^']) => {
                *value = rest.contains("unnamed");
            }
            _ => return Err(unknown()),
        }
    } else if let Some((.., field)) = without("no").filter(|_| rest.is_empty()) {
        *field(&mut options) = false;
    } else if let Some((.., field)) = without("inv").filter(|_| rest.is_empty()) {
        let value = field(&mut options);
        *value = !*value;
    } else {
        let mut numbers = NUMBERS.iter();
        let found = numbers.find(|(long, short)| name == *long || name == *short);
        let (long, _) = found.ok_or_else(unknown)?;
        let old = number(&options, long);
        let parse = |text: &str| text.parse::<u64>().map_err(|_| unknown());
        let new = match rest {
            "" | "?" => return Ok(Some(format!("{long}={old}"))),
            "&" => number(&VimSettings::default(), long),
            _ => match rest.split_once('=').ok_or_else(unknown)? {
                ("", value) => parse(value)?,
                ("+", value) => old.saturating_add(parse(value)?),
                ("-", value) => old.saturating_sub(parse(value)?),
                _ => return Err(unknown()),
            },
        };
        match *long {
            "scrolloff" => options.scroll_off = new as usize,
            _ => options.timeout = new,
        }
    }
    change(options);
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_set_as_in_vim() {
        change(VimSettings::default());
        for text in [
            "nu",
            "rnu!",
            "nowrapscan",
            "so=5",
            "so+=2",
            "clipboard=unnamedplus",
        ] {
            assert_eq!(set(text), Ok(None), "{text}");
        }
        let options = get();
        assert!(options.number && options.relative_number && options.clipboard);
        assert!(!options.wrap_scan);
        assert_eq!(options.scroll_off, 7);
        assert_eq!(set("nu?"), Ok(Some("number".into())));
        assert_eq!(set("ws?"), Ok(Some("nowrapscan".into())));
        assert_eq!(set("so"), Ok(Some("scrolloff=7".into())));
        for text in ["fly", "nonsense", "nu=3", "so=x", "noso", ""] {
            assert!(set(text).is_err(), "{text}");
        }
        assert_eq!(set("invnu"), Ok(None));
        assert_eq!(set("all&"), Ok(None));
        assert_eq!(get(), VimSettings::default());
    }
}
