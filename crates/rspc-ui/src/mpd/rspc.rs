//! Custom MPD protocol extensions implemented by the rspc daemon.
use std::collections::HashSet;

pub(crate) const IDENTITY: &str = "rspc_identity";
pub(crate) const GX: &str = "rspc_gx";
pub(crate) const GX_STARS: &str = "rspc_gx_stars";
pub(crate) const GX_SET: &str = "rspc_gx_set";
pub(crate) const GX_ADD: &str = "rspc_gx_add";
pub(crate) const GX_ENDLESS: &str = "rspc_gx_endless";
pub(crate) const GX_PLAY: &str = "rspc_gx_play";
pub(crate) const ARTIST_ALBUMS: &str = "rspc_artist_albums";
pub(crate) const SELECTION_INFO: &str = "rspc_selection_info";
pub(crate) const PLAYLIST_CREATE: &str = "rspc_playlist_create";
pub(crate) const LIBRARY_ADD: &str = "rspc_library_add";
pub(crate) const LIBRARY_REMOVE: &str = "rspc_library_remove";
pub(crate) const LIBRARY_TOGGLE: &str = "rspc_library_toggle";
pub(crate) const LIBRARY_ITEMS: &str = "rspc_library_items";
pub(crate) const LIBRARY_UPDATE: &str = "rspc_library_update";

pub(crate) fn is_rspc(commands: &HashSet<String>) -> bool {
    commands.contains(IDENTITY)
}

pub(crate) fn supports_gx(commands: &HashSet<String>) -> bool {
    commands.contains(GX)
}

pub(crate) fn supports_artist_albums(commands: &HashSet<String>) -> bool {
    commands.contains(ARTIST_ALBUMS)
}

pub(crate) fn supports_selection_info(commands: &HashSet<String>) -> bool {
    commands.contains(SELECTION_INFO)
}

pub(crate) fn supports_liked_songs(commands: &HashSet<String>) -> bool {
    supports_liked_song_add(commands) || supports_liked_song_remove(commands)
}

pub(crate) fn supports_liked_song_add(commands: &HashSet<String>) -> bool {
    commands.contains(LIBRARY_ADD)
}

pub(crate) fn supports_liked_song_remove(commands: &HashSet<String>) -> bool {
    commands.contains(LIBRARY_REMOVE)
}

pub(crate) fn supports_saved_library(commands: &HashSet<String>) -> bool {
    commands.contains(LIBRARY_ITEMS) && commands.contains(LIBRARY_UPDATE)
}
