//! MPD idle subsystem bitmask and notifications.

/// These are MPD's names, except for GX.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum Subsystem {
    Database,
    Update,
    StoredPlaylist,
    Playlist,
    Player,
    Mixer,
    Output,
    Options,
    #[strum(serialize = "rspc_gx")]
    Gx,
}
impl Subsystem {
    pub fn name(self) -> &'static str {
        self.into()
    }
    /// Other clients may not accept names that MPD does not have.
    pub fn is_mpds(self) -> bool {
        self != Self::Gx
    }
}
