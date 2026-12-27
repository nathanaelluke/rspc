//! What only rspc has: the interface uses it for the Spotify library and the
//! launcher for the setup.
use super::{arg, on_one_line, reply::json};
use crate::{
    daemon::{command_error::CommandError, engine::Engine},
    spotify::{CollectionEdit, connection},
};
use anyhow::{Result, bail, ensure};

/// The launcher compares the version, because a daemon keeps running during an
/// upgrade.
pub fn identity(engine: &Engine) -> String {
    format!(
        "name: rspc\nversion: {}\ndemo: {}\n",
        env!("CARGO_PKG_VERSION"),
        u8::from(engine.catalog.account.is_demo())
    )
}

pub async fn pair(engine: &Engine) -> Result<String> {
    engine.prepare_audio().await?;
    let device = engine.catalog.settings.lock().player.device_name.clone();
    Ok(format!("device: {}\n", on_one_line(&device)))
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

pub async fn selection_info(engine: &Engine, args: &[String]) -> Result<String> {
    let (kind, value) = (arg(args, 1)?, arg(args, 2)?);
    let info = engine.catalog.selection_info(kind, value).await?;
    json("selection_info", &info)
}

pub async fn library_items(engine: &Engine, args: &[String]) -> Result<String> {
    let (kind, value) = (arg(args, 1)?, arg(args, 2)?);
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
        engine.changed(vec!["database"]);
    }
    Ok(changes)
}

/// Save an album, follow an artist, or undo that.
pub async fn update_saved(engine: &Engine, args: &[String]) -> Result<String> {
    let remove = match arg(args, 2)? {
        "save" => false,
        "remove" => true,
        _ => bail!(CommandError::argument("expected save or remove")),
    };
    let uri = arg(args, 1)?;
    let count = engine.catalog.update_saved_item(uri, remove).await?;
    if count > 0 {
        engine.changed(vec!["database"]);
    }
    Ok(format!("library_updated: {count}\n"))
}
