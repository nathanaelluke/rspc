//! MPD response line formatting.
use super::TagTypes;
use crate::daemon::queue::Entry;
use anyhow::Result;
use std::fmt::Write as _;

pub fn push_field(reply: &mut String, prefix: &str, value: &str) {
    reply.push_str(prefix);
    let mut start = 0;
    for (i, byte) in value.bytes().enumerate() {
        if matches!(byte, b'\n' | b'\r' | 0) {
            // These single-byte characters are always UTF-8 boundaries.
            reply.push_str(&value[start..i]);
            reply.push(' ');
            start = i + 1;
        }
    }
    reply.push_str(&value[start..]);
    reply.push('\n');
}

/// A line for each value.
pub fn fields(prefix: &str, values: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let mut reply = String::new();
    for value in values {
        push_field(&mut reply, prefix, value.as_ref());
    }
    reply
}

/// A single field that holds JSON.
pub fn json(name: &str, value: &impl serde::Serialize) -> Result<String> {
    Ok(format!("{name}: {}\n", serde_json::to_string(value)?))
}

#[cfg(test)]
pub fn song(entry: &Entry, position: Option<usize>) -> String {
    let mut reply = String::with_capacity(256);
    push_song(&mut reply, entry, position, TagTypes::ALL);
    reply
}

pub fn push_song(reply: &mut String, entry: &Entry, position: Option<usize>, tags: TagTypes) {
    let track = &entry.track;
    push_field(reply, "file: ", track.uri.as_deref().unwrap_or_default());
    let date = track.release_date.as_deref().unwrap_or_default();
    // An empty tag would count as known and hide what a theme shows instead.
    for (field, value) in [
        ("Title", &*track.name),
        ("Album", &track.album),
        ("Date", date),
    ] {
        if !value.is_empty() && tags.contains(field) {
            reply.push_str(field);
            push_field(reply, ": ", value);
        }
    }
    if track.track_number > 0 && tags.contains("Track") {
        writeln!(reply, "Track: {}", track.track_number).unwrap();
    }
    writeln!(
        reply,
        "Time: {}\nduration: {:.3}",
        track.duration_ms / 1000,
        track.duration_ms as f64 / 1000.0
    )
    .unwrap();
    if track.disc_number > 0 && tags.contains("Disc") {
        writeln!(reply, "Disc: {}", track.disc_number).unwrap();
    }
    if tags.contains("Artist") {
        for artist in &track.artists {
            push_field(reply, "Artist: ", artist);
        }
    }
    if let Some(added_at) = track.added_at {
        writeln!(reply, "Added: {}", added_at.to_rfc3339()).unwrap();
    }
    if tags.contains("Genre") {
        for genre in &track.genres {
            push_field(reply, "Genre: ", genre);
        }
    }
    if tags.contains("AlbumArtist") {
        for artist in track.album_artists() {
            push_field(reply, "AlbumArtist: ", artist);
        }
    }
    for (tag, value) in &track.tags {
        if (tags.contains(tag)
            || tag.eq_ignore_ascii_case("Format")
            || tag.eq_ignore_ascii_case("Last-Modified"))
            && !tag.is_empty()
            && !tag.contains(['\n', '\r', '\0', ':'])
        {
            reply.push_str(tag);
            push_field(reply, ": ", value);
        }
    }
    if let Some(position) = position {
        writeln!(reply, "Pos: {position}\nId: {}", entry.id).unwrap();
    }
}
