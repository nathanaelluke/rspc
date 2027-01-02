use crate::support::{Harness, Protocol, quote, state_is, wait};
use anyhow::Result;
use serde_json::Value;
use std::{fs, io::BufRead, os::unix::fs::PermissionsExt, thread, time::Duration};

#[test]
fn capital_d_clears_gx_without_clearing_the_queue() -> Result<()> {
    let h = Harness::demo()?;
    let before = h.raw("playlistinfo")?;
    assert!(!before.is_empty());
    h.raw("rspc_gx_set sound \"hip hop\"")?;
    h.raw("rspc_gx_set released 1990-2000")?;
    h.raw("rspc_gx_set songs 12")?;
    h.tui("\t | +1990-2000 | D | -1990-2000")?;
    let session = h.raw("rspc_gx")?;
    let gx: Value = serde_json::from_str(session.trim().strip_prefix("gx: ").unwrap())?;
    // How many songs to add is not about which ones.
    let inputs = gx["inputs"].as_object().unwrap();
    for (name, input) in inputs {
        assert_eq!(input, if name == "songs" { "12" } else { "" }, "{name}");
    }
    assert_eq!(before, h.raw("playlistinfo")?);
    Ok(())
}

#[test]
fn changes_of_the_forms_can_be_undone() -> Result<()> {
    let h = Harness::demo()?;
    h.raw("rspc_gx_set released 1990-2000")?;
    h.tui(
        "2gt | +1990-2000 | i | rainy\r | +rainy | D | -rainy | -1990-2000 | u | +rainy | +1990-2000 | \
        u | -rainy | +1990-2000 | u | +Nothing to undo | \x12 | +rainy | \x12 | -rainy | \
        \x12 | +Nothing to redo | u | +rainy",
    )?;
    let gx = h.raw("rspc_gx")?;
    assert!(gx.contains("rainy") && gx.contains("1990-2000"), "{gx}");
    h.tui(
        "8gt | +Any Tag | i | window\r | +Found 1 matching songs | i | \x15morning\r | \
        +Morning Light | -Second Window | u | +Second Window | \x12 | \
        +morning | u | +window | u | -window | u | +Nothing to undo",
    )?;
    Ok(())
}

#[test]
fn info_about_a_song_has_its_plays() -> Result<()> {
    let h = Harness::demo()?;
    let plays = h.raw("rspc_plays spotify:track:demo1 spotify:track:unknown")?;
    assert!(
        plays.contains(r#""spotify:track:demo1":{"total":null,"own":0}"#),
        "{plays}"
    );
    h.tui("oi | +Song info | +Song plays | +Your plays | \x1b | 4gt | +Your plays: 0")?;
    Ok(())
}

#[test]
fn popups_survive_terminal_resizes() -> Result<()> {
    let h = Harness::demo()?;
    h.tui(
        "oi | +Song info | =48x240 | j | +Song info | =20x64 | k | +Song info | \x1b | \
        -Song info | ? | +Keybinds | \x1b | -Keybinds",
    )?;
    assert_eq!(h.queue()?.len(), 3);
    Ok(())
}

#[test]
fn visual_selection_moves_and_deletes_a_contiguous_queue_block() -> Result<()> {
    let h = Harness::demo()?;
    let original = h.queue()?;
    h.tui("V | j | J")?;
    let moved = h.queue()?;
    assert_eq!(
        moved.iter().map(|track| &track["file"]).collect::<Vec<_>>(),
        vec![
            &original[2]["file"],
            &original[0]["file"],
            &original[1]["file"]
        ]
    );
    h.tui("V | j | d")?;
    assert_eq!(h.queue()?.len(), 1);
    Ok(())
}

#[test]
fn quit_reopen_and_terminal_hangup_keep_playing() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["play", "0"])?;
    let before = h.status()?;
    h.tui("")?;
    thread::sleep(Duration::from_millis(400));
    let after = h.status()?;
    assert!(state_is(&after, "play"));
    assert_eq!(before["songid"], after["songid"]);
    assert!(after["elapsed"].as_f64() > before["elapsed"].as_f64());
    h.tui("")?;
    h.hang_up_tui()?;
    assert!(state_is(&h.status()?, "play"));
    assert_eq!(h.socket.metadata()?.permissions().mode() & 0o777, 0o600);
    Ok(())
}

#[test]
fn launcher_starts_daemon_automatically() -> Result<()> {
    let h = Harness::isolated(true)?;
    assert!(!h.socket.exists());
    h.cli(&["status"])?;
    assert_eq!(h.queue()?.len(), 3);
    Ok(())
}

#[test]
fn song_info_opens_full_catalog_without_changing_playback() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["play", "0"])?;
    let id = h.status()?["songid"].clone();
    let output = h.tui(
        "oI | +spotify:track:demo1 | jjjj | \r | +Spotify catalog | / | Morning | \r | h | \
        -Spotify catalog",
    )?;
    assert!(output.contains("Spotify catalog"));
    assert_eq!(h.status()?["songid"], id);
    Ok(())
}

#[test]
fn curator_browser_and_public_playlists() -> Result<()> {
    let h = Harness::demo()?;
    for (path, expected) in [
        ("", "directory: People"),
        ("People", "Example Curator"),
        ("People/profile/demo-user/Example Curator", "Demo Mix"),
        ("People/playlist/demo1/Demo Mix", "Morning Light"),
    ] {
        assert!(
            h.raw(&format!("lsinfo {}", quote(path)))?
                .contains(expected)
        );
    }
    let output = h.tui("7gt | / | Example | \r | l | l | l | 1gt")?;
    assert!(output.contains("Example Curator") && output.contains("Demo Mix"));
    assert!(state_is(&h.status()?, "stop"));
    Ok(())
}

#[test]
fn queue_controls_browsers_and_command_lists() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["play", "0"])?;
    let id = h.status()?["songid"].clone();
    h.raw("move 0 2")?;
    assert_eq!(h.status()?["songid"], id);
    h.cli(&["volume", "42"])?;
    h.cli(&["seek", "12"])?;
    h.cli(&["pause"])?;
    let status = h.status()?;
    assert_eq!(status["volume"], 42);
    assert!(state_is(&status, "pause"));
    assert!(status["elapsed"].as_f64().unwrap() >= 12.0);
    h.cli(&["play"])?;
    assert!(state_is(&h.status()?, "play"));
    assert!(h.status()?["elapsed"].as_f64().unwrap() >= 12.0);
    assert!(
        h.raw("find \"(Artist == 'The Example Ensemble')\"")?
            .contains("Morning Light")
    );
    assert!(h.raw("listplaylists")?.contains("Demo Mix"));
    assert!(h.raw("lsinfo \"\"")?.contains("directory: Liked Songs"));
    h.raw("command_list_ok_begin\nrepeat 1\nrandom 1\ncommand_list_end")?;
    let status = h.status()?;
    assert_eq!(status["repeat"], 1);
    assert_eq!(status["random"], 1);
    Ok(())
}

#[test]
fn paged_artist_index_and_whole_artist_queue_actions() -> Result<()> {
    let h = Harness::demo()?;
    let reply = h.raw("rspc_artist_albums \"The Example Ensemble\" 0")?;
    let page: Value = serde_json::from_str(reply.trim().strip_prefix("album_page: ").unwrap())?;
    assert!(page["next"].is_null());
    assert_eq!(page["albums"].as_array().unwrap().len(), 1);
    let uri = page["albums"][0]["uri"].as_str().unwrap();
    assert_eq!(
        h.raw(&format!("lsinfo {}", quote(uri)))?
            .matches("file: ")
            .count(),
        3
    );
    h.raw("clear")?;
    h.raw(&format!("add {}", quote(uri)))?;
    assert_eq!(h.count("playlistinfo")?, 3);
    let output = h.tui("3gt | l | l | oi | \x1b")?;
    assert!(!output.contains("rspc does not answer"));
    assert!(!output.contains("The connection was closed"));
    assert!(output.contains("Morning Light"));
    assert_eq!(h.count("playlistinfo")?, 3);
    Ok(())
}

#[test]
fn like_shortcuts_tell_selection_from_playback() -> Result<()> {
    let mut h = Harness::isolated(true)?;
    h.write_queue(&[
        ("spotify:track:current-fixture", "Current fixture", 180_000),
        (
            "spotify:track:selected-fixture",
            "Selected fixture",
            180_000,
        ),
        ("spotify:track:demo1", "Morning Light", 180_000),
    ])?;
    h.start()?;
    h.cli(&["play", "0"])?;
    let before = h.status()?["songid"].clone();
    h.tui(
        "+Selected fixture | j | \x13l | +1 song to Liked Songs | 4gt | \
        +File: spotify:track:selected-fixture",
    )?;
    let liked = h.raw("listallinfo \"Liked Songs\"")?;
    assert!(liked.contains("spotify:track:selected-fixture"));
    assert!(!liked.contains("spotify:track:current-fixture"));
    h.tui(
        "+Selected fixture | j | 3gt | +The Example Ensemble | \x13L | \
        +1 song to Liked Songs | 4gt | +File: spotify:track:current-fixture",
    )?;
    let liked = h.raw("listallinfo \"Liked Songs\"")?;
    assert!(liked.contains("spotify:track:current-fixture"));
    assert!(liked.contains("spotify:track:selected-fixture"));
    assert_eq!(h.status()?["songid"], before);
    assert!(state_is(&h.status()?, "play"));
    Ok(())
}

#[test]
fn changing_likes_keeps_the_search() -> Result<()> {
    let h = Harness::demo()?;
    h.tui(
        "8gt | +Any Tag | i | wInDoW\r | +Found 1 matching songs | l | \x1a | \
        +Remove from Liked Songs | / | Remove from Liked Songs | \r | \r | \
        +Remove 1 song from Spotify Liked Songs? | \r | +Removed 1 song from Liked Songs | \
        4gt | +Morning Light | -Second Window | 8gt | +wInDoW | +Second Window | \x1a | \
        +Add to Liked Songs | / | Add to Liked Songs | \r | \r | \
        +Added 1 song to Liked Songs | 4gt | +Second Window | 8gt | +wInDoW | +Second Window | \
        \x13l | +Removed 1 song from Liked Songs | +wInDoW | +Second Window | \x13l | \
        +Added 1 song to Liked Songs",
    )?;
    assert!(h.raw("lsinfo \"Liked Songs\"")?.contains("Second Window"));
    Ok(())
}

#[test]
fn liked_song_toggle_inverts_each_selected_track() -> Result<()> {
    let h = Harness::demo()?;
    h.raw("rspc_library remove spotify:track:demo2")?;
    h.tui("Vj | \x13l | +Liked 1 and unliked 1 in Liked Songs")?;
    let liked = h.raw("lsinfo \"Liked Songs\"")?;
    assert!(!liked.contains("spotify:track:demo1"));
    assert!(liked.contains("spotify:track:demo2"));
    assert!(liked.contains("spotify:track:demo3"));
    Ok(())
}

#[test]
fn like_menus_follow_the_library() -> Result<()> {
    let h = Harness::demo()?;
    let liked_menu = h.tui("\x1a | +Remove from Liked Songs | -Add to Liked Songs | \x1b")?;
    assert!(!liked_menu.contains("Add to Liked Songs"));
    h.raw("rspc_library remove spotify:track:demo1")?;
    let mixed_menu = h.tui(
        "\x1a | +Add to Liked Songs | -Remove from Liked Songs | \x1b | Vj | \x1a | \
        +Add to Liked Songs | +Remove from Liked Songs | / | Add to Liked Songs | \r | \r | \
        -Add to Liked Songs | +Added 1 song to Liked Songs | ggVj | \x1a | \
        +Remove from Liked Songs | -Add to Liked Songs | / | Remove from Liked Songs | \r | \
        \r | +Remove 2 songs from Spotify Liked Songs? | \r | \
        -Remove 2 songs from Spotify Liked Songs? | +Removed 2 songs from Liked Songs",
    )?;
    assert!(!mixed_menu.contains("rspc does not answer"));
    let liked = h.raw("lsinfo \"Liked Songs\"")?;
    assert_eq!(liked.matches("file: ").count(), 1);
    assert!(liked.contains("spotify:track:demo3"));
    assert_eq!(h.count("playlistinfo")?, 3);
    Ok(())
}

#[test]
fn local_song_menus_do_not_offer_spotify_library_actions() -> Result<()> {
    let mut h = Harness::isolated(true)?;
    h.write_queue(&[
        ("spotify:track:demo1", "Morning Light", 180_000),
        ("mpd:local.flac", "Local fixture", 180_000),
    ])?;
    h.start()?;
    let output = h.tui("+Local fixture | j\x1a | +Add to playlist | \x1b")?;
    assert!(!output.contains("Add to Liked Songs"));
    assert!(!output.contains("Remove from Liked Songs"));
    assert_eq!(h.count("lsinfo \"Liked Songs\"")?, 3);
    Ok(())
}

#[test]
fn album_and_artist_menus_follow_saved_state() -> Result<()> {
    let h = Harness::demo()?;
    let queue = h.raw("playlistinfo")?;
    let output = h.tui(
        "\x1a | +Remove album: Example Sessions | +Unfollow artist: The Example Ensemble | \
        / | Remove album | \r\r | +Remove album \"Example Sessions\"? | \x1b | \
        -Remove album \"Example Sessions\"? | \x1a | +Remove album: Example Sessions | / | \
        Remove album | \r\r | +Remove album \"Example Sessions\"? | \r | \
        +Removed album: Example Sessions | \x1a | +Save album: Example Sessions | \
        -Remove album: Example Sessions | / | Save album | \r\r | \
        +Saved album: Example Sessions | \x1a | +Unfollow artist: The Example Ensemble | \
        / | Unfollow artist | \r\r | +Unfollow artist \"The Example Ensemble\"? | \r | \
        +Unfollowed artist: The Example Ensemble | \x1a | \
        +Follow artist: The Example Ensemble | -Unfollow artist: The Example Ensemble | / | \
        Follow artist | \r\r | +Following artist: The Example Ensemble | 5gt | \
        +Example Sessions | \x1a | +Remove album: Example Sessions | \x1b | 3gt | \
        +The Example Ensemble | \x1a | +Unfollow artist: The Example Ensemble | \x1b",
    )?;
    assert!(!output.contains("rspc does not answer"));
    assert_eq!(h.raw("playlistinfo")?, queue);
    assert_eq!(h.count("lsinfo \"Liked Songs\"")?, 3);
    Ok(())
}

#[test]
fn selections_end_once_they_are_used() -> Result<()> {
    let h = Harness::demo()?;
    for tab in [1, 4] {
        h.tui(&format!(
            "{tab}gt | +Morning Light | V | +Visual | j | \x1a | +Remove from Liked Songs | / | \
        Remove from Liked Songs | \r\r | +Remove 2 songs from Spotify Liked Songs? | \x1b | \
        +Normal | gg | Vjy | +Copied 2 items | +Normal | V | +Visual | \x1b | +Normal"
        ))?;
    }
    assert_eq!(h.count("lsinfo \"Liked Songs\"")?, 3);
    Ok(())
}

#[test]
fn removing_likes_supports_selections_and_menus() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["play", "0"])?;
    let queue = h.raw("playlistinfo")?;
    let playlist = h.raw("listplaylistinfo \"Demo Mix\"")?;
    h.tui(
        "4gt | +File: spotify:track:demo1 | sr | gg | Vj | D | \
        +Remove 2 songs from Spotify Liked Songs? | \x1b | \
        -Remove 2 songs from Spotify Liked Songs?",
    )?;
    assert_eq!(h.count("lsinfo \"Liked Songs\"")?, 3);
    h.tui(
        "4gt | +File: spotify:track:demo3 | Vj | D | \
        +Remove 2 songs from Spotify Liked Songs? | \r | \
        -Remove 2 songs from Spotify Liked Songs? | +File: spotify:track:demo1",
    )?;
    let liked = h.raw("lsinfo \"Liked Songs\"")?;
    assert_eq!(liked.matches("file: ").count(), 1);
    assert!(liked.contains("spotify:track:demo1"));
    h.tui(
        "\x1a | +Remove from Liked Songs | / | Remove from Liked Songs | \r | \r | \
        +Remove 1 song from Spotify Liked Songs? | \r | \
        -Remove 1 song from Spotify Liked Songs?",
    )?;
    assert!(!h.raw("lsinfo \"Liked Songs\"")?.contains("file: "));
    assert_eq!(h.raw("playlistinfo")?, queue);
    assert_eq!(h.raw("listplaylistinfo \"Demo Mix\"")?, playlist);
    assert!(state_is(&h.status()?, "play"));
    Ok(())
}

#[test]
fn removing_a_like_keeps_the_page_open() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["play", "0"])?;
    h.tui(
        "4gt | +File: spotify:track:demo1 | D | \
        +Remove 1 song from Spotify Liked Songs? | \r | \
        -Remove 1 song from Spotify Liked Songs? | +File: spotify:track:demo2",
    )?;
    assert_eq!(h.count("lsinfo \"Liked Songs\"")?, 2);
    assert!(state_is(&h.status()?, "play"));
    Ok(())
}

#[test]
fn selection_info_on_every_library_page() -> Result<()> {
    let h = Harness::demo()?;
    for (open, title) in [
        ("7gt | +Example Curator", "Selection info"),
        ("3gt | +The Example Ensemble", "Selection info"),
        ("4gt | +Morning Light", "Song info"),
        ("5gt | +Example Sessions", "Selection info"),
        ("6gt | +Demo Mix", "Selection info"),
    ] {
        h.tui(&format!("{open} | oi | +{title} | \x1b | -{title}"))?;
    }
    for (path, field) in [
        ("Playlists", "Playlists"),
        ("Albums", "Albums"),
        ("People", "People"),
        (
            "People/profile/demo-user/Example Curator",
            "Public playlists",
        ),
        ("Artists/The Example Ensemble", "Releases"),
    ] {
        let info = h.raw(&format!("rspc_selection_info {}", quote(path)))?;
        assert!(info.contains(&format!("[\"{field}\",\"1\"]")), "{info}");
    }
    for path in ["Liked Songs", "Albums", "Playlists", "People"] {
        assert_eq!(
            h.raw(&format!("listallinfo {}", quote(path)))?
                .matches("file: ")
                .count(),
            3
        );
    }
    Ok(())
}

#[test]
fn sigterm_removes_socket_and_saves_private_queue() -> Result<()> {
    let mut h = Harness::demo()?;
    h.cli(&["status"])?;
    let pid = h.daemon.as_ref().unwrap().0.id();
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    wait(|| Ok(h.daemon.as_mut().unwrap().0.try_wait()?.is_some()))?;
    assert!(!h.socket.exists());
    let path = h.path("state/rspc/demo-queue.json");
    let queue: Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(queue["entries"].as_array().unwrap().len(), 3);
    assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
    Ok(())
}

#[test]
fn idle_coalesces_changes_and_supports_cancellation() -> Result<()> {
    let h = Harness::demo()?;
    let mut client = Protocol::connect(&h.socket)?;
    h.raw("move 0 2")?;
    h.cli(&["play", "0"])?;
    assert_eq!(client.command("idle playlist")?, "changed: playlist\n");
    client.send("idle database")?;
    h.cli(&["volume", "51"])?;
    client
        .reader
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(150)))?;
    let mut line = String::new();
    assert!(client.reader.read_line(&mut line).is_err());
    client
        .reader
        .get_mut()
        .set_read_timeout(Some(Duration::from_secs(3)))?;
    assert_eq!(client.command("noidle")?, "");
    Ok(())
}

#[test]
fn repeated_seeks_and_updates_keep_tui_connected() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["play", "0"])?;
    h.cli(&["pause"])?;
    let id = h.status()?["songid"].clone();
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&done);
    let socket = h.socket.clone();
    let worker = thread::spawn(move || -> Result<()> {
        while !stop.load(Ordering::Relaxed) {
            Protocol::connect(&socket)?.command("seekcur +0.001")?;
            thread::sleep(Duration::from_millis(4));
        }
        Ok(())
    });
    let output = h.tui(&vec!["f | b"; 16].join(" | "));
    done.store(true, Ordering::Relaxed);
    worker.join().unwrap()?;
    let output = output?.to_lowercase();
    for error in [
        "lost the connection",
        "connected to rspc again",
        "rspc does not answer",
        "the connection was closed",
    ] {
        assert!(!output.contains(error), "{error}");
    }
    assert_eq!(h.status()?["songid"], id);
    assert!(state_is(&h.status()?, "pause"));
    Ok(())
}

#[test]
fn saved_playlist_edits_preserve_queue() -> Result<()> {
    let h = Harness::demo()?;
    let queue = h.queue()?;
    h.cli(&["save", "Editable Copy"])?;
    for command in [
        "playlistadd \"Editable Copy\" \"spotify:track:demo1\"",
        "playlistdelete \"Editable Copy\" 0",
        "playlistmove \"Editable Copy\" 0 2",
    ] {
        h.raw(command)?;
    }
    let songs = h.raw("listplaylistinfo \"Editable Copy\"")?;
    assert!(songs.find("Title: After Hours") < songs.find("Title: Morning Light"));
    assert!(songs.find("Title: Morning Light") < songs.find("Title: Second Window"));
    h.raw("rename \"Editable Copy\" \"Renamed Copy\"")?;
    h.raw("playlistdelete \"Renamed Copy\" 0:")?;
    assert!(h.raw("listplaylistinfo \"Renamed Copy\"")?.is_empty());
    h.raw("rm \"Renamed Copy\"")?;
    assert!(!h.raw("listplaylists")?.contains("Renamed Copy"));
    assert_eq!(h.queue()?, queue);
    Ok(())
}

#[test]
fn exclusions_reload_without_restarting_playback() -> Result<()> {
    let mut h = Harness::isolated(true)?;
    let config = h.path("config/rspc/config.ron");
    fs::create_dir(h.path("config/rspc"))?;
    fs::write(&config, "(spotify: (exclude_playlists: [\"Demo Mix\"]))")?;
    h.start()?;
    h.cli(&["play", "0"])?;
    assert!(!h.raw("listplaylists")?.contains("Demo Mix"));
    let id = h.status()?["songid"].clone();
    let mut client = Protocol::connect(&h.socket)?;
    client.send("idle stored_playlist")?;
    fs::write(config, "(spotify: (exclude_playlists: []))")?;
    assert_eq!(client.response()?, "changed: stored_playlist\n");
    wait(|| Ok(h.raw("listplaylists")?.contains("Demo Mix")))?;
    assert_eq!(h.status()?["songid"], id);
    assert!(state_is(&h.status()?, "play"));
    Ok(())
}

#[test]
fn consume_once_and_single_once_advance_at_natural_end() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["play", "0"])?;
    h.cli(&["consume", "oneshot"])?;
    h.cli(&["seek", "180"])?;
    wait(|| Ok(h.status()?["playlistlength"] == 2))?;
    let status = h.status()?;
    assert!(state_is(&status, "play"));
    assert_eq!(status["consume"], 0);
    h.cli(&["single", "oneshot"])?;
    h.cli(&["seek", "210"])?;
    wait(|| Ok(state_is(&h.status()?, "stop")))?;
    assert_eq!(h.status()?["single"], 0);
    Ok(())
}

#[test]
fn undo_leaves_songs_from_elsewhere_alone() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["save", "Copy"])?;
    h.raw("playlistadd Copy spotify:track:demo1")?;
    h.raw("rspc_undo playlists")?;
    h.raw("rspc_redo playlists")?;
    // Saving does not go through the history, like a change on another device.
    h.raw("rm Copy")?;
    h.raw("move 0 2")?;
    h.raw("rspc_playlist_create Copy spotify:track:demo1 spotify:track:demo2 spotify:track:demo3 spotify:track:demo3")?;
    let before = h.raw("listplaylist Copy")?;
    assert!(h.raw("rspc_undo playlists").is_err());
    assert_eq!(h.raw("listplaylist Copy")?, before);
    Ok(())
}

/// Press keys with a new queue of the songs 1, 2 and 3, and compare what is in it then.
fn check_queue_after(cases: &[(&str, &str)]) -> Result<()> {
    let h = Harness::demo()?;
    for (keys, expected) in cases {
        h.raw("clear")?;
        for song in ["demo1", "demo2", "demo3"] {
            h.raw(&format!("add spotify:track:{song}"))?;
        }
        h.tui(keys)?;
        let queue = h.queue()?;
        let files = queue.iter().map(|song| song["file"].as_str().unwrap());
        let files: String = files.map(|file| &file[file.len() - 1..]).collect();
        assert_eq!(files, *expected, "{keys}");
    }
    Ok(())
}

#[test]
fn vim_keys_remove_and_put_songs() -> Result<()> {
    check_queue_after(&[
        ("dd", "23"),
        ("ddp", "213"),
        ("ddpuu", "123"),
        ("2dd | -Morning | P", "123"),
        ("jdG", "1"),
        ("yyG3p", "123111"),
        ("yyG3pu", "123"),
        ("jddu | \x12", "13"),
        ("D | +Cleared the queue", ""),
        ("D | +Cleared the queue | u", "123"),
        ("Vjx | +Removed 2 songs", "3"),
        ("Vjx | +Removed 2 songs | \"1P", "123"),
        ("\"ayyjdd\"ap", "131"),
        ("\"ayyjdd\"ap | .", "1311"),
        ("yyjVp", "113"),
        ("Vjydd", "23"),
        ("\"ayyG\"Ayygg\"ap", "11323"),
    ])
}

#[test]
fn vim_keys_repeat_and_move() -> Result<()> {
    check_queue_after(&[
        ("d5j", ""),
        ("jyip | P", "123123"),
        ("ddd\x1b", "23"),
        ("dd | .", "3"),
        ("2J", "231"),
        ("VjJ | K", "123"),
        ("VjJd", "3"),
        ("majd'a", "3"),
        ("2J | u", "123"),
        ("d2j | u | 3.", ""),
        ("d2\x1b | jdd", "13"),
        ("daqdd", "23"),
    ])
}

#[test]
fn colon_commands_change_the_queue() -> Result<()> {
    check_queue_after(&[
        (":2,3d\r", "1"),
        (":2,3d\r | :u\r", "123"),
        (":1m$\r", "231"),
        (":1t.\r", "1123"),
        (":g/Window/d\r", "13"),
        (":v/Window/d\r", "2"),
        (":1,2g/After/d\r", "123"),
        (":g//d\r", "123"),
        (":sort title\r", "312"),
        (":sort! title\r", "213"),
        (":sort title\r | u", "123"),
        (":norm jdd\r", "13"),
        (":delete 0\r", "23"),
        ("Gyy | :0put\r", "3123"),
        (":1d\r | @:", "3"),
        (":map w Cut\r | w | :unmap w\r | w", "23"),
    ])
}

#[test]
fn songs_are_put_into_playlists_and_removed_again() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["save", "Copy"])?;
    let files = || -> Result<String> {
        let songs = h.raw("listplaylist Copy")?;
        let songs = songs.lines().map(|line| &line[line.len() - 1..]);
        Ok(songs.collect())
    };
    let open = "6gt | +Copy | gg | /Copy\r | l | +Your plays";
    for (keys, expected) in [
        ("dd | +Removed 1 song", "23"),
        ("u | +Undid", "123"),
        ("yyjp | +Put 1 song", "1213"),
        ("u | +Undid", "123"),
        ("Vjd | +Removed 2 songs", "3"),
    ] {
        h.tui(&format!("{open} | {keys}"))?;
        assert_eq!(files()?, expected, "{keys}");
    }
    h.raw("rspc_undo playlists")?;
    h.tui("yy | 6gt | +Copy | gg | /Copy\r | p | +already in the playlist | \r | +Added 1 song")?;
    assert_eq!(files()?, "1231");
    // Without a change of the playlist from there, it is about the queue.
    h.tui(&format!(
        "{open} | a | +Added 1 item | u | +Undid a change to the queue"
    ))?;
    assert_eq!(h.queue()?.len(), 3);
    assert_eq!(files()?, "1231");
    Ok(())
}

#[test]
fn numbers_on_the_gx_tab_and_the_volume_can_be_raised() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["volume", "40"])?;
    h.tui(
        "5\x01 | 2- | +VOL 35% | 2gt | Gkk | \x01 | 10\x01 | 3\x18 | :w Saved\r | +Saved the queue",
    )?;
    let gx = h.raw("rspc_gx")?;
    assert!(gx.contains(r#""songs":"13""#), "{gx}");
    assert!(h.raw("listplaylists")?.contains("Saved"));
    assert_eq!(h.status()?["volume"], 35);
    // :norm z flushes timeout-disambiguated keys at the end of :normal.
    h.tui(":norm z\r")?;
    assert_eq!(h.status()?["repeat"], 1);
    Ok(())
}

#[test]
fn the_cursor_moves_as_in_vim() -> Result<()> {
    let h = Harness::demo()?;
    h.tui(
        ":set nu ru\r | +  1 | +1/3 | 3G | +3/3 | H | +1/3 | 2j | +3/3 | \x0f | +1/3 | '' | \
        +3/3 | ma | gg | 3gt | +The Example Ensemble | 'a | +3/3 | :1\r | +1/3 | \
        50% | +2/3 | \x07 | +row 2 of 3 --66%-- | 4gt | g\t | +Morning Light | \x1b[6;5~ | \x1b[5;5~ | 2gT | gt | gt | +Morning Light | \
        :set nonu rnu\r | :set nu?\r | +nonumber | :b sea\r | +Any Tag | :tabfir\r | \
        :set noru\r | +3 tracks | :reg\r | +nothing to show | yy | +Copied 1 item | :reg\r | \
        +Registers | +Second Window | \x1b | :h undo\r | +Keybinds /undo | \x1b | :fly\r | \
        +does not understand | /after\r | gg | n | :set ru\r | \x07 | +After Hours | \
        gg | Vj | \x1b | G | '< | +1/3 | '> | +2/3 | :1mark z\r | +2/3 | 'z | +1/3 | \
        :delm z\r | 'z | +no such mark",
    )?;
    Ok(())
}

#[test]
fn catalog_popup_supports_visual_mode_yank_and_closing() -> Result<()> {
    let h = Harness::demo()?;
    h.tui(
        "gf | +Example Sessions · Spotify catalog | \x07 | +row 1 of 3 | \
        V | +Visual | j | y | +Copied 2 items | +Normal | \
        V | +Visual | \x1a | +Add to queue | \x1b | +Normal | \x1b | \
        -Example Sessions · Spotify catalog | G | p | +Put 2 items",
    )?;
    assert_eq!(h.count("playlistinfo")?, 5);
    Ok(())
}

#[test]
fn menu_new_playlist_input_works_after_search() -> Result<()> {
    let h = Harness::demo()?;
    // Searching for a nonexistent term on row 0 ("New playlist") and canceling with Esc
    // must not trigger New playlist or leave the filter stuck.
    h.tui(
        "\x13s | +New playlist | / | nonexistent\r | +New playlist | / | Demo | \x1b | \
        -/Demo | / | Demo | \r | gg | \r | AfterSearch\r | +Created playlist AfterSearch",
    )?;
    assert!(h.raw("listplaylists")?.contains("playlist: AfterSearch"));
    Ok(())
}

#[test]
fn sorted_playlist_delete_keeps_cursor_and_r_e_wq_work() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["save", "SortTest"])?;
    // Open SortTest, sort by Title (After Hours, Morning Light, Second Window),
    // delete row 2 (Morning Light), and verify cursor lands on Second Window (not row 1).
    h.tui(
        ":e SortTest\r | +Morning Light | st | +Songs sorted by title | gg | \
        +Title: After Hours | j | +Title: Morning Light | dd | +Removed 1 song | \
        -Title: Morning Light | +Title: Second Window",
    )?;
    // :r on a non-writable tab must not leak its playlist into a later p on Queue.
    h.tui(
        "3gt | +The Example Ensemble | :r SortTest\r | +Songs cannot be put here | \
        1gt | +Morning Light | yy | G | p | +Put 1 item",
    )?;
    let queue = h.queue()?;
    assert_eq!(queue.len(), 4);
    assert_eq!(queue[3]["file"], "spotify:track:demo1");
    // :r on Queue inserts the playlist's songs below cursor; :wq saves and quits.
    h.tui_until_exit("gg | :r SortTest\r | +Put 1 item | :wq SavedOnQuit\r")?;
    assert_eq!(h.count("playlistinfo")?, 6);
    assert!(h.raw("listplaylists")?.contains("playlist: SavedOnQuit"));
    Ok(())
}

#[test]
fn search_clear_field_and_gx_endless_map_undo() -> Result<()> {
    let h = Harness::demo()?;
    // Clearing one Search form field re-searches the remaining fields instead of blanking results.
    h.tui(
        "8gt | +Any Tag | j | i | Ensemble\r | +Found 3 matching songs | jjj | i | Window\r | \
        +Found 1 matching songs | D | +Found 3 matching songs",
    )?;
    // GX undoes and redoes both Map view changes and Endless toggles.
    h.tui(
        "2gt | +Endless | Gk | \r | +Endless | +On | m | +Released | u | +Genre | \
        u | +Off | \x12 | +On",
    )?;
    Ok(())
}

#[test]
fn registers_marks_counts_and_rapid_moves_regression() -> Result<()> {
    let h = Harness::demo()?;
    // 2"ap pastes twice; D on empty queue does not clobber "".
    check_queue_after(&[
        ("\"ayyG2\"ap", "12311"),
        ("D | +Cleared the queue | D | p", "123"),
        // Mark row 3 (demo3), delete row 1 (demo1) so demo3 shifts to row 2,
        // then d'a from row 1 deletes rows 1..=2 (demo2 + demo3), not out-of-bounds.
        ("Gma | ggdd | d'a", ""),
        // Rapid Queue moves settle in the exact requested order.
        ("J | J | K", "213"),
    ])?;
    // :delmarks! keeps special marks (' and .) while clearing user marks,
    // and '< / '> stay clamped after selected rows are deleted.
    h.raw("clear")?;
    for song in ["demo1", "demo2", "demo3"] {
        h.raw(&format!("add spotify:track:{song}"))?;
    }
    h.tui(
        ":set ru\r | ma | G | '' | +1/3 | :delm!\r | 'a | +no such mark | '' | +3/3 | \
        gg | Vj | d | +Removed 2 songs | '< | +1/1 | '> | +1/1",
    )?;
    Ok(())
}

#[test]
fn concurrent_playlist_deletes_and_reads_keep_atomic_undo() -> Result<()> {
    let h = Harness::demo()?;
    h.raw("add spotify:track:demo1")?;
    h.raw("save Atomic")?;
    let expected = h.raw("listplaylist Atomic")?;
    assert_eq!(expected.lines().count(), 4);

    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    struct StopGuard(Arc<AtomicBool>);
    impl Drop for StopGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = StopGuard(Arc::new(AtomicBool::new(false)));
    let started = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&stop.0);
    let ready = Arc::clone(&started);
    let socket = h.socket.clone();
    let reader = thread::spawn(move || -> Result<()> {
        let mut client = Protocol::connect(&socket)?;
        ready.store(true, Ordering::Release);
        while !done.load(Ordering::Relaxed) {
            if client.command("listplaylistinfo Atomic").is_err() {
                break;
            }
        }
        Ok(())
    });
    while !started.load(Ordering::Acquire) && !reader.is_finished() {
        thread::sleep(Duration::from_millis(2));
    }

    // Send a multi-delete command list while another connection reads constantly.
    let mut writer = Protocol::connect(&h.socket)?;
    let write_res = writer.command(
        "command_list_begin\nplaylistdelete Atomic 3:4\nplaylistdelete Atomic 1:2\ncommand_list_end",
    );
    drop(stop);
    reader.join().unwrap()?;
    write_res?;

    assert_eq!(h.raw("listplaylist Atomic")?.lines().count(), 2);
    // One undo must restore both deleted songs atomically.
    h.raw("rspc_undo playlists")?;
    assert_eq!(h.raw("listplaylist Atomic")?, expected);
    Ok(())
}

#[test]
fn wide_char_scrolling_title_renders_cleanly() -> Result<()> {
    let mut h = Harness::isolated(true)?;
    h.write_queue(&[
        (
            "spotify:track:wide",
            "音楽の夜 🎵 — Long CJK and Emoji Title That Scrolls Across The Top Bar Without Garbling",
            180_000,
        ),
        ("spotify:track:demo1", "Morning Light", 180_000),
    ])?;
    h.start()?;
    h.cli(&["play", "0"])?;
    let screen = h.tui("+音楽の夜 | :set ru\r | +1/2")?;
    assert!(screen.contains("音楽の夜"));
    Ok(())
}
