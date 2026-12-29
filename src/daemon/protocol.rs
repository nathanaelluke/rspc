//! MPD protocol server for the shared queue.
mod commands;
mod connection;
mod extensions;
mod library;
mod playback;
mod playlists;
mod queue;
mod reply;
mod server;

use super::{
    command_error::CommandError,
    engine::{Change, Engine},
    gx,
};
use crate::{playback::Direction, spotify::CollectionEdit};
use anyhow::{Context, Result, ensure};
use commands::Command;
pub use connection::serve;
use queue::By;
use reply::fields;
#[cfg(test)]
pub use reply::song;
use server::TagTypes;

const MIN_BINARY_LIMIT: usize = 64;
const MAX_BINARY_LIMIT: usize = 8_400_896;

struct ClientState {
    binary_limit: usize,
    ignore_diacritics: bool,
    tags: TagTypes,
}

impl ClientState {
    fn new() -> Self {
        Self {
            binary_limit: super::local::DEFAULT_BINARY_LIMIT,
            ignore_diacritics: false,
            tags: TagTypes::ALL,
        }
    }

    async fn execute(&mut self, engine: &Engine, args: &[String]) -> Result<Vec<u8>> {
        let command = Command::parse(arg(args, 0)?)?;
        if matches!(command, Command::AlbumArt | Command::ReadPicture) {
            return library::artwork(engine, args, self.binary_limit).await;
        }
        self.execute_text(engine, command, args)
            .await
            .map(String::into_bytes)
    }

    async fn execute_text(
        &mut self,
        engine: &Engine,
        command: Command,
        args: &[String],
    ) -> Result<String> {
        match command {
            Command::AlbumArt | Command::ReadPicture => unreachable!("they send binary data"),
            Command::BinaryLimit => return self.set_binary_limit(args).map(|()| String::new()),
            Command::StringNormalization => return self.string_normalization(&args[1..]),
            Command::Find | Command::Search | Command::FindAdd | Command::SearchAdd => {
                return library::find(engine, command, args, self.ignore_diacritics, self.tags)
                    .await;
            }

            Command::Ping | Command::Password | Command::NoIdle => {}
            Command::NotCommands | Command::Channels | Command::UrlHandlers => {}
            Command::Commands => return Ok(fields("command: ", Command::NAMES)),
            Command::TagTypes => return self.tags.command(&args[1..]),
            Command::Config => return Ok("music_directory: /rspc\n".into()),
            Command::Outputs => return Ok(server::outputs(engine).await),
            Command::EnableOutput | Command::DisableOutput | Command::ToggleOutput => {
                server::set_output(engine, command, args).await?;
            }
            Command::Decoders => return server::decoders(engine).await,
            Command::ListPartitions | Command::GetPartitions => {
                return Ok("partition: default\n".into());
            }
            Command::Partition => {
                ensure!(arg(args, 1)? == "default", "rspc has only one partition");
            }
            Command::Shutdown | Command::Close | Command::Idle => {
                unreachable!("connection-level command is handled before execute_text")
            }

            Command::Status => return Ok(playback::status(engine).await),
            Command::CurrentSong => return Ok(playback::current_song(engine, self.tags).await),
            Command::GetVol => {
                return Ok(format!("volume: {}\n", engine.playback().await.volume));
            }
            Command::ClearError => engine.clear_error().await,
            Command::Play if args.len() == 1 || args.get(1).map(String::as_str) == Some("-1") => {
                engine.pause(Some(false)).await?
            }
            Command::Play => engine.play(arg(args, 1)?.parse()?).await?,
            Command::PlayId if args.len() == 1 || args.get(1).map(String::as_str) == Some("-1") => {
                engine.pause(Some(false)).await?
            }
            Command::PlayId => engine.play_id(arg(args, 1)?.parse()?).await?,
            Command::Pause => playback::pause(engine, args).await?,
            Command::Stop => engine.stop().await,
            Command::Next => engine.skip(Direction::Next).await?,
            Command::Previous => engine.skip(Direction::Previous).await?,
            Command::Seek => {
                let position = arg(args, 1)?.parse()?;
                let seconds = parse_seconds(arg(args, 2)?)?;
                engine.seek_position(position, seconds).await?;
            }
            Command::SeekId => {
                let id = arg(args, 1)?.parse()?;
                let seconds = parse_seconds(arg(args, 2)?)?;
                engine.seek_id(id, seconds).await?;
            }
            Command::SeekCur => {
                let time = arg(args, 1)?;
                let seconds = parse_seconds(time)?;
                let relative = time.starts_with(['+', '-']);
                let to = if relative { Change::By } else { Change::To };
                engine.seek(to(seconds)).await?;
            }
            Command::SetVol => {
                let volume: i64 = arg(args, 1)?.parse()?;
                ensure!(
                    (0..=100).contains(&volume),
                    CommandError::argument("volume out of range")
                );
                engine.volume(Change::To(volume)).await;
            }
            Command::Volume => engine.volume(Change::By(arg(args, 1)?.parse()?)).await,
            Command::Repeat | Command::Random | Command::Single | Command::Consume => {
                playback::set_mode(engine, command, arg(args, 1)?).await?;
            }
            Command::Crossfade => {
                let seconds: u32 = arg(args, 1)?.parse()?;
                engine.set_crossfade(u8::try_from(seconds).unwrap_or(u8::MAX));
            }

            Command::Stats => return Ok(queue::stats(engine).await),
            Command::PlaylistInfo | Command::PlaylistId => {
                return queue::songs(engine, command, args, self.tags).await;
            }
            Command::PlChanges | Command::PlChangesPosId => {
                return queue::changes(engine, command, args, self.tags).await;
            }
            Command::Add => {
                queue::add(engine, args).await?;
            }
            Command::AddId => return queue::add_id(engine, args).await,
            Command::Clear => engine.clear_queue().await,
            Command::Delete => queue::delete(engine, args, By::Position).await?,
            Command::DeleteId => queue::delete(engine, args, By::Id).await?,
            Command::Move => queue::move_songs(engine, args, By::Position).await?,
            Command::MoveId => queue::move_songs(engine, args, By::Id).await?,
            Command::Swap => queue::swap(engine, args, By::Position).await?,
            Command::SwapId => queue::swap(engine, args, By::Id).await?,
            Command::Shuffle => queue::shuffle(engine, args).await?,

            Command::List => return library::tags(engine, args).await,
            Command::LsInfo | Command::ListFiles | Command::ListAll | Command::ListAllInfo => {
                return library::browse(engine, command, args, self.tags).await;
            }
            Command::Update | Command::Rescan => {
                return library::update(engine, args).await;
            }

            Command::ListPlaylists => return playlists::names(engine).await,
            Command::ListPlaylist => {
                let tracks = engine.catalog.playlist_tracks(arg(args, 1)?).await?;
                let uris = tracks.iter().filter_map(|track| track.uri.as_ref());
                return Ok(fields("file: ", uris));
            }
            Command::ListPlaylistInfo => return playlists::songs(engine, args, self.tags).await,
            Command::Load => playlists::load(engine, args).await?,
            Command::PlaylistCreate => playlists::create(engine, args).await?,
            Command::Save => playlists::save(engine, args).await?,
            Command::PlaylistAdd
            | Command::PlaylistDelete
            | Command::PlaylistMove
            | Command::PlaylistClear
            | Command::Rename
            | Command::Rm => playlists::edit(engine, command, args).await?,

            Command::Identity => return Ok(extensions::identity(engine)),
            Command::Diagnostics => return Ok(engine.diagnostics().await),
            Command::AuthReload => engine.reload_auth().await,
            Command::ArtistAlbums => return extensions::artist_albums(engine, args).await,
            Command::SelectionInfo => return extensions::selection_info(engine, args).await,
            Command::LibraryAdd => {
                let (added, _) = extensions::edit_liked(engine, args, CollectionEdit::Add).await?;
                return Ok(format!("library_added: {added}\n"));
            }
            Command::LibraryRemove => {
                let edit = CollectionEdit::Remove;
                let (_, removed) = extensions::edit_liked(engine, args, edit).await?;
                return Ok(format!("library_removed: {removed}\n"));
            }
            Command::LibraryToggle => {
                let edit = CollectionEdit::Toggle;
                let (added, removed) = extensions::edit_liked(engine, args, edit).await?;
                return Ok(format!(
                    "library_added: {added}\nlibrary_removed: {removed}\n"
                ));
            }
            Command::LibraryItems => return extensions::library_items(engine, args).await,
            Command::LibraryUpdate => return extensions::update_saved(engine, args).await,
            Command::Gx => {
                engine.gx.request_map();
                return Ok(format!("gx: {}\n", engine.gx.session_json()));
            }
            Command::GxStars => return Ok(format!("gx_stars: {}\n", engine.gx.stars())),
            Command::GxSet => engine.gx.set(arg(args, 1)?, arg(args, 2)?)?,
            Command::GxAdd => {
                let count = args.get(1).map(|count| count.parse()).transpose()?;
                gx::Session::new(engine).add(count).await?;
            }
            Command::GxEndless => {
                let on = match arg(args, 1)? {
                    "1" => true,
                    "0" => false,
                    _ => return Err(CommandError::argument("expected 0 or 1").into()),
                };
                gx::Session::new(engine).set_endless(on).await;
            }
            Command::GxPlay => {
                let region = args.get(2).map_or("", String::as_str);
                gx::Session::new(engine)
                    .play_from(arg(args, 1)?, region)
                    .await?;
            }
            Command::GxReload => engine.gx.reload(),
        }
        Ok(String::new())
    }

    fn set_binary_limit(&mut self, args: &[String]) -> Result<()> {
        let [_, limit] = args else {
            return Err(CommandError::argument("expected one binary limit").into());
        };
        let limit = limit.parse::<usize>()?;
        ensure!(
            (MIN_BINARY_LIMIT..=MAX_BINARY_LIMIT).contains(&limit),
            CommandError::argument("binary limit out of range")
        );
        self.binary_limit = limit;
        Ok(())
    }

    /// Which differences between letters a search ignores.
    fn string_normalization(&mut self, args: &[String]) -> Result<String> {
        const NAME: &str = "strip_diacritics";
        let Some((action, names)) = args.split_first() else {
            let enabled = self.ignore_diacritics.then_some(NAME);
            return Ok(fields("stringnormalization: ", enabled));
        };
        let enable = match action.as_str() {
            "available" => return Ok(fields("stringnormalization: ", [NAME])),
            "all" | "enable" => true,
            "clear" | "disable" => false,
            _ => return Err(CommandError::argument("unknown sub command").into()),
        };
        if matches!(action.as_str(), "enable" | "disable")
            && (names.is_empty() || names.iter().any(|name| name != NAME))
        {
            return Err(CommandError::argument("unknown string normalization").into());
        }
        self.ignore_diacritics = enable;
        Ok(String::new())
    }
}

#[cfg(test)]
pub async fn execute(engine: &Engine, args: &[String]) -> Result<Vec<u8>> {
    ClientState::new().execute(engine, args).await
}

/// Split a command into its arguments, which can be quoted.
pub fn words(line: &str) -> Result<Vec<String>> {
    let mut result = Vec::new();
    let mut chars = line.trim().chars().peekable();
    while chars.peek().is_some() {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut token = String::new();
        let quote = if matches!(chars.peek(), Some('"') | Some('\'')) {
            chars.next()
        } else {
            None
        };
        let mut closed = quote.is_none();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                token.push(chars.next().context("truncated escape")?);
            } else if Some(ch) == quote {
                closed = true;
                break;
            } else if quote.is_none() && ch.is_whitespace() {
                break;
            } else {
                token.push(ch);
            }
        }
        ensure!(closed, "unterminated quoted argument");
        result.push(token);
    }
    Ok(result)
}
fn parse_seconds(text: &str) -> Result<f64> {
    let seconds: f64 = text.parse()?;
    ensure!(
        seconds.is_finite(),
        CommandError::argument("invalid seek time")
    );
    Ok(seconds)
}
fn arg(args: &[String], n: usize) -> Result<&str> {
    args.get(n)
        .map(String::as_str)
        .context(CommandError::argument("missing command argument"))
}
fn open_range(text: &str) -> Result<crate::daemon::catalog::PlaylistRange> {
    let parse_digits = |s: &str| -> Result<usize> {
        ensure!(
            !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
            CommandError::argument("invalid range")
        );
        Ok(s.parse()?)
    };
    if let Some((start, end)) = text.split_once(':') {
        Ok(crate::daemon::catalog::PlaylistRange {
            start: parse_digits(start)?,
            end: (!end.is_empty()).then(|| parse_digits(end)).transpose()?,
        })
    } else {
        let start = parse_digits(text)?;
        let end = start
            .checked_add(1)
            .context(CommandError::argument("queue position is too large"))?;
        Ok(crate::daemon::catalog::PlaylistRange {
            start,
            end: Some(end),
        })
    }
}
fn range(text: &str, len: usize) -> Result<(usize, usize)> {
    let range = open_range(text)?;
    let end = range.end.unwrap_or(len);
    ensure!(range.start <= end, CommandError::argument("invalid range"));
    Ok((range.start, end))
}

#[cfg(test)]
mod tests;
