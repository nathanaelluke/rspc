//! Reads commands that start with a colon, as in Vim.
use std::ops::RangeInclusive;

/// Names of commands, and how many letters are enough for them.
const NAMES: [(&str, usize); 54] = [
    ("quit", 1),
    ("quitall", 5),
    ("qall", 2),
    ("wq", 2),
    ("wqall", 3),
    ("xit", 1),
    ("xall", 2),
    ("exit", 3),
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
    ("earlier", 2),
    ("later", 3),
    ("sort", 3),
    ("global", 1),
    ("vglobal", 1),
    ("normal", 4),
    ("nohlsearch", 3),
    ("set", 2),
    ("registers", 3),
    ("display", 2),
    ("mark", 2),
    ("k", 1),
    ("marks", 5),
    ("delmarks", 4),
    ("jumps", 2),
    ("history", 3),
    ("map", 3),
    ("unmap", 3),
    ("tabs", 4),
    ("tabnext", 4),
    ("tabprevious", 4),
    ("tabNext", 4),
    ("tabfirst", 6),
    ("tabrewind", 4),
    ("tablast", 4),
    ("buffer", 1),
    ("bnext", 2),
    ("bprevious", 2),
    ("bNext", 2),
    ("file", 1),
    ("version", 2),
    ("help", 1),
    ("redraw", 4),
    ("next", 1),
    ("previous", 4),
];

/// Commands of the player that are worth typing.
const PLAYER: [&str; 18] = [
    "add",
    "clear",
    "consume",
    "pause",
    "play",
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

fn split_number(text: &str) -> (Option<usize>, &str) {
    let end = text.find(|ch: char| !ch.is_ascii_digit());
    let (digits, rest) = text.split_at(end.unwrap_or(text.len()));
    (digits.parse().ok(), rest)
}

impl Place<'_> {
    /// Read a row such as `5`, `.`, `$`, `'a` or `.+3`. Returns what follows.
    pub fn row<'b>(&self, text: &'b str) -> Result<(Option<usize>, &'b str), String> {
        let text = text.trim_start();
        let (mut row, mut rest) = split_number(text);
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
            let (number, after) = split_number(&rest[1..]);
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
            (Some(1..=self.last), rest)
        } else {
            let (first, rest) = self.row(line)?;
            match rest.trim_start().strip_prefix([',', ';']) {
                Some(rest) => {
                    let (last, rest) = self.row(rest)?;
                    let ends = [first, last].map(|row| row.unwrap_or(self.cursor));
                    (Some(ends[0].min(ends[1])..=ends[0].max(ends[1])), rest)
                }
                None => (first.map(|row| row..=row), rest),
            }
        };
        let rest = rest.trim();
        let end = rest.find(|ch: char| !ch.is_ascii_alphabetic());
        let (name, mut args) = rest.split_at(end.unwrap_or(rest.len()));
        if rest.is_empty() {
            let row = range.map(|range| self.last.min(*range.end()));
            return Ok(row.map(|row| Command {
                range: Some(row..=row),
                name: "",
                bang: false,
                args,
            }));
        }
        if range.as_ref().is_some_and(|range| *range.end() > self.last) {
            return Err("There are not that many rows".into());
        }
        let bang = args.strip_prefix('!');
        args = bang.unwrap_or(args).trim();
        // The player also deletes and moves songs, but by their place.
        let words = args.split_whitespace().count();
        let is_player = range.is_none()
            && (args.starts_with('_')
                || name == "delete" && words > 0
                || name == "move" && words > 1);
        let found = NAMES
            .iter()
            .find(|(full, least)| name.len() >= *least && full.starts_with(name) && !is_player);
        match found {
            Some((name, _)) => Ok(Some(Command {
                range,
                name,
                bang: bang.is_some(),
                args,
            })),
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
        for line in ["1,99d", "'b", "2fly"] {
            assert!(place.parse(line).is_err(), "{line}");
        }
        assert_eq!(words(":add \"a b\"").unwrap(), ["add", "a b"]);
    }
}
