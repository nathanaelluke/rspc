//! Mechanical architecture guardrails enforced as part of `make check`.
use anyhow::Result;
use std::{
    fs,
    path::{Path, PathBuf},
};

fn rust_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Return only the non-test portion of a source file.
fn production_source(path: &Path) -> Result<Option<String>> {
    if path.file_name().and_then(|n| n.to_str()) == Some("tests.rs") {
        return Ok(None);
    }
    let text = fs::read_to_string(path)?;
    // Drop trailing `#[cfg(test)] mod tests { ... }` section if present.
    let cut = text
        .find("\n#[cfg(test)]\nmod ")
        .or_else(|| text.find("\n#[cfg(test)]\npub mod "))
        .or_else(|| text.find("\n#[cfg(test)]\nimpl "));
    Ok(Some(match cut {
        Some(idx) => text[..idx].to_owned(),
        None => text,
    }))
}

#[test]
fn module_dependency_boundaries_are_respected() -> Result<()> {
    let root = xtask::root();
    let rules: &[(&str, &[&str])] = &[
        (
            "src/audio",
            &["crate::daemon", "super::daemon", "spotify::client"],
        ),
        ("src/spotify", &["crate::daemon", "crate::audio"]),
        (
            "src/daemon/local",
            &[
                "crate::spotify",
                "crate::daemon::gx",
                "crate::daemon::engine",
            ],
        ),
    ];
    for (subdir, forbidden) in rules {
        for file in rust_files(&root.join(subdir))? {
            let Some(src) = production_source(&file)? else {
                continue;
            };
            for needle in *forbidden {
                assert!(
                    !src.contains(needle),
                    "{} violates module boundary by referencing {needle:?}",
                    file.display()
                );
            }
        }
    }
    Ok(())
}

#[test]
fn mpd_adapter_never_mutates_partitions_or_playback() -> Result<()> {
    let root = xtask::root();
    let forbidden = [
        "newpartition",
        "delpartition",
        "moveoutput",
        "enableoutput",
        "disableoutput",
        "\"partition ",
        "\"setvol",
    ];
    for file in rust_files(&root.join("src/daemon/local"))? {
        let Some(src) = production_source(&file)? else {
            continue;
        };
        for needle in forbidden {
            assert!(
                !src.contains(needle),
                "{} contains forbidden MPD mutation token {needle:?}",
                file.display()
            );
        }
    }
    Ok(())
}

#[test]
fn source_files_have_no_clippy_suppressions_or_panic_hiding() -> Result<()> {
    let root = xtask::root();
    for file in rust_files(&root.join("src"))? {
        let Some(src) = production_source(&file)? else {
            continue;
        };
        assert!(
            !src.contains("#[allow(clippy::"),
            "{} suppresses a Clippy lint instead of refactoring",
            file.display()
        );
        assert!(
            !src.contains("catch_unwind"),
            "{} uses catch_unwind to hide panics",
            file.display()
        );
    }
    Ok(())
}

#[test]
fn ui_rspc_extensions_match_daemon_command_registry() -> Result<()> {
    let root = xtask::root();
    let ui_rspc = fs::read_to_string(root.join("crates/rspc-ui/src/mpd/rspc.rs"))?;
    let daemon_commands = fs::read_to_string(root.join("src/daemon/protocol/commands.rs"))?;
    let mut checked = 0_usize;
    for line in ui_rspc.lines() {
        let trimmed = line.trim();
        if let Some((_, rhs)) = trimmed.split_once("= \"rspc_")
            && let Some((rest, _)) = rhs.split_once('"')
        {
            let name = format!("\"rspc_{rest}\"");
            assert!(
                daemon_commands.contains(&name),
                "UI extension {name} is missing from src/daemon/protocol/commands.rs"
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 10,
        "expected to verify rspc_* UI constants, found {checked}"
    );
    Ok(())
}

#[test]
fn no_legacy_mpd_lease_or_port_scraping_refs() -> Result<()> {
    let root = xtask::root();
    let files = [
        "flake.nix",
        "packaging/nix/package.nix",
        "packaging/homebrew/rspc.rb",
        "packaging/aur/rspc-git/PKGBUILD",
        "packaging/aur/rspc-git/.SRCINFO",
        "README.md",
        ".github/workflows/ci.yml",
        ".github/workflows/release.yml",
    ];
    let forbidden = ["takeover_output", "rspc_mpd_output", "mpd-output-lease"];
    for rel in files {
        let content = fs::read_to_string(root.join(rel))?.to_lowercase();
        for needle in forbidden {
            assert!(
                !content.contains(needle),
                "{rel} still references removed feature {needle:?}"
            );
        }
    }
    for file in rust_files(&root.join("src"))? {
        let Some(src) = production_source(&file)? else {
            continue;
        };
        for needle in ["/proc/net/tcp", "\"lsof\"", "takeover_output"] {
            assert!(
                !src.contains(needle),
                "{} contains forbidden legacy pattern {needle:?}",
                file.display()
            );
        }
    }
    Ok(())
}

#[test]
fn all_production_files_stay_under_size_ceiling() -> Result<()> {
    const MAX_PROD_LOC: usize = 600;
    let root = xtask::root();
    for file in rust_files(&root.join("src"))? {
        let Some(src) = production_source(&file)? else {
            continue;
        };
        let loc = src.lines().count();
        assert!(
            loc <= MAX_PROD_LOC,
            "{} has {loc} production lines (ceiling is {MAX_PROD_LOC}); split it into smaller cohesive modules",
            file.display()
        );
    }
    Ok(())
}
