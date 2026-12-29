//! What clients see: the session, the map and the diagnostics.
use super::{Gx, busy, criteria, galaxy::Galaxy, picker};
use crate::{
    fields::Fields,
    gx::{Inputs, Map, Pick, Session, Star, View},
};

impl Gx {
    #[cfg(test)]
    pub(super) fn snapshot(&self) -> serde_json::Value {
        serde_json::to_value(self.session()).unwrap()
    }

    pub fn session(&self) -> Session {
        // Playback can update history while a client is resolving the picks of a
        // long queue, so do not hold the lock.
        let (mut session, galaxy, planned, usual, no_match) = {
            let state = self.state();
            let session = Session {
                endless: state.saved.endless,
                ready: state.map.galaxy.is_some(),
                busy: state.working,
                problem: state.problem.clone(),
                inputs: state.saved.inputs.clone(),
                version: state.map.version,
                ..Session::default()
            };
            (
                session,
                state.map.galaxy.clone(),
                state.saved.planned.clone(),
                state.config.songs,
                state.search.no_match.clone(),
            )
        };
        let inputs = &session.inputs;
        let mut problems = criteria::read(inputs, chrono::Utc::now()).1;
        if let Some(problem) = criteria::songs(inputs, usual).1 {
            problems.insert("songs".into(), problem);
        }
        if let Some((searched, term)) = no_match
            && (searched.get("sound")).eq_ignore_ascii_case(inputs.get("sound"))
        {
            problems.insert("sound".into(), format!("Nothing was found for \"{term}\""));
        }
        session.problems = problems;
        let pick = |song: super::Planned| Pick {
            id: song.id,
            batch: song.batch,
            star: (galaxy.as_ref()).and_then(|galaxy| galaxy.location(&song.uri)),
        };
        session.picks = planned.into_iter().map(pick).collect();
        session
    }

    /// Omit song titles and the typed vibe, which may name a person.
    pub fn diagnostics(&self, fields: &mut Fields) {
        let (galaxy, inputs) = {
            let state = self.state();
            let saved = &state.saved;
            fields.add("gx_endless", u8::from(saved.endless));
            fields.add("gx_working", u8::from(state.working));
            fields.add("gx_searching", u8::from(state.search.running));
            fields.add("gx_waiting", state.waiting_count());
            fields.add("gx_planned", saved.planned.len());
            fields.add("gx_vibe", u8::from(!saved.inputs.get("sound").is_empty()));
            fields.add("gx_vibe_unknown", u8::from(state.search.no_match.is_some()));
            fields.add("gx_problem", state.problem.as_deref().unwrap_or_default());
            (state.map.galaxy.clone(), saved.inputs.clone())
        };
        for name in ["released", "plays", "listeners", "heard", "known", "songs"] {
            fields.add(&format!("gx_{name}"), inputs.get(name));
        }
        let (songs, new, fit) = galaxy.map_or((0, 0, 0), |galaxy| {
            let fit = self.count_new(&galaxy, &Self::criteria(&inputs), 0.0);
            (galaxy.stars.len(), galaxy.unheard(), fit)
        });
        fields.add("gx_map", songs);
        fields.add("gx_map_new", new);
        fields.add("gx_new_that_fit", fit);
    }

    pub fn map(&self) -> Map {
        let (galaxy, inputs, version) = {
            let state = self.state();
            let inputs = state.saved.inputs.clone();
            (state.map.galaxy.clone(), inputs, state.map.version)
        };
        busy(|| Self::describe(&galaxy.unwrap_or_default(), &inputs, version))
    }
    fn describe(galaxy: &Galaxy, inputs: &Inputs, version: u64) -> Map {
        let criteria = Self::criteria(inputs);
        let filter = picker::Filter::new(galaxy, &criteria);
        let views = View::ALL.map(|view| galaxy.division(view));
        let small = |v: f32| (v * 1000.0).round() as i32;
        let stars = galaxy.stars.iter().enumerate();
        let stars = stars.map(|(index, star)| Star {
            x: small(star.at[0]),
            y: small(star.at[1]),
            heard: star.heard.is_some(),
            matches: filter.allows(star) && picker::wanted(&criteria, star),
            regions: views.map(|(_, of)| of[index]),
        });
        Map {
            version,
            stars: stars.collect(),
            regions: views.map(|(regions, _)| regions.clone()),
        }
    }
}
