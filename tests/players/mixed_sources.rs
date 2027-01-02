use crate::support::{self, Harness, Protocol, state_is, wait};
use anyhow::Result;
use std::{fs, thread, time::Duration};

/// Wait until a song has played up to this second.
fn plays(h: &Harness, second: f64) -> Result<()> {
    wait(|| {
        let state = h.status()?;
        let elapsed = state["elapsed"].as_f64().unwrap_or(0.0);
        Ok(state_is(&state, "play") && elapsed >= second && state["error"].is_null())
    })
}

#[test]
fn local_songs_need_no_spotify_login() -> Result<()> {
    let h = Harness::mixed()?;
    h.raw("playid 4")?;
    plays(&h, 0.0)?;
    assert!(h.tui("")?.contains("long.wav"));
    h.raw("seekcur 5")?;
    plays(&h, 5.0)?;
    h.raw("stop")?;
    h.raw("play")?;
    plays(&h, 0.0)?;
    assert!(h.status()?["elapsed"].as_f64() < Some(5.0));
    let found = h.raw("search \"(any contains 'long')\"")?;
    assert!(found.contains("mpd:long.wav") && !found.contains("short"));
    Ok(())
}

#[test]
fn files_play_without_mpd() -> Result<()> {
    let mut h = Harness::isolated(false)?;
    h.start()?;
    support::wav(&h.path("standalone.wav"), 6.0)?;
    h.cli(&["add", h.path("standalone.wav").to_str().unwrap()])?;
    h.cli(&["add", "http://127.0.0.1:1/stream.wav"])?;
    assert_eq!(h.count("playlistinfo")?, 2);
    h.raw("play 0")?;
    plays(&h, 0.0)?;
    assert!(h.status()?["duration"].as_f64() >= Some(5.0));
    h.raw("seekcur 3")?;
    plays(&h, 3.0)
}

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
    plays(&h, 0.0)?;
    h.raw("pause 1")?;
    thread::sleep(Duration::from_millis(2200));
    h.raw("seekcur 2")?;
    h.raw("playlistadd \"Local Playlists/Recovery\" \"mpd:long.wav\"")?;
    assert_eq!(h.count("listplaylistinfo \"Local Playlists/Recovery\"")?, 1);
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
    for (index, song) in queue.iter().enumerate() {
        assert_eq!(song["duration"], 30.0, "{song}");
        h.raw(&format!("play {index}"))?;
        plays(&h, 0.2)?;
    }
    Ok(())
}

#[test]
fn config_chooses_mpd_server_and_music_directory() -> Result<()> {
    let mut h = Harness::mixed()?;
    h.stop()?;
    h.env.remove(std::ffi::OsStr::new("RSPC_MPD_ADDRESS"));
    let config = h.path("config/rspc/config.ron");
    let socket = h.path("mpd.sock");
    let music = h.path("music");
    fs::write(
        &config,
        format!("(mpd: (address: {socket:?}, music_directory: {music:?}))"),
    )?;
    h.start()?;
    h.raw("playid 4")?;
    plays(&h, 0.0)?;
    Ok(())
}

#[test]
fn playback_and_browsing_never_touch_default_mpd_partition() -> Result<()> {
    let h = Harness::mixed()?;
    let before_queue = h.mpd("playlistinfo", "default")?;
    let before_outputs = h.mpd("outputs", "default")?;
    let before_partitions = h.mpd("listpartitions", "default")?;
    assert!(!before_partitions.contains("partition: rspc\n"));

    h.raw("playid 4")?;
    plays(&h, 0.0)?;
    assert_eq!(h.count("listallinfo \"Local Files\"")?, 3);

    assert_eq!(h.mpd("playlistinfo", "default")?, before_queue);
    assert_eq!(h.mpd("outputs", "default")?, before_outputs);
    assert_eq!(h.mpd("listpartitions", "default")?, before_partitions);
    let doctor = h.doctor()?;
    assert!(doctor.contains("audio_backend: null\n"), "{doctor}");
    assert!(doctor.contains("mpd_connected: 1\n"), "{doctor}");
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
    let screen = h.tui(&format!("+{prompt} | n\r | +Morning Light"))?;
    assert!(screen.contains(prompt));
    assert!(declined.exists());

    let screen = h.tui("")?;
    assert!(!screen.contains(prompt));

    fs::remove_file(&declined)?;
    h.cli(&["status"])?;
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
    plays(&h, 0.0)?;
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
fn mpd_database_changes_notify_unified_browser() -> Result<()> {
    let h = Harness::mixed()?;
    let mut watcher = Protocol::connect(&h.socket)?;
    watcher.send("idle database")?;
    support::wav(&h.path("music/added.wav"), 0.5)?;
    h.mpd("update", "default")?;
    let reply = watcher.response()?;
    assert!(reply.contains("changed: database\n"), "{reply}");
    wait(|| Ok(h.raw("lsinfo \"Local Files\"")?.contains("mpd:added.wav")))?;
    Ok(())
}

#[test]
fn local_playlist_add_move_rename_and_undo_redo() -> Result<()> {
    let h = Harness::mixed()?;
    let read = |name: &str| -> Result<Vec<String>> {
        Ok(h.raw(&format!("listplaylist {}", support::quote(name)))?
            .lines()
            .filter_map(|line| line.strip_prefix("file: ").map(str::to_owned))
            .collect())
    };
    let name = "Local Playlists/UndoMix";
    let renamed = "Local Playlists/RenamedMix";
    let outside = h.path("outside.wav");
    fs::copy(h.path("music/short.wav"), &outside)?;
    let abs_uri = format!("mpd:{}", outside.display());
    let expected_abs = abs_uri.clone();

    // Add to a brand-new local playlist using mpd:, raw relative, and absolute paths.
    h.raw(&format!(
        "playlistadd {} \"mpd:short.wav\"",
        support::quote(name)
    ))?;
    h.raw(&format!(
        "playlistadd {} \"long.wav\"",
        support::quote(name)
    ))?;
    h.raw(&format!(
        "playlistadd {} {}",
        support::quote(name),
        support::quote(&abs_uri)
    ))?;
    assert_eq!(
        read(name)?,
        ["mpd:short.wav", "mpd:long.wav", &expected_abs]
    );

    // Undo and redo the absolute-path addition (verifies canonical URI matching).
    h.raw("rspc_undo playlists")?;
    assert_eq!(read(name)?, ["mpd:short.wav", "mpd:long.wav"]);
    h.raw("rspc_redo playlists")?;
    assert_eq!(
        read(name)?,
        ["mpd:short.wav", "mpd:long.wav", &expected_abs]
    );

    // Insert at pos 0, move, then undo both.
    h.raw(&format!(
        "rspc_playlist_insert {} 0 \"mpd:long.wav\"",
        support::quote(name)
    ))?;
    assert_eq!(
        read(name)?,
        [
            "mpd:long.wav",
            "mpd:short.wav",
            "mpd:long.wav",
            &expected_abs
        ]
    );
    h.raw("rspc_undo playlists")?;
    assert_eq!(
        read(name)?,
        ["mpd:short.wav", "mpd:long.wav", &expected_abs]
    );

    h.raw(&format!("playlistmove {} 0 2", support::quote(name)))?;
    assert_eq!(
        read(name)?,
        ["mpd:long.wav", &expected_abs, "mpd:short.wav"]
    );
    h.raw("rspc_undo playlists")?;
    assert_eq!(
        read(name)?,
        ["mpd:short.wav", "mpd:long.wav", &expected_abs]
    );

    // Rename without Local Playlists/ prefix, then undo — must stay local, not target Spotify.
    h.raw(&format!("rename {} \"RenamedMix\"", support::quote(name)))?;
    assert!(
        h.raw("listplaylists")?
            .contains(&format!("playlist: {renamed}"))
    );
    h.raw("rspc_undo playlists")?;
    assert!(
        h.raw("listplaylists")?
            .contains(&format!("playlist: {name}"))
    );
    assert_eq!(
        read(name)?,
        ["mpd:short.wav", "mpd:long.wav", &expected_abs]
    );

    h.raw(&format!("rm {}", support::quote(name)))?;
    Ok(())
}
