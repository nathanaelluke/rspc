//! Formatter for `rspc doctor` diagnostic output.
use crate::client::Reply;
use std::fmt::Write as _;

pub fn report(state: &Reply) -> String {
    let mut report = format!("rspc {}\n", env!("CARGO_PKG_VERSION"));
    let mut line = |name: &str, text: String| {
        writeln!(report, "{name:<16}{text}").expect("a string can always be written to");
    };
    line("Audio", audio(state));
    line("Spotify", spotify(state));
    line("MPD library", mpd(state));
    line("Playing from", source(state));
    line("GX", gx(state));
    for (name, key) in [("Problem", "error"), ("Problem in GX", "gx_problem")] {
        if let Some(problem) = state.get(key).filter(|problem| !problem.is_empty()) {
            line(name, problem.into());
        }
    }
    report
}

fn audio(state: &Reply) -> String {
    let backend = state.get("audio_backend").unwrap_or("unknown");
    let device = state.get("audio_device").unwrap_or("default");
    let fade = state.get("crossfade_secs").unwrap_or("0");
    if fade != "0" {
        format!("{backend} ({device}), crossfade {fade}s")
    } else {
        format!("{backend} ({device})")
    }
}

fn spotify(state: &Reply) -> String {
    let status = match state.get("catalog_auth") {
        Some("signed_in" | "catalog") => "signed in",
        Some("connecting") => "connecting",
        _ => "not connected",
    };
    let playback = match state.get("spotify_playback") {
        Some("soloist") => ", playback via Soloist",
        Some("soloist_ready") => ", Soloist ready",
        Some("soloist_unpaired") => ", Soloist not paired (run rspc login)",
        Some("soloist_stopped") => ", Soloist stopped",
        Some("librespot") => ", playback via librespot",
        Some("librespot_ready") => ", librespot ready",
        _ => "",
    };
    let sent = state.get("spotify_requests").unwrap_or("0");
    let refused = state.get("spotify_requests_refused").unwrap_or("0");
    if refused == "0" {
        format!("{status}{playback}, {sent} requests")
    } else {
        format!("{status}{playback}, {sent} requests, {refused} refused as too many")
    }
}

fn mpd(state: &Reply) -> String {
    if state.is_set("mpd_connected") {
        "connected (read-only library)".into()
    } else if state.get("mpd_configured") == Some("0") {
        "not configured".into()
    } else {
        "not connected".into()
    }
}

fn source(state: &Reply) -> String {
    let source = match state.get("active_source") {
        Some("spotify") => "Spotify",
        Some("mpd") => "local / MPD",
        _ => "nothing",
    };
    if state.is_set("loading") {
        return format!("{source}, loading");
    }
    source.into()
}

fn gx(state: &Reply) -> String {
    let count = |name: &str| state.get(name).unwrap_or("0");
    let mut text = format!(
        "{} songs on the map, {} new, {} of them fit the boxes",
        count("gx_map"),
        count("gx_map_new"),
        count("gx_new_that_fit")
    );
    for (flag, words) in [
        ("gx_endless", ", endless"),
        ("gx_searching", ", looking for songs"),
    ] {
        if state.is_set(flag) {
            text += words;
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_marks_problems() {
        let state = "audio_backend: cpal\naudio_device: default\ncrossfade_secs: 4\ncatalog_auth: signed_in\nspotify_requests: 12\nspotify_requests_refused: 3\nmpd_connected: 0\nmpd_configured: 1\nactive_source: spotify\ngx_map: 900\ngx_map_new: 500\ngx_new_that_fit: 20\ngx_endless: 1\ngx_problem: \nerror: Audio output unavailable\n";
        let report = report(&Reply::new(state));
        let lines: Vec<_> = report.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "Audio           cpal (default), crossfade 4s",
                "Spotify         signed in, 12 requests, 3 refused as too many",
                "MPD library     not connected",
                "Playing from    Spotify",
                "GX              900 songs on the map, 500 new, 20 of them fit the boxes, endless",
                "Problem         Audio output unavailable",
            ]
        );
    }
}
