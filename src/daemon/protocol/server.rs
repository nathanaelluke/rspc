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

/// Supported built-in audio decoders (librespot + Symphonia + pure-Rust Opus).
pub async fn decoders(_engine: &Engine) -> Result<String> {
    Ok(String::from(
        "plugin: rspc\nsuffix: ogg\nsuffix: opus\nsuffix: webm\nsuffix: mkv\nsuffix: flac\nsuffix: mp3\nsuffix: aac\nsuffix: m4a\nsuffix: alac\nsuffix: wav\nsuffix: aiff\nmime_type: audio/ogg\nmime_type: audio/opus\nmime_type: audio/webm\nmime_type: audio/flac\nmime_type: audio/mpeg\nmime_type: audio/aac\nmime_type: audio/mp4\nmime_type: audio/wav\nmime_type: audio/aiff\n",
    ))
}
