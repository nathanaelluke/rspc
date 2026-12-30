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
        "2 | +1990-2000 | i | jazz\r | +jazz | D | -jazz | -1990-2000 | u | +jazz | +1990-2000 | \
        u | -jazz | +1990-2000 | u | +Nothing to undo | \x12 | +jazz | \x12 | -jazz | \
        \x12 | +Nothing to redo | u | +jazz",
    )?;
    let gx = h.raw("rspc_gx")?;
    assert!(gx.contains("jazz") && gx.contains("1990-2000"), "{gx}");
    h.tui(
        "8 | +Any Tag | i | window\r | +Found 1 matching songs | i | \x15morning\r | \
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
    h.tui("oi | +Song info | +Song plays | +Your plays | \x1b | 4 | +Your plays: 0")?;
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
    let output = h.tui("7 | / | Example | \r | l | l | l | 1")?;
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
    let output = h.tui("3 | l | l | oi | \x1b")?;
    assert!(!output.contains("timed out"));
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
        "+Selected fixture | j | \x13l | +1 song to Liked Songs | 4 | \
        +File: spotify:track:selected-fixture",
    )?;
    let liked = h.raw("listallinfo \"Liked Songs\"")?;
    assert!(liked.contains("spotify:track:selected-fixture"));
    assert!(!liked.contains("spotify:track:current-fixture"));
    h.tui(
        "+Selected fixture | j | 3 | +The Example Ensemble | \x13L | \
        +1 song to Liked Songs | 4 | +File: spotify:track:current-fixture",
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
        "8 | +Any Tag | i | wInDoW\r | +Found 1 matching songs | l | \x1a | \
        +Remove from Liked Songs | / | Remove from Liked Songs | \r | \r | \
        +Remove 1 song from Spotify Liked Songs? | \r | +Removed 1 song from Liked Songs | \
        4 | +Morning Light | -Second Window | 8 | +wInDoW | +Second Window | \x1a | \
        +Add to Liked Songs | / | Add to Liked Songs | \r | \r | \
        +Added 1 song to Liked Songs | 4 | +Second Window | 8 | +wInDoW | +Second Window | \
        \x13l | +Removed 1 song from Liked Songs | +wInDoW | +Second Window | \x13l | \
        +Added 1 song to Liked Songs",
    )?;
    assert!(h.raw("lsinfo \"Liked Songs\"")?.contains("Second Window"));
    Ok(())
}

#[test]
fn liked_song_toggle_inverts_each_marked_track() -> Result<()> {
    let h = Harness::demo()?;
    h.raw("rspc_library remove spotify:track:demo2")?;
    h.tui("mjm | \x13l | +Liked 1 and unliked 1 in Liked Songs")?;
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
        "\x1a | +Add to Liked Songs | -Remove from Liked Songs | \x1b | mjmj | \x1a | \
        +Add to Liked Songs | +Remove from Liked Songs | / | Add to Liked Songs | \r | \r | \
        -Add to Liked Songs | +Added 1 song to Liked Songs | ggmjmj | \x1a | \
        +Remove from Liked Songs | -Add to Liked Songs | / | Remove from Liked Songs | \r | \
        \r | +Remove 2 songs from Spotify Liked Songs? | \r | \
        -Remove 2 songs from Spotify Liked Songs? | +Removed 2 songs from Liked Songs",
    )?;
    assert!(!mixed_menu.contains("music database has been updated"));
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
        Follow artist | \r\r | +Following artist: The Example Ensemble | 5 | \
        +Example Sessions | \x1a | +Remove album: Example Sessions | \x1b | 3 | \
        +The Example Ensemble | \x1a | +Unfollow artist: The Example Ensemble | \x1b",
    )?;
    assert!(!output.contains("music database has been updated"));
    assert_eq!(h.raw("playlistinfo")?, queue);
    assert_eq!(h.count("lsinfo \"Liked Songs\"")?, 3);
    Ok(())
}

#[test]
fn marking_with_m_keeps_the_cursor_on_the_marked_song() -> Result<()> {
    let h = Harness::demo()?;
    for tab in [1, 4] {
        let output = h.tui(&format!(
            "{tab} | +Morning Light | mm | oi | +Song info | +spotify:track:demo1 | \x1b | \
        -Song info | mjm | \x1a | +Remove from Liked Songs | / | Remove from Liked Songs | \
        \r\r | +Remove 2 songs from Spotify Liked Songs? | \x1b"
        ))?;
        assert!(output.contains("M "));
    }
    assert_eq!(h.count("lsinfo \"Liked Songs\"")?, 3);
    Ok(())
}

#[test]
fn removing_likes_supports_marks_and_menus() -> Result<()> {
    let h = Harness::demo()?;
    h.cli(&["play", "0"])?;
    let queue = h.raw("playlistinfo")?;
    let playlist = h.raw("listplaylistinfo \"Demo Mix\"")?;
    h.tui(
        "4 | +File: spotify:track:demo1 | sr | gg | mjmj | D | \
        +Remove 2 songs from Spotify Liked Songs? | \x1b | \
        -Remove 2 songs from Spotify Liked Songs?",
    )?;
    assert_eq!(h.count("lsinfo \"Liked Songs\"")?, 3);
    h.tui(
        "4 | +File: spotify:track:demo3 | mjmj | D | \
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
        "4 | +File: spotify:track:demo1 | D | \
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
        ("7 | +Example Curator", "Selection info"),
        ("3 | +The Example Ensemble", "Selection info"),
        ("4 | +Morning Light", "Song info"),
        ("5 | +Example Sessions", "Selection info"),
        ("6 | +Demo Mix", "Selection info"),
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
        "lost connection",
        "reconnected to mpd",
        "response from mpd timed out",
    ] {
        assert!(!output.contains(error));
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
