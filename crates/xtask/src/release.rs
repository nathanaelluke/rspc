use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{fs, io::Read, path::Path, process::Command};

pub const TARGETS: [&str; 3] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
];
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Written by cargo-about into the build directory.
pub const LICENSES: &str = "LICENSE-THIRD-PARTY";

pub fn digest(path: &Path) -> Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("Cannot read {}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub fn archive(root: &Path, target: &str, build: &Path, output: &Path) -> Result<()> {
    ensure!(TARGETS.contains(&target), "Unsupported release target");
    let build = if build.is_relative() {
        root.join(build)
    } else {
        build.to_path_buf()
    };
    ensure!(
        build.join(LICENSES).is_file(),
        "Write {LICENSES} with cargo-about first, see the release workflow"
    );
    let stage = tempfile::tempdir()?;
    let prefix = format!("rspc-{VERSION}");
    crate::run(
        Command::new("bash")
            .arg(root.join("scripts/install.sh"))
            .arg("--prefix")
            .arg(stage.path().join(&prefix))
            .arg("--build-dir")
            .arg(build.canonicalize()?)
            .env_remove("DESTDIR"),
    )?;
    fs::create_dir_all(output)?;
    crate::run(
        Command::new("tar")
            .arg("-czf")
            .arg(output.join(format!("{prefix}-{target}.tar.gz")))
            .arg("-C")
            .arg(stage.path())
            .arg(&prefix),
    )
}

/// Homebrew installs a beta only when asked for it by name.
pub fn cask_name(version: &str) -> &'static str {
    if version.contains('-') {
        "rspc@beta"
    } else {
        "rspc"
    }
}

/// Fill in the Homebrew cask for the archives of a release.
///
/// `downloads` is where Homebrew finds the archives, by default the release on GitHub.
pub fn cask(
    root: &Path,
    version: &str,
    artifacts: &Path,
    downloads: Option<&str>,
    output: &Path,
) -> Result<()> {
    let release = format!("https://github.com/nathanaelluke/rspc/releases/download/v{version}");
    let name = cask_name(version);
    let conflicts = if name == "rspc" {
        "  conflicts_with cask: \"rspc@beta\"\n"
    } else {
        "  conflicts_with cask: \"rspc\"\n"
    };
    let mut cask = fs::read_to_string(root.join("packaging/homebrew/rspc.rb"))?
        .replace("@NAME@", name)
        .replace("@VERSION@", version)
        .replace("@DOWNLOADS@", downloads.unwrap_or(&release))
        .replace("@CONFLICTS@", conflicts);
    for target in TARGETS {
        let hash = digest(&artifacts.join(format!("rspc-{version}-{target}.tar.gz")))?;
        cask = cask.replace(&format!("@{target}@"), &hash);
    }
    ensure!(
        !has_unfilled_placeholder(&cask),
        "Unfilled placeholder left in generated Homebrew cask"
    );
    fs::create_dir_all(output)?;
    Ok(fs::write(output.join(format!("{name}.rb")), cask)?)
}

fn has_unfilled_placeholder(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(offset) = bytes[i..].iter().position(|&b| b == b'@') {
        let start = i + offset + 1;
        let mut end = start;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'-' | b'_'))
        {
            end += 1;
        }
        if end > start && end < bytes.len() && bytes[end] == b'@' {
            return true;
        }
        i = start;
    }
    false
}
