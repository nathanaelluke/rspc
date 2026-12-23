use anyhow::{Result, ensure};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
};
use xtask::release;

struct Install {
    temp: tempfile::TempDir,
}
impl Install {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        fs::create_dir(temp.path().join("build with spaces"))?;
        for name in ["rspc", "rspc-ui"] {
            let file = temp.path().join("build with spaces").join(name);
            fs::write(&file, format!("#!/bin/sh\nprintf '{name} test\\n'\n"))?;
            fs::set_permissions(file, fs::Permissions::from_mode(0o755))?;
        }
        Ok(Self { temp })
    }
    fn prefix(&self) -> std::path::PathBuf {
        self.temp.path().join("installed prefix")
    }
    fn command(&self) -> Command {
        let mut command = Command::new("bash");
        command
            .arg(xtask::root().join("scripts/install.sh"))
            .arg("--prefix")
            .arg(self.prefix())
            .arg("--build-dir")
            .arg(self.temp.path().join("build with spaces"))
            .env_remove("DESTDIR");
        command
    }
    fn install(&self) -> Result<()> {
        xtask::run(&mut self.command())
    }
}

#[test]
fn install_copies_both_binaries_and_preserves_config() -> Result<()> {
    let install = Install::new()?;
    fs::create_dir(install.prefix())?;
    fs::write(install.prefix().join("config.ron"), "my configuration")?;
    install.install()?;
    for name in ["rspc", "rspc-ui"] {
        let file = install.prefix().join("bin").join(name);
        assert!(!file.is_symlink());
        assert_eq!(
            xtask::capture(&mut Command::new(file), 1024)?,
            format!("{name} test\n").as_bytes()
        );
    }
    assert_eq!(
        fs::read_to_string(install.prefix().join("config.ron"))?,
        "my configuration"
    );
    assert!(
        install
            .prefix()
            .join("share/rspc/config/themes/default.ron")
            .is_file()
    );
    assert!(
        install
            .prefix()
            .join("share/licenses/rspc/LICENSE-BSD-3-Clause")
            .is_file()
    );
    assert!(!install.prefix().join("bin/soloist").exists());
    assert_eq!(
        fs::read(
            install
                .prefix()
                .join("share/licenses/rspc/LICENSE-THIRD-PARTY")
        )?,
        fs::read(xtask::root().join(xtask::licenses::BUNDLE))?
    );
    Ok(())
}

#[test]
fn reinstall_replaces_symlink_without_touching_target() -> Result<()> {
    let install = Install::new()?;
    fs::create_dir_all(install.prefix().join("bin"))?;
    let old = install.temp.path().join("old build");
    fs::write(&old, "old build must remain intact")?;
    symlink(&old, install.prefix().join("bin/rspc"))?;
    install.install()?;
    install.install()?;
    assert_eq!(fs::read_to_string(old)?, "old build must remain intact");
    assert!(!install.prefix().join("bin/rspc").is_symlink());
    Ok(())
}

#[test]
fn missing_frontend_fails_before_any_installation() -> Result<()> {
    let install = Install::new()?;
    fs::remove_file(install.temp.path().join("build with spaces/rspc-ui"))?;
    assert!(!install.command().output()?.status.success());
    assert!(!install.prefix().exists());
    Ok(())
}

#[test]
fn staged_prefix_is_respected() -> Result<()> {
    let install = Install::new()?;
    let stage = install.temp.path().join("stage");
    xtask::run(
        install
            .command()
            .arg("--prefix")
            .arg("/usr")
            .env("DESTDIR", &stage),
    )?;
    assert!(stage.join("usr/bin/rspc-ui").is_file());
    assert!(!install.prefix().exists());
    Ok(())
}

#[test]
fn checkout_private_files_are_not_packaged() -> Result<()> {
    let install = Install::new()?;
    let root = xtask::root();
    let checkout = install.temp.path().join("checkout");
    fs::create_dir_all(checkout.join("scripts"))?;
    fs::create_dir_all(checkout.join("config/themes"))?;
    fs::create_dir_all(checkout.join("assets"))?;
    fs::create_dir_all(checkout.join("packaging"))?;
    for name in [
        "README.md",
        "assets/screenshot.png",
        "NOTICE",
        "LICENSE-MIT",
        "LICENSE-BSD-3-Clause",
        "LICENSE-librespot",
        "packaging/LICENSE-THIRD-PARTY",
        "scripts/install.sh",
        "config/config.ron",
        "config/themes/default.ron",
    ] {
        fs::copy(root.join(name), checkout.join(name))?;
    }
    fs::write(
        checkout.join("config/themes/private.local.ron"),
        "private fixture",
    )?;
    fs::write(checkout.join("LICENSE-private.key"), "private fixture")?;
    xtask::run(
        Command::new("bash")
            .arg(checkout.join("scripts/install.sh"))
            .arg("--prefix")
            .arg(install.prefix())
            .arg("--build-dir")
            .arg(install.temp.path().join("build with spaces")),
    )?;
    assert!(
        !install
            .prefix()
            .join("share/rspc/config/themes/private.local.ron")
            .exists()
    );
    assert!(
        !install
            .prefix()
            .join("share/licenses/rspc/LICENSE-private.key")
            .exists()
    );
    Ok(())
}

#[test]
fn release_archive_contains_only_player_executables() -> Result<()> {
    let install = Install::new()?;
    let output = install.temp.path().join("release");
    release::archive(
        &xtask::root(),
        release::TARGETS[0],
        &install.temp.path().join("build with spaces"),
        &output,
    )?;
    let file = fs::read_dir(&output)?.next().unwrap()?.path();
    let listing = xtask::capture(Command::new("tar").arg("-tzf").arg(&file), 64 * 1024)?;
    let listing = String::from_utf8(listing)?;
    assert!(listing.contains("/bin/rspc\n"));
    assert!(listing.contains("/bin/rspc-ui\n"));
    assert!(!listing.lines().any(|line| line.ends_with("/soloist")));
    assert!(listing.contains("/share/doc/rspc/NOTICE"));
    assert!(listing.contains("/share/licenses/rspc/LICENSE-THIRD-PARTY"));
    Ok(())
}

fn artifacts(path: &Path, version: &str) -> Result<()> {
    fs::create_dir_all(path)?;
    for target in release::TARGETS.into_iter().chain(["source"]) {
        fs::write(path.join(format!("rspc-{version}-{target}.tar.gz")), target)?;
    }
    Ok(())
}

#[test]
fn recipes_have_real_checksums_and_existing_player_dependencies() -> Result<()> {
    let version = "0.2.0";
    let tmp = tempfile::tempdir()?;
    let assets = tmp.path().join("artifacts");
    artifacts(&assets, version)?;
    let output = tmp.path().join("recipes");
    release::recipes(&xtask::root(), version, &assets, &output)?;
    let cask = fs::read_to_string(output.join("homebrew/Casks/rspc.rb"))?;
    let dependencies = cask
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("depends_on "))
        .collect::<Vec<_>>();
    assert_eq!(
        dependencies,
        [
            "depends_on arch: :arm64",
            "depends_on macos: :ventura",
            "depends_on cask: \"spotify-soloist\"",
            "depends_on formula: \"openssl@3\"",
        ]
    );
    assert!(!cask.contains("no_check"));
    for target in release::TARGETS {
        assert!(cask.contains(&release::digest(
            &assets.join(format!("rspc-{version}-{target}.tar.gz"))
        )?));
    }
    let aur = output.join("aur/rspc/PKGBUILD");
    xtask::run(Command::new("bash").arg("-n").arg(&aur))?;
    let fields = xtask::capture(
        Command::new("bash")
            .arg("-c")
            .arg(
                r#"source "$1"
printf '%s\n' "$pkgname" "$pkgver" "${depends[@]}" "${sha256sums[@]}"
"#,
            )
            .arg("packaging-test")
            .arg(&aur),
        64 * 1024,
    )?;
    let fields = String::from_utf8(fields)?;
    assert!(fields.lines().any(|line| line == "spotify-soloist-bin"));
    assert!(fields.lines().any(|line| line == version));
    assert!(fields.contains(&release::digest(
        &assets.join(format!("rspc-{version}-source.tar.gz"))
    )?));
    assert!(!fields.contains("SKIP"));
    assert!(!fs::read_to_string(aur)?.contains("pkgver()"));
    Ok(())
}

#[test]
fn a_beta_leaves_the_stable_packages_alone() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let assets = tmp.path().join("artifacts");
    artifacts(&assets, "0.2.0-beta.1")?;
    let output = tmp.path().join("recipes");
    release::recipes(&xtask::root(), "0.2.0-beta.1", &assets, &output)?;
    let name = release::cask_name("0.2.0-beta.1");
    let cask = fs::read_to_string(output.join(format!("homebrew/Casks/{name}.rb")))?;
    assert!(cask.starts_with("cask \"rspc@beta\" do\n  version \"0.2.0-beta.1\"\n"));
    assert!(cask.contains("  conflicts_with cask: \"rspc\"\n"));
    assert!(!output.join("homebrew/Casks/rspc.rb").exists());
    assert!(!output.join("aur").exists());
    Ok(())
}

#[test]
fn recipes_refuse_missing_platform_instead_of_inventing_a_hash() -> Result<()> {
    let version = release::VERSION;
    let tmp = tempfile::tempdir()?;
    let assets = tmp.path().join("artifacts");
    artifacts(&assets, version)?;
    fs::remove_file(assets.join(format!("rspc-{version}-aarch64-apple-darwin.tar.gz")))?;
    let output = tmp.path().join("recipes");
    assert!(release::recipes(&xtask::root(), version, &assets, &output).is_err());
    assert!(!output.exists());
    Ok(())
}

#[test]
fn checksum_manifest_covers_all_archives() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    artifacts(tmp.path(), release::VERSION)?;
    fs::write(tmp.path().join("package-recipes.tar.gz"), "recipes")?;
    release::checksums(tmp.path())?;
    let manifest = fs::read_to_string(tmp.path().join("SHA256SUMS"))?;
    assert_eq!(manifest.lines().count(), 5);
    for line in manifest.lines() {
        let (hash, name) = line.split_once("  ").unwrap();
        ensure!(
            hash == release::digest(&tmp.path().join(name))?,
            "Checksum mismatch"
        );
    }
    Ok(())
}

#[test]
fn development_recipe_matches_srcinfo_and_service_path() -> Result<()> {
    // Arch versions allow no hyphen.
    let version = release::VERSION.replace('-', "");
    let root = xtask::root();
    let directory = root.join("packaging/aur/rspc-git");
    xtask::run(
        Command::new("bash")
            .arg("-n")
            .arg(directory.join("PKGBUILD")),
    )?;
    let srcinfo = fs::read_to_string(directory.join(".SRCINFO"))?;
    let recipe = fs::read_to_string(directory.join("PKGBUILD"))?;
    assert!(srcinfo.contains("depends = spotify-soloist-bin"));
    assert!(recipe.contains("'spotify-soloist-bin'"));
    assert!(
        srcinfo
            .lines()
            .any(|line| line.trim() == format!("pkgver = {version}"))
    );
    assert!(
        recipe
            .lines()
            .any(|line| line == format!("pkgver={version}"))
    );
    assert!(root.join("packaging/rspc.service").is_file());
    Ok(())
}
