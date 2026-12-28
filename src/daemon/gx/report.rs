//! What clients see: the session, the map and the diagnostics.
use super::{
    Gx, Planned, busy,
    criteria::{self, Inputs},
    galaxy::Galaxy,
    picker,
    regions::{self, View},
};
use crate::fields::Fields;
use serde::Serialize;
use serde_json::json;
use std::{collections::HashMap, sync::Arc};

/// A queued pick and its star.
#[derive(Serialize)]
struct Shown<'a> {
    #[serde(flatten)]
    song: &'a Planned,
    /// Index into the map version returned with this snapshot.
    star: Option<usize>,
}

/// The map in its protocol form.
pub(super) struct SentMap {
    version: u64,
    json: Arc<str>,
}

impl Gx {
    #[cfg(test)]
    pub(super) fn snapshot(&self) -> serde_json::Value {
        serde_json::from_str(&self.session_json()).unwrap()
    }

    pub fn session_json(&self) -> String {
        #[derive(Serialize)]
        struct Session<'a> {
            endless: bool,
            ready: bool,
            busy: bool,
            problem: Option<String>,
            inputs: Inputs,
            problems: std::collections::BTreeMap<&'static str, String>,
            version: u64,
            heard: usize,
            new: usize,
            picks: Vec<Shown<'a>>,
        }

        // Take one consistent snapshot. Playback can update history while a
        // client is resolving the picks and encoding a long queue.
        let state = self.state();
        let galaxy = state.map.galaxy.clone();
        let planned = state.saved.planned.clone();
        let inputs = state.saved.inputs.clone();
        let usual = state.config.songs;
        let no_match = state
            .search
            .no_match
            .as_ref()
            .filter(|(searched, _)| {
                searched
                    .sound
                    .trim()
                    .eq_ignore_ascii_case(inputs.sound.trim())
            })
            .map(|(_, term)| term.clone());
        let mut session = Session {
            endless: state.saved.endless,
            ready: galaxy.is_some(),
            busy: state.working,
            problem: state.problem.clone(),
            inputs,
            problems: Default::default(),
            version: state.map.version,
            heard: 0,
            new: 0,
            picks: Vec::new(),
        };
        drop(state);
        session.problems = criteria::read(&session.inputs, chrono::Utc::now()).1;
        session.problems.extend(
            criteria::songs(&session.inputs, usual)
                .1
                .map(|text| ("songs", text)),
        );
        if let Some(term) = no_match {
            session
                .problems
                .insert("sound", format!("Nothing was found for \"{term}\""));
        }
        if let Some(galaxy) = &galaxy {
            session.new = galaxy.unheard();
            session.heard = galaxy.stars.len() - session.new;
        }
        session.picks = planned
            .iter()
            .map(|song| Shown {
                song,
                star: galaxy
                    .as_ref()
                    .and_then(|galaxy| galaxy.location(&song.pick.uri)),
            })
            .collect();
        serde_json::to_string(&session).expect("GX session is valid JSON")
    }

    /// Omit song titles and the typed vibe, which may name a person.
    pub fn diagnostics(&self, fields: &mut Fields) {
        let rev = self.saved_rev.load(std::sync::atomic::Ordering::Relaxed);
        let (galaxy, inputs, version, plays, cached_fit) = {
            let state = self.state();
            let saved = &state.saved;
            let waiting = state.waiting_count();
            fields.add("gx_endless", u8::from(saved.endless));
            fields.add("gx_working", u8::from(state.working));
            fields.add("gx_searching", u8::from(state.search.running));
            fields.add("gx_waiting", waiting);
            fields.add("gx_planned", saved.planned.len());
            fields.add("gx_vibe", u8::from(!saved.inputs.sound.is_empty()));
            fields.add("gx_vibe_unknown", u8::from(state.search.no_match.is_some()));
            fields.add("gx_problem", state.problem.as_deref().unwrap_or_default());
            let cached_fit = state
                .map
                .fit_cache
                .filter(|&(v, p, r, at, _)| {
                    v == state.map.version
                        && p == state.map.plays
                        && r == rev
                        && at.elapsed() < std::time::Duration::from_secs(60)
                })
                .map(|(_, _, _, _, fit)| fit);
            (
                state.map.galaxy.clone(),
                saved.inputs.clone(),
                state.map.version,
                state.map.plays,
                cached_fit,
            )
        };
        fields.add("gx_released", &inputs.released);
        fields.add("gx_plays", &inputs.plays);
        fields.add("gx_listeners", &inputs.listeners);
        fields.add("gx_heard", &inputs.heard);
        fields.add("gx_known", &inputs.known);
        fields.add("gx_songs", &inputs.songs);
        let (songs, new, fit) = galaxy.map_or((0, 0, 0), |galaxy| {
            let fit = cached_fit.unwrap_or_else(|| {
                let fit = self.count_new(&galaxy, &Self::criteria(&inputs));
                let mut state = self.state();
                if state.map.version == version && state.map.plays == plays {
                    state.map.fit_cache =
                        Some((version, plays, rev, std::time::Instant::now(), fit));
                }
                fit
            });
            (galaxy.stars.len(), galaxy.unheard(), fit)
        });
        fields.add("gx_map", songs);
        fields.add("gx_map_new", new);
        fields.add("gx_new_that_fit", fit);
    }

    /// The map as JSON.
    pub fn stars(&self) -> Arc<str> {
        let (galaxy, inputs, version) = {
            let state = self.state();
            // Every client asks for the same.
            if let Some(sent) = &state.map.sent
                && sent.version == state.map.version
            {
                return Arc::clone(&sent.json);
            }
            (
                state.map.galaxy.clone(),
                state.saved.inputs.clone(),
                state.map.version,
            )
        };
        let Some(galaxy) = galaxy else {
            let empty = json!({"version": version, "regions": {}, "stars": []});
            return empty.to_string().into();
        };
        let json: Arc<str> = busy(|| Self::map_json(&galaxy, &inputs, version)).into();
        let mut state = self.state();
        if state.map.version == version {
            state.map.sent = Some(SentMap {
                version,
                json: Arc::clone(&json),
            });
        }
        json
    }
    fn map_json(galaxy: &Galaxy, inputs: &Inputs, version: u64) -> String {
        #[derive(Serialize)]
        struct Map<'a> {
            version: u64,
            regions: HashMap<&'a str, &'a [regions::Region]>,
            stars: Vec<ShownStar>,
        }
        #[derive(Serialize)]
        struct ShownStar {
            /// From -1000 to 1000, like `y`.
            x: i32,
            y: i32,
            heard: bool,
            /// The song fits the text boxes.
            matches: bool,
            /// The index of its region in each of `View::ALL`.
            regions: [Option<usize>; View::ALL.len()],
        }
        let criteria = Self::criteria(inputs);
        let filter = picker::Filter::new(galaxy, &criteria);
        let views = View::ALL.map(|view| galaxy.division(view));
        let small = |v: f32| (v * 1000.0).round() as i32;
        let stars = galaxy.stars.iter().enumerate();
        let stars = stars.map(|(index, star)| ShownStar {
            x: small(star.at[0]),
            y: small(star.at[1]),
            heard: star.heard.is_some(),
            matches: filter.allows(star) && picker::wanted(&criteria, star),
            regions: std::array::from_fn(|view| views[view].1[index]),
        });
        let regions = views.iter().map(|(regions, _)| regions.as_slice());
        let names = View::ALL.map(View::name);
        let map = Map {
            version,
            regions: names.into_iter().zip(regions).collect(),
            stars: stars.collect(),
        };
        serde_json::to_string(&map).expect("numbers and names are valid JSON")
    }
}
