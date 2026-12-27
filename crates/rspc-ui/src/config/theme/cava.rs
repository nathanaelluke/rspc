use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result, bail, ensure};
use crossterm::style::Color as CrosstermColor;
use itertools::Itertools;
use ratatui::{prelude::IntoCrossterm, style::Color as RatatuiColor};
use serde::{Deserialize, Deserializer, Serialize};

use super::{ConfigColor, style::parse_color};
use crate::shared::ext::vec::VecExt;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CavaThemeFile {
    pub bar_symbols: Vec<char>,
    pub inverted_bar_symbols: Vec<char>,
    pub bg_color: Option<String>,
    pub bar_color: CavaColorFile,
    pub bar_spacing: u16,
    pub bar_width: u16,
    pub orientation: Orientation,
}

impl Default for CavaThemeFile {
    fn default() -> Self {
        Self {
            bar_symbols: "▁▂▃▄▅▆▇█".chars().collect(),
            inverted_bar_symbols: "▔🮂🮃▀🮄🮅🮆█".chars().collect(),
            bg_color: None,
            bar_color: CavaColorFile::Single("blue".into()),
            bar_spacing: 1,
            bar_width: 1,
            orientation: Orientation::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CavaTheme {
    pub bar_symbols: Vec<String>,
    pub inverted_bar_symbols: Vec<String>,
    pub bg_color: CrosstermColor,
    pub bar_color: CavaColor,
    pub bar_spacing: u16,
    pub bar_width: u16,
    pub orientation: Orientation,
}

impl Default for CavaTheme {
    fn default() -> Self {
        Self {
            bar_symbols: "▁▂▃▄▅▆▇█".chars().map(|c| c.to_string()).collect(),
            inverted_bar_symbols: "▔🮂🮃▀🮄🮅🮆█".chars().map(|c| c.to_string()).collect(),
            bg_color: CrosstermColor::Black,
            bar_color: CavaColor::Single(CrosstermColor::Blue),
            bar_spacing: 1,
            bar_width: 1,
            orientation: Orientation::default(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Orientation {
    Top,
    #[default]
    Bottom,
    Horizontal,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum CavaColorFile {
    Single(String),
    Rows(#[serde(deserialize_with = "vec_with_min_len_1")] Vec<String>),
    Gradient(#[serde(deserialize_with = "map_with_min_2_elements")] HashMap<u8, String>),
}

#[derive(Debug, Clone)]
pub enum CavaColor {
    Single(CrosstermColor),
    Rows(Vec<CrosstermColor>),
    Gradient(Vec<CrosstermColor>),
}

impl Default for CavaColor {
    fn default() -> Self {
        Self::Single(CrosstermColor::Reset)
    }
}

impl Default for CavaColorFile {
    fn default() -> Self {
        Self::Single("blue".into())
    }
}

fn lerp_u8(a: u8, b: u8, t: f64) -> u8 {
    let result = a as f64 + (b as f64 - a as f64) * t;
    result.round().clamp(0.0, 255.0) as u8
}

impl CavaThemeFile {
    pub fn into_config(self, default_bg_color: Option<RatatuiColor>) -> Result<CavaTheme> {
        let color = |color: &str| -> Result<CrosstermColor> {
            Ok(RatatuiColor::from(ConfigColor::try_from(color.as_bytes())?).into_crossterm())
        };
        let widen = |symbols: Vec<char>| -> Vec<String> {
            symbols
                .into_iter()
                .map(|c| c.to_string().repeat(self.bar_width as usize))
                .collect()
        };

        Ok(CavaTheme {
            bar_symbols: widen(self.bar_symbols),
            inverted_bar_symbols: widen(self.inverted_bar_symbols),
            bar_spacing: self.bar_spacing,
            bar_width: self.bar_width,
            orientation: self.orientation,
            bg_color: parse_color(self.bg_color.as_deref())?
                .or(default_bg_color)
                .map_or(CrosstermColor::Reset, |c| c.into_crossterm()),
            bar_color: match self.bar_color {
                CavaColorFile::Single(c) => CavaColor::Single(color(&c)?),
                CavaColorFile::Rows(cs) => {
                    CavaColor::Rows(cs.iter().map(|c| color(c)).try_collect()?)
                }
                CavaColorFile::Gradient(cs) => CavaColor::Gradient(gradient(&cs)?),
            },
        })
    }
}

/// One color for every percent from 0 to 100, interpolated between the given
/// stops.
fn gradient(stops: &HashMap<u8, String>) -> Result<Vec<CrosstermColor>> {
    ensure!(
        stops.keys().all(|k| *k <= 100),
        "Gradient keys must be in the range 0-100, got: {:?}",
        stops.keys()
    );

    let stops: BTreeMap<u8, (u8, u8, u8)> = stops
        .iter()
        .map(|(k, v)| match ConfigColor::try_from(v.as_bytes())? {
            ConfigColor::Rgb(r, g, b) => Ok((*k, (r, g, b))),
            ConfigColor::Hex(u) => Ok((*k, ((u >> 16) as u8, (u >> 8) as u8, u as u8))),
            other => bail!("Gradient colors must be hex or RGB colors, got {other:?}"),
        })
        .try_collect()?;

    (0..=100)
        .map(|i| {
            let below = stops.range(..=i).next_back();
            let above = stops.range(i..).next();
            let (from, to) = below
                .or(above)
                .zip(above.or(below))
                .context("Gradient must have at least one color")?;
            let (from_key, a) = from;
            let (to_key, b) = to;

            let progress = if from_key == to_key {
                0.0
            } else {
                f64::from(i - from_key) / f64::from(to_key - from_key)
            };
            Ok(CrosstermColor::Rgb {
                r: lerp_u8(a.0, b.0, progress),
                g: lerp_u8(a.1, b.1, progress),
                b: lerp_u8(a.2, b.2, progress),
            })
        })
        .collect()
}

impl CavaColor {
    #[inline]
    pub fn get_color(&self, y: usize, height: u16) -> CrosstermColor {
        // The invariants here are guaranteed by the deserialization process.
        match self {
            CavaColor::Single(c) => *c,
            CavaColor::Rows(cs) => *cs
                .get_or_last(y)
                .expect("Rows should have at least one element"),
            CavaColor::Gradient(cs) => {
                let perc = (y as f64 / height as f64 * 100.0).round() as usize;
                *cs.get_or_last(perc)
                    .expect("Gradient should have 101 elements")
            }
        }
    }
}

fn map_with_min_2_elements<'de, D, K, V>(deserializer: D) -> Result<HashMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
    K: std::cmp::Eq + Deserialize<'de> + std::hash::Hash,
{
    let v = HashMap::deserialize(deserializer)?;
    if v.len() < 2 {
        return Err(serde::de::Error::custom(format!(
            "Expected at least 2 elements, got {}",
            v.len()
        )));
    }
    Ok(v)
}

fn vec_with_min_len_1<'de, D, V>(deserializer: D) -> Result<Vec<V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    let v = Vec::deserialize(deserializer)?;
    if v.is_empty() {
        return Err(serde::de::Error::custom(format!(
            "Expected at least 1 element, got {}",
            v.len()
        )));
    }
    Ok(v)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn gradient_covers_every_percent() {
        let stops = HashMap::from([(20, "#000000".to_owned()), (70, "#64c832".to_owned())]);
        let rgb = |r, g, b| CrosstermColor::Rgb { r, g, b };

        let colors = gradient(&stops).unwrap();

        assert_eq!(colors.len(), 101);
        assert_eq!(colors[0], rgb(0, 0, 0));
        assert_eq!(colors[20], rgb(0, 0, 0));
        assert_eq!(colors[45], rgb(50, 100, 25));
        assert_eq!(colors[70], rgb(100, 200, 50));
        assert_eq!(colors[100], rgb(100, 200, 50));
    }
}
