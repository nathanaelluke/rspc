//! What only rspc has: the interface uses it for the Spotify library and the
//! launcher for the setup.
use super::{arg, reply::json};
use crate::{
    daemon::{Subsystem, catalog::SelectionKind, command_error::CommandError, engine::Engine},
    fields::Fields,
    spotify::{CollectionEdit, connection},
};
use anyhow::{Result, bail, ensure};

/// The launcher compares the version, because a daemon keeps running during an
/// upgrade.
pub fn identity(engine: &Engine) -> String {
    let mut reply = Fields::default();
    reply.add("name", "rspc");
    reply.add("version", env!("CARGO_PKG_VERSION"));
    reply.add("demo", u8::from(engine.catalog.account.is_demo()));
    reply.into_text()
}

pub async fn pair(engine: &Engine) -> Result<String> {
    engine.prepare_audio().await?;
    let device = engine.catalog.settings.lock().player.device_name.clone();
    let mut reply = Fields::default();
    reply.add("device", device);
    Ok(reply.into_text())
}

pub async fn check_spotify(engine: &Engine) -> Result<String> {
    ensure!(
        !engine.catalog.account.is_demo(),
        "The demo has no Spotify login"
    );
    connection::check_pairing().await?;
    Ok(format!("catalog_auth: {}\n", connection::description()))
}

pub async fn artist_albums(engine: &Engine, args: &[String]) -> Result<String> {
    let offset = arg(args, 2)?.parse()?;
    let page = engine
        .catalog
        .artist_album_page(arg(args, 1)?, offset)
        .await?;
    json("album_page", &page)
}

fn selection(args: &[String]) -> Result<(SelectionKind, &str)> {
    let kind = arg(args, 1)?.parse();
    let kind = kind.map_err(|_| CommandError::argument("unknown kind of selection"))?;
    Ok((kind, arg(args, 2)?))
}
pub async fn selection_info(engine: &Engine, args: &[String]) -> Result<String> {
    let (kind, value) = selection(args)?;
    let info = engine.catalog.selection_info(kind, value).await?;
    json("selection_info", &info)
}

pub async fn library_items(engine: &Engine, args: &[String]) -> Result<String> {
    let (kind, value) = selection(args)?;
    let items = engine.catalog.library_items(kind, value).await?;
    json("library_items", &items)
}

/// Like songs or not. Returns how many were added and removed.
pub async fn edit_liked(
    engine: &Engine,
    args: &[String],
    edit: CollectionEdit,
) -> Result<(usize, usize)> {
    let changes = engine.catalog.edit_liked(&args[1..], edit).await?;
    if changes != (0, 0) {
        engine.changed([Subsystem::Database]);
    }
    Ok(changes)
}

/// Save an album, follow an artist, or undo that.
pub async fn update_saved(engine: &Engine, args: &[String]) -> Result<String> {
    let edit = match arg(args, 2)? {
        "save" => CollectionEdit::Add,
        "remove" => CollectionEdit::Remove,
        _ => bail!(CommandError::argument("expected save or remove")),
    };
    let uri = arg(args, 1)?;
    let count = engine.catalog.update_saved_item(uri, edit).await?;
    if count > 0 {
        engine.changed([Subsystem::Database]);
    }
    Ok(format!("library_updated: {count}\n"))
}
