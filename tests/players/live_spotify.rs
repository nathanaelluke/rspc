use crate::support::{self, Harness};
use anyhow::{Result, ensure};
use std::{fs, os::unix::fs::PermissionsExt};

fn catalog_harness() -> Result<Harness> {
    let credentials = rspc::paths::cache().join("streaming_cache/credentials.json");
    ensure!(credentials.is_file(), "A saved Spotify login is required");
    let mut h = Harness::isolated(false)?;
    h.env.insert(
        "RSPC_MPD_ADDRESS".into(),
        h.path("absent-mpd.sock").into_os_string(),
    );
    let cache = h.path("cache/rspc/streaming_cache");
    fs::create_dir_all(&cache)?;
    fs::copy(credentials, cache.join("credentials.json"))?;
    fs::set_permissions(
        cache.join("credentials.json"),
        fs::Permissions::from_mode(0o600),
    )?;
    Ok(h)
}

#[test]
#[ignore = "creates, edits and removes a private playlist named rspc verification"]
fn private_playlist_round_trip() -> Result<()> {
    use support::quote;
    let mut h = catalog_harness()?;
    h.start()?;
    let name = "rspc verification";
    let renamed = "rspc verification renamed";
    let existing = h.raw("listplaylists")?;
    ensure!(
        !existing.lines().any(|line| {
            line == format!("playlist: {name}") || line == format!("playlist: {renamed}")
        }),
        "Verification playlist already exists; refusing to modify it"
    );
    let mut client = support::Protocol::connect(&h.socket)?;
    client
        .reader
        .get_mut()
        .set_read_timeout(Some(std::time::Duration::from_secs(90)))?;
    let tracks = client.command("lsinfo \"Liked Songs\"")?;
    let uris: Vec<_> = tracks
        .lines()
        .filter_map(|line| line.strip_prefix("file: spotify:track:"))
        .take(2)
        .map(|id| format!("spotify:track:{id}"))
        .collect();
    ensure!(uris.len() == 2, "Two saved tracks are required");
    h.raw(&format!("save {}", quote(name)))?;
    struct Cleanup<'a>(&'a Harness, &'a [&'a str]);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let Ok(existing) = self.0.raw("listplaylists") else {
                eprintln!("Could not verify cleanup of temporary Spotify playlist");
                return;
            };
            for name in self.1 {
                if existing
                    .lines()
                    .any(|line| line == format!("playlist: {name}"))
                    && let Err(error) = self.0.raw(&format!("rm {}", quote(name)))
                {
                    eprintln!(
                        "Remove the private verification playlist '{name}' manually: {error}"
                    );
                }
            }
        }
    }
    let cleanup = Cleanup(&h, &[name, renamed]);
    let read = || -> Result<Vec<String>> {
        Ok(h.raw(&format!("listplaylist {}", quote(name)))?
            .lines()
            .filter_map(|line| line.strip_prefix("file: ").map(str::to_owned))
            .collect())
    };
    for uri in &uris {
        h.raw(&format!("playlistadd {} {}", quote(name), quote(uri)))?;
    }
    ensure!(read()? == uris, "Playlist additions did not persist");

    // Insert at position 0, then undo and redo against real Spotify.
    h.raw(&format!(
        "rspc_playlist_insert {} 0 {}",
        quote(name),
        quote(&uris[1])
    ))?;
    ensure!(
        read()? == [uris[1].clone(), uris[0].clone(), uris[1].clone()],
        "Playlist insert did not persist"
    );
    h.raw("rspc_undo playlists")?;
    ensure!(read()? == uris, "Undo of playlist insert failed");
    h.raw("rspc_redo playlists")?;
    ensure!(
        read()? == [uris[1].clone(), uris[0].clone(), uris[1].clone()],
        "Redo of playlist insert failed"
    );
    h.raw("rspc_undo playlists")?;
    ensure!(read()? == uris, "Second undo of playlist insert failed");

    // Move and undo/redo.
    h.raw(&format!("playlistmove {} 0 1", quote(name)))?;
    ensure!(
        read()? == [uris[1].clone(), uris[0].clone()],
        "Playlist move did not persist"
    );
    h.raw("rspc_undo playlists")?;
    ensure!(read()? == uris, "Undo of playlist move failed");
    h.raw("rspc_redo playlists")?;
    ensure!(
        read()? == [uris[1].clone(), uris[0].clone()],
        "Redo of playlist move failed"
    );

    // Rename and undo.
    h.raw(&format!("rename {} {}", quote(name), quote(renamed)))?;
    ensure!(
        h.raw("listplaylists")?
            .lines()
            .any(|line| line == format!("playlist: {renamed}")),
        "Playlist rename did not persist"
    );
    h.raw("rspc_undo playlists")?;
    ensure!(
        h.raw("listplaylists")?
            .lines()
            .any(|line| line == format!("playlist: {name}")),
        "Undo of playlist rename failed"
    );

    // Delete and undo, then delete all.
    h.raw(&format!("playlistdelete {} 0", quote(name)))?;
    ensure!(
        read()? == [uris[0].clone()],
        "Playlist deletion did not persist"
    );
    h.raw("rspc_undo playlists")?;
    ensure!(
        read()? == [uris[1].clone(), uris[0].clone()],
        "Undo of playlist deletion failed"
    );
    h.raw(&format!("playlistdelete {} 0:2", quote(name)))?;
    ensure!(read()?.is_empty(), "The songs are still there");

    // Verify play counts endpoint returns valid JSON for both real Spotify tracks.
    let plays = h.raw(&format!(
        "rspc_plays {} {}",
        quote(&uris[0]),
        quote(&uris[1])
    ))?;
    let json_str = plays
        .lines()
        .find_map(|line| line.strip_prefix("plays: "))
        .ok_or_else(|| anyhow::anyhow!("Missing plays response: {plays}"))?;
    let parsed: serde_json::Value = serde_json::from_str(json_str)?;
    ensure!(
        parsed.get(&uris[0]).is_some(),
        "Missing {} in {parsed}",
        uris[0]
    );
    ensure!(
        parsed.get(&uris[1]).is_some(),
        "Missing {} in {parsed}",
        uris[1]
    );

    // Remove the verification playlist cleanly.
    h.raw(&format!("rm {}", quote(name)))?;
    drop(cleanup);
    ensure!(
        !h.raw("listplaylists")?
            .lines()
            .any(|line| line == format!("playlist: {name}")
                || line == format!("playlist: {renamed}")),
        "Verification playlist was not removed"
    );
    Ok(())
}
