use crate::{
    support::{self, Harness, Protocol, state_is, wait},
    terminal::TuiStep,
};
use anyhow::Result;
use std::{fs, thread, time::Duration};

#[test]
fn expired_mpd_connections_recover() -> Result<()> {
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
    wait(|| Ok(state_is(&h.status()?, "play")))?;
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
    assert_eq!(h.status()?["volume"], 37);
    Ok(())
}

#[test]
fn files_added_by_path_play_in_process() -> Result<()> {
    let h = Harness::mixed()?;
    let outside = h.path("été #1 100%.wav");
    fs::copy(h.path("music/long.wav"), &outside)?;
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
            Ok(state_is(&state, "play") && state["elapsed"].as_f64().unwrap_or(0.0) > 0.2)
        })?;
        assert!(h.status()?["error"].is_null());
    }
    Ok(())
}

#[test]
fn config_chooses_mpd_server_and_music_directory() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    h.env.remove(std::ffi::OsStr::new("RSPC_MPD_ADDRESS"));
    fs::create_dir_all(h.path("config/rmpc"))?;
    fs::write(
        h.path("config/rmpc/config.ron"),
        r#"(address: "/other.sock", password: Some("fixture"))"#,
    )?;
    let config = h.path("config/rspc/config.ron");
    let socket = h.path("mpd.sock");
    let music = h.path("music");
    fs::write(
        &config,
        format!("(mpd: (address: {socket:?}, music_directory: {music:?}))"),
    )?;
    h.start()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    assert!(h.status()?["error"].is_null());
    Ok(())
}

#[test]
fn both_launch_modes_use_the_same_mpd_address() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    h.env.remove(std::ffi::OsStr::new("RSPC_MPD_ADDRESS"));
    fs::create_dir_all(h.path("config/rmpc"))?;
    let socket = h.path("mpd.sock");
    fs::write(
        h.path("config/rmpc/config.ron"),
        format!("(address: {socket:?})"),
    )?;
    h.start()?;
    assert!(h.raw("lsinfo \"Local Files\"")?.contains("mpd:long.wav"));
    let local_out = support::output(
        std::process::Command::new(support::executable("rspc"))
            .env_clear()
            .envs(&h.env)
            .args(["--local", "--", "queue"]),
        Duration::from_secs(15),
    )?;
    assert!(local_out.status.success());
    assert!(String::from_utf8_lossy(&local_out.stdout).contains("sentinel.wav"));
    Ok(())
}

#[test]
fn playback_and_selection_info_never_mutate_default_mpd_partition() -> Result<()> {
    let h = Harness::mixed()?;
    let before_queue = h.mpd("playlistinfo", "default")?;
    let before_outputs = h.mpd("outputs", "default")?;
    let before_partitions = h.mpd("listpartitions", "default")?;
    assert!(!before_partitions.contains("partition: rspc\n"));

    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    let info = h.selection_info("path", "Local Files")?;
    assert!(!info.is_empty());

    assert_eq!(h.mpd("playlistinfo", "default")?, before_queue);
    assert_eq!(h.mpd("outputs", "default")?, before_outputs);
    assert_eq!(h.mpd("listpartitions", "default")?, before_partitions);
    assert!(!h.path("state/rspc/mpd-output-lease.json").exists());
    let doctor = h.doctor()?;
    assert!(doctor.contains("audio_backend: null\n"), "{doctor}");
    assert!(doctor.contains("mpd_connected: 1\n"), "{doctor}");
    Ok(())
}

#[test]
fn seeking_a_local_track_selects_it_and_restarts_it_after_stop() -> Result<()> {
    let h = Harness::mixed()?;
    h.raw("seekid 4 5")?;
    wait(|| {
        let state = h.status()?;
        Ok(state_is(&state, "play") && state["elapsed"].as_f64().unwrap_or(0.0) >= 4.5)
    })?;
    h.raw("stop")?;
    wait(|| Ok(state_is(&h.status()?, "stop")))?;
    h.raw("seekid 4 8")?;
    wait(|| {
        let state = h.status()?;
        Ok(state_is(&state, "play") && state["elapsed"].as_f64().unwrap_or(0.0) >= 7.5)
    })?;
    Ok(())
}

#[test]
fn controls_and_ui_exit_preserve_local_playback() -> Result<()> {
    let h = Harness::mixed()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    let screen = h.tui(&[])?;
    let screen = String::from_utf8_lossy(&screen);
    assert!(screen.contains("long.wav"), "{screen}");
    assert!(state_is(&h.status()?, "play"));
    h.cli(&["pause"])?;
    wait(|| Ok(state_is(&h.status()?, "pause")))?;
    h.cli(&["unpause"])?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    Ok(())
}

#[test]
fn local_browsing_search_and_queue_edits_need_no_spotify_login() -> Result<()> {
    let h = Harness::mixed()?;
    let ls = h.raw("lsinfo \"Local Files\"")?;
    assert!(ls.contains("mpd:long.wav"));
    assert!(ls.contains("mpd:short.wav"));
    let found = h.raw("search any \"long\"")?;
    assert!(found.contains("mpd:long.wav"));
    h.raw("clear")?;
    h.raw("add \"mpd:short.wav\"")?;
    h.raw("add \"mpd:long.wav\"")?;
    h.raw("play 0")?;
    wait(|| {
        let s = h.status()?;
        Ok(state_is(&s, "play") && s["song"] == 1)
    })?;
    Ok(())
}

#[test]
fn missing_local_file_reports_error_without_skipping_queue() -> Result<()> {
    let h = Harness::mixed()?;
    h.raw("clear")?;
    let ghost = h.path("music/ghost.wav");
    support::wav(&ghost, 1.0)?;
    h.cli(&["add", ghost.to_str().unwrap()])?;
    h.cli(&["add", h.path("music/long.wav").to_str().unwrap()])?;
    fs::remove_file(&ghost)?;
    assert!(h.raw("play 0").is_err());
    let state = h.status()?;
    assert!(state_is(&state, "stop"));
    assert_eq!(state["song"], 0);
    assert!(state["error"].as_str().is_some_and(|e| !e.is_empty()));
    Ok(())
}

#[test]
fn first_launch_offers_sign_in_and_remembers_decline() -> Result<()> {
    let h = Harness::mixed()?;
    let declined = h.path("state/rspc/spotify-setup-declined");
    let prompt = "Sign in to Spotify in your browser?";
    fs::remove_file(&declined)?;
    let screen = h.tui_steps(&[
        TuiStep::WaitFor(prompt.as_bytes()),
        TuiStep::Key(b"n\r"),
        TuiStep::WaitFor(b"Morning Light"),
    ])?;
    let screen = String::from_utf8_lossy(&screen);
    assert!(screen.contains(prompt));
    assert!(declined.exists());

    let screen = h.tui(&[])?;
    let screen = String::from_utf8_lossy(&screen);
    assert!(!screen.contains(prompt));

    fs::remove_file(&declined)?;
    h.cli(&["status"])?;
    Ok(())
}

#[test]
fn playback_settings_and_volume_survive_restarts() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.raw("setvol 42")?;
    h.raw("repeat 1")?;
    h.raw("random 1")?;
    h.raw("single oneshot")?;
    h.stop()?;
    h.start()?;
    let state = h.status()?;
    assert_eq!(state["volume"], 42);
    assert_eq!(state["repeat"], true);
    assert_eq!(state["random"], true);
    assert_eq!(state["single"], "Oneshot");
    Ok(())
}

#[test]
fn a_broken_config_neither_blocks_the_daemon_nor_floods_its_log() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    fs::create_dir_all(h.path("config/rspc"))?;
    fs::write(h.path("config/rspc/config.ron"), "(broken")?;
    h.start()?;
    h.raw("playid 4")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    thread::sleep(Duration::from_millis(1200));
    let log = fs::read_to_string(h.path("daemon-stderr.log")).unwrap_or_default();
    assert!(
        log.matches("config is not used until it is fixed").count() <= 2,
        "{log}"
    );
    Ok(())
}

#[test]
fn local_playlist_edits_need_no_spotify_login() -> Result<()> {
    let h = Harness::mixed()?;
    h.raw("playlistadd \"Local Playlists/Mix\" \"mpd:short.wav\"")?;
    h.raw("playlistadd \"Local Playlists/Mix\" \"mpd:long.wav\"")?;
    let list = h.raw("listplaylistinfo \"Local Playlists/Mix\"")?;
    assert_eq!(list.matches("file: ").count(), 2);
    h.raw("playlistdelete \"Local Playlists/Mix\" 0")?;
    let list = h.raw("listplaylistinfo \"Local Playlists/Mix\"")?;
    assert_eq!(list.matches("file: ").count(), 1);
    assert!(list.contains("mpd:long.wav"));
    h.raw("rm \"Local Playlists/Mix\"")?;
    Ok(())
}

#[test]
fn audio_url_streams_in_process_in_the_same_queue() -> Result<()> {
    use std::io::{Read, Write};
    let h = Harness::mixed()?;
    let body = fs::read(h.path("music/short.wav"))?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let server = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    h.raw("clear")?;
    h.cli(&["add", &format!("http://{addr}/stream.wav")])?;
    h.raw("play 0")?;
    wait(|| Ok(state_is(&h.status()?, "play")))?;
    let _ = server.join();
    Ok(())
}

#[test]
fn mpd_database_changes_notify_unified_browser() -> Result<()> {
    let h = Harness::mixed()?;
    let mut watcher = Protocol::connect(&h.socket)?;
    watcher.send("idle database update")?;
    support::wav(&h.path("music/added.wav"), 0.5)?;
    h.mpd("update", "default")?;
    let reply = watcher.response()?;
    assert!(reply.contains("changed: database\n"), "{reply}");
    wait(|| Ok(h.raw("lsinfo \"Local Files\"")?.contains("mpd:added.wav")))?;
    Ok(())
}

#[test]
fn direct_local_file_without_mpd_probes_duration_and_allows_seeking() -> Result<()> {
    let mut h = Harness::isolated(false)?;
    h.start()?;
    let wav = h.path("standalone.wav");
    support::wav(&wav, 6.0)?;
    h.cli(&["add", wav.to_str().unwrap()])?;
    h.raw("play 0")?;
    wait(|| {
        let state = h.status()?;
        Ok(state_is(&state, "play") && state["duration"]["secs"].as_u64().unwrap_or(0) >= 5)
    })?;
    h.raw("seekcur 3")?;
    wait(|| {
        let state = h.status()?;
        Ok(state_is(&state, "play") && state["elapsed"].as_f64().unwrap_or(0.0) >= 2.5)
    })?;
    Ok(())
}
