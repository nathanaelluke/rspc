//! MPD server metadata and capability commands.
use super::{CommandError, reply::fields};
use crate::daemon::engine::Engine;
use anyhow::Result;

pub const OUTPUTS: &str =
    "outputid: 0\noutputname: rspc audio\noutputenabled: 1\nplugin: in-process\n";

const TAGS: [&str; 10] = [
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

pub fn supported_tag(name: &str) -> bool {
    TAGS.iter().any(|tag| name.eq_ignore_ascii_case(tag))
}

#[derive(Clone, Copy)]
pub struct TagTypes {
    enabled: [bool; TAGS.len()],
    // Local MPD can supply additional tags that rspc does not advertise.
    pass_through: bool,
}

impl TagTypes {
    pub const ALL: Self = Self {
        enabled: [true; TAGS.len()],
        pass_through: true,
    };
    const NONE: Self = Self {
        enabled: [false; TAGS.len()],
        pass_through: false,
    };

    pub fn contains(&self, name: &str) -> bool {
        TAGS.iter()
            .position(|tag| name.eq_ignore_ascii_case(tag))
            .map_or(self.pass_through, |i| self.enabled[i])
    }

    pub fn command(&mut self, args: &[String]) -> Result<String> {
        let Some((action, names)) = args.split_first() else {
            return Ok(fields(
                "tagtype: ",
                TAGS.into_iter().filter(|tag| self.contains(tag)),
            ));
        };
        let mut next = *self;
        match action.as_str() {
            "all" if names.is_empty() => next = Self::ALL,
            "clear" if names.is_empty() => next = Self::NONE,
            "enable" | "disable" | "reset" if !names.is_empty() => {
                if action == "reset" {
                    next = Self::NONE;
                }
                for name in names {
                    let index = TAGS
                        .iter()
                        .position(|tag| name.eq_ignore_ascii_case(tag))
                        .ok_or(CommandError::argument("unknown tag type"))?;
                    next.enabled[index] = action != "disable";
                }
            }
            _ => return Err(CommandError::argument("invalid tagtypes arguments").into()),
        }
        *self = next;
        Ok(String::new())
    }
}

/// Supported built-in audio decoders (librespot + Symphonia + pure-Rust Opus).
pub async fn decoders(_engine: &Engine) -> Result<String> {
    Ok(String::from(
        "plugin: rspc\nsuffix: ogg\nsuffix: opus\nsuffix: webm\nsuffix: mkv\nsuffix: flac\nsuffix: mp3\nsuffix: aac\nsuffix: m4a\nsuffix: alac\nsuffix: wav\nsuffix: aiff\nmime_type: audio/ogg\nmime_type: audio/opus\nmime_type: audio/webm\nmime_type: audio/flac\nmime_type: audio/mpeg\nmime_type: audio/aac\nmime_type: audio/mp4\nmime_type: audio/wav\nmime_type: audio/aiff\n",
    ))
}
