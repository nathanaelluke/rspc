//! What clients see: the session, the map and the diagnostics.
use super::{
    Gx, Planned, busy,
    criteria::{self, Inputs},
    galaxy::Galaxy,
    picker,
    regions::{self, View},
};
use crate::daemon::protocol::on_one_line;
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
            .filter(|(searched, _)| searched.sound == inputs.sound)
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
    pub fn diagnostics(&self) -> String {
        let (galaxy, inputs, mut lines) = {
            let state = self.state();
            let saved = &state.saved;
            let waiting: usize = state.orders.iter().map(|order| order.count).sum();
            let lines = format!(
                "gx_endless: {}\ngx_working: {}\ngx_searching: {}\ngx_waiting: {waiting}\ngx_planned: {}\ngx_vibe: {}\ngx_vibe_unknown: {}\ngx_problem: {}\n",
                u8::from(saved.endless),
                u8::from(state.working),
                u8::from(state.search.running),
                saved.planned.len(),
                u8::from(!saved.inputs.sound.is_empty()),
                u8::from(state.search.no_match.is_some()),
                on_one_line(state.problem.as_deref().unwrap_or_default()),
            );
            (state.map.galaxy.clone(), saved.inputs.clone(), lines)
        };
        for (name, text) in [
            ("released", &inputs.released),
            ("plays", &inputs.plays),
            ("listeners", &inputs.listeners),
            ("heard", &inputs.heard),
            ("known", &inputs.known),
            ("songs", &inputs.songs),
        ] {
            lines += &format!("gx_{name}: {}\n", on_one_line(text));
        }
        let (songs, new, fit) = galaxy.map_or((0, 0, 0), |galaxy| {
            let fit = self.count_new(&galaxy, &Self::criteria(&inputs));
            (galaxy.stars.len(), galaxy.unheard(), fit)
        });
        format!("{lines}gx_map: {songs}\ngx_map_new: {new}\ngx_new_that_fit: {fit}\n")
    }

    /// Each star encodes x, y, heard, matches, then one region index per view.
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
        struct Stars<'a> {
            version: u64,
            regions: HashMap<&'a str, &'a [regions::Region]>,
            stars: Vec<[i32; 8]>,
        }
        let criteria = Self::criteria(inputs);
        let filter = picker::Filter::new(galaxy, &criteria);
        let views = View::ALL.map(|view| galaxy.division(view));
        let small = |v: f32| (v * 1000.0).round() as i32;
        let stars: Vec<_> = galaxy
            .stars
            .iter()
            .enumerate()
            .map(|(i, star)| {
                let region = |view: usize| views[view].1[i].map_or(-1, |region| region as i32);
                [
                    small(star.at[0]),
                    small(star.at[1]),
                    i32::from(star.heard.is_some()),
                    i32::from(filter.allows(star) && picker::wanted(&criteria, star)),
                    region(0),
                    region(1),
                    region(2),
                    region(3),
                ]
            })
            .collect();
        let regions = views.iter().map(|(regions, _)| regions.as_slice());
        let names = View::ALL.map(View::name);
        let shown = Stars {
            version,
            regions: names.into_iter().zip(regions).collect(),
            stars,
        };
        serde_json::to_string(&shown).expect("numbers and names are valid JSON")
    }
}
