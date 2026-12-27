//! Browsing, searching and artwork.
use super::*;
use crate::daemon::{
    catalog::{self, Catalog},
    local::MAX_ARTWORK_CHUNK,
};

pub(super) async fn run(
    engine: &Engine,
    command: &str,
    args: &[String],
    client: &ClientState,
) -> Result<Option<Vec<u8>>> {
    let text = match command {
        "find" | "search" | "findadd" | "searchadd" => {
            let reply = find(engine, command, args, client.ignore_diacritics).await?;
            return Ok(Some(reply));
        }
        "lsinfo" | "listfiles" | "listall" | "listallinfo" => {
            return Ok(Some(browse(engine, command, args).await?));
        }
        "albumart" | "readpicture" => {
            return Ok(Some(
                artwork(engine, command, args, client.binary_limit).await?,
            ));
        }
        "list" => {
            let tag = arg(args, 1)?;
            let tags = engine
                .catalog
                .tags(tag, args.get(2).map(String::as_str).unwrap_or(""))
                .await?;
            fields(&format!("{}: ", clean(tag)), tags)
        }
        "update" | "rescan" => {
            engine.catalog.invalidate().await;
            if !engine.catalog.demo
                && let Err(error) = engine.catalog.local.request(command).await
            {
                log::info!("MPD does not look for new files: {error:#}");
            }
            engine.changed(vec!["database", "update"]);
            "updating_db: 1\n".into()
        }
        _ => return Ok(None),
    };
    Ok(Some(text.into_bytes()))
}

async fn find(
    engine: &Engine,
    command: &str,
    args: &[String],
    ignore_diacritics: bool,
) -> Result<Vec<u8>> {
    let search = command.starts_with("search");
    let add = command.ends_with("add");
    let query = arg(args, 1)?;
    let mut filter_args = &args[1..];
    let expression = query.trim_start().starts_with('(');
    let mut position = None;
    if add && args.get(2).is_some_and(|key| key == "position") && expression {
        position = Some(arg(args, 3)?);
    } else if add
        && let [filters @ .., key, value] = filter_args
        && key == "position"
        && (filters.len() == 1 || filters.len().is_multiple_of(2))
    {
        filter_args = filters;
        position = Some(value.as_str());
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
                let position = position
                    .map(|value| queue.position(value))
                    .transpose()?
                    .unwrap_or(queue.entries.len());
                queue.add(tracks, position)
            })
            .await?;
        Ok(Vec::new())
    } else {
        Ok(list_songs(engine, tracks).await)
    }
}

async fn browse(engine: &Engine, command: &str, args: &[String]) -> Result<Vec<u8>> {
    let catalog = &engine.catalog;
    let path = args.get(1).map_or("", String::as_str);
    if command == "listallinfo" {
        return Ok(list_songs(engine, catalog.selection_tracks(path).await?).await);
    }
    let text = match path {
        "" | "/" if command == "listall" => {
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
        "Liked Songs" if command == "lsinfo" => {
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
            } else if path.starts_with(catalog::browse::PREFIX) {
                catalog.browse_catalog(path).await?
            } else if path == "Local Files" || path.starts_with("Local Files/") {
                let folder = path.strip_prefix("Local Files/").unwrap_or("");
                let found = catalog.local.browse(folder, command == "listall").await?;
                (found.directories, found.tracks)
            } else {
                (Vec::new(), catalog.resolve(path).await?)
            };
            let mut reply = fields("directory: ", directories).into_bytes();
            reply.extend(list_songs(engine, tracks).await);
            return Ok(reply);
        }
    };
    Ok(text.into_bytes())
}

async fn artwork(engine: &Engine, command: &str, args: &[String], limit: usize) -> Result<Vec<u8>> {
    let uri = arg(args, 1)?;
    let offset: usize = arg(args, 2)?.parse()?;
    if let Some(file) = uri.strip_prefix("mpd:") {
        let reply = engine
            .catalog
            .local
            .artwork(command, file, offset, limit)
            .await?;
        return limit_binary_response(reply, limit);
    }
    let tracks = engine.catalog.resolve(uri).await?;
    let track = tracks.first().context("track not found")?;
    let uri = track.image_url.as_deref().ok_or(MissingArtwork)?;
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
