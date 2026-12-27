mod config;
mod daemon;
pub mod hash;
mod model;
pub mod paths;
mod playback;
pub mod setup;
mod soloist;
mod spotify;
pub use daemon::{DaemonOptions, import_history, run_daemon};
pub fn credentials_available() -> anyhow::Result<bool> {
    spotify::login::available()
}
