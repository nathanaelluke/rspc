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
    },
    /// Refresh Nix's checksums from Spotify's official archives.
    UpdateSoloist {
        #[arg(long)]
        write: bool,
        /// Fail if the pinned archives differ from the current ones.
        #[arg(long, conflicts_with = "write")]
        check: bool,
    },
    /// Temporarily allow manual phone pairing on NixOS.
    PairOnLan {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        interface: Option<String>,
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=600))]
        timeout: u64,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let root = xtask::root();
    match Args::parse().command {
        Action::Version => println!("{}", xtask::release::VERSION),
        Action::Archive {
            target,
            build_dir,
            output,
        } => xtask::release::archive(&root, &target, &build_dir, &output)?,
        Action::Cask { artifacts, output } => {
            xtask::release::cask(&root, xtask::release::VERSION, &artifacts, &output)?
        }
        Action::UpdateSoloist { write, check } => {
            xtask::soloist::update(&root, write, check).await?
        }
        Action::PairOnLan {
            dry_run,
            interface,
            timeout,
        } => xtask::pairing::pair(&root, dry_run, interface.as_deref(), timeout).await?,
    }
    Ok(())
}
