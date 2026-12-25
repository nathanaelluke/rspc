//! Ways to divide the galaxy into regions. Each region has a name, and what to
//! type into which box to get its songs.
use super::galaxy::{Galaxy, Star};
use serde::Serialize;
use std::collections::BTreeMap;

/// In the order that clients get them.
pub const VIEWS: [&str; 4] = ["genre", "released", "plays", "listeners"];
/// Older songs share one region.
const FIRST_DECADE: i32 = 1950;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Region {
    pub name: String,
    /// The box, and the text for it.
    pub input: &'static str,
    pub text: String,
}
fn region(name: impl Into<String>, input: &'static str, text: impl Into<String>) -> Region {
    Region {
        name: name.into(),
        input,
        text: text.into(),
    }
}

/// The regions on the way around the galaxy, and which one each star is in.
pub fn divide(galaxy: &Galaxy, view: &str) -> (Vec<Region>, Vec<Option<usize>>) {
    if view == "genre" {
        return genres(galaxy);
    }
    let place = |star: &Star| match view {
        "released" => star.year.map(released),
        "plays" => star.plays.map(|count| counted("plays", count, 9)),
        "listeners" => star.listeners.map(|count| counted("listeners", count, 7)),
        _ => None,
    };
    let places: Vec<_> = galaxy.stars.iter().map(place).collect();
    // Only regions with songs, in their order.
    let found: BTreeMap<i32, Region> = places.iter().flatten().cloned().collect();
    let order: Vec<i32> = found.keys().copied().collect();
    let index = |place: Option<(i32, Region)>| order.binary_search(&place?.0).ok();
    let of = places.into_iter().map(index).collect();
    (found.into_values().collect(), of)
}

fn genres(galaxy: &Galaxy) -> (Vec<Region>, Vec<Option<usize>>) {
    let mut labels: Vec<_> = galaxy.labels.iter().collect();
    // Genres that sound alike are next to each other.
    let angle = |at: [f32; 2]| at[1].atan2(at[0]);
    labels.sort_by(|a, b| angle(a.at).total_cmp(&angle(b.at)));
    let far = |at: [f32; 2], to: [f32; 2]| (at[0] - to[0]).hypot(at[1] - to[1]);
    let nearest = |star: &Star| {
        let far = |label: usize| far(labels[label].at, star.at);
        (0..labels.len()).min_by(|a, b| far(*a).total_cmp(&far(*b)))
    };
    let of = galaxy.stars.iter().map(nearest).collect();
    let regions = labels
        .iter()
        .map(|label| region(&label.name, "sound", &label.name));
    (regions.collect(), of)
}

fn released(year: i32) -> (i32, Region) {
    if year < FIRST_DECADE {
        let last = FIRST_DECADE - 1;
        let name = format!("before {FIRST_DECADE}");
        return (0, region(name, "released", format!("to {last}")));
    }
    let name = format!("{:02}s", year / 10 % 10 * 10);
    let text = format!("{name} to {name}");
    (year / 10, region(name, "released", text))
}

/// Ten times as many are the next region. The numbers of digits have limits.
fn counted(input: &'static str, count: u64, most: u32) -> (i32, Region) {
    let short = |digits: u32| match digits {
        0..6 => format!("{}k", 10_u32.pow(digits - 3)),
        6..9 => format!("{}m", 10_u32.pow(digits - 6)),
        _ => "1b".to_owned(),
    };
    let digits = count.max(1).ilog10().clamp(3, most);
    let (low, high) = (short(digits), short(digits + 1));
    let region = if digits == 3 {
        region(format!("under {high}"), input, format!("to {high}"))
    } else if digits == most {
        region(format!("over {low}"), input, format!("{low} to"))
    } else {
        region(format!("{low} – {high}"), input, format!("{low} to {high}"))
    };
    (digits as i32, region)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::gx::{demo, picker::Filter, wishes};

    #[test]
    fn the_text_of_a_region_finds_its_songs() {
        let (galaxy, _) = demo::galaxy();
        let now = chrono::Utc::now();
        for view in VIEWS {
            let (regions, of) = divide(&galaxy, view);
            assert!((3..=20).contains(&regions.len()), "{view}: {regions:?}");
            assert_eq!(of.len(), galaxy.stars.len());
            for (index, region) in regions.iter().enumerate() {
                let mut inputs = wishes::Inputs::default();
                assert!(inputs.set(region.input, &region.text));
                let (wishes, problems) = wishes::read(&inputs, now);
                assert!(problems.is_empty(), "{problems:?}");
                assert_ne!(wishes, wishes::Wishes::default());
                let filter = Filter::new(&galaxy, &wishes);
                let songs = (galaxy.stars.iter().zip(&of)).filter(|(_, of)| **of == Some(index));
                assert!(songs.clone().count() > 0);
                // Genres have songs of others nearby.
                if view != "genre" {
                    assert!(
                        songs.clone().all(|(star, _)| filter.allows(star)),
                        "{region:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn numbers_have_short_names() {
        let name = |count, most| counted("plays", count, most).1.name;
        assert_eq!(name(0, 9), "under 10k");
        assert_eq!(name(9_999, 9), "under 10k");
        assert_eq!(name(10_000, 9), "10k – 100k");
        assert_eq!(name(999_999, 9), "100k – 1m");
        assert_eq!(name(50_000_000, 9), "10m – 100m");
        assert_eq!(name(500_000_000, 9), "100m – 1b");
        assert_eq!(name(5_000_000_000, 9), "over 1b");
        assert_eq!(name(50_000_000, 7), "over 10m");
        assert_eq!(released(2004).1.name, "00s");
        assert_eq!(released(1949).1.text, "to 1949");
    }
}
