//! Installs the default config and theme, and updates the config of people who
//! never changed it.
use anyhow::Result;
use rspc::{hash::sha256, paths::write_private_file_atomic};
use std::{fs, path::Path};

const CONFIG: &str = include_str!("../config/config.ron");
const THEME: &str = include_str!("../config/themes/default.ron");
/// The hash of the default config and theme that were installed last.
const INSTALLED_CONFIG: &str = "default-config.sha256";
const INSTALLED_THEME: &str = "default-theme.sha256";
/// Versions up to 0.2.0 did not write that file.
const EARLIER_DEFAULTS: [&str; 4] = [
    // 0.1.0
    "662e33cf93b53afa8b33acefb876936312b8237cdbcf8ee68e49b17817d91820",
    // 0.1.1
    "81e6f8a68bdf561c5429fba02ae5aed6a13a24aeea3efcf5430b585d92369868",
    // 0.1.2
    "31ac6d31f98a1438b9fd29dd61b822b9cc74027b137e9b75f81fc6497a36b774",
    // 0.2.0
    "6f1b38a6b1a81b65425f7fba0e20ba48984c5216b6f9c8ce2a1bc53b07811a68",
];

pub fn install(config: &Path, themes: &Path, state: &Path) -> Result<()> {
    install_managed(
        &themes.join("default.ron"),
        THEME,
        &state.join(INSTALLED_THEME),
        &[],
    )?;
    install_managed(
        config,
        CONFIG,
        &state.join(INSTALLED_CONFIG),
        &EARLIER_DEFAULTS,
    )?;
    Ok(())
}

fn install_managed(path: &Path, content: &str, installed: &Path, earlier: &[&str]) -> Result<()> {
    if write_if_absent(path, content)? {
        let _ = write_private_file_atomic(installed, sha256(content.as_bytes()).as_bytes());
        return Ok(());
    }
    if let Err(error) = update(path, content, installed, earlier) {
        eprintln!("Cannot update {}: {error:#}", path.display());
    }
    Ok(())
}

/// A file that could not be written completely must not stay behind, because it
/// would count as the user's own from then on. Returns whether the file was
/// newly created.
fn write_if_absent(path: &Path, content: &str) -> Result<bool> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    match fs::symlink_metadata(path) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    rspc::paths::ensure_private_dir(parent)?;
    let tmp = parent.join(format!(
        ".rspc-{}-{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<bool> {
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&tmp, path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.into()),
        }
    })();
    let _ = fs::remove_file(&tmp);
    result
}

/// Replace a config that was never edited, so that it gets new tabs. Edited files
/// and links to files elsewhere stay as they are. The old one is kept for going
/// back to an earlier version.
fn update(config: &Path, content: &str, installed: &Path, earlier: &[&str]) -> Result<()> {
    if !fs::symlink_metadata(config)?.is_file() {
        return Ok(());
    }
    let old = rspc::paths::read_private_file(config, 1024 * 1024)?;
    let old_hash = sha256(&old);
    let last = fs::read_to_string(installed).unwrap_or_default();
    let is_default = last == old_hash || earlier.contains(&old_hash.as_str());
    let current_hash = if old.as_slice() != content.as_bytes() {
        if !is_default {
            return Ok(());
        }
        let mut backup = config.as_os_str().to_os_string();
        backup.push(".old");
        write_private_file_atomic(Path::new(&backup), &old)?;
        write_private_file_atomic(config, content.as_bytes())?;
        sha256(content.as_bytes())
    } else {
        old_hash
    };
    if last != current_hash {
        write_private_file_atomic(installed, current_hash.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn defaults_are_installed_whole_and_never_over_an_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.ron");
        write_if_absent(&path, "default").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "default");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        write_if_absent(&path, "other").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "default");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        // The target may only be missing for now, such as on an unmounted disk.
        let link = directory.path().join("link.ron");
        symlink("missing.ron", &link).unwrap();
        write_if_absent(&link, "default").unwrap();
        assert!(link.is_symlink());
    }

    #[test]
    fn only_a_config_that_was_never_edited_is_updated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.ron");
        let installed = directory.path().join(INSTALLED_CONFIG);
        let read = |path: &Path| fs::read_to_string(path).unwrap();
        fs::write(&path, "first").unwrap();
        update(&path, "first", &installed, &EARLIER_DEFAULTS).unwrap();
        update(&path, "second", &installed, &EARLIER_DEFAULTS).unwrap();
        assert_eq!(read(&path), "second");
        assert_eq!(read(&path.with_extension("ron.old")), "first");
        update(&path, "third", &installed, &EARLIER_DEFAULTS).unwrap();
        assert_eq!(read(&path), "third");

        fs::write(&path, "edited").unwrap();
        update(&path, "fourth", &installed, &EARLIER_DEFAULTS).unwrap();
        assert_eq!(read(&path), "edited");

        let target = directory.path().join("dotfiles.ron");
        fs::write(&target, "third").unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        update(&path, "fourth", &installed, &EARLIER_DEFAULTS).unwrap();
        assert_eq!(read(&target), "third");
    }

    #[test]
    fn unedited_default_theme_is_updated_while_edited_theme_is_kept() {
        let directory = tempfile::tempdir().unwrap();
        let theme = directory.path().join("default.ron");
        let installed = directory.path().join(INSTALLED_THEME);
        install_managed(&theme, "v1", &installed, &[]).unwrap();
        assert_eq!(fs::read_to_string(&theme).unwrap(), "v1");
        install_managed(&theme, "v2", &installed, &[]).unwrap();
        assert_eq!(fs::read_to_string(&theme).unwrap(), "v2");
        assert_eq!(
            fs::read_to_string(theme.with_extension("ron.old")).unwrap(),
            "v1"
        );
        fs::write(&theme, "custom").unwrap();
        install_managed(&theme, "v3", &installed, &[]).unwrap();
        assert_eq!(fs::read_to_string(&theme).unwrap(), "custom");
    }

    #[test]
    fn v0_2_0_default_config_is_updated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.ron");
        let old = r##"#![enable(implicit_some)]
#![enable(unwrap_newtypes)]
#![enable(unwrap_variant_newtypes)]
(
    theme: Some("default"),
    volume_step: 5,
    song_info_max_aspect_ratio: Some(2.0),
    modal_max_aspect_ratio: Some(2.0),
    album_art: (method: Auto, vertical_align: Top),
    enable_lyrics_index: false,
    enable_lyrics_hot_reload: false,
    spotify: (
        exclude_folders: ["archive"],
        exclude_playlists: [],
    ),
    tabs: [
        (
            name: "Queue",
            pane: Split(direction: Horizontal, panes: [
                (size: "32%", pane: Component("now_playing")),
                (size: "68%", pane: Split(direction: Horizontal, panes: [
                    (size: "3", pane: Component("content_divider")),
                    (size: "100%", pane: Split(direction: Vertical, panes: [
                        (size: "1", pane: Pane(QueueHeader())),
                        (size: "100%", pane: Pane(Queue)),
                    ])),
                ])),
            ]),
        ),
        (
            name: "GX",
            pane: Split(direction: Vertical, panes: [
                (size: "100%", pane: Pane(GX)),
            ]),
        ),
        (
            name: "Artists",
            pane: Split(direction: Vertical, panes: [
                (size: "100%", pane: Pane(Artists)),
            ]),
        ),
        (
            name: "Liked Songs",
            pane: Split(direction: Vertical, panes: [
                (size: "100%", pane: Pane(LikedSongs)),
            ]),
        ),
        (
            name: "Albums",
            pane: Split(direction: Vertical, panes: [
                (size: "100%", pane: Pane(Albums)),
            ]),
        ),
        (
            name: "Playlists",
            pane: Split(direction: Vertical, panes: [
                (size: "100%", pane: Pane(Playlists)),
            ]),
        ),
        (
            name: "Directories",
            pane: Split(direction: Vertical, panes: [
                (size: "100%", pane: Pane(Directories)),
            ]),
        ),
        (
            name: "Search",
            pane: Split(direction: Vertical, panes: [
                (size: "100%", pane: Pane(Search)),
            ]),
        ),
    ],
)
"##;
        fs::write(&path, old).unwrap();
        update(
            &path,
            "new",
            &directory.path().join(INSTALLED_CONFIG),
            &EARLIER_DEFAULTS,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
    }
}
