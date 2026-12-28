use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "rspc development tools")]
struct Args {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Print the shared workspace version.
    Version,
    /// Package an existing native build.
    Archive {
        #[arg(long)]
        target: String,
        #[arg(long, default_value = "target/release")]
        build_dir: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// Write the Homebrew cask for the archives of a release.
    Cask {
        #[arg(long)]
        artifacts: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Download the archives from here instead of from the release on GitHub.
        #[arg(long)]
        downloads: Option<String>,
    },
    /// Refresh Nix's checksums from Spotify's official archives.
    UpdateSoloist {
        #[arg(long)]
        write: bool,
        /// Fail if the pinned archives differ from the current ones.
        #[arg(long, conflicts_with = "write")]
        check: bool,
    },
}

fn main() -> Result<()> {
    let root = xtask::root();
    match Args::parse().command {
        Action::Version => println!("{}", xtask::release::VERSION),
        Action::Archive {
            target,
            build_dir,
            output,
        } => xtask::release::archive(&root, &target, &build_dir, &output)?,
        Action::Cask {
            artifacts,
            output,
            downloads,
        } => xtask::release::cask(
            &root,
            xtask::release::VERSION,
            &artifacts,
            downloads.as_deref(),
            &output,
        )?,
        Action::UpdateSoloist { write, check } => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(xtask::soloist::update(&root, write, check))?,
    }
    Ok(())
}
