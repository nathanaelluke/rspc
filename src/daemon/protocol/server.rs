//! MPD server metadata and capability commands.
use super::reply::fields;
use crate::daemon::engine::Engine;
use anyhow::Result;

pub const OUTPUTS: &str =
    "outputid: 0\noutputname: rspc audio\noutputenabled: 1\nplugin: in-process\n";

pub fn tag_types(args: &[String]) -> String {
    if args.len() > 1 {
        return String::new();
    }
    let tags = [
        "Artist",
        "AlbumArtist",
        "Album",
        "Title",
        "Track",
        "Disc",
        "Date",
        "OriginalDate",
        "Genre",
        "Composer",
    ];
    fields("tagtype: ", tags)
}

/// Supported built-in audio decoders (librespot + Symphonia).
pub async fn decoders(_engine: &Engine) -> Result<String> {
    Ok(String::from(
        "plugin: rspc\nsuffix: ogg\nsuffix: flac\nsuffix: mp3\nsuffix: aac\nsuffix: m4a\nsuffix: wav\nmime_type: audio/ogg\nmime_type: audio/flac\nmime_type: audio/mpeg\nmime_type: audio/aac\nmime_type: audio/mp4\nmime_type: audio/wav\n",
    ))
}
