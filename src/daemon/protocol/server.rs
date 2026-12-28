//! MPD server metadata and capability commands.
use super::reply::fields;
use crate::daemon::engine::Engine;
use anyhow::Result;

pub const OUTPUTS: &str =
    "outputid: 0\noutputname: rspc shared queue\noutputenabled: 1\nplugin: Soloist+MPD\n";

pub fn tag_types(args: &[String]) -> String {
    if args.len() > 1 {
        // Which tags a client wants to see. It always gets all of them.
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

/// Soloist's formats, then those of the MPD that plays local files.
pub async fn decoders(engine: &Engine) -> Result<String> {
    let mut reply = String::from(
        "plugin: Soloist\nsuffix: ogg\nsuffix: flac\nsuffix: aac\nmime_type: audio/ogg\nmime_type: audio/flac\nmime_type: audio/aac\n",
    );
    if let Ok(local) = engine.catalog.local.request("decoders").await {
        reply.push_str(std::str::from_utf8(&local)?);
    }
    Ok(reply)
}
