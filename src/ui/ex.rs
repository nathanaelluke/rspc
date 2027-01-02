//! Reads commands that start with a colon, as in Vim.
use std::ops::RangeInclusive;

/// Names of commands, and how many letters are enough for them.
const NAMES: [(&str, usize); 34] = [
    ("quit", 1),
    ("qall", 2),
    ("wq", 2),
    ("xit", 1),
    ("write", 1),
    ("read", 1),
    ("edit", 1),
    ("delete", 1),
    ("yank", 1),
    ("put", 2),
    ("move", 1),
    ("t", 1),
    ("copy", 2),
    ("undo", 1),
    ("redo", 3),
    ("sort", 3),
    ("global", 1),
    ("vglobal", 1),
    ("normal", 4),
    ("nohlsearch", 3),
    ("set", 2),
    ("registers", 3),
    ("mark", 2),
    ("k", 1),
    ("marks", 5),
    ("delmarks", 4),
    ("map", 3),
    ("unmap", 3),
    ("tabnext", 4),
    ("tabprevious", 4),
    ("tabfirst", 6),
    ("tablast", 4),
    ("buffer", 1),
    ("help", 1),
];

/// Commands of the player that are worth typing.
const PLAYER: [&str; 21] = [
    "add",
    "addyt",
    "clear",
    "consume",
    "next",
    "pause",
    "play",
    "previous",
    "random",
    "repeat",
    "rescan",
    "rm",
    "rspc_gx_add",
    "save",
    "seek",
    "shuffle",
    "single",
    "status",
    "stop",
    "update",
    "volume",
];

pub fn names() -> impl Iterator<Item = &'static str> {
    let names = NAMES.iter().map(|(name, _)| *name);
    names.filter(|name| name.len() > 1).chain(PLAYER)
}

/// What addresses in front of a command can refer to. Rows are counted from 1.
pub struct Place<'a> {
    pub cursor: usize,
    pub last: usize,
    pub mark: &'a dyn Fn(char) -> Option<usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Command<'a> {
    pub range: Option<RangeInclusive<usize>>,
    /// The whole name. Nothing if there is only a row to go to.
    pub name: &'static str,
    /// With an exclamation mark.
    pub bang: bool,
    pub args: &'a str,
}

fn split_number(text: &str) -> Result<(Option<usize>, &str), String> {
    let end = text.find(|ch: char| !ch.is_ascii_digit());
    let (digits, rest) = text.split_at(end.unwrap_or(text.len()));
    if digits.is_empty() {
        return Ok((None, rest));
    }
    let number = digits
        .parse()
        .map_err(|_| "There are not that many rows".to_owned())?;
    Ok((Some(number), rest))
}

impl Place<'_> {
    /// Read a row such as `5`, `.`, `$`, `'a` or `.+3`. Returns what follows.
    pub fn row<'b>(&self, text: &'b str) -> Result<(Option<usize>, &'b str), String> {
        let text = text.trim_start();
        let (mut row, mut rest) = split_number(text)?;
        if let Some(after) = text.strip_prefix('.') {
            (row, rest) = (Some(self.cursor), after);
        } else if let Some(after) = text.strip_prefix('$') {
            (row, rest) = (Some(self.last), after);
        } else if let Some(after) = text.strip_prefix('\'') {
            let mut letters = after.chars();
            let found = letters.next().and_then(self.mark);
            (row, rest) = (
                Some(found.ok_or("There is no such mark here")?),
                letters.as_str(),
            );
        }
        while let Some(sign) = rest.chars().next().filter(|ch| matches!(ch, '+' | '-')) {
            let (number, after) = split_number(&rest[1..])?;
            let (from, by) = (row.unwrap_or(self.cursor), number.unwrap_or(1));
            row = Some(if sign == '+' {
                from.saturating_add(by)
            } else {
                from.saturating_sub(by)
            });
            rest = after;
        }
        Ok((row, rest))
    }

    /// Read a command. Returns nothing if it is one for the player.
    pub fn parse<'b>(&self, line: &'b str) -> Result<Option<Command<'b>>, String> {
        let line = line.trim_start_matches(|ch: char| ch == ':' || ch.is_whitespace());
        let (range, rest) = if let Some(rest) = line.strip_prefix('%') {
            if self.last == 0 {
                return Err("The list is empty".into());
            }
            (Some(1..=self.last), rest)
        } else {
            let (first, rest) = self.row(line)?;
            let trimmed = rest.trim_start();
            if let Some(after) = trimmed.strip_prefix([',', ';']) {
                let cursor = if trimmed.starts_with(';') {
                    first.unwrap_or(self.cursor)
                } else {
                    self.cursor
                };
                let next_place = Place { cursor, ..*self };
                let (last, rest) = next_place.row(after)?;
                let a = first.unwrap_or(self.cursor);
                let b = last.unwrap_or(cursor);
                (Some(a.min(b)..=a.max(b)), rest)
            } else {
                (first.map(|row| row..=row), rest)
            }
        };
        let rest = rest.trim_start();
        let end = rest.find(|ch: char| !ch.is_ascii_alphabetic() && ch != '_');
        let (name, mut args) = rest.split_at(end.unwrap_or(rest.len()));
        if rest.trim().is_empty() {
            let row = range.map(|range| self.last.min(*range.end()));
            return Ok(row.map(|row| Command {
                range: Some(row..=row),
                name: "",
                bang: false,
                args: "",
            }));
        }
        if range.as_ref().is_some_and(|range| *range.end() > self.last) {
            return Err("There are not that many rows".into());
        }
        let bang = args.strip_prefix('!');
        let raw_args = bang.unwrap_or(args);
        args = raw_args.trim();
        // The player also deletes and moves songs, but by their place.
        let words = args.split_whitespace().count();
        let delete_place =
            name == "delete" && args.chars().next().is_some_and(|ch| ch.is_ascii_digit());
        let is_player = range.is_none() && (delete_place || name == "move" && words > 1);
        let found = NAMES
            .iter()
            .find(|(full, least)| name.len() >= *least && full.starts_with(name) && !is_player);
        match found {
            Some((name, _)) => {
                let allows_zero = matches!(*name, "put" | "read");
                if !allows_zero && range.as_ref().is_some_and(|range| *range.start() == 0) {
                    return Err("There is no row 0".into());
                }
                let args = if *name == "normal" {
                    raw_args.strip_prefix(' ').unwrap_or(raw_args.trim_start())
                } else {
                    args
                };
                Ok(Some(Command {
                    range,
                    name,
                    bang: bang.is_some(),
                    args,
                }))
            }
            None if range.is_some() => Err(format!("Not a command for rows: {name}")),
            None => Ok(None),
        }
    }
}

/// The words of a command for the player.
pub fn words(line: &str) -> Result<Vec<String>, String> {
    shell_words::split(line.trim_start_matches([':', ' '])).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_read_as_in_vim() {
        let mark = |name| (name == 'a').then_some(7);
        let place = Place {
            cursor: 3,
            last: 10,
            mark: &mark,
        };
        for (line, range, name, args) in [
            ("q", None, "quit", ""),
            ("42", Some(10..=10), "", ""),
            ("5", Some(5..=5), "", ""),
            ("$", Some(10..=10), "", ""),
            ("+2", Some(5..=5), "", ""),
            ("d", None, "delete", ""),
            ("%y a", Some(1..=10), "yank", "a"),
            ("2,4d", Some(2..=4), "delete", ""),
            (".,$d", Some(3..=10), "delete", ""),
            (".,+1m0", Some(3..=4), "move", "0"),
            ("'a,.t $", Some(3..=7), "t", "$"),
            ("delete", None, "delete", ""),
            ("g/a b/d", None, "global", "/a b/d"),
            ("sor! title", None, "sort", "title"),
            ("se rnu", None, "set", "rnu"),
            ("noh", None, "nohlsearch", ""),
            ("ma x", None, "mark", "x"),
            ("marks", None, "marks", ""),
            ("5;+2d", Some(5..=7), "delete", ""),
            ("d _", None, "delete", "_"),
            ("delete a", None, "delete", "a"),
            ("w _mix", None, "write", "_mix"),
            ("0put", Some(0..=0), "put", ""),
            ("norm j ", None, "normal", "j "),
        ] {
            let found = place.parse(line).unwrap().unwrap();
            assert_eq!(
                (found.range, found.name, found.args),
                (range, name, args),
                "{line}"
            );
        }
        for line in ["delete 3", "move 1 2", "volume +5", "rspc_gx", "stop", ""] {
            assert_eq!(place.parse(line), Ok(None), "{line}");
        }
        for line in [
            "1,99d",
            "'b",
            "2fly",
            "0d",
            "99999999999999999999999999d",
            "1,99999999999999999999999999d",
        ] {
            assert!(place.parse(line).is_err(), "{line}");
        }
        assert_eq!(words(":add \"a b\"").unwrap(), ["add", "a b"]);
    }
}
