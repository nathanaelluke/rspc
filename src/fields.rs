//! Lines of names and values, as in MPD's replies.
use std::fmt::{Display, Write as _};

/// A value ends with its line.
pub fn on_one_line(value: &str) -> String {
    value.replace(['\n', '\r', '\0'], " ")
}

#[derive(Debug, Default)]
pub struct Fields(String);
impl Fields {
    pub fn add(&mut self, name: &str, value: impl Display) {
        let value = on_one_line(&value.to_string());
        writeln!(self.0, "{name}: {value}").expect("a string takes any text");
    }
    /// Add lines that are already in this form.
    pub fn extend(&mut self, lines: &str) {
        self.0.push_str(lines);
    }
    pub fn into_text(self) -> String {
        self.0
    }
}

/// The names and values in a text.
pub fn parse(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines().filter_map(|line| line.split_once(": "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_stay_on_their_line() {
        let mut fields = Fields::default();
        fields.add("error", "first\nsecond: third");
        fields.add("volume", 7);
        let text = fields.into_text();
        let read: Vec<_> = parse(&text).collect();
        assert_eq!(read, [("error", "first second: third"), ("volume", "7")]);
    }
}
