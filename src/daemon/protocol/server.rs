//! What clients ask about the server itself.
use super::*;

pub(super) async fn run(
    engine: &Engine,
    command: &str,
    args: &[String],
) -> Result<Option<Vec<u8>>> {
    let text = match command {
        "ping" | "password" | "noidle" => String::new(),
        "commands" => fields("command: ", COMMANDS),
        "notcommands" | "channels" | "urlhandlers" => String::new(),
        "tagtypes" => {
            if args.len() == 1 {
                fields(
                    "tagtype: ",
                    [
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
                    ],
                )
            } else {
                String::new()
            }
        }
        "config" => "music_directory: /rspc\n".into(),
        "outputs" => {
            "outputid: 0\noutputname: rspc shared queue\noutputenabled: 1\nplugin: Soloist+MPD\n"
                .into()
        }
        "decoders" => {
            let mut reply = b"plugin: Soloist\nsuffix: ogg\nsuffix: flac\nsuffix: aac\nmime_type: audio/ogg\nmime_type: audio/flac\nmime_type: audio/aac\n".to_vec();
            if !engine.catalog.demo
                && let Ok(local) = engine.catalog.local.request("decoders").await
            {
                reply.extend(local);
            }
            return Ok(Some(reply));
        }
        "listpartitions" | "getpartitions" => "partition: default\n".into(),
        "partition" => {
            ensure!(arg(args, 1)? == "default", "rspc has one Spotify session");
            String::new()
        }
        "rspc_shutdown" => bail!("shutdown is not allowed in a command list"),
        _ => return Ok(None),
    };
    Ok(Some(text.into_bytes()))
}
