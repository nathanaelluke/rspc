use crate::support::{self, Harness, Protocol, TuiStep, quote, state_is, wait};
use anyhow::Result;
use serde_json::json;
use std::{
    fs, thread,
    time::{Duration, Instant},
};

#[test]
fn expired_mpd_connections_recover_on_the_first_browse_control_and_handoff() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    let config = fs::read_to_string(h.path("mpd.conf"))?;
    fs::write(
        h.path("mpd.conf"),
        format!("{config}\nconnection_timeout \"1\"\n"),
    )?;
    h.restart_mpd()?;
    h.start()?;
    h.raw("lsinfo \"Local Files\"")?;
    thread::sleep(Duration::from_millis(2200));
    assert!(h.raw("lsinfo \"Local Files\"")?.contains("mpd:long.wav"));
    h.raw("playid 4")?;
    h.raw("pause 1")?;
    thread::sleep(Duration::from_millis(2200));
    h.raw("seekcur 2")?;
    h.raw("playlistadd \"Local Playlists/Recovery\" \"mpd:long.wav\"")?;
    assert_eq!(
        h.raw("listplaylistinfo \"Local Playlists/Recovery\"")?
            .matches("file: ")
            .count(),
        1
    );
    h.raw("setvol 37")?;
    h.raw("pause 0")?;
    assert!(state_is(&h.status()?, "play"));
    thread::sleep(Duration::from_millis(2200));
    h.raw("playid 1")?;
    wait(|| Ok(h.spotify()["uri"] == "spotify:track:first"))?;
    h.raw("stop")?;
    if let Some(mut mpd) = h.mpd.take() {
        mpd.0.kill()?;
        mpd.0.wait()?;
    }
    h.raw("playid 3")?;
    wait(|| Ok(h.spotify()["uri"] == "spotify:track:last"))?;
    assert!(h.status()?["error"].is_null());
    Ok(())
}

#[test]
fn files_added_by_their_path_play_from_inside_and_outside_the_library() -> Result<()> {
    let h = Harness::mixed()?;
    let outside = h.path("été #1 100%.wav");
    std::fs::copy(h.path("music/long.wav"), &outside)?;
    let inside = h.path("music/long.wav");
    h.raw("clear")?;
    for file in [&inside, &outside] {
        h.cli(&["add", file.to_str().unwrap()])?;
    }
    let queue = h.queue()?;
    assert_eq!(queue[0]["file"], "mpd:long.wav");
    assert_eq!(queue[1]["file"], format!("mpd:{}", outside.display()));
    h.raw("save \"Local Playlists/Outside\"")?;
    let uri = format!("mpd:{}", outside.display());
    h.raw(&format!(
        "playlistadd \"Local Playlists/Outside\" {}",
        support::quote(&uri)
    ))?;
    let saved = h.raw("listplaylistinfo \"Local Playlists/Outside\"")?;
    let files: Vec<_> = saved
        .lines()
        .filter_map(|line| line.strip_prefix("file: "))
        .collect();
    assert_eq!(files, ["mpd:long.wav", uri.as_str(), uri.as_str()]);
    for (index, song) in queue.as_array().unwrap().iter().enumerate() {
        assert_eq!(song["duration"]["secs"], 30, "{song}");
        h.raw(&format!("play {index}"))?;
        wait(|| {
            let state = h.status()?;
            Ok(state_is(&state, "play") && state["elapsed"].as_f64().unwrap_or(0.0) > 0.3)
        })?;
        assert!(h.status()?["error"].is_null());
    }
    Ok(())
}

#[test]
fn the_config_can_choose_the_mpd_server_and_its_output() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    h.env.remove(std::ffi::OsStr::new("RSPC_MPD_ADDRESS"));
    // A different server's saved password must not be sent to the test MPD.
    fs::create_dir_all(h.path("config/rmpc"))?;
    fs::write(
        h.path("config/rmpc/config.ron"),
        r#"(address: "/other.sock", password: Some("fixture"))"#,
    )?;
    let config = h.path("config/rspc/config.ron");
    let socket = h.path("mpd.sock");
    let write = |output: &str| {
        let text = format!("(mpd: (address: {socket:?}, output: {output:?}))");
        std::fs::write(&config, text)
    };
    write("Isolated fixture")?;
    h.start()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    h.stop()?;
    write("Missing")?;
    h.start()?;
    let error = h.raw("playid 4").unwrap_err().to_string();
    assert!(error.contains("check mpd.output"), "{error}");
    Ok(())
}

#[test]
fn an_explicit_config_supplies_the_same_mpd_address_in_both_launch_modes() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    h.env.remove(std::ffi::OsStr::new("RSPC_MPD_ADDRESS"));
    let file = h.path("other.ron");
    // The interface accepts legacy files with text after the final bracket.
    fs::write(
        &file,
        format!("(address: {:?})\n) leftover", h.path("mpd.sock")),
    )?;
    h.extra.extend(["--config".into(), file.into_os_string()]);
    h.start()?;
    assert!(h.raw("lsinfo \"Local Files\"")?.contains("mpd:long.wav"));
    h.stop()?;
    h.cli(&["status"])?;
    assert!(h.raw("lsinfo \"Local Files\"")?.contains("mpd:long.wav"));
    h.stop()?;
    Ok(())
}

#[test]
fn restarting_mpd_recovers_the_same_local_song_without_skipping_the_queue() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.raw("playid 4")?;
    h.raw("seekcur 2")?;
    let queue = h.queue()?;
    h.restart_mpd()?;
    wait(|| {
        let state = h.status()?;
        Ok(state["songid"] == 4
            && state_is(&state, "play")
            && state["elapsed"].as_f64().unwrap_or(0.0) >= 2.0
            && h.mpd("status", "rspc")
                .is_ok_and(|status| status.contains("state: play")))
    })?;
    assert_eq!(h.queue()?, queue);
    assert!(h.status()?["error"].is_null());
    Ok(())
}

#[test]
fn restarting_mpd_keeps_paused_local_playback_paused_and_resumable() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.raw("playid 4")?;
    h.raw("seekcur 2")?;
    h.raw("pause 1")?;
    h.restart_mpd()?;
    wait(|| Ok(h.doctor()?.contains("active_source: none")))?;
    let state = h.status()?;
    assert!(state_is(&state, "pause"));
    assert_eq!(state["songid"], 4);
    assert!(state["elapsed"].as_f64().unwrap_or(0.0) >= 2.0);
    h.raw("pause 0")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert_eq!(h.queue()?.as_array().unwrap().len(), 4);
    Ok(())
}

#[test]
fn an_mpd_outage_preserves_position_and_does_not_disable_spotify() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.raw("playid 4")?;
    h.raw("seekcur 2")?;
    let queue = h.queue()?;
    if let Some(mut mpd) = h.mpd.take() {
        mpd.0.kill()?;
        mpd.0.wait()?;
    }
    wait(|| {
        let state = h.status()?;
        Ok(state_is(&state, "pause")
            && state["error"]
                .as_str()
                .is_some_and(|message| message.contains("Resume to retry")))
    })?;
    let state = h.status()?;
    assert_eq!(state["songid"], 4);
    assert!(state["elapsed"].as_f64().unwrap_or(0.0) >= 2.0);
    assert_eq!(h.queue()?, queue);
    h.raw("playid 1")?;
    wait(|| Ok(h.spotify()["uri"] == "spotify:track:first"))?;
    h.restart_mpd()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert_eq!(h.status()?["songid"], 4);
    Ok(())
}

#[test]
fn spotify_startup_recovers_from_a_stale_port_file() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    fs::write(
        h.path("state/rspc/soloist/fixture-startup-delay.json"),
        "0.2",
    )?;
    h.start()?;
    h.raw("playid 1")?;
    wait(|| Ok(h.spotify()["uri"] == "spotify:track:first"))?;
    assert!(state_is(&h.status()?, "play"));
    Ok(())
}

#[test]
fn selection_info_preserves_default_mpd_queue_outputs_and_state() -> Result<()> {
    let h = Harness::mixed()?;
    let queue = h.mpd("playlistinfo", "default")?;
    let outputs = h.mpd("outputs", "default")?;
    let state = h.mpd("status", "default")?;
    let reply = h.raw("rspc_selection_info \"path\" \"Local Files\"")?;
    let info: Vec<(String, String)> =
        serde_json::from_str(reply.trim().strip_prefix("selection_info: ").unwrap())?;
    assert!(info.contains(&("Songs".into(), "3".into())));
    assert_eq!(
        h.raw("listallinfo \"Local Files\"")?
            .matches("file: ")
            .count(),
        3
    );
    h.mpd("playlistadd \"Folder Info\" \"long.wav\"", "default")?;
    for (kind, path, field) in [
        ("path", "Local Playlists", "Playlists"),
        ("playlist", "Local Playlists/Folder Info", "Songs"),
    ] {
        let reply = h.raw(&format!(
            "rspc_selection_info {} {}",
            quote(kind),
            quote(path)
        ))?;
        let info: Vec<(String, String)> =
            serde_json::from_str(reply.trim().strip_prefix("selection_info: ").unwrap())?;
        assert!(info.contains(&(field.into(), "1".into())));
    }
    assert_eq!(h.mpd("playlistinfo", "default")?, queue);
    assert_eq!(h.mpd("outputs", "default")?, outputs);
    assert_eq!(h.mpd("status", "default")?, state);
    Ok(())
}

#[test]
fn natural_spotify_local_spotify_handoff_preserves_queue() -> Result<()> {
    let h = Harness::mixed()?;
    h.cli(&["play", "0"])?;
    wait(|| {
        let state = h.status()?;
        Ok(state["songid"] == 2 && state_is(&state, "play"))
    })?;
    assert!([json!("paused"), json!("idle")].contains(&h.spotify()["status"]));
    assert!(h.mpd("status", "rspc")?.contains("state: play"));
    wait(|| {
        let state = h.status()?;
        Ok(state["songid"] == 3 && state_is(&state, "play"))
    })?;
    assert!(h.mpd("status", "rspc")?.contains("state: stop"));
    assert_eq!(h.queue()?.as_array().unwrap().len(), 4);
    assert_eq!(
        h.mpd("playlistinfo", "default")?
            .matches("file: sentinel.wav")
            .count(),
        1
    );
    Ok(())
}

#[test]
fn slow_handoff_does_not_block_new_connections() -> Result<()> {
    let h = Harness::mixed()?;
    fs::write(
        h.path("state/rspc/soloist/fixture-delays.json"),
        r#"{"play:spotify:track:last":1.5}"#,
    )?;
    h.cli(&["play", "0"])?;
    wait(|| Ok(h.path("state/rspc/soloist/fixture-pending.json").exists()))?;
    let start = Instant::now();
    h.raw("ping")?;
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(h.queue()?.as_array().unwrap().len(), 4);
    Ok(())
}

#[test]
fn deleting_paused_tracks_keeps_both_players_paused() -> Result<()> {
    let h = Harness::mixed()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    h.raw("setvol 23")?;
    h.raw("pause 1")?;
    let uri = h.spotify()["uri"].clone();
    h.raw("moveid 4 0")?;
    h.raw("deleteid 4")?;
    wait(|| Ok(h.status()?["songid"] == 1))?;
    assert!(state_is(&h.status()?, "pause"));
    assert_eq!(h.spotify()["uri"], uri);
    assert!(h.mpd("status", "rspc")?.contains("state: stop"));
    h.raw("pause 0")?;
    wait(|| Ok(h.spotify()["volume"] == 23 && h.spotify()["uri"] == "spotify:track:first"))?;
    h.raw("pause 1")?;
    h.raw("deleteid 1")?;
    wait(|| Ok(h.status()?["songid"] == 2))?;
    assert!(state_is(&h.status()?, "pause"));
    assert!(h.mpd("status", "rspc")?.contains("state: stop"));
    h.raw("seekcur 0.1")?;
    h.raw("pause 0")?;
    wait(|| {
        let state = h.status()?;
        Ok(state["songid"] == 2
            && state_is(&state, "play")
            && state["elapsed"].as_f64().unwrap_or(0.0) >= 0.1)
    })?;
    assert!(h.status()?["elapsed"].as_f64().unwrap() >= 0.1);
    assert!(h.mpd("status", "rspc")?.contains("volume: 23"));
    assert_eq!(
        h.mpd("playlistinfo", "default")?
            .matches("file: sentinel.wav")
            .count(),
        1
    );
    Ok(())
}

#[test]
fn seeking_a_local_track_selects_it_and_restarts_it_after_stop() -> Result<()> {
    let h = Harness::mixed()?;
    for (command, position) in [("seekid 4 2", 2.0), ("seek 3 3", 3.0)] {
        h.raw(command)?;
        wait(|| {
            let status = h.status()?;
            Ok(status["songid"] == 4
                && state_is(&status, "play")
                && status["elapsed"].as_f64().unwrap_or_default() >= position)
        })?;
        assert!(h.mpd("status", "rspc")?.contains("state: play"));
        h.raw("stop")?;
    }
    Ok(())
}

#[test]
fn connect_reactivation_restores_song_and_notifies_ui_without_controls() -> Result<()> {
    let h = Harness::mixed()?;
    h.cli(&["play", "0"])?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    let original: Vec<_> = h
        .queue()?
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].clone())
        .collect();
    h.remote(json!({"active":false,"status":"paused","position":200,"duration":60000}))?;
    wait(|| Ok(state_is(&h.status()?, "stop")))?;
    let mut client = Protocol::connect(&h.socket)?;
    client.command("status")?;
    client.send("idle player")?;
    h.remote(json!({"active":true,"status":"playing","position":500}))?;
    loop {
        assert_eq!(client.response()?, "changed: player\n");
        if state_is(&h.status()?, "play") {
            break;
        }
        client.send("idle player")?;
    }
    assert_eq!(h.status()?["songid"], 1);
    assert!(h.raw("currentsong")?.contains("file: spotify:track:first"));
    let current: Vec<_> = h
        .queue()?
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].clone())
        .collect();
    assert_eq!(current, original);
    Ok(())
}

#[test]
fn switching_back_to_spotify_after_stop_keeps_the_local_volume() -> Result<()> {
    let h = Harness::mixed()?;
    h.raw("single 1")?;
    h.raw("playid 1")?;
    h.raw("setvol 23")?;
    wait(|| Ok(h.spotify()["volume"] == 23))?;

    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert!(h.mpd("status", "rspc")?.contains("volume: 23"));
    h.raw("setvol 31")?;
    h.raw("stop")?;
    assert_eq!(h.status()?["volume"], 31);

    h.raw("playid 3")?;
    wait(|| Ok(h.spotify()["uri"] == "spotify:track:last"))?;
    assert_eq!(h.spotify()["volume"], 31);
    assert_eq!(h.status()?["volume"], 31);
    Ok(())
}

#[test]
fn controls_and_ui_exit_preserve_local_playback_and_handoff() -> Result<()> {
    let h = Harness::mixed()?;
    h.cli(&["play", "3"])?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    h.cli(&["volume", "23"])?;
    h.cli(&["seek", "2"])?;
    h.cli(&["pause"])?;
    let before = h.status()?;
    thread::sleep(Duration::from_millis(100));
    let after = h.status()?;
    assert!(state_is(&after, "pause"));
    assert!(
        (after["elapsed"].as_f64().unwrap() - before["elapsed"].as_f64().unwrap()).abs() < 0.05
    );
    assert!(h.mpd("status", "rspc")?.contains("volume: 23"));
    h.cli(&["play"])?;
    h.tui(&[], false)?;
    let before = h.status()?;
    thread::sleep(Duration::from_millis(150));
    assert!(h.status()?["elapsed"].as_f64() > before["elapsed"].as_f64());
    assert!(h.doctor()?.contains("active_source: mpd"));
    h.raw("playid 3")?;
    wait(|| Ok(h.doctor()?.contains("active_source: spotify") && state_is(&h.status()?, "play")))?;
    wait(|| Ok(h.spotify()["volume"] == 23))?;
    assert!(h.mpd("status", "rspc")?.contains("state: stop"));
    assert_eq!(
        h.mpd("playlistinfo", "default")?
            .matches("file: sentinel.wav")
            .count(),
        1
    );
    Ok(())
}

#[test]
fn local_browsing_search_and_queue_edits_need_no_catalog_login() -> Result<()> {
    let h = Harness::mixed()?;
    assert!(h.raw("lsinfo")?.contains("directory: Local Files"));
    assert!(
        h.raw("lsinfo \"Local Files\"")?
            .contains("file: mpd:long.wav")
    );
    assert!(
        h.raw("find \"(file == 'mpd:long.wav')\"")?
            .contains("Title: long.wav")
    );
    assert!(
        h.raw("search \"(any contains 'long')\"")?
            .contains("file: mpd:long.wav")
    );
    h.cli(&["add", h.path("music/long.wav").to_str().unwrap()])?;
    assert_eq!(h.status()?["playlistlength"], 5);
    let reply = h.raw("addid \"mpd:long.wav\"")?;
    let id = reply.trim().strip_prefix("Id: ").unwrap().parse::<u64>()?;
    h.raw(&format!("moveid {id} 0"))?;
    h.raw(&format!("playid {id}"))?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert_eq!(h.status()?["songid"], id);
    h.raw("move 0 3")?;
    assert_eq!(h.status()?["songid"], id);
    h.raw(&format!("deleteid {id}"))?;
    assert!(
        !h.queue()?
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == id)
    );
    Ok(())
}

#[test]
fn missing_local_file_reports_error_without_skipping_queue() -> Result<()> {
    let h = Harness::mixed()?;
    h.cli(&["play", "3"])?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    let queue = h.queue()?;
    fs::remove_file(h.path("music/long.wav"))?;
    h.cli(&["stop"])?;
    let _ = h.raw("playid 4");
    wait(|| {
        let state = h.status()?;
        Ok(state_is(&state, "stop") && state["error"].as_str().is_some_and(|e| !e.is_empty()))
    })?;
    assert_eq!(h.queue()?, queue);
    assert!(
        h.mpd("outputs", "default")?
            .contains("outputname: Isolated fixture")
    );
    Ok(())
}

#[test]
fn local_playback_works_without_soloist_or_spotify_credentials() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    h.env.insert(
        "RSPC_SOLOIST_PATH".into(),
        h.path("not-installed").into_os_string(),
    );
    h.env.remove(std::ffi::OsStr::new("RSPC_SOLOIST_API_KEY"));
    h.start()?;
    h.cli(&["play", "3"])?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert!(h.doctor()?.contains("active_source: mpd"));
    h.cli(&["pause"])?;
    assert!(state_is(&h.status()?, "pause"));
    h.cli(&["play"])?;
    assert!(state_is(&h.status()?, "play"));
    assert!(
        h.raw("lsinfo \"Local Files\"")?
            .contains("file: mpd:long.wav")
    );
    Ok(())
}

#[test]
fn first_launch_offers_one_sign_in_that_local_users_can_decline_for_good() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.env.remove(std::ffi::OsStr::new("RSPC_SOLOIST_API_KEY"));
    let declined = h.path("state/rspc/spotify-setup-declined");
    let prompt = "Paste the key here";
    fs::remove_file(&declined)?;
    let screen = h.tui_steps(
        &[
            TuiStep::Key(b"not a key\r"),
            TuiStep::WaitFor(b"does not look like"),
            TuiStep::Key(b"\r"),
            TuiStep::WaitFor(b"Morning Light"),
        ],
        false,
    )?;
    let screen = String::from_utf8_lossy(&screen);
    assert!(screen.contains(prompt));
    assert!(!screen.contains("not a key"), "typed text must stay hidden");
    assert!(declined.exists());
    assert!(!h.path("config/rspc/soloist-api-key").exists());

    let screen = h.tui(&[], false)?;
    let screen = String::from_utf8_lossy(&screen);
    assert!(!screen.contains(prompt));
    // Nobody who declined needs to hear that Spotify is missing.
    assert!(!screen.contains("authorization"), "{screen}");
    // Scripted commands never wait for input.
    fs::remove_file(&declined)?;
    h.cli(&["status"])?;
    Ok(())
}

#[test]
fn first_local_playback_keeps_the_mpd_volume() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    h.env.insert(
        "RSPC_SOLOIST_PATH".into(),
        h.path("not-installed").into_os_string(),
    );
    h.mpd("setvol 30", "default")?;
    h.start()?;
    wait(|| Ok(h.status()?["volume"] == 30))?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert!(h.mpd("status", "rspc")?.contains("volume: 30\n"));
    assert_eq!(h.status()?["volume"], 30);
    h.stop()?;

    // A step before anything has played starts from MPD's volume too.
    h.start()?;
    h.raw("volume -5")?;
    h.raw("playid 4")?;
    wait(|| Ok(h.mpd("status", "rspc")?.contains("volume: 25\n")))?;
    Ok(())
}

#[test]
fn replacing_the_mpd_output_blocks_neither_player_after_a_crash() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    let lease = h.path("state/rspc/mpd-output-lease.json");
    // Kill the daemon so it cannot return the output, then rename the output.
    h.daemon.take();
    let saved = fs::read(&lease)?;
    let config = fs::read_to_string(h.path("mpd.conf"))?;
    fs::write(
        h.path("mpd.conf"),
        config.replace("Isolated fixture", "Renamed fixture"),
    )?;
    h.restart_mpd()?;
    fs::remove_file(&h.socket)?;
    h.start()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert!(fs::read_to_string(&lease)?.contains("Renamed fixture"));
    h.raw("playid 1")?;
    wait(|| Ok(h.spotify()["uri"] == "spotify:track:first"))?;
    assert!(!lease.exists());

    // Loading the stale lease must not block Spotify either.
    h.stop()?;
    fs::write(&lease, saved)?;
    h.start()?;
    h.raw("playid 4")?;
    h.raw("playid 1")?;
    wait(|| Ok(h.spotify()["uri"] == "spotify:track:first"))?;
    assert!(h.status()?["error"].is_null());
    Ok(())
}

fn soloist_pid(h: &Harness) -> Result<i32> {
    Ok(fs::read_to_string(h.path("state/rspc/soloist/soloist.pid"))?.parse()?)
}
fn running(pid: i32) -> bool {
    // Linux build sandboxes have no ps, and macOS has no /proc.
    let state = if cfg!(target_os = "linux") {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| Some(stat.rsplit_once(") ")?.1.to_owned()))
    } else {
        std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
    };
    state.is_some_and(|state| !state.trim().is_empty() && !state.trim().starts_with('Z'))
}

#[test]
fn a_force_killed_daemon_leaves_no_player_behind() -> Result<()> {
    let mut h = Harness::mixed()?;
    let old = soloist_pid(&h)?;
    assert!(running(old));
    h.daemon.take();
    // Linux stops the player at once. Elsewhere the next daemon does.
    if cfg!(target_os = "linux") {
        wait(|| Ok(!running(old)))?;
    }
    fs::remove_file(&h.socket)?;
    h.start()?;
    h.raw("playid 1")?;
    wait(|| Ok(h.spotify()["uri"] == "spotify:track:first"))?;
    assert_ne!(soloist_pid(&h)?, old);
    assert!(!running(old));
    Ok(())
}

#[test]
fn the_soloist_key_stays_off_the_command_line_when_the_player_allows_it() -> Result<()> {
    let mut h = Harness::mixed()?;
    // The fixture refuses to start if the key arrives the wrong way.
    let saved = h.path("state/rspc/soloist/fixture-key");
    assert_eq!(fs::read_to_string(&saved)?, "isolated-test-fixture");
    h.stop()?;
    h.env
        .insert("RSPC_SOLOIST_API_KEY".into(), "replacement".into());
    h.start()?;
    wait(|| Ok(h.doctor()?.contains("logged_in: 1\n")))?;
    assert_eq!(fs::read_to_string(&saved)?, "replacement");
    h.stop()?;
    h.env
        .insert("RSPC_FIXTURE_LEGACY_SOLOIST".into(), "1".into());
    h.start()?;
    wait(|| Ok(h.doctor()?.contains("logged_in: 1\n")))?;
    Ok(())
}

#[test]
fn playback_settings_and_volume_survive_restarts() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.raw("repeat 1")?;
    h.raw("random 1")?;
    h.raw("single oneshot")?;
    h.raw("playid 1")?;
    h.raw("setvol 22")?;
    wait(|| Ok(h.spotify()["volume"] == 22))?;
    h.stop()?;
    h.start()?;
    let status = h.raw("status")?;
    for line in ["repeat: 1", "random: 1", "single: oneshot", "volume: 22"] {
        assert!(status.lines().any(|found| found == line), "{status}");
    }
    // The player starts at its own level and receives the saved one.
    wait(|| Ok(h.doctor()?.contains("logged_in: 1\n")))?;
    assert_eq!(h.status()?["volume"], 22);
    h.raw("playid 1")?;
    wait(|| Ok(h.spotify()["volume"] == 22))?;
    // MPD's mixer was not involved, so its level must not be overwritten.
    h.stop()?;
    h.mpd("setvol 15", "default")?;
    h.start()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert!(h.mpd("status", "rspc")?.contains("volume: 15\n"));
    wait(|| Ok(h.status()?["volume"] == 15))?;
    Ok(())
}

#[test]
fn a_volume_set_before_the_first_spotify_song_is_kept() -> Result<()> {
    let h = Harness::mixed()?;
    wait(|| Ok(h.doctor()?.contains("logged_in: 1\n")))?;
    h.raw("setvol 12")?;
    h.raw("playid 1")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    thread::sleep(Duration::from_millis(300));
    assert_eq!(h.spotify()["volume"], 12);
    assert_eq!(h.status()?["volume"], 12);
    // A change that follows is left alone.
    h.raw("setvol 30")?;
    wait(|| Ok(h.spotify()["volume"] == 30 && h.status()?["volume"] == 30))?;
    Ok(())
}

#[test]
fn local_playback_after_a_restart_never_jumps_to_a_louder_mpd() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.mpd("setvol 100", "default")?;
    h.raw("playid 4")?;
    h.raw("setvol 22")?;
    wait(|| Ok(h.mpd("status", "rspc")?.contains("volume: 22\n")))?;
    h.stop()?;
    h.mpd("setvol 100", "default")?;
    h.start()?;
    wait(|| Ok(h.status()?["volume"] == 22))?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert!(h.mpd("status", "rspc")?.contains("volume: 22\n"));

    // The same goes for a level that was last used with Spotify.
    h.raw("playid 1")?;
    h.raw("setvol 18")?;
    wait(|| Ok(h.spotify()["volume"] == 18))?;
    h.stop()?;
    h.mpd("setvol 100", "default")?;
    h.start()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert!(h.mpd("status", "rspc")?.contains("volume: 18\n"));
    assert_eq!(h.status()?["volume"], 18);
    Ok(())
}

#[test]
fn a_broken_config_neither_blocks_the_daemon_nor_floods_its_log() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    let config = h.path("config/rspc/config.ron");
    let working = fs::read_to_string(&config)?;
    fs::write(&config, "(spotify: (exclude_folders: [")?;
    let log = h.path("daemon-output.log");
    h.daemon = Some(support::Process(
        h.command()
            .arg("daemon")
            .stdout(std::process::Stdio::null())
            .stderr(fs::File::create(&log)?)
            .spawn()?,
    ));
    wait(|| Ok(h.socket.exists()))?;
    h.raw("playid 4")?;
    // Commands still reach this daemon instead of the default MPD address.
    assert!(h.cli(&["status"])?.contains("\"state\""));
    thread::sleep(Duration::from_millis(3200));
    assert_eq!(
        fs::read_to_string(&log)?
            .matches("read settings from")
            .count(),
        1
    );
    fs::write(&config, working)?;
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        fs::read_to_string(&log)?
            .matches("read settings from")
            .count(),
        1
    );
    Ok(())
}

#[test]
fn playback_outlives_a_shortage_of_file_descriptors() -> Result<()> {
    use std::os::unix::process::CommandExt;
    let mut h = Harness::mixed()?;
    h.stop()?;
    let mut command = h.command();
    command
        .arg("daemon")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // setrlimit is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 64,
                rlim_max: 64,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    h.daemon = Some(support::Process(command.spawn()?));
    wait(|| Ok(h.socket.exists()))?;
    h.raw("playid 4")?;
    let mut control = Protocol::connect(&h.socket)?;
    let flood: Vec<_> = (0..100)
        .filter_map(|_| std::os::unix::net::UnixStream::connect(&h.socket).ok())
        .collect();
    thread::sleep(Duration::from_millis(600));
    assert!(control.command("status")?.contains("state: play\n"));
    drop(flood);
    wait(|| Ok(h.raw("ping").is_ok()))?;
    assert!(state_is(&h.status()?, "play"));
    Ok(())
}

#[test]
fn a_spotify_outage_is_explained_while_local_results_stay_available() -> Result<()> {
    let mut h = Harness::mixed()?;
    // Without a login there is nothing to explain.
    h.raw("find \"(Title == 'missing')\"")?;
    h.raw("listplaylists")?;
    assert!(h.status()?["error"].is_null());
    h.stop()?;
    let login = h.path("cache/rspc/streaming_cache");
    fs::create_dir_all(&login)?;
    fs::write(
        login.join("credentials.json"),
        r#"{"username":"fixture","auth_type":1,"auth_data":"Zml4dHVyZQ=="}"#,
    )?;
    // Nothing listens on this port, so the test never reaches the network.
    h.env
        .insert("RSPC_STREAMING_PROXY".into(), "http://127.0.0.1:9".into());
    h.start()?;
    h.mpd("playlistadd Mine sentinel.wav", "default")?;
    assert!(h.raw("listplaylists")?.contains("Local Playlists/Mine"));
    wait(|| {
        Ok(h.status()?["error"]
            .as_str()
            .is_some_and(|error| error.contains("showing local music only")))
    })?;
    h.raw("clearerror")?;
    assert!(h.status()?["error"].is_null());
    Ok(())
}

#[test]
fn local_mode_shows_which_outputs_another_partition_uses() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    let mpd = h.path("mpd.sock");
    let engine = std::mem::replace(&mut h.socket, mpd);
    // Exercise the same installed config even when testing a debug frontend.
    h.extra = vec![
        "--local".into(),
        "--config".into(),
        h.path("config/rspc/config.ron").into_os_string(),
    ];
    h.ready = "1 tracks";
    let screen = h.tui_steps(
        &[
            TuiStep::Key(b"o"),
            TuiStep::Key(b"o"),
            TuiStep::WaitFor(b"Isolated fixture"),
            TuiStep::Key(b"\x1b"),
            TuiStep::WaitUntilGone(b"Isolated fixture"),
        ],
        false,
    )?;
    h.socket = engine;
    h.extra.clear();
    let screen = String::from_utf8_lossy(&screen);
    let row = screen
        .lines()
        .find(|line| line.contains("Isolated fixture"))
        .expect("output row");
    assert!(row.contains("other"), "{row}");
    // Looking at the outputs must not disturb the player that uses them.
    assert!(state_is(&h.status()?, "play"));
    assert!(h.mpd("outputs", "rspc")?.contains("outputenabled: 1"));
    Ok(())
}

#[test]
fn local_playlist_edits_need_no_spotify_login() -> Result<()> {
    let h = Harness::mixed()?;
    h.cli(&["clear"])?;
    h.cli(&["add", h.path("music/long.wav").to_str().unwrap()])?;
    h.cli(&["save", "Local Playlists/Fixture"])?;
    h.raw("playlistadd \"Local Playlists/Fixture\" \"mpd:short.wav\"")?;
    assert!(
        h.raw("listplaylistinfo \"Local Playlists/Fixture\"")?
            .contains("file: mpd:short.wav")
    );
    h.raw("playlistmove \"Local Playlists/Fixture\" 1 0")?;
    h.raw("playlistdelete \"Local Playlists/Fixture\" 1")?;
    assert!(
        !h.raw("listplaylistinfo \"Local Playlists/Fixture\"")?
            .contains("long.wav")
    );
    assert_eq!(h.status()?["playlistlength"], 1);
    h.raw("rename \"Local Playlists/Fixture\" \"Local Playlists/Renamed\"")?;
    h.raw("rm \"Local Playlists/Renamed\"")?;
    assert!(!h.raw("listplaylists")?.contains("Renamed"));
    Ok(())
}

#[test]
fn replacing_a_local_playlist_with_a_missing_file_preserves_the_original() -> Result<()> {
    let h = Harness::mixed()?;
    h.mpd("playlistadd Keep sentinel.wav", "default")?;
    h.raw("clear")?;
    h.raw("add mpd:short.wav")?;
    let queue = h.mpd("playlistinfo", "default")?;
    let partitions = h.mpd("listpartitions", "default")?;
    h.raw("save \"Local Playlists/Keep\" replace")?;
    assert_eq!(h.mpd("listplaylist Keep", "default")?, "file: short.wav\n");
    h.mpd("playlistclear Keep", "default")?;
    h.mpd("playlistadd Keep sentinel.wav", "default")?;
    h.raw("add mpd:long.wav")?;
    fs::remove_file(h.path("music/long.wav"))?;
    h.mpd("update", "default")?;
    wait(|| Ok(h.mpd("stats", "default")?.contains("songs: 2")))?;
    assert!(h.raw("save \"Local Playlists/Keep\" replace").is_err());
    assert_eq!(
        h.mpd("listplaylist Keep", "default")?,
        "file: sentinel.wav\n"
    );
    assert_eq!(h.mpd("playlistinfo", "default")?, queue);
    assert_eq!(h.mpd("listpartitions", "default")?, partitions);
    Ok(())
}

#[test]
fn audio_url_uses_mpd_in_the_same_queue() -> Result<()> {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };
    let h = Harness::mixed()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let bytes = fs::read(h.path("music/long.wav"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&stop);
    let server = thread::spawn(move || {
        while !done.load(Ordering::Relaxed) {
            if let Ok((mut stream, _)) = listener.accept() {
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .expect("set fixture socket read timeout");
                stream
                    .set_write_timeout(Some(Duration::from_secs(1)))
                    .expect("set fixture socket write timeout");
                if let Ok(clone) = stream.try_clone() {
                    let mut input = BufReader::new(clone);
                    let mut header = String::new();
                    while input.read_line(&mut header).unwrap_or(0) > 0 {
                        if header.ends_with("\r\n\r\n") || header.len() > 65536 {
                            break;
                        }
                    }
                    let _ = write!(
                        stream,
                        "HTTP/1.0 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\n\r\n",
                        bytes.len()
                    );
                    let _ = stream.write_all(&bytes);
                }
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
    });
    let result = (|| -> Result<()> {
        let uri = format!("http://127.0.0.1:{port}/long.wav");
        let reply = h.raw(&format!("addid {}", quote(&uri)))?;
        let id = reply.trim().strip_prefix("Id: ").unwrap();
        h.raw(&format!("playid {id}"))?;
        wait(|| Ok(state_is(&h.status()?, "play")))?;
        assert!(h.doctor()?.contains("active_source: mpd"));
        assert!(h.raw("currentsong")?.contains(&format!("file: mpd:{uri}")));
        assert_eq!(h.status()?["playlistlength"], 5);
        h.cli(&["stop"])?;
        Ok(())
    })();
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
    result
}

#[test]
fn mpd_database_changes_notify_unified_browser() -> Result<()> {
    let h = Harness::mixed()?;
    h.raw("search \"(any contains 'long')\"")?;
    fs::copy(h.path("music/long.wav"), h.path("music/new.wav"))?;
    let mut client = Protocol::connect(&h.socket)?;
    client.send("idle database")?;
    h.mpd("update", "default")?;
    assert_eq!(client.response()?, "changed: database\n");
    wait(|| Ok(h.mpd("stats", "default")?.contains("songs: 4")))?;
    wait(|| {
        Ok(h.raw("search \"(any contains 'new.wav')\"")?
            .contains("file: mpd:new.wav"))
    })?;
    Ok(())
}
