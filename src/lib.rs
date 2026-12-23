mod config;
mod daemon;
mod model;
pub mod paths;
mod playback;
pub mod setup;
mod soloist;
mod spotify;
pub use daemon::{DaemonOptions, import_history, run_daemon};
/// Identify the owned player's Connect socket without inspecting its command line.
pub fn pairing_port(pid: u32) -> anyhow::Result<u16> {
    soloist::discovery::port(pid)
}
pub fn credentials_available() -> anyhow::Result<bool> {
    spotify::login::available()
}
