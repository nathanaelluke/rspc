pub mod release;
pub mod soloist;

use anyhow::{Context, Result, ensure};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

pub fn run(command: &mut Command) -> Result<()> {
    ensure!(
        command
            .status()
            .with_context(|| format!("Cannot start {}", command.get_program().to_string_lossy()))?
            .success(),
        "Command failed: {}",
        command.get_program().to_string_lossy()
    );
    Ok(())
}
