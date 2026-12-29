use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::Context;

use crate::{
    config::keys::actions::{AddOpts, AutoplayKind, Position},
    ctx::Ctx,
    mpd::{
        QueuePosition,
        commands::{IdleEvent, State, outputs::Outputs, stickers::Stickers},
        errors::{ErrorCode, MpdError, MpdFailureResponse},
        mpd_client::{Filter, FilterKind, MpdClient, MpdCommand, SingleOrRange, Tag},
        proto_client::ProtoClient,
        version::Version,
    },
    shared::macros::{status_info, status_warn},
};

pub trait MpdClientExt {
    fn resolve_and_enqueue(
        ctx: &Ctx,
        items: Vec<Enqueue>,
        position: Position,
        autoplay: AutoplayKind,
        current_song_idx: Option<usize>,
        hovered_song_idx: Option<usize>,
    ) {
        let opts = AddOpts {
            autoplay,
            position,
            all: false,
        };
        let replace = matches!(position, Position::Replace);
        let (autoplay_idx, position) = match opts.autoplay_idx_and_queue_position(
            &ctx.queue,
            current_song_idx,
            hovered_song_idx,
        ) {
            Ok(v) => v,
            Err(err) => {
                status_warn!("{}", err);
                return;
            }
        };

        ctx.command(move |client| {
            client.enqueue_multiple(items, autoplay_idx, position, replace)?;
            Ok(())
        });
    }
    fn play_position_safe(&mut self, queue_len: usize) -> Result<(), MpdError>;
    fn enqueue_multiple(
        &mut self,
        items: Vec<Enqueue>,
        autoplay_idx: Option<usize>,
        position: Option<QueuePosition>,
        replace: bool,
    ) -> Result<(), MpdError>;
    fn delete_multiple(&mut self, items: Vec<MpdDelete>) -> Result<(), MpdError>;
    fn add_to_playlist_multiple(
        &mut self,
        playlist_name: &str,
        song_paths: Vec<String>,
    ) -> Result<(), MpdError>;
    fn list_partitioned_outputs(
        &mut self,
        current_partition: &str,
    ) -> Result<Vec<PartitionedOutput>, MpdError>;
    fn create_playlist(&mut self, name: &str, items: Vec<String>) -> Result<(), MpdError>;
    fn next_keep_state(&mut self, keep: bool, state: State) -> Result<(), MpdError>;
    fn prev_keep_state(&mut self, keep: bool, state: State) -> Result<(), MpdError>;
    fn fetch_song_stickers(
        &mut self,
        song_uris: Vec<String>,
    ) -> Result<HashMap<String, HashMap<String, String>>, MpdError>;
    fn set_sticker_multiple(
        &mut self,
        key: &str,
        value: String,
        items: Vec<Enqueue>,
    ) -> Result<(), MpdError>;
    fn delete_sticker_multiple(&mut self, key: &str, items: Vec<Enqueue>) -> Result<(), MpdError>;
    /// Returns once the update with the given ID, or a later one, is over.
    fn wait_for_update(&mut self, job_id: u32) -> Result<(), MpdError>;
    fn add_downloaded_file_to_queue(
        &mut self,
        path: PathBuf,
        cache_dir: Option<&Path>,
        place: &QueuePlace,
    ) -> Result<(), MpdError>;
}

/// Where downloads go in the queue. The songs of one playlist share it, so each
/// follows the one before, even if the player has moved on in the meantime.
#[derive(Debug, Clone, Default)]
pub struct QueuePlace {
    position: Option<QueuePosition>,
    /// The id of the last song that was added here.
    last: Arc<Mutex<Option<u32>>>,
}

impl From<Option<QueuePosition>> for QueuePlace {
    fn from(position: Option<QueuePosition>) -> Self {
        Self {
            position,
            last: Arc::default(),
        }
    }
}

impl QueuePlace {
    fn add(&self, client: &mut impl MpdClient, uri: &str) -> Result<(), MpdError> {
        let Some(position) = self.position else {
            return client.add(uri, None);
        };
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let after = match *last {
            Some(id) => (client.playlist_info()?.unwrap_or_default().iter())
                .position(|song| song.id == id)
                .map(|index| QueuePosition::Absolute(index + 1)),
            None => None,
        };
        *last = Some(client.add_id(uri, after.unwrap_or(position))?.id);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum MpdDelete {
    SongInPlaylist {
        playlist: Arc<str>,
        range: SingleOrRange,
    },
    Playlist {
        name: String,
    },
}

#[derive(Debug, Clone)]
pub enum Enqueue {
    File {
        path: String,
    },
    Playlist {
        name: String,
    },
    Find {
        filter: Vec<(Tag, FilterKind, String)>,
    },
}

fn validate_playlist_songs(name: &str, items: &[String]) -> Result<(), MpdError> {
    if name.starts_with("Local Playlists/") {
        if items.iter().any(|uri| uri.starts_with("spotify:")) {
            return Err(MpdError::Generic(
                "Local playlists cannot contain Spotify songs".into(),
            ));
        }
    } else if items.iter().any(|uri| !uri.starts_with("spotify:track:")) {
        return Err(MpdError::Generic(
            "Spotify playlists can only contain Spotify tracks".into(),
        ));
    }
    Ok(())
}

impl<T: MpdClient + MpdCommand + ProtoClient> MpdClientExt for T {
    fn play_position_safe(&mut self, queue_len: usize) -> Result<(), MpdError> {
        match self.play_pos(queue_len) {
            Err(MpdError::Mpd(MpdFailureResponse {
                code: ErrorCode::Argument,
                ..
            })) => {
                // This can happen when multiple clients modify the queue at the
                // same time. But a more robust solution would require refetching
                // the whole queue and searching for the added song. This should
                // be good enough.
                log::warn!("Failed to autoplay song");
                Ok(())
            }
            result => result,
        }
    }

    fn enqueue_multiple(
        &mut self,
        mut items: Vec<Enqueue>,
        autoplay_idx: Option<usize>,
        position: Option<QueuePosition>,
        replace: bool,
    ) -> Result<(), MpdError> {
        self.with_catalog_timeout(|client| {
            if items.is_empty() {
                return Ok(());
            }
            if position.is_some_and(QueuePosition::reverses_additions) {
                items.reverse();
            }

            client.send_start_cmd_list()?;
            if replace {
                client.send_clear()?;
            }

            let items_len = items.len();
            for item in items {
                match item {
                    Enqueue::File { path } => client.send_add(&path, position),
                    Enqueue::Playlist { name } => client.send_load_playlist(&name, position),
                    Enqueue::Find { filter } => client.send_find_add(&to_filters(filter), position),
                }?;
            }
            client.send_execute_cmd_list()?;
            client.read_ok()?;
            if items_len == 1 {
                status_info!("Added 1 item to the queue");
            } else {
                status_info!("Added {items_len} items to the queue");
            }

            if let Some(autoplay_idx) = autoplay_idx {
                client.play_position_safe(autoplay_idx)?;
            }

            Ok(())
        })
    }

    fn delete_multiple(&mut self, items: Vec<MpdDelete>) -> Result<(), MpdError> {
        let items_len = items.len();
        if items_len == 0 {
            return Ok(());
        }

        self.send_start_cmd_list()?;
        for item in items.into_iter().rev() {
            match item {
                MpdDelete::SongInPlaylist { playlist, range } => {
                    self.send_delete_from_playlist(&playlist, &range)?;
                }
                MpdDelete::Playlist { name } => {
                    self.send_delete_playlist(&name)?;
                }
            }
        }
        self.send_execute_cmd_list()?;
        self.read_ok()?;

        if items_len == 1 {
            status_info!("Deleted 1 item");
        } else {
            status_info!("Deleted {} items", items_len);
        }

        Ok(())
    }

    fn add_to_playlist_multiple(
        &mut self,
        playlist_name: &str,
        song_paths: Vec<String>,
    ) -> Result<(), MpdError> {
        let items_len = song_paths.len();
        if items_len == 0 {
            return Ok(());
        }

        if self.is_rspc() {
            validate_playlist_songs(playlist_name, &song_paths)?;
        }
        self.send_start_cmd_list()?;
        for path in song_paths {
            self.send_add_to_playlist(playlist_name, &path)?;
        }
        self.send_execute_cmd_list()?;
        self.read_ok()?;

        if items_len == 1 {
            status_info!("Added 1 song to playlist {}", playlist_name);
        } else {
            status_info!("Added {} songs to playlist {}", items_len, playlist_name);
        }

        Ok(())
    }

    fn list_partitioned_outputs(
        &mut self,
        current_partition: &str,
    ) -> Result<Vec<PartitionedOutput>, MpdError> {
        let mut outputs = if current_partition == "default" {
            self.outputs()?
                .0
                .into_iter()
                .map(|output| PartitionedOutput {
                    id: output.id,
                    name: output.name,
                    enabled: output.enabled && output.plugin != "dummy",
                    kind: if output.plugin == "dummy" {
                        PartitionedOutputKind::OtherPartition
                    } else {
                        PartitionedOutputKind::CurrentPartition
                    },
                    plugin: output.plugin,
                })
                .collect::<Vec<_>>()
        } else {
            // MPD lists all outputs only on the default partition so we have to
            // switch to it, list the outputs and then switch back. We also have to
            // list outputs on the current partition to find out which output is
            // actually enabled on the current partition.
            self.send_start_cmd_list_ok()?;
            self.send_switch_to_partition("default")?;
            self.send_outputs()?;
            self.send_switch_to_partition(current_partition)?;
            self.send_outputs()?;
            self.send_execute_cmd_list()?;

            self.read_ok()?; // switch to default
            let all_outputs = self.read_response::<Outputs>()?.0;
            self.read_ok()?; // switch to current
            let mut current_outputs = self.read_response::<Outputs>()?.0;
            self.read_ok()?; // OK for the whole command list

            let mut result = Vec::with_capacity(all_outputs.len());
            for output in all_outputs {
                if let Some(current) = current_outputs
                    .iter_mut()
                    .find(|o| o.name == output.name && o.plugin != "dummy")
                {
                    result.push(PartitionedOutput {
                        id: current.id,
                        name: std::mem::take(&mut current.name),
                        enabled: current.enabled,
                        plugin: std::mem::take(&mut current.plugin),
                        kind: PartitionedOutputKind::CurrentPartition,
                    });
                } else {
                    result.push(PartitionedOutput {
                        id: output.id,
                        name: output.name,
                        enabled: false,
                        plugin: output.plugin,
                        kind: PartitionedOutputKind::OtherPartition,
                    });
                }
            }

            result
        };

        // MPD 0.25 shows outputs of other partitions like disabled ones of this
        // partition. Disabling again changes nothing, but it is refused for an
        // output that belongs elsewhere.
        if self.version() >= Version::new(0, 25, 0) {
            for output in outputs.iter_mut().filter(|output| {
                !output.enabled && output.kind == PartitionedOutputKind::CurrentPartition
            }) {
                match self.disable_output(output.id) {
                    Err(MpdError::Mpd(error)) if error.is_no_exist() => {
                        output.kind = PartitionedOutputKind::OtherPartition;
                    }
                    Err(MpdError::Mpd(error)) => {
                        log::warn!(error:?; "Cannot tell whether an output is on this partition");
                    }
                    result => result?,
                }
            }
        }
        Ok(outputs)
    }

    fn create_playlist(&mut self, name: &str, items: Vec<String>) -> Result<(), MpdError> {
        if items.is_empty() {
            return Ok(());
        }
        if self.is_rspc() {
            validate_playlist_songs(name, &items)?;
            self.create_rspc_playlist(name, &items)?;
        } else {
            // Plain MPD has no command to create a playlist from a selection.
            self.send_start_cmd_list()?;
            self.send_save_queue_as_playlist(name, None)?;
            self.send_clear_playlist(name)?;
            for item in &items {
                self.send_add_to_playlist(name, item)?;
            }
            self.send_execute_cmd_list()?;
            self.read_ok()?;
        }

        status_info!("Created playlist {name} with {} items", items.len());

        Ok(())
    }

    fn next_keep_state(&mut self, keep: bool, state: State) -> Result<(), MpdError> {
        if !keep {
            return self.next();
        }

        match state {
            State::Play => self.next(),
            State::Stop => Ok(()),
            State::Pause => {
                self.send_start_cmd_list()?;
                self.send_next()?;
                self.send_pause()?;
                self.send_execute_cmd_list()?;
                self.read_ok()
            }
        }
    }

    fn prev_keep_state(&mut self, keep: bool, state: State) -> Result<(), MpdError> {
        if !keep {
            return self.prev();
        }

        match state {
            State::Play => self.prev(),
            State::Stop => Ok(()),
            State::Pause => {
                self.send_start_cmd_list()?;
                self.send_prev()?;
                self.send_pause()?;
                self.send_execute_cmd_list()?;
                self.read_ok()
            }
        }
    }

    fn fetch_song_stickers(
        &mut self,
        song_uris: Vec<String>,
    ) -> Result<HashMap<String, HashMap<String, String>>, MpdError> {
        let mut result = HashMap::with_capacity(song_uris.len());
        let mut remaining = song_uris.into_iter();
        // MPD stops the list at the first song that it does not know. The songs
        // after it need a new one.
        'lists: while !remaining.as_slice().is_empty() {
            self.send_start_cmd_list_ok()?;
            for uri in remaining.as_slice() {
                self.send_list_stickers(uri)?;
            }
            self.send_execute_cmd_list()?;

            for uri in remaining.by_ref() {
                match self.read_response::<Stickers>() {
                    Ok(stickers) => {
                        result.insert(uri, stickers.0);
                    }
                    Err(MpdError::Mpd(error)) => {
                        log::warn!(error:?, file = uri.as_str(); "Cannot list the stickers of a song");
                        result.insert(uri, HashMap::new());
                        continue 'lists;
                    }
                    Err(error) => return Err(error),
                }
            }
            self.read_ok()?; // OK for the whole command list
        }
        log::debug!(count = result.len(); "Fetched stickers for songs");
        Ok(result)
    }

    fn set_sticker_multiple(
        &mut self,
        key: &str,
        value: String,
        items: Vec<Enqueue>,
    ) -> Result<(), MpdError> {
        let uris = song_uris(self, items)?;

        self.send_start_cmd_list()?;
        for uri in uris {
            self.send_set_sticker(&uri, key, &value)?;
        }
        self.send_execute_cmd_list()?;
        self.read_ok()
    }

    fn delete_sticker_multiple(&mut self, key: &str, items: Vec<Enqueue>) -> Result<(), MpdError> {
        for uri in song_uris(self, items)? {
            match self.delete_sticker(&uri, key) {
                Err(MpdError::Mpd(error)) if error.is_no_exist() => {}
                result => result?,
            }
        }

        Ok(())
    }

    fn wait_for_update(&mut self, job_id: u32) -> Result<(), MpdError> {
        loop {
            log::trace!(job_id; "Waiting for an update event");
            self.idle(Some(IdleEvent::Update))?;
            if self
                .get_status()?
                .updating_db
                .is_none_or(|current_id| current_id > job_id)
            {
                return Ok(());
            }
        }
    }

    fn add_downloaded_file_to_queue(
        &mut self,
        path: PathBuf,
        cache_dir: Option<&Path>,
        place: &QueuePlace,
    ) -> Result<(), MpdError> {
        let uri = path
            .to_str()
            .with_context(|| format!("Path '{}' is not valid UTF-8", path.display()))?;
        let err = match place.add(self, uri) {
            Err(MpdError::Mpd(err)) if err.is_no_exist() => err,
            result => return result,
        };

        let Some(cache_dir) = cache_dir else {
            // This should not happen, the download should only happen when
            // cache_dir is defined in the first place.
            log::error!(err:?; "MPD reported error when adding files from yt-dlp cache dir, but cache_dir is not configured");
            return Err(MpdError::Mpd(err));
        };
        let Some(cfg) = self.config() else {
            // This should not happen either, music_directory is required for
            // MPD to work and rspc needs socket connection to use yt-dlp so it
            // should always have permission to access the config.
            log::error!(err:?; "MPD reported error when adding files from yt-dlp cache dir, but cannot get music_directory from MPD");
            return Err(MpdError::Mpd(err));
        };
        let music_directory = &cfg.music_directory;

        log::warn!(cache_dir:?, music_directory:?; "MPD reported noexist error when adding files from yt-dlp cache dir. Will try again after issuing database update.");

        let Ok(update_dir) = cache_dir.strip_prefix(music_directory) else {
            // The cache_dir is not inside the music_directory so there is no
            // reason to try to issue update to mpd.
            return Err(MpdError::Mpd(err));
        };
        let update_dir = update_dir
            .to_str() // MPD protocol is always utf-8, this should be safe
            .context("update dir is not valid utf-8")?;

        log::trace!("Issuing database update");
        let job_id = self.update(Some(update_dir))?.job_id;
        self.wait_for_update(job_id)?;

        log::debug!("Trying to add the downloaded files again");
        place.add(self, uri)
    }
}

fn song_uris(client: &mut impl MpdClient, items: Vec<Enqueue>) -> Result<Vec<String>, MpdError> {
    let mut uris = Vec::new();
    for item in items {
        match item {
            Enqueue::File { path } if path.starts_with("rspc://artist-album/") => {
                uris.extend(client.lsinfo(Some(&path))?.into_files());
            }
            Enqueue::File { path } => uris.push(path),
            Enqueue::Playlist { name } => uris.extend(client.list_playlist(&name)?),
            Enqueue::Find { filter } => {
                let songs = client.find(&to_filters(filter))?;
                uris.extend(songs.into_iter().map(|song| song.file));
            }
        }
    }
    Ok(uris)
}

fn to_filters(filter: Vec<(Tag, FilterKind, String)>) -> Vec<Filter<'static>> {
    filter
        .into_iter()
        .map(|(tag, kind, value)| Filter::new_with_kind(tag, value, kind))
        .collect()
}

/// Output where ID is only defined when the output is on the current
/// partition.
#[derive(Debug)]
pub struct PartitionedOutput {
    pub id: u32,
    pub name: String,
    pub enabled: bool,
    pub plugin: String,
    pub kind: PartitionedOutputKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionedOutputKind {
    OtherPartition,
    CurrentPartition,
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use rstest::{fixture, rstest};

    use crate::{
        config::keys::actions::{AddOpts, AutoplayKind, Position},
        ctx::Ctx,
        mpd::{QueuePosition, commands::Song},
        tests::fixtures::ctx,
    };

    mod enqueue_multiple {
        use std::collections::HashMap;

        use super::*;

        #[fixture]
        fn ctx_with_queue(mut ctx: Ctx) -> Ctx {
            let albums = ["a", "b", "b", "b", "c", "c", "d", "e", "e", "f"];
            for i in 0..10 {
                ctx.queue.push(Song {
                    id: i,
                    file: format!("song{i}"),
                    metadata: HashMap::from([(
                        "album".to_owned(),
                        albums[i as usize].to_owned().into(),
                    )]),
                    ..Default::default()
                });
            }
            ctx
        }

        #[rstest]
        #[rustfmt::skip]
        #[case(Position::AfterCurrentAlbum, Some(4), None, AutoplayKind::First, Some(QueuePosition::Absolute(6)), Some(6))]
        #[case(Position::AfterCurrentAlbum, Some(4), Some(1), AutoplayKind::Hovered, Some(QueuePosition::Absolute(6)), Some(7))]
        #[case(Position::AfterCurrentAlbum, Some(4), Some(1), AutoplayKind::None, Some(QueuePosition::Absolute(6)), None)]
        #[case(Position::AfterCurrentAlbum, Some(9), None, AutoplayKind::First, Some(QueuePosition::Absolute(10)), Some(10))]
        #[case(Position::BeforeCurrentAlbum, Some(5), None, AutoplayKind::First, Some(QueuePosition::Absolute(4)), Some(4))]
        #[case(Position::BeforeCurrentAlbum, Some(5), Some(1), AutoplayKind::Hovered, Some(QueuePosition::Absolute(4)), Some(5))]
        #[case(Position::BeforeCurrentAlbum, Some(5), Some(1), AutoplayKind::None, Some(QueuePosition::Absolute(4)), None)]
        #[case(Position::AfterCurrentSong, Some(5), None, AutoplayKind::First, Some(QueuePosition::RelativeAdd(0)), Some(6))]
        #[case(Position::AfterCurrentSong, Some(5), Some(1), AutoplayKind::Hovered, Some(QueuePosition::RelativeAdd(0)), Some(7))]
        #[case(Position::AfterCurrentSong, Some(5), Some(1), AutoplayKind::None, Some(QueuePosition::RelativeAdd(0)), None)]
        #[case(Position::StartOfQueue, Some(5), None, AutoplayKind::First, Some(QueuePosition::Absolute(0)), Some(0))]
        #[case(Position::StartOfQueue, Some(5), Some(1), AutoplayKind::Hovered, Some(QueuePosition::Absolute(0)), Some(1))]
        #[case(Position::StartOfQueue, Some(5), Some(1), AutoplayKind::None, Some(QueuePosition::Absolute(0)), None)]
        #[case(Position::Replace, Some(5), Some(1), AutoplayKind::First, None, Some(0))]
        #[case(Position::Replace, Some(5), Some(1), AutoplayKind::Hovered, None, Some(1))]
        #[case(Position::Replace, Some(5), Some(1), AutoplayKind::None, None, None)]
        #[case(Position::BeforeCurrentSong, Some(5), Some(1), AutoplayKind::First, Some(QueuePosition::RelativeSub(0)), Some(5))]
        #[case(Position::BeforeCurrentSong, Some(5), Some(1), AutoplayKind::Hovered, Some(QueuePosition::RelativeSub(0)), Some(6))]
        #[case(Position::BeforeCurrentSong, Some(5), Some(1), AutoplayKind::None, Some(QueuePosition::RelativeSub(0)), None)]
        #[case(Position::EndOfQueue, Some(5), Some(1), AutoplayKind::First, None, Some(10))]
        #[case(Position::EndOfQueue, Some(5), Some(1), AutoplayKind::Hovered, None, Some(11))]
        #[case(Position::EndOfQueue, Some(5), Some(1), AutoplayKind::None, None, None)]
        fn position_and_autoplay(
            ctx_with_queue: Ctx,
            #[case] position: Position,
            #[case] current_song_idx: Option<usize>,
            #[case] hovered: Option<usize>,
            #[case] autoplay: AutoplayKind,
            #[case] expected_position: Option<QueuePosition>,
            #[case] expected_autoplay: Option<usize>,
        ) {
            let opts = AddOpts {
                autoplay,
                position,
                all: false,
            };

            let (autoplay_idx, queue_position) = opts
                .autoplay_idx_and_queue_position(&ctx_with_queue.queue, current_song_idx, hovered)
                .unwrap();

            assert_eq!(queue_position, expected_position);
            assert_eq!(autoplay_idx, expected_autoplay);
        }
    }

    /// Three songs of a playlist are downloaded while the queue goes on.
    #[test]
    fn downloads_of_a_playlist_follow_each_other() {
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixListener,
            time::Duration,
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mpd.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"OK MPD 0.24.0\n").unwrap();
            let mut answers = [
                "Id: 7\nOK\n",
                // The first one was moved to the third place meanwhile.
                "file: a\nPos: 0\nId: 1\nfile: b\nPos: 1\nId: 2\nfile: x\nPos: 2\nId: 7\nOK\n",
                "Id: 8\nOK\n",
                // Neither is there any more.
                "file: a\nPos: 0\nId: 1\nOK\n",
                "Id: 9\nOK\n",
            ]
            .into_iter();
            let mut asked = Vec::new();
            for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                let line = line.unwrap();
                if line == "commands" || line.starts_with("binarylimit") {
                    stream.write_all(b"OK\n").unwrap();
                } else {
                    stream
                        .write_all(answers.next().unwrap().as_bytes())
                        .unwrap();
                    asked.push(line);
                }
            }
            asked
        });
        let second = Duration::from_secs(1);
        let address = crate::config::address::MpdAddress::SocketPath(path.to_str().unwrap().into());
        let mut client =
            crate::mpd::client::Client::init(address, None, "test", None, false, (second, second))
                .unwrap();
        let place = super::QueuePlace::from(Some(QueuePosition::RelativeAdd(0)));
        for song in ["x", "y", "z"] {
            // Each download has its own copy.
            place.clone().add(&mut client, song).unwrap();
        }
        drop(client);
        let asked = server.join().unwrap();
        let added: Vec<_> = asked
            .iter()
            .filter(|line| line.starts_with("add"))
            .collect();
        assert_eq!(added, ["addid \"x\" +0", "addid \"y\" 3", "addid \"z\" +0"]);
    }
}
