//! Commands that only rspc has. The interface uses them for the Spotify library, GX
//! and the setup.
use super::*;

pub(super) async fn run(
    engine: &Engine,
    command: &str,
    args: &[String],
) -> Result<Option<Vec<u8>>> {
    let text = match command {
        "rspc_library_add" | "rspc_library_remove" => {
            let (count, label) = if command == "rspc_library_add" {
                (engine.catalog.add_liked(&args[1..]).await?, "added")
            } else {
                (engine.catalog.remove_liked(&args[1..]).await?, "removed")
            };
            if count > 0 {
                engine.changed(vec!["database"]);
            }
            format!("library_{label}: {count}\n")
        }
        "rspc_library_toggle" => {
            let (added, removed) = engine.catalog.toggle_liked(&args[1..]).await?;
            if added + removed > 0 {
                engine.changed(vec!["database"]);
            }
            format!("library_added: {added}\nlibrary_removed: {removed}\n")
        }
        "rspc_library_items" => {
            let items = engine
                .catalog
                .library_items(arg(args, 1)?, arg(args, 2)?)
                .await?;
            json("library_items", &items)?
        }
        "rspc_library_update" => {
            let remove = match arg(args, 2)? {
                "save" => false,
                "remove" => true,
                _ => bail!("Expected save or remove"),
            };
            let count = engine
                .catalog
                .update_saved_item(arg(args, 1)?, remove)
                .await?;
            if count > 0 {
                engine.changed(vec!["database"]);
            }
            format!("library_updated: {count}\n")
        }
        "rspc_selection_info" => {
            let info = engine
                .catalog
                .selection_info(arg(args, 1)?, arg(args, 2)?)
                .await?;
            json("selection_info", &info)?
        }
        "rspc_artist_albums" => {
            let page = engine
                .catalog
                .artist_album_page(arg(args, 1)?, arg(args, 2)?.parse()?)
                .await?;
            json("album_page", &page)?
        }
        "rspc_gx" => {
            engine.gx_wanted();
            format!("gx: {}\n", engine.gx.session_json())
        }
        "rspc_gx_stars" => format!("gx_stars: {}\n", engine.gx.stars()),
        "rspc_gx_set" => {
            engine.gx_set(arg(args, 1)?, arg(args, 2)?)?;
            String::new()
        }
        "rspc_gx_add" => {
            let count = args.get(1).map(|count| count.parse()).transpose()?;
            engine.gx_add(count).await?;
            String::new()
        }
        "rspc_gx_endless" => {
            engine.gx_endless(arg(args, 1)? == "1").await;
            String::new()
        }
        "rspc_gx_play" => {
            engine
                .gx_play(arg(args, 1)?, args.get(2).map_or("", String::as_str))
                .await?;
            String::new()
        }
        "rspc_gx_reload" => {
            engine.gx_reload();
            String::new()
        }
        "rspc_diagnostics" => engine.diagnostics().await,
        "rspc_pair" => {
            let reply = engine.prepare_audio().await?;
            let device = engine.catalog.settings.lock().player.device_name.clone();
            format!("{reply}device: {}\n", clean(&device))
        }
        "rspc_login" => engine.login_spotify().await?,
        "rspc_check_spotify" => {
            ensure!(
                !engine.catalog.demo,
                "Spotify login is unavailable in demo mode"
            );
            crate::spotify::connection::check_pairing().await?;
            format!(
                "catalog_auth: {}\n",
                crate::spotify::connection::description()
            )
        }
        "rspc_identity" => format!(
            "name: rspc\nengine: rspc\nfrontend: rspc-ui\ndemo: {}\n",
            u8::from(engine.catalog.demo)
        ),
        _ => return Ok(None),
    };
    Ok(Some(text.into_bytes()))
}
