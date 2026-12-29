//! Key-value line builder for MPD replies.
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
    pub fn add_json(&mut self, name: &str, value: &impl serde::Serialize) -> anyhow::Result<()> {
        self.add(name, serde_json::to_string(value)?);
        Ok(())
    }
    pub fn into_text(self) -> String {
        self.0
    }
}

/// The names and values in a text.
pub fn parse(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines().filter_map(|line| line.split_once(": "))
}

/// The first value with this name.
pub fn get<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    parse(text).find_map(|(key, value)| (key == name).then_some(value))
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
