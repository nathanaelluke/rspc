mod config;
mod daemon;
pub mod fields;
pub mod hash;
mod model;
pub mod paths;
mod playback;
pub mod setup;
mod soloist;
mod spotify;
mod text;
pub use daemon::{DaemonOptions, import_history, lock_path, run_daemon};
pub fn credentials_available() -> anyhow::Result<bool> {
    spotify::login::available()
}
