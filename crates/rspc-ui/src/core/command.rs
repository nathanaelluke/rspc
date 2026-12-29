use std::{
    borrow::Cow,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use itertools::Itertools;

use crate::{
    config::{
        cli::{AddRandom, Command, Provider, StickerCmd},
        cli_config::CliConfig,
    },
    ctx::Ctx,
    mpd::{
        QueuePosition,
        client::Client,
        commands::{IdleEvent, State, Update, mpd_config::MpdConfig, volume::Bound},
        mpd_client::{AlbumArtOrder, Filter, MpdClient, MpdCommand, Tag, ValueChange},
        proto_client::ProtoClient,
        version::Version,
    },
    shared::{
        ext::duration::DurationExt,
        lrc::{LrcIndex, get_lrc_path},
        macros::status_error,
        mpd_client_ext::{MpdClientExt, QueuePlace},
        ytdlp::{self, YtDlp, YtDlpHost},
    },
};

/// A command that worked, but had nothing to show. The command line only tells
/// by its exit code. The TUI runs the same commands, so they must not exit.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct NoResult {
    message: &'static str,
    pub exit_code: i32,
}

impl NoResult {
    fn new(message: &'static str) -> Self {
        Self {
            message,
            exit_code: 1,
        }
    }
}

impl Command {
    pub fn execute(
        mut self,
        config: &CliConfig,
    ) -> Result<Box<dyn FnOnce(&mut Client<'_>) -> Result<()> + Send + 'static>> {
        match self {
            Command::Config { .. } => bail!("Cannot use config command here."),
            Command::Theme { .. } => bail!("Cannot use theme command here."),
            Command::Version => bail!("Cannot use version command here."),
            Command::DebugInfo => bail!("Cannot use debuginfo command here."),
            Command::Raw { .. } => bail!("Cannot use raw command here."),
            Command::Remote { .. } => bail!("Cannot use remote command here."),
            Command::AddRandom { tag, count } => Ok(Box::new(move |client| {
                match tag {
                    AddRandom::Song => {
                        client.add_random_songs(count)?;
                    }
                    AddRandom::Artist => {
                        client.add_random_tag(count, Tag::Artist)?;
                    }
                    AddRandom::Album => {
                        client.add_random_tag(count, Tag::Album)?;
                    }
                    AddRandom::AlbumArtist => {
                        client.add_random_tag(count, Tag::AlbumArtist)?;
                    }
                    AddRandom::Genre => {
                        client.add_random_tag(count, Tag::Genre)?;
                    }
                }
                Ok(())
            })),
            Command::Update { ref mut path, wait } | Command::Rescan { ref mut path, wait } => {
                let path = path.take();
                Ok(Box::new(move |client| {
                    let Update { job_id } = if matches!(self, Command::Update { .. }) {
                        client.update(path.as_deref())?
                    } else {
                        client.rescan(path.as_deref())?
                    };

                    if wait {
                        client.wait_for_update(job_id)?;
                    }
                    Ok(())
                }))
            }
            Command::LyricsIndex => {
                let lyrics_dir = config.lyrics_dir.clone();
                Ok(Box::new(|_| {
                    let Some(dir) = lyrics_dir else {
                        bail!("Lyrics dir is not configured");
                    };
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&LrcIndex::index(&PathBuf::from(dir)))?
                    );
                    Ok(())
                }))
            }
            Command::Queue => Ok(Box::new(|client| {
                let queue = client.playlist_info()?;
                let queue = queue.ok_or(NoResult::new("The queue is empty"))?;
                println!("{}", serde_json::ser::to_string(&queue)?);
                Ok(())
            })),
            Command::ListAll { files } => Ok(Box::new(|client| {
                let result = if files.is_empty() {
                    client.list_all(None)?
                } else {
                    client.send_start_cmd_list()?;
                    for file in files {
                        client.send_list_all(Some(&file))?;
                    }
                    client.send_execute_cmd_list()?;
                    client.read_response()?
                };

                result.into_files().for_each(|file| println!("{file}"));
                Ok(())
            })),
            Command::Play { position: None } => Ok(Box::new(|client| Ok(client.play()?))),
            Command::Play {
                position: Some(pos),
            } => Ok(Box::new(move |client| Ok(client.play_pos(pos)?))),
            Command::Pause => Ok(Box::new(|client| Ok(client.pause()?))),
            Command::TogglePause => Ok(Box::new(|client| {
                let status = client.get_status()?;
                if matches!(status.state, State::Play | State::Pause) {
                    client.pause_toggle()?;
                } else {
                    client.play()?;
                }
                Ok(())
            })),
            Command::Unpause => Ok(Box::new(|client| Ok(client.unpause()?))),
            Command::Stop => Ok(Box::new(|client| Ok(client.stop()?))),
            Command::Volume { value: Some(value) } => {
                Ok(Box::new(move |client| Ok(client.volume(value.parse()?)?)))
            }
            Command::Volume { value: None } => Ok(Box::new(|client| {
                println!("{}", client.get_status()?.volume.value());
                Ok(())
            })),
            Command::Next { keep_state } => Ok(Box::new(move |client| {
                let status = client.get_status()?;
                Ok(client.next_keep_state(keep_state, status.state)?)
            })),
            Command::Prev {
                rewind_to_start,
                keep_state,
            } => Ok(Box::new(move |client| {
                let status = client.get_status()?;
                match rewind_to_start {
                    Some(value) if status.elapsed.as_secs() >= value => {
                        client.seek_current(ValueChange::Set(0))?;
                    }
                    _ => {
                        client.prev_keep_state(keep_state, status.state)?;
                    }
                }
                Ok(())
            })),
            Command::Repeat { value } => {
                Ok(Box::new(move |client| Ok(client.repeat((value).into())?)))
            }
            Command::Random { value } => {
                Ok(Box::new(move |client| Ok(client.random((value).into())?)))
            }
            Command::Single { value } => {
                Ok(Box::new(move |client| Ok(client.single((value).into())?)))
            }
            Command::Consume { value } => {
                Ok(Box::new(move |client| Ok(client.consume((value).into())?)))
            }
            Command::ToggleRepeat => Ok(Box::new(move |client| {
                let status = client.get_status()?;
                Ok(client.repeat(!status.repeat)?)
            })),
            Command::ToggleRandom => Ok(Box::new(move |client| {
                let status = client.get_status()?;
                Ok(client.random(!status.random)?)
            })),
            Command::ToggleSingle { skip_oneshot } => Ok(Box::new(move |client| {
                let status = client.get_status()?;
                if skip_oneshot || client.version() < Version::new(0, 21, 0) {
                    client.single(status.single.cycle_skip_oneshot())?;
                } else {
                    client.single(status.single.cycle())?;
                }
                Ok(())
            })),
            Command::ToggleConsume { skip_oneshot } => Ok(Box::new(move |client| {
                let status = client.get_status()?;
                if skip_oneshot || client.version() < Version::new(0, 24, 0) {
                    client.consume(status.consume.cycle_skip_oneshot())?;
                } else {
                    client.consume(status.consume.cycle())?;
                }
                Ok(())
            })),
            Command::Seek { value } => Ok(Box::new(move |client| {
                Ok(client.seek_current(value.parse()?)?)
            })),
            Command::Clear => Ok(Box::new(|client| Ok(client.clear()?))),
            Command::Add {
                mut files,
                skip_ext_check,
                position,
            } if files.iter().any(|path| path.is_absolute()) => Ok(Box::new(move |client| {
                let Some(MpdConfig {
                    music_directory, ..
                }) = client.config()
                else {
                    status_error!("Cannot add absolute path without socket connection to MPD");
                    return Ok(());
                };

                let dir = PathBuf::from(music_directory);

                if !skip_ext_check {
                    let supported_extensions = client
                        .decoders()?
                        .into_iter()
                        .flat_map(|decoder| decoder.suffixes)
                        .collect_vec();

                    files.retain(|path| {
                        path.as_os_str() == "/"
                            || path.extension().is_some_and(|ext| {
                                supported_extensions
                                    .iter()
                                    .any(|supported_ext| ext == supported_ext.as_str())
                            })
                    });
                }

                if position.is_some_and(QueuePosition::reverses_additions) {
                    files.reverse();
                }
                for file in files {
                    client.add(&relative_uri(&file, &dir), position)?;
                }

                Ok(())
            })),
            Command::Add {
                mut files,
                position,
                ..
            } => Ok(Box::new(move |client| {
                if position.is_some_and(QueuePosition::reverses_additions) {
                    files.reverse();
                }
                for file in files {
                    client.add(&file.to_string_lossy(), position)?;
                }

                Ok(())
            })),
            Command::AddYt { url, position } => {
                let config = config.clone();
                Ok(Box::new(move |client| {
                    download_and_add(client, &config, &url, position)
                }))
            }
            Command::SearchYt {
                query,
                provider,
                interactive,
                limit,
                position,
            } => {
                let kind: YtDlpHost = provider.into();
                let chosen_url = if interactive {
                    ytdlp::search_pick_cli(kind, query.trim(), limit)?
                } else {
                    YtDlp::search(kind, query.trim(), 1)?
                        .into_iter()
                        .next()
                        .with_context(|| format!("No results found for query '{query}'"))?
                        .url
                };

                let config = config.clone();
                Ok(Box::new(move |client| {
                    download_and_add(client, &config, &chosen_url, position)
                }))
            }
            Command::Save { name } => Ok(Box::new(move |client| {
                client.save_queue_as_playlist(&name, None)?;
                Ok(())
            })),
            Command::Load { names } => Ok(Box::new(|client| {
                client.send_start_cmd_list()?;
                for name in names {
                    client.send_load_playlist(&name, None)?;
                }
                client.send_execute_cmd_list()?;
                client.read_ok()?;
                Ok(())
            })),
            Command::Decoders => Ok(Box::new(|client| {
                println!("{}", serde_json::ser::to_string(&client.decoders()?)?);
                Ok(())
            })),
            Command::Outputs => Ok(Box::new(|client| {
                println!("{}", serde_json::ser::to_string(&client.outputs()?)?);
                Ok(())
            })),
            Command::ToggleOutput { id } => {
                Ok(Box::new(move |client| Ok(client.toggle_output(id)?)))
            }
            Command::EnableOutput { id } => {
                Ok(Box::new(move |client| Ok(client.enable_output(id)?)))
            }
            Command::DisableOutput { id } => {
                Ok(Box::new(move |client| Ok(client.disable_output(id)?)))
            }
            Command::Status => Ok(Box::new(|client| {
                println!("{}", serde_json::ser::to_string(&client.get_status()?)?);
                Ok(())
            })),
            Command::Song { path: Some(paths) } if paths.len() == 1 => {
                Ok(Box::new(move |client| {
                    let path = &paths[0];
                    if let Some(song) = client.find_one(&[Filter::new(Tag::File, path.as_str())])? {
                        println!("{}", serde_json::ser::to_string(&song)?);
                        Ok(())
                    } else {
                        println!("Song with path '{path}' not found.");
                        Err(NoResult::new("Song not found").into())
                    }
                }))
            }
            Command::Song { path: Some(paths) } => Ok(Box::new(move |client| {
                let mut songs = Vec::new();
                for path in &paths {
                    if let Some(song) = client.find_one(&[Filter::new(Tag::File, path.as_str())])? {
                        songs.push(song);
                    } else {
                        println!("Song with path '{path}' not found.");
                        return Err(NoResult::new("Song not found").into());
                    }
                }
                println!("{}", serde_json::ser::to_string(&songs)?);
                Ok(())
            })),
            Command::Song { path: None } => Ok(Box::new(|client| {
                let song = client
                    .get_current_song()?
                    .ok_or(NoResult::new("No song is playing"))?;
                println!("{}", serde_json::ser::to_string(&song)?);
                Ok(())
            })),
            Command::Mount { name, path } => {
                Ok(Box::new(move |client| Ok(client.mount(&name, &path)?)))
            }
            Command::Unmount { name } => Ok(Box::new(move |client| Ok(client.unmount(&name)?))),
            Command::ListMounts => Ok(Box::new(|client| {
                println!("{}", serde_json::ser::to_string(&client.list_mounts()?)?);
                Ok(())
            })),
            Command::ListPartitions => Ok(Box::new(|client| {
                println!(
                    "{}",
                    serde_json::ser::to_string(&client.list_partitions()?.0)?
                );
                Ok(())
            })),
            Command::AlbumArt { output } => Ok(Box::new(move |client| {
                let song = client.get_current_song()?.ok_or(NoResult {
                    message: "No song is playing",
                    exit_code: 3,
                })?;
                let album_art = client
                    .find_album_art(&song.file, AlbumArtOrder::EmbeddedFirst)?
                    .ok_or(NoResult {
                        message: "No album art found",
                        exit_code: 2,
                    })?;

                if output == "-" {
                    let mut stdout = std::io::stdout();
                    stdout.write_all(&album_art)?;
                    stdout.flush()?;
                } else {
                    std::fs::write(output, &album_art)?;
                }
                Ok(())
            })),
            Command::Sticker { .. } => Ok(Box::new(move |client| {
                if client.is_rspc() {
                    anyhow::bail!(
                        "Stickers are only available when connected directly to MPD (use `rspc --local`)."
                    );
                }
                match self {
                    Command::Sticker {
                        cmd: StickerCmd::Set { uri, key, value },
                    } => {
                        client.set_sticker(&uri, &key, &value)?;
                    }
                    Command::Sticker {
                        cmd: StickerCmd::Get { uri, key },
                    } => {
                        let sticker = client
                            .sticker(&uri, &key)?
                            .ok_or(NoResult::new("Sticker not found"))?;
                        println!("{}", serde_json::ser::to_string(&sticker)?);
                    }
                    Command::Sticker {
                        cmd: StickerCmd::Delete { uri, key },
                    } => {
                        client.delete_sticker(&uri, &key)?;
                    }
                    Command::Sticker {
                        cmd: StickerCmd::DeleteAll { uri },
                    } => {
                        client.delete_all_stickers(&uri)?;
                    }
                    Command::Sticker {
                        cmd: StickerCmd::List { uri },
                    } => {
                        let stickers = client.list_stickers(&uri)?;
                        println!("{}", serde_json::ser::to_string(&stickers)?);
                    }
                    Command::Sticker {
                        cmd: StickerCmd::Find { uri, key },
                    } => {
                        let stickers = client.find_stickers(&uri, &key, None)?;
                        println!("{}", serde_json::ser::to_string(&stickers)?);
                    }
                    _ => unreachable!(),
                }
                Ok(())
            })),
            Command::SendMessage { channel, content } => Ok(Box::new(move |client| {
                if client.is_rspc() {
                    anyhow::bail!(
                        "MPD channels are only available when connected directly to MPD (use `rspc --local`)."
                    );
                }
                client.send_message(&channel, &content)?;
                Ok(())
            })),
        }
    }
}

/// Songs below the music directory are known by their path in it.
fn relative_uri<'a>(file: &'a Path, music_directory: &Path) -> Cow<'a, str> {
    file.strip_prefix(music_directory)
        .unwrap_or(file)
        .to_string_lossy()
}

impl From<Provider> for YtDlpHost {
    fn from(p: Provider) -> Self {
        match p {
            Provider::Youtube => YtDlpHost::Youtube,
            Provider::Soundcloud => YtDlpHost::Soundcloud,
            Provider::Nicovideo => YtDlpHost::NicoVideo,
        }
    }
}

pub fn run_external_blocking<'a, E>(command: &[String], envs: E) -> Result<()>
where
    E: IntoIterator<Item = (&'a str, &'a str)> + std::fmt::Debug,
{
    let [cmd, args @ ..] = command else {
        bail!("Invalid command: {command:?}");
    };

    let mut cmd = std::process::Command::new(cmd);
    cmd.args(args);

    for (key, val) in envs {
        cmd.env(key, val);
    }

    log::debug!(command:?; "Running external command");
    log::trace!(command:?, envs:? = cmd.get_envs(); "Running external command");

    let out = cmd
        .output()
        .context("Unexpected error when executing external command")?;

    if !out.status.success() {
        bail!(
            "External command failed: exit code: '{}', stdout: '{}', stderr: '{}'",
            out.status
                .code()
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    Ok(())
}

/// Always leaves idle again, since the TUI goes on using the same connection.
fn download_and_add(
    client: &mut Client<'_>,
    config: &CliConfig,
    url: &str,
    position: Option<QueuePosition>,
) -> Result<()> {
    let place = QueuePlace::from(position);
    // Nothing is subscribed to any channel, so this idles until it is ended.
    client.enter_idle(Some(IdleEvent::Message))?;
    let mut idling = true;
    let downloaded = ytdlp::init_and_download(config, url, |path| {
        idling = false;
        client.noidle()?;
        let added = client.add_downloaded_file_to_queue(path, config.cache_dir.as_deref(), &place);
        client.enter_idle(Some(IdleEvent::Message))?;
        idling = true;
        added.context("Failed to add downloaded file to queue")
    });
    if idling {
        let end = client.noidle();
        downloaded?;
        end?;
        Ok(())
    } else {
        downloaded
    }
}

pub fn run_external<K: Into<String>, V: Into<String>>(
    command: Arc<Vec<String>>,
    envs: Vec<(K, V)>,
) {
    let envs = envs
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect_vec();

    std::thread::spawn(move || {
        if let Err(err) = run_external_blocking(
            command.as_slice(),
            envs.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        ) {
            status_error!("{err:#}");
        }
    });
}

pub fn create_env<'a>(
    ctx: &Ctx,
    selected_songs_paths: impl IntoIterator<Item = &'a str>,
) -> Vec<(String, String)> {
    let mut result = Vec::new();

    if let Some((_, current)) = ctx.find_current_song_in_queue() {
        result.push(("CURRENT_SONG".to_owned(), current.file.clone()));
        result.extend(
            current
                .metadata
                .iter()
                .map(|(k, v)| (k.to_ascii_uppercase(), v.last().to_owned())),
        );
        let lrc_path = ctx
            .config
            .lyrics_dir
            .as_ref()
            .and_then(|dir| get_lrc_path(dir, &current.file).ok())
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        let lrc = ctx.find_lrc().ok().flatten();
        let duration = current.duration.map_or_else(String::new, |d| d.to_string());
        result.push(("DURATION".to_owned(), duration));
        result.push(("HAS_LRC".to_owned(), lrc.is_some().to_string()));
        result.push(("LRC_FILE".to_owned(), lrc_path));
        result.push(("FILE".to_owned(), current.file.clone()));
    }
    result.push(("PID".to_owned(), std::process::id().to_string()));

    let songs = selected_songs_paths.into_iter().join("\n");
    if !songs.is_empty() {
        result.push(("SELECTED_SONGS".to_owned(), songs));
    }
    result.push(("VERSION".to_owned(), env!("CARGO_PKG_VERSION").to_string()));

    result.push(("STATE".to_owned(), ctx.status.state.to_string()));

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_music_directory_itself_is_cut_from_a_path() {
        let music = Path::new("/music");
        for (file, uri) in [
            ("/music/a.flac", "a.flac"),
            ("/music/album/", "album"),
            ("/music/music/a.flac", "music/a.flac"),
            ("/musical/a.flac", "/musical/a.flac"),
            ("/", "/"),
        ] {
            assert_eq!(relative_uri(Path::new(file), music), uri);
            assert_eq!(
                relative_uri(Path::new(file), Path::new("/music/")),
                uri,
                "a trailing slash changes nothing"
            );
        }
    }
}
