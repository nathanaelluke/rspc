//! MPD server metadata and capability commands.
use super::{Command, CommandError, arg, reply::fields};
use crate::{daemon::engine::Engine, fields::on_one_line};
use anyhow::Result;
use std::fmt::Write as _;

pub async fn outputs(engine: &Engine) -> String {
    let mut reply = String::new();
    for output in engine.outputs().await {
        writeln!(
            reply,
            "outputid: {}\noutputname: {}\noutputenabled: {}\nplugin: {}",
            output.id,
            on_one_line(&output.name),
            u8::from(output.enabled),
            output.plugin
        )
        .unwrap();
    }
    reply
}

pub async fn set_output(engine: &Engine, command: Command, args: &[String]) -> Result<()> {
    let id: u32 = arg(args, 1)?
        .parse()
        .map_err(|_| CommandError::argument("invalid output id"))?;
    let enable = match command {
        Command::EnableOutput => Some(true),
        Command::DisableOutput => Some(false),
        _ => None,
    };
    engine.set_output(id, enable).await
}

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
