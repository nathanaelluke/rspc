//! Formatter for `rspc doctor` diagnostic output.
use crate::client::Reply;
use std::fmt::Write as _;

pub fn report(state: &Reply) -> String {
    let mut report = format!("rspc {}\n", env!("CARGO_PKG_VERSION"));
    let mut line = |name: &str, text: String| {
        writeln!(report, "{name:<16}{text}").expect("a string can always be written to");
    };
    line("Soloist", soloist(state));
    line("Spotify library", library(state));
    line("MPD", mpd(state));
    line("Playing from", source(state));
    if let Some(start) = last_start(state) {
        line("Last start", start);
    }
    line("GX", gx(state));
    for (name, key) in [("Problem", "error"), ("Problem in GX", "gx_problem")] {
        if let Some(problem) = state.get(key).filter(|problem| !problem.is_empty()) {
            line(name, problem.into());
        }
    }
    report
}

fn soloist(state: &Reply) -> String {
    let mut text = match (state.is_set("logged_in"), state.is_set("active")) {
        (true, true) => "signed in, plays on this computer".to_owned(),
        (true, false) => "signed in".to_owned(),
        // Soloist only starts with the first song from Spotify.
        _ => "not running or not signed in".to_owned(),
    };
    if let Some(version) = state.get("soloist_version").filter(|v| !v.is_empty()) {
        let expiry = state
            .get("soloist_expires_in_days")
            .and_then(|days| days.parse::<i64>().ok())
            .map(|days| {
                if days <= 0 {
                    ", expired — update spotify-soloist".to_owned()
                } else if days <= 14 {
                    format!(", expires in {days} days — update spotify-soloist")
                } else {
                    format!(", expires in {days} days")
                }
            })
            .unwrap_or_default();
        let _ = write!(text, " ({version}{expiry})");
    }
    text
}

fn mpd(state: &Reply) -> String {
    if state.is_set("mpd_connected") {
        if state.is_set("mpd_output_leased") {
            match state.get("mpd_output_name").filter(|name| !name.is_empty()) {
                Some(name) => format!("connected, output \"{name}\" leased"),
                None => "connected, output leased".into(),
            }
        } else {
            "connected".into()
        }
    } else if state.get("mpd_configured") == Some("0") {
        "not configured".into()
    } else {
        "not connected".into()
    }
}

fn library(state: &Reply) -> String {
    let status = match state.get("catalog_auth") {
        Some("catalog") => "signed in",
        Some("connecting") => "connecting",
        _ => "not connected",
    };
    let sent = state.get("spotify_requests").unwrap_or("0");
    let refused = state.get("spotify_requests_refused").unwrap_or("0");
    if refused == "0" {
        format!("{status}, {sent} requests")
    } else {
        format!("{status}, {sent} requests, {refused} refused as too many")
    }
}

fn source(state: &Reply) -> String {
    let source = match state.get("active_source") {
        Some("spotify") => "Spotify",
        Some("mpd") => "MPD",
        _ => "nothing",
    };
    if state.is_set("loading") {
        return format!("{source}, loading");
    }
    if state.get("queue_control") == Some("spotify") {
        return format!("{source}, controlled by another Spotify app");
    }
    source.into()
}

fn last_start(state: &Reply) -> Option<String> {
    let setup = state.get("last_spotify_setup_ms")?;
    let load = state.get("last_spotify_load_ms")?;
    Some(format!(
        "{setup} ms to prepare the song, {load} ms until Soloist played it"
    ))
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
        let state = "logged_in: 1\nactive: 0\ncatalog_auth: catalog\nspotify_requests: 12\nspotify_requests_refused: 3\nmpd_connected: 0\nactive_source: spotify\nlast_spotify_setup_ms: 40\nlast_spotify_load_ms: 700\ngx_map: 900\ngx_map_new: 500\ngx_new_that_fit: 20\ngx_endless: 1\ngx_problem: \nerror: MPD has no output\n";
        let report = report(&Reply::new(state));
        let lines: Vec<_> = report.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "Soloist         signed in",
                "Spotify library signed in, 12 requests, 3 refused as too many",
                "MPD             not connected",
                "Playing from    Spotify",
                "Last start      40 ms to prepare the song, 700 ms until Soloist played it",
                "GX              900 songs on the map, 500 new, 20 of them fit the boxes, endless",
                "Problem         MPD has no output",
            ]
        );
    }

    #[test]
    fn report_includes_soloist_expiry_and_mpd_lease() {
        let state = "logged_in: 1\nactive: 1\nsoloist_version: 2.1.1.15\nsoloist_expires_in_days: 5\ncatalog_auth: catalog\nspotify_requests: 1\nspotify_requests_refused: 0\nmpd_connected: 1\nmpd_output_leased: 1\nmpd_output_name: PipeWire\nactive_source: mpd\ngx_map: 0\ngx_map_new: 0\ngx_new_that_fit: 0\n";
        let report = report(&Reply::new(state));
        assert!(report.contains(
            "Soloist         signed in, plays on this computer (2.1.1.15, expires in 5 days — update spotify-soloist)"
        ));
        assert!(report.contains("MPD             connected, output \"PipeWire\" leased"));
    }
}
