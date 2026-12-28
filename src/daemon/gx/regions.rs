//! Divides the map into named regions. Each region also stores the filter value
//! that selects its songs.
use super::galaxy::{Galaxy, Star};
use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum View {
    Genre,
    Released,
    Plays,
    Listeners,
}
impl View {
    /// In protocol order.
    pub const ALL: [Self; 4] = [Self::Genre, Self::Released, Self::Plays, Self::Listeners];
    /// The name used in the protocol.
    pub fn name(self) -> &'static str {
        match self {
            Self::Genre => "genre",
            Self::Released => "released",
            Self::Plays => "plays",
            Self::Listeners => "listeners",
        }
    }
}
/// Earlier decades are merged into one region.
const FIRST_DECADE: i32 = 1950;
/// Powers of ten above these are merged into one region.
const MOST_PLAYS: i32 = 9;
const MOST_LISTENERS: i32 = 7;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Region {
    pub name: String,
    /// The input box and its value for this region.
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

/// The regions in map order, and the region of every star.
pub type Division = (Vec<Region>, Vec<Option<usize>>);

pub fn divide(galaxy: &Galaxy, view: View) -> Division {
    match view {
        View::Genre => genres(galaxy),
        View::Released => ranges(galaxy, |star| star.year.map(decade), released),
        View::Plays => ranges(
            galaxy,
            |star| star.plays.map(|count| digits(count, MOST_PLAYS)),
            |place| counted("plays", place, MOST_PLAYS),
        ),
        View::Listeners => ranges(
            galaxy,
            |star| star.listeners.map(|count| digits(count, MOST_LISTENERS)),
            |place| counted("listeners", place, MOST_LISTENERS),
        ),
    }
}

fn ranges(
    galaxy: &Galaxy,
    place: impl Fn(&Star) -> Option<i32>,
    region: impl Fn(i32) -> Region,
) -> (Vec<Region>, Vec<Option<usize>>) {
    let places: Vec<_> = galaxy.stars.iter().map(place).collect();
    // Leave out empty regions and keep the order.
    let order: Vec<i32> = (places.iter().flatten().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let index = |place: Option<i32>| order.binary_search(&place?).ok();
    let of = places.into_iter().map(index).collect();
    (order.into_iter().map(region).collect(), of)
}

fn genres(galaxy: &Galaxy) -> (Vec<Region>, Vec<Option<usize>>) {
    let mut labels: Vec<_> = galaxy.labels.iter().collect();
    // Order genres so that similar ones are neighbors.
    let angle = |at: [f32; 2]| at[1].atan2(at[0]);
    labels.sort_by(|a, b| angle(a.at).total_cmp(&angle(b.at)));
    let label_index: std::collections::HashMap<&str, usize> = labels
        .iter()
        .enumerate()
        .map(|(index, label)| (label.name.as_str(), index))
        .collect();
    let far = |at: [f32; 2], to: [f32; 2]| (at[0] - to[0]).hypot(at[1] - to[1]);
    let nearest = |star: &Star| {
        let far = |label: usize| far(labels[label].at, star.at);
        // A strong genre tag is better evidence than a neighboring cluster.
        let tagged = star
            .tags
            .iter()
            .filter(|(_, weight)| *weight >= super::picker::CLEAR_GENRE)
            .filter_map(|(tag, _)| label_index.get(tag.as_str()).copied());
        let closer = |a: &usize, b: &usize| far(*a).total_cmp(&far(*b));
        tagged
            .min_by(closer)
            .or_else(|| (0..labels.len()).min_by(closer))
    };
    let of = galaxy.stars.iter().map(nearest).collect();
    let regions = labels
        .iter()
        .map(|label| region(&label.name, "sound", &label.name));
    (regions.collect(), of)
}

fn decade(year: i32) -> i32 {
    year.max(FIRST_DECADE - 1) / 10
}
fn released(decade: i32) -> Region {
    if decade * 10 < FIRST_DECADE {
        let last = FIRST_DECADE - 1;
        let name = format!("before {FIRST_DECADE}");
        return region(name, "released", format!("-{last}"));
    }
    let name = format!("{:02}s", decade % 10 * 10);
    region(&name, "released", &name)
}

/// One region per power of ten.
fn digits(count: u64, most: i32) -> i32 {
    (count.max(1).ilog10() as i32).clamp(3, most)
}
fn counted(input: &'static str, digits: i32, most: i32) -> Region {
    const LABELS: [&str; 7] = ["1k", "10k", "100k", "1m", "10m", "100m", "1b"];
    let short = |digits: i32| LABELS[(digits.clamp(3, 9) - 3) as usize];
    let (low, high) = (short(digits), short(digits + 1));
    if digits == 3 {
        region(format!("under {high}"), input, format!("-{high}"))
    } else if digits == most {
        region(format!("over {low}"), input, format!("{low}-"))
    } else {
        region(format!("{low} – {high}"), input, format!("{low}-{high}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::gx::{criteria, demo, picker::Filter};

    #[test]
    fn region_filters_select_their_songs() {
        let (galaxy, _) = demo::galaxy();
        let now = chrono::Utc::now();
        for view in View::ALL {
            let (regions, of) = divide(&galaxy, view);
            assert!((3..=20).contains(&regions.len()), "{view:?}: {regions:?}");
            assert_eq!(of.len(), galaxy.stars.len());
            for (index, region) in regions.iter().enumerate() {
                let mut inputs = criteria::Inputs::default();
                assert!(inputs.set(region.input, &region.text));
                let (criteria, problems) = criteria::read(&inputs, now);
                assert!(problems.is_empty(), "{problems:?}");
                assert_ne!(criteria, criteria::Criteria::default());
                let filter = Filter::new(&galaxy, &criteria);
                let songs = (galaxy.stars.iter().zip(&of)).filter(|(_, of)| **of == Some(index));
                assert!(songs.clone().count() > 0);
                // Genres have songs of others nearby.
                if view != View::Genre {
                    assert!(
                        songs.clone().all(|(star, _)| filter.allows(star)),
                        "{region:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_strong_genre_tag_beats_a_nearer_unrelated_cluster() {
        use crate::daemon::gx::space::Label;
        let (mut galaxy, _) = demo::galaxy();
        galaxy.labels = vec![
            Label {
                name: "indie folk".into(),
                at: [1.0, 0.0],
            },
            Label {
                name: "musicals".into(),
                at: [-1.0, 0.0],
            },
        ];
        galaxy.stars[0].at = [-1.0, 0.0];
        galaxy.stars[0].tags = vec![("indie folk".into(), 1.0)].into();
        let (regions, of) = divide(&galaxy, View::Genre);
        assert_eq!(regions[of[0].unwrap()].name, "indie folk");
    }

    #[test]
    fn count_ranges_have_short_names() {
        let name = |count, most| counted("plays", digits(count, most), most).name;
        assert_eq!(name(0, 9), "under 10k");
        assert_eq!(name(9_999, 9), "under 10k");
        assert_eq!(name(10_000, 9), "10k – 100k");
        assert_eq!(name(999_999, 9), "100k – 1m");
        assert_eq!(name(50_000_000, 9), "10m – 100m");
        assert_eq!(name(500_000_000, 9), "100m – 1b");
        assert_eq!(name(5_000_000_000, 9), "over 1b");
        assert_eq!(name(50_000_000, 7), "over 10m");
        assert_eq!(released(decade(2004)).name, "00s");
        assert_eq!(released(decade(1949)).text, "-1949");
    }
}
