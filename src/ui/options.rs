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
    OPTIONS.set(options.clamped());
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

pub fn switch_names() -> impl Iterator<Item = &'static str> {
    SWITCHES.iter().map(|(name, ..)| *name)
}

pub fn names() -> impl Iterator<Item = &'static str> {
    switch_names().chain(NUMBERS.iter().map(|(name, _)| *name))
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

/// Change an option as in `:set`, such as `rnu`, `nornu`, `rnu!` or `so=5`.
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
    let without_no = name.strip_prefix("no").and_then(find);
    if let Some((long, _, field)) = find(name) {
        let value = field(&mut options);
        match rest {
            "" => *value = true,
            "!" => *value = !*value,
            "?" => return Ok(Some(format!("{}{long}", if *value { "" } else { "no" }))),
            "=unnamed" | "=unnamedplus" if *long == "clipboard" => *value = true,
            "=" if *long == "clipboard" => *value = false,
            _ => return Err(unknown()),
        }
    } else if let Some((.., field)) = without_no.filter(|_| rest.is_empty()) {
        *field(&mut options) = false;
    } else {
        let mut numbers = NUMBERS.iter();
        let found = numbers.find(|(long, short)| name == *long || name == *short);
        let (long, _) = found.ok_or_else(unknown)?;
        let old = number(&options, long);
        if matches!(rest, "" | "?") {
            return Ok(Some(format!("{long}={old}")));
        }
        let new: u64 = (rest.strip_prefix('='))
            .and_then(|value| value.parse().ok())
            .ok_or_else(unknown)?;
        match *long {
            "scrolloff" => {
                options.scroll_off = new.min(crate::config::MAX_SCROLL_OFF as u64) as usize
            }
            _ => options.timeout = new.min(crate::config::MAX_VIM_TIMEOUT),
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
        for text in ["nu", "rnu!", "nowrapscan", "so=7", "cb"] {
            assert_eq!(set(text), Ok(None), "{text}");
        }
        let options = get();
        assert!(options.number && options.relative_number && options.clipboard);
        assert!(!options.wrap_scan);
        assert_eq!(options.scroll_off, 7);
        assert_eq!(set("nu?"), Ok(Some("number".into())));
        assert_eq!(set("ws?"), Ok(Some("nowrapscan".into())));
        assert_eq!(set("so"), Ok(Some("scrolloff=7".into())));
        assert_eq!(set("tm=9999999999999"), Ok(None));
        assert_eq!(get().timeout, crate::config::MAX_VIM_TIMEOUT);
        assert_eq!(set("cb=unnamedplus"), Ok(None));
        assert!(get().clipboard);
        assert_eq!(set("cb="), Ok(None));
        assert!(!get().clipboard);
        for text in ["fly", "nonsense", "nu=3", "so=x", "noso", ""] {
            assert!(set(text).is_err(), "{text}");
        }
    }
}
