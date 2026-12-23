//! Web API objects reduced to rspc's own records, see `catalog::records`.
use serde_json::{Value, json};

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}
pub(super) fn artist(source: &Value) -> Value {
    json!({
        "id": source["id"],
        "uri": source["uri"],
        "type": "artist",
        "name": source["name"],
        "images": pictures(&source["images"]),
    })
}
fn artists(source: &Value) -> Vec<Value> {
    list(source).map(artist).collect()
}
fn pictures(source: &Value) -> Vec<Value> {
    list(source).cloned().collect()
}
pub(super) fn release(source: &Value) -> Value {
    let mut release = json!({
        "id": source["id"],
        "uri": source["uri"],
        "type": "album",
        "name": source["name"],
        "artists": artists(&source["artists"]),
        "images": pictures(&source["images"]),
        "release_date": source["release_date"],
        "release_date_precision": source["release_date_precision"],
        "album_type": source["album_type"],
        "total_tracks": source["total_tracks"],
    });
    if source["album_group"].is_string() {
        release["album_group"] = source["album_group"].clone();
    }
    release
}
/// An album together with its songs, so that opening it needs no request.
pub(super) fn album<'a>(source: &Value, songs: impl Iterator<Item = &'a Value>) -> Value {
    let mut album = release(source);
    let songs: Vec<_> = songs
        .filter_map(song)
        .map(|mut song| {
            if let Some(song) = song.as_object_mut() {
                song.remove("album");
            }
            song
        })
        .collect();
    album["rspc_track_uris"] = songs.iter().map(|song| song["uri"].clone()).collect();
    album["rspc_tracks"] = songs.into();
    album
}
/// ID and URI. Spotify may stand in a different release of the same song; the
/// one that the user picked is what can be found and edited again.
pub(super) fn original(source: &Value) -> (&Value, &Value) {
    let original = &source["linked_from"];
    let item = if original["uri"].is_string() {
        original
    } else {
        source
    };
    (&item["id"], &item["uri"])
}
/// A song or an episode.
pub(super) fn song(source: &Value) -> Option<Value> {
    let (id, uri) = original(source);
    let address = uri.as_str()?;
    let local = source["is_local"] == true || address.starts_with("spotify:local:");
    if address.starts_with("spotify:episode:") {
        return Some(json!({
            "id": id,
            "uri": uri,
            "type": "episode",
            "name": source["name"],
            "description": source["description"],
            "duration_ms": source["duration_ms"],
            "explicit": source["explicit"],
            "images": pictures(&source["images"]),
            "show": {"name": source["show"]["name"]},
        }));
    }
    Some(json!({
        "id": id,
        "uri": uri,
        "type": "track",
        "name": source["name"],
        "artists": artists(&source["artists"]),
        "album": release(&source["album"]),
        "duration_ms": source["duration_ms"],
        "track_number": source["track_number"],
        "disc_number": source["disc_number"],
        "explicit": source["explicit"] == true,
        "is_local": local,
        "is_playable": !local && source["is_playable"] != false,
    }))
}
pub(super) fn playlist(source: &Value) -> Option<Value> {
    let owner = &source["owner"];
    let count = source["items"]["total"]
        .as_u64()
        .or(source["tracks"]["total"].as_u64());
    source["id"].as_str()?;
    Some(json!({
        "id": source["id"],
        "uri": source["uri"],
        "name": source["name"],
        "description": source["description"],
        "owner": {
            "id": owner["id"],
            "display_name": owner["display_name"].as_str().or(owner["id"].as_str()),
        },
        "images": pictures(&source["images"]),
        "collaborative": source["collaborative"] == true,
        "snapshot_id": source["snapshot_id"],
        "items": {"total": count.unwrap_or(0)},
    }))
}
/// Every position keeps its row, because edits count positions.
pub(super) fn playlist_row(source: &Value) -> Value {
    let item = if source["item"].is_object() {
        &source["item"]
    } else {
        &source["track"]
    };
    let mut row = json!({
        "item": song(item),
        "is_local": source["is_local"] == true,
    });
    if source["added_at"].is_string() {
        row["added_at"] = source["added_at"].clone();
    }
    if let Some(id) = source["added_by"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
    {
        row["added_by"] = json!({"id": id, "display_name": id});
    }
    row
}
