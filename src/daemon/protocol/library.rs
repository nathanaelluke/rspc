//! Browsing, searching and artwork.
use super::{
    Command, arg, on_one_line,
    reply::{fields, push_song},
};
use crate::{
    daemon::{
        catalog::{CATALOG_PREFIX, Catalog},
        command_error::CommandError,
        engine::Engine,
        filter,
        local::MAX_ARTWORK_CHUNK,
        queue::Entry,
    },
    model::TrackInfo,
};
use anyhow::{Context, Result, ensure};

pub async fn list_songs(engine: &Engine, tracks: Vec<TrackInfo>) -> String {
    let tracks = engine.catalog.remember(tracks).await;
    let mut reply = String::with_capacity(tracks.len().min(4096) * 256);
    for track in tracks {
        push_song(&mut reply, &Entry { id: 0, track }, None);
    }
    reply
}

pub async fn tags(engine: &Engine, args: &[String]) -> Result<String> {
    let tag = arg(args, 1)?;
    let filter = args.get(2).map_or("", String::as_str);
    let tags = engine.catalog.tags(tag, filter).await?;
    Ok(fields(&format!("{}: ", on_one_line(tag)), tags))
}

pub async fn update(engine: &Engine, command: &str) -> String {
    engine.catalog.invalidate().await;
    if let Err(error) = engine.catalog.local.request(command).await {
        log::info!("MPD does not look for new files: {error:#}");
    }
    engine.changed(vec!["database", "update"]);
    "updating_db: 1\n".into()
}

pub async fn find(
    engine: &Engine,
    command: Command,
    args: &[String],
    ignore_diacritics: bool,
) -> Result<String> {
    let search = matches!(command, Command::Search | Command::SearchAdd);
    let add = matches!(command, Command::FindAdd | Command::SearchAdd);
    let query = arg(args, 1)?;
    let mut filter_args = &args[1..];
    let expression = query.trim_start().starts_with('(');
    let mut position = None;
    if add && args.get(2).is_some_and(|key| key == "position") && expression {
        let missing = CommandError::argument("missing position");
        position = Some(args.get(3).context(missing)?);
    } else if add
        && let [filters @ .., key, value] = filter_args
        && key == "position"
        && (filters.len() == 1 || filters.len().is_multiple_of(2))
    {
        filter_args = filters;
        position = Some(value);
    }
    let mut filters = if expression || filter_args.len() == 1 {
        filter::parse(query)?
    } else {
        filter::parse_pairs(filter_args, search)?
    };
    for filter in &mut filters {
        filter.ignore_diacritics = ignore_diacritics;
    }
    let tracks = engine.catalog.find_filtered(&filters, search).await?;
    if add {
        engine
            .edit_queue(|queue| {
                let position = queue.position_or_end(position)?;
                queue.add(tracks, position)
            })
            .await?;
        Ok(String::new())
    } else {
        Ok(list_songs(engine, tracks).await)
    }
}

pub async fn browse(engine: &Engine, command: Command, args: &[String]) -> Result<String> {
    let catalog = &engine.catalog;
    let path = args.get(1).map_or("", String::as_str);
    if command == Command::ListAllInfo {
        return Ok(list_songs(engine, catalog.selection_tracks(path).await?).await);
    }
    let text = match path {
        "" | "/" if command == Command::ListAll => {
            let tracks = catalog.library_tracks().await?;
            let uris = tracks.iter().filter_map(|track| track.uri.as_ref());
            fields("file: ", uris)
        }
        "" | "/" => fields(
            "directory: ",
            [
                "Liked Songs",
                "Recently Played",
                "Playlists",
                "Albums",
                "Artists",
                "People",
                "Local Files",
                "Local Playlists",
            ],
        ),
        "Playlists" => fields(
            "directory: Playlists/",
            catalog.playlist_names().await?.keys(),
        ),
        "Local Playlists" => fields("playlist: ", catalog.local.playlists().await?),
        "Albums" => {
            let names = catalog.tags("Album", "").await?;
            fields("directory: ", Catalog::library_directories("album", names))
        }
        "Artists" => {
            let names = catalog.tags("Artist", "").await?;
            fields("directory: ", Catalog::library_directories("artist", names))
        }
        "Liked Songs" if command == Command::LsInfo => {
            // The interface loads this folder on launch. Without a login it is
            // empty, which is no error for people who use local music.
            let tracks = match catalog.liked().await {
                Err(error) if crate::spotify::connection::is_signed_out(&error) => vec![],
                tracks => tracks?,
            };
            return Ok(list_songs(engine, tracks).await);
        }
        _ => {
            let (directories, tracks) = if path == "People" || path.starts_with("People/") {
                catalog.browse_people(path).await?
            } else if path.starts_with(CATALOG_PREFIX) {
                catalog.browse_catalog(path).await?
            } else if path == "Local Files" || path.starts_with("Local Files/") {
                let folder = path.strip_prefix("Local Files/").unwrap_or("");
                let found = catalog
                    .local
                    .browse(folder, command == Command::ListAll)
                    .await?;
                (found.directories, found.tracks)
            } else {
                (Vec::new(), catalog.resolve(path).await?)
            };
            fields("directory: ", directories) + &list_songs(engine, tracks).await
        }
    };
    Ok(text)
}

pub async fn artwork(engine: &Engine, args: &[String], limit: usize) -> Result<Vec<u8>> {
    let uri = arg(args, 1)?;
    let offset: usize = arg(args, 2)?.parse()?;
    if let Some(file) = uri.strip_prefix("mpd:") {
        let reply = engine
            .catalog
            .local
            .artwork(&args[0], file, offset, limit)
            .await?;
        return limit_binary_response(reply, limit);
    }
    let tracks = engine.catalog.resolve(uri).await?;
    let track = tracks.first().context("track not found")?;
    let uri = track
        .image_url
        .as_deref()
        .ok_or(CommandError::not_found("this song has no cover"))?;
    let data = engine.catalog.artwork(uri).await?;
    ensure!(offset <= data.len(), "artwork offset out of range");
    let end = (offset + limit.min(MAX_ARTWORK_CHUNK)).min(data.len());
    let mut reply = format!(
        "size: {}\ntype: image/jpeg\nbinary: {}\n",
        data.len(),
        end - offset
    )
    .into_bytes();
    reply.extend_from_slice(&data[offset..end]);
    reply.push(b'\n');
    Ok(reply)
}

/// MPD's own binary limit cannot be set as low as a client may ask.
fn limit_binary_response(reply: Vec<u8>, limit: usize) -> Result<Vec<u8>> {
    let mut start = 0;
    while let Some(end) = reply[start..].iter().position(|&byte| byte == b'\n') {
        let end = start + end;
        if let Some(length) = reply[start..end].strip_prefix(b"binary: ") {
            let length = std::str::from_utf8(length)?.parse::<usize>()?;
            let data = &reply[end + 1..];
            ensure!(
                length.checked_add(1) == Some(data.len()) && data.last() == Some(&b'\n'),
                "invalid binary response"
            );
            if length <= limit {
                return Ok(reply);
            }
            let mut limited = reply[..start].to_vec();
            limited.extend_from_slice(format!("binary: {limit}\n").as_bytes());
            limited.extend_from_slice(&data[..limit]);
            limited.push(b'\n');
            return Ok(limited);
        }
        start = end + 1;
    }
    Ok(reply)
}
