//! Spotify service endpoints and persisted search query hashes.
//! Isolated here so upstream endpoint changes are updated in one place.

pub(super) const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
pub(super) const DEVICE_AUTH_URL: &str = "https://accounts.spotify.com/oauth2/device/authorize";
pub(super) const SEARCH_URL: &str = "https://api-partner.spotify.com/pathfinder/v2/query";

/// Desktop client ID used by librespot for catalog OAuth.
pub(super) const DESKTOP_CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";

/// Persisted GraphQL hashes for `searchDesktop`. Tried in order so a retired
/// primary hash falls back to the previous revision.
pub(super) const SEARCH_DESKTOP_HASHES: &[&str] = &[
    "eef7cc54888d91bdd6802623477873caa3948ae173a0c34fd86827b267e94c03",
    "fcad5a3e0d5af727fb76966f06971c19cfa2275e6ff7671196753e008611873c",
];

/// Effective `searchDesktop` persisted hashes: any `RSPC_SEARCH_HASH` override
/// (single hash or comma-separated list) is tried before the built-in hashes.
pub(super) fn search_desktop_hashes() -> Vec<String> {
    let mut hashes = Vec::new();
    if let Ok(raw) = std::env::var("RSPC_SEARCH_HASH") {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !hashes.iter().any(|h| h == trimmed) {
                hashes.push(trimmed.to_owned());
            }
        }
    }
    for &builtin in SEARCH_DESKTOP_HASHES {
        if !hashes.iter().any(|h| h == builtin) {
            hashes.push(builtin.to_owned());
        }
    }
    hashes
}
