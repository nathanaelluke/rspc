use std::{
    borrow::Cow,
    collections::HashSet,
    ops::{Deref, DerefMut},
};

use anyhow::Result;
use input_section::InputSection;
use itertools::Itertools;
use list_section::ListSection;
use modal::MenuModal;
use multi_action_section::MultiActionSection;
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
};

use crate::{
    config::keys::actions::{AddOpts, DuplicateStrategy},
    ctx::{Ctx, LIKE_STICKER, RATING_STICKER},
    mpd::{
        client::Client,
        errors::{ErrorCode, MpdError, MpdFailureResponse},
        mpd_client::{MpdClient, MpdCommand, SingleOrRange},
        proto_client::ProtoClient,
    },
    shared::{
        cmp::StringCompare,
        macros::{modal, status_error, status_info, status_warn},
        mpd_client_ext::{Enqueue, MpdClientExt as _},
    },
    ui::modals::confirm_modal::{Action, ConfirmModal},
};

mod input_section;
mod library;
pub(crate) use library::LibraryData;
pub use library::{
    add_saved_library_actions, add_song_collection_actions, add_to_liked_songs,
    remove_from_liked_songs, update_selected_liked_songs,
};
mod list_section;
pub mod modal;
mod multi_action_section;
mod rows;

pub fn song_sort_modal<'a>(context: String, has_added_dates: bool, ctx: &Ctx) -> MenuModal<'a> {
    use crate::config::sort_mode::{SongSort, SongSortKey};
    let options = [
        (SongSortKey::Original, "Original order"),
        (SongSortKey::Recent, "Recently added"),
        (SongSortKey::Title, "Title"),
        (SongSortKey::Artist, "Artist"),
        (SongSortKey::Album, "Album"),
        (SongSortKey::Duration, "Duration"),
    ];
    MenuModal::new(ctx)
        .list_section(ctx, move |mut section| {
            for (by, label) in options {
                let context = context.clone();
                section.add_item(label, move |ctx| {
                    if by == SongSortKey::Recent && !has_added_dates {
                        status_warn!("Addition dates are unavailable for these songs");
                        return Ok(());
                    }
                    ctx.collection_sorts
                        .borrow_mut()
                        .set(&context, SongSort::new(by))?;
                    status_info!("Songs sorted by {by}");
                    ctx.render()?;
                    Ok(())
                });
            }
            Some(section)
        })
        .build()
}

trait Section {
    fn down(&mut self) -> bool;
    fn up(&mut self) -> bool;
    fn right(&mut self) {}
    fn left(&mut self) {}
    fn selected(&self) -> Option<usize>;
    fn select(&mut self, idx: usize);
    fn unselect(&mut self, ctx: &Ctx);
    fn unfocus(&mut self, _ctx: &Ctx) {}

    /// Returns true if the modal should be destroyed upon executing
    fn confirm(&mut self, ctx: &Ctx) -> Result<bool>;
    fn on_close(&mut self, _ctx: &Ctx) {}

    fn len(&self) -> usize;
    fn preferred_height(&self) -> u16;
    /// `filter` has to be lowercase.
    fn render(&mut self, area: Rect, buf: &mut Buffer, filter: Option<&str>, ctx: &Ctx);

    fn left_click(&mut self, pos: Position, ctx: &Ctx);
    fn double_click(&mut self, pos: Position, ctx: &Ctx) -> Result<bool>;

    fn item_labels_iter(&self) -> Box<dyn Iterator<Item = &str> + '_>;
}

#[derive(Debug)]
enum SectionType<'a> {
    Menu(ListSection),
    Multi(MultiActionSection<'a>),
    Input(InputSection<'a>),
}

impl<'a> Deref for SectionType<'a> {
    type Target = dyn Section + 'a;

    fn deref(&self) -> &Self::Target {
        match self {
            SectionType::Menu(s) => s,
            SectionType::Multi(s) => s,
            SectionType::Input(s) => s,
        }
    }
}

impl DerefMut for SectionType<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            SectionType::Menu(s) => s,
            SectionType::Multi(s) => s,
            SectionType::Input(s) => s,
        }
    }
}

pub fn create_rating_modal<'a>(
    items: Vec<Enqueue>,
    values: &[i32],
    min_rating: i32,
    max_rating: i32,
    custom: bool,
    like: bool,
    ctx: &Ctx,
) -> MenuModal<'a> {
    let custom_items = items.clone();
    let select_items = items.clone();
    let like_items = items.clone();

    MenuModal::new(ctx)
        .input_section(ctx, "Rating", move |section| {
            if !custom {
                return None;
            }

            let section = section.action(move |ctx, value| {
                let Ok(value) = value.trim().parse::<i32>() else {
                    status_error!("Rating must be a valid number");
                    return;
                };

                if value < min_rating {
                    status_error!("Rating must be at least {min_rating}");
                    return;
                }

                if value > max_rating {
                    status_error!("Rating must be at most {max_rating}");
                    return;
                }

                set_sticker(ctx, RATING_STICKER, value.to_string(), custom_items);
            });

            Some(section)
        })
        .list_section(ctx, move |mut section| {
            if values.is_empty() {
                return None;
            }

            for i in values {
                section.add_choice(i.to_string());
            }

            section.action(move |ctx, value| {
                set_sticker(ctx, RATING_STICKER, value, select_items);
                Ok(())
            });

            Some(section)
        })
        .list_section(ctx, |mut section| {
            if !like {
                return None;
            }
            for (label, value) in [("Like", "2"), ("Neutral", "1"), ("Dislike", "0")] {
                let items = like_items.clone();
                section.add_item(label, move |ctx| {
                    set_sticker(ctx, LIKE_STICKER, value.to_owned(), items);
                    Ok(())
                });
            }
            Some(section)
        })
        .list_section(ctx, |mut section| {
            if custom || !values.is_empty() {
                section.add_item("Clear rating", |ctx| {
                    delete_sticker(ctx, RATING_STICKER, like_items);
                    Ok(())
                });
            }
            if like {
                section.add_item("Clear like state", |ctx| {
                    delete_sticker(ctx, LIKE_STICKER, items);
                    Ok(())
                });
            }

            section.add_item("Cancel", |_ctx| Ok(()));

            Some(section)
        })
        .build()
}

fn set_sticker(ctx: &Ctx, sticker: &'static str, value: String, items: Vec<Enqueue>) {
    ctx.command(move |client| Ok(client.set_sticker_multiple(sticker, value, items)?));
}

fn delete_sticker(ctx: &Ctx, sticker: &'static str, items: Vec<Enqueue>) {
    ctx.command(move |client| Ok(client.delete_sticker_multiple(sticker, items)?));
}

pub fn create_add_modal<'a>(
    opts: Vec<(String, AddOpts, (Vec<Enqueue>, Option<usize>))>,
    ctx: &Ctx,
) -> MenuModal<'a> {
    MenuModal::new(ctx)
        .list_section(ctx, |mut section| {
            for (label, options, (enqueue, hovered_idx)) in opts {
                section.add_item(label, move |ctx| {
                    if !enqueue.is_empty() {
                        let current_song_idx = ctx.find_current_song_in_queue().map(|(i, _)| i);
                        Client::resolve_and_enqueue(
                            ctx,
                            enqueue,
                            options.position,
                            options.autoplay,
                            current_song_idx,
                            hovered_idx,
                        );
                    }
                    Ok(())
                });
            }
            Some(section)
        })
        .list_section(ctx, |section| Some(section.item("Cancel", |_ctx| Ok(()))))
        .build()
}

fn playlist_names(client: &mut Client<'_>) -> Result<Vec<String>> {
    let compare = StringCompare::builder().fold_case(true).build();
    let playlists = client.list_playlists()?;
    Ok(playlists
        .into_iter()
        .map(|playlist| playlist.name)
        .sorted_by(|a, b| compare.compare(a, b))
        .collect())
}

/// Rows shown before a list of playlists starts to scroll.
const MAX_PLAYLIST_ROWS: usize = 12;

/// Lets the user choose the playlist that these songs are added to.
pub fn open_save_modal(
    songs: impl FnOnce(&mut Client<'_>) -> Result<Vec<String>> + Send + 'static,
    initial_playlist_name: Option<String>,
    duplicate_strategy: DuplicateStrategy,
    ctx: &Ctx,
) {
    ctx.query_then(
        move |client| {
            let songs = songs(client)?;
            let playlists = if songs.is_empty() {
                Vec::new()
            } else {
                playlist_names(client)?
            };
            Ok((songs, playlists))
        },
        move |ctx, (songs, playlists)| {
            if songs.is_empty() {
                status_warn!("No songs selected to save");
                return Ok(());
            }
            let name = initial_playlist_name.as_deref();
            modal!(
                ctx,
                create_save_modal(songs, playlists, name, duplicate_strategy, ctx)
            );
            Ok(())
        },
    );
}

fn create_save_modal<'a>(
    song_paths: Vec<String>,
    playlists: Vec<String>,
    initial_playlist_name: Option<&str>,
    duplicate_strategy: DuplicateStrategy,
    ctx: &Ctx,
) -> MenuModal<'a> {
    MenuModal::new(ctx)
        .width(80)
        .input_section(ctx, "New playlist", |sect| {
            ctx.input
                .create_buffer(sect.buffer_id, initial_playlist_name.unwrap_or_default());
            let song_paths = song_paths.clone();
            Some(sect.action(|ctx, value| {
                if !value.is_empty() {
                    ctx.command(move |client| {
                        client.create_playlist(&value, song_paths)?;
                        Ok(())
                    });
                }
            }))
        })
        .list_section(ctx, move |mut sect| {
            sect.action(move |ctx, playlist_name| {
                add_to_playlist_or_show_modal(
                    playlist_name,
                    |_| Ok(song_paths),
                    duplicate_strategy,
                    ctx,
                );
                Ok(())
            });
            for playlist in playlists {
                sect.add_choice(playlist);
            }
            sect.add_max_height(MAX_PLAYLIST_ROWS);
            Some(sect)
        })
        .list_section(ctx, |section| Some(section.item("Cancel", |_ctx| Ok(()))))
        .build()
}

pub fn add_to_playlist_or_show_modal(
    playlist_name: String,
    songs: impl FnOnce(&mut Client<'_>) -> Result<Vec<String>> + Send + 'static,
    duplicate_strategy: DuplicateStrategy,
    ctx: &Ctx,
) {
    let pl_name = playlist_name.clone();
    ctx.query_then(
        move |client| {
            let songs = songs(client)?;
            let present: HashSet<_> = if songs.is_empty() {
                HashSet::new()
            } else {
                let present = client.list_playlist_info(&pl_name, None)?;
                present.into_iter().map(|song| song.file).collect()
            };
            Ok((songs, present))
        },
        move |ctx, (songs, present)| {
            if songs.is_empty() {
                status_warn!("No songs selected to save");
            } else {
                add_songs(playlist_name, songs, &present, duplicate_strategy, ctx);
            }
            Ok(())
        },
    );
}

fn add_songs(
    playlist_name: String,
    all_songs: Vec<String>,
    songs_in_playlist: &HashSet<String>,
    duplicate_strategy: DuplicateStrategy,
    ctx: &Ctx,
) {
    let (duplicate_songs, non_duplicate_songs): (Vec<_>, Vec<_>) = all_songs
        .iter()
        .cloned()
        .partition(|s| songs_in_playlist.contains(s));

    let songs = match duplicate_strategy {
        _ if duplicate_songs.is_empty() => all_songs,
        DuplicateStrategy::All => all_songs,
        DuplicateStrategy::NonDuplicate => non_duplicate_songs,
        DuplicateStrategy::None => return,
        DuplicateStrategy::Ask => {
            let modal = create_duplicate_songs_modal(
                playlist_name,
                all_songs,
                &duplicate_songs,
                non_duplicate_songs,
                ctx,
            );
            modal!(ctx, modal);
            return;
        }
    };
    ctx.command(move |client| Ok(client.add_to_playlist_multiple(&playlist_name, songs)?));
}

fn create_duplicate_songs_modal<'a>(
    playlist_name: String,
    all_songs: Vec<String>,
    duplicate_songs: &[String],
    non_duplicate_songs: Vec<String>,
    ctx: &Ctx,
) -> ConfirmModal<'a> {
    let max = 5;
    let mut message: Vec<Cow<_>> = vec![
        format!("You are trying to add songs that are already in the playlist '{playlist_name}':")
            .into(),
        "\n".into(),
    ];

    for d in duplicate_songs.iter().take(max) {
        message.push(format!("  - {d}").into());
    }

    if duplicate_songs.len() > max {
        let count = duplicate_songs.len() - max;
        if count == 1 {
            message.push("  ... and 1 other".into());
        } else {
            message.push(format!("  ... and {count} others").into());
        }
    }

    let playlist_name2 = playlist_name.clone();
    ConfirmModal::builder()
        .ctx(ctx)
        .message(message)
        .action(Action::CustomButtons {
            buttons: vec![
                (
                    "Add anyway",
                    Box::new(|ctx| {
                        ctx.command(move |client| {
                            client.add_to_playlist_multiple(&playlist_name2, all_songs)?;
                            Ok(())
                        });
                        Ok(())
                    }),
                ),
                (
                    "Add non duplicates",
                    Box::new(|ctx| {
                        ctx.command(move |client| {
                            client.add_to_playlist_multiple(&playlist_name, non_duplicate_songs)?;
                            Ok(())
                        });
                        Ok(())
                    }),
                ),
                ("Cancel", Box::new(|_ctx| Ok(()))),
            ],
        })
        .build()
}

/// Lets the user choose the playlist that these songs are removed from.
pub fn open_delete_modal(
    songs: impl FnOnce(&mut Client<'_>) -> Result<HashSet<String>> + Send + 'static,
    confirmation: bool,
    ctx: &Ctx,
) {
    ctx.query_then(
        move |client| {
            let songs = songs(client)?;
            let playlists = if songs.is_empty() {
                Vec::new()
            } else {
                playlist_names(client)?
            };
            Ok((songs, playlists))
        },
        move |ctx, (songs, playlists)| {
            if songs.is_empty() {
                status_warn!("No songs selected to delete");
                return Ok(());
            }
            modal!(
                ctx,
                create_delete_modal(songs, playlists, confirmation, ctx)
            );
            Ok(())
        },
    );
}

fn create_delete_modal<'a>(
    song_paths: HashSet<String>,
    playlists: Vec<String>,
    confirmation: bool,
    ctx: &Ctx,
) -> MenuModal<'a> {
    MenuModal::new(ctx)
        .list_section(ctx, move |mut sect| {
            for playlist in playlists {
                sect.add_choice(playlist);
            }
            sect.add_max_height(MAX_PLAYLIST_ROWS);
            sect.action(move |ctx, playlist| {
                delete_from_playlist_or_show_confirmation(
                    playlist,
                    |_| Ok(song_paths),
                    confirmation,
                    ctx,
                );
                Ok(())
            });
            Some(sect)
        })
        .list_section(ctx, |section| Some(section.item("Cancel", |_ctx| Ok(()))))
        .build()
}

pub(super) fn plural_songs(count: usize) -> String {
    if count == 1 {
        "1 song".to_owned()
    } else {
        format!("{count} songs")
    }
}

pub fn delete_from_playlist_or_show_confirmation(
    playlist_name: String,
    songs: impl FnOnce(&mut Client<'_>) -> Result<HashSet<String>> + Send + 'static,
    confirmation: bool,
    ctx: &Ctx,
) {
    let pl_name = playlist_name.clone();
    ctx.query_then(
        move |client| {
            let songs = songs(client)?;
            if songs.is_empty() {
                status_warn!("No songs selected to delete");
                return Ok(None);
            }
            match client.list_playlist_info(&pl_name, None) {
                Ok(present) => {
                    let present = present.into_iter().map(|song| song.file).collect_vec();
                    Ok(Some((songs, present)))
                }
                Err(MpdError::Mpd(MpdFailureResponse {
                    code: ErrorCode::NoExist,
                    ..
                })) => {
                    status_warn!("Cannot remove songs from playlist, playlist does not exist");
                    Ok(None)
                }
                Err(err) => Err(err.into()),
            }
        },
        move |ctx, found| {
            if let Some((songs, present)) = found {
                delete_songs(playlist_name, songs, &present, confirmation, ctx);
            }
            Ok(())
        },
    );
}

fn delete_songs(
    playlist_name: String,
    song_paths: HashSet<String>,
    songs_in_playlist: &[String],
    confirmation: bool,
    ctx: &Ctx,
) {
    let songs_to_remove = songs_in_playlist
        .iter()
        .filter(|song| song_paths.contains(*song))
        .count();

    if songs_to_remove == 0 {
        status_warn!("No matching songs found in playlist");
        return;
    }

    let confirmation_message = format!(
        "Remove {} from playlist \"{playlist_name}\"?",
        plural_songs(songs_to_remove)
    );

    let delete_songs = move |ctx: &Ctx| {
        ctx.command(move |client| {
            // The playlist may have changed while the user was asked, and only
            // positions identify the songs to delete.
            let songs = client.list_playlist_info(&playlist_name, None)?;
            let positions = songs
                .iter()
                .positions(|song| song_paths.contains(&song.file))
                .collect_vec();
            let songs_to_remove = positions.len();
            if songs_to_remove == 0 {
                status_warn!("No matching songs found in playlist");
                return Ok(());
            }
            client.send_start_cmd_list()?;
            for position in positions.into_iter().rev() {
                client
                    .send_delete_from_playlist(&playlist_name, &SingleOrRange::single(position))?;
            }
            client.send_execute_cmd_list()?;
            client.read_ok()?;
            status_info!(
                "Removed {} from playlist \"{playlist_name}\"",
                plural_songs(songs_to_remove)
            );
            Ok(())
        });
    };

    if confirmation {
        let modal = ConfirmModal::builder()
            .ctx(ctx)
            .message(vec![confirmation_message])
            .action(Action::Single {
                confirm_label: Some("Delete"),
                cancel_label: None,
                on_confirm: Box::new(|ctx| {
                    delete_songs(ctx);
                    Ok(())
                }),
            })
            .build();
        modal!(ctx, modal);
    } else {
        delete_songs(ctx);
    }
}
