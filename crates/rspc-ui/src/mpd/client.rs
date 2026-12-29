#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
#[cfg(target_os = "linux")]
use std::os::unix::net::SocketAddr;
use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Write},
    net::{Shutdown, TcpStream},
    os::unix::net::UnixStream,
    time::Duration,
};

use anyhow::Result;
use log::debug;

use super::{
    commands::mpd_config::MpdConfig, errors::MpdError, proto_client::SocketClient, version::Version,
};
use crate::{
    config::{MpdAddress, address::MpdPassword},
    mpd::{
        errors::{ErrorCode, MpdFailureResponse},
        mpd_client::MpdClient,
    },
    shared::macros::status_warn,
};

type MpdResult<T> = Result<T, MpdError>;

const MIN_SUPPORTED_VERSION: Version = Version {
    major: 0,
    minor: 23,
    patch: 5,
};

pub struct Client<'name> {
    name: &'name str,
    rx: BufReader<TcpOrUnixStream>,
    pub stream: TcpOrUnixStream,
    addr: MpdAddress,
    password: Option<MpdPassword>,
    pub version: Version,
    pub config: Option<MpdConfig>,
    pub supported_commands: HashSet<String>,
    partition: Option<String>,
    autocreate_partition: bool,
}

impl Client<'_> {
    pub(crate) fn is_rspc(&self) -> bool {
        super::rspc::is_rspc(&self.supported_commands)
    }

    pub(crate) fn supports_gx(&self) -> bool {
        super::rspc::supports_gx(&self.supported_commands)
    }
}

impl std::fmt::Debug for Client<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Client {{ name: {:?}, addr: {:?} }}",
            self.name, self.addr
        )
    }
}

pub enum TcpOrUnixStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl TcpOrUnixStream {
    fn set_write_timeout(&mut self, duration: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.set_write_timeout(duration),
            Self::Tcp(s) => s.set_write_timeout(duration),
        }
    }

    fn read_timeout(&self) -> std::io::Result<Option<Duration>> {
        match self {
            Self::Unix(stream) => stream.read_timeout(),
            Self::Tcp(stream) => stream.read_timeout(),
        }
    }

    fn set_read_timeout(&mut self, duration: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Unix(s) => s.set_read_timeout(duration),
            Self::Tcp(s) => s.set_read_timeout(duration),
        }
    }

    pub fn try_clone(&self) -> std::io::Result<Self> {
        Ok(match self {
            TcpOrUnixStream::Unix(s) => TcpOrUnixStream::Unix(s.try_clone()?),
            TcpOrUnixStream::Tcp(s) => TcpOrUnixStream::Tcp(s.try_clone()?),
        })
    }

    pub fn shutdown_both(&mut self) -> std::io::Result<()> {
        match self {
            TcpOrUnixStream::Unix(s) => s.shutdown(Shutdown::Both),
            TcpOrUnixStream::Tcp(s) => s.shutdown(Shutdown::Both),
        }
    }
}

impl std::io::Read for TcpOrUnixStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            TcpOrUnixStream::Unix(s) => s.read(buf),
            TcpOrUnixStream::Tcp(s) => s.read(buf),
        }
    }
}

impl std::io::Write for TcpOrUnixStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            TcpOrUnixStream::Unix(s) => s.write(buf),
            TcpOrUnixStream::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            TcpOrUnixStream::Unix(s) => s.flush(),
            TcpOrUnixStream::Tcp(s) => s.flush(),
        }
    }
}

impl<'name> Client<'name> {
    pub fn init(
        addr: MpdAddress,
        password: Option<MpdPassword>,
        name: &'name str,
        partition: Option<String>,
        autocreate_partition: bool,
        (read_timeout, write_timeout): (Duration, Duration),
    ) -> MpdResult<Client<'name>> {
        let mut stream = match addr {
            MpdAddress::IpAndPort(ref addr) => TcpOrUnixStream::Tcp(TcpStream::connect(addr)?),
            MpdAddress::SocketPath(ref addr) => TcpOrUnixStream::Unix(UnixStream::connect(addr)?),
            #[cfg(target_os = "linux")]
            MpdAddress::AbstractSocket(ref addr) => {
                let addr = SocketAddr::from_abstract_name(addr)?;
                TcpOrUnixStream::Unix(UnixStream::connect_addr(&addr)?)
            }
            #[cfg(not(target_os = "linux"))]
            MpdAddress::AbstractSocket(ref _addr) => {
                return Err(MpdError::Generic(
                    "Abstract socket only supported on Linux".to_string(),
                ));
            }
        };
        stream.set_write_timeout(Some(write_timeout))?;
        stream.set_read_timeout(Some(read_timeout))?;
        let mut rx = BufReader::new(stream.try_clone()?);

        let mut buf = String::new();
        rx.read_line(&mut buf)?;
        if !buf.starts_with("OK") {
            return Err(MpdError::Generic(format!(
                "Handshake validation failed. '{buf}'"
            )));
        }
        let Some(version): Option<Version> =
            buf.strip_prefix("OK MPD ").and_then(|v| v.parse().ok())
        else {
            return Err(MpdError::Generic(format!(
                "Handshake validation failed. Cannot parse version from '{buf}'"
            )));
        };

        debug!(name, addr:?, version = version.to_string().as_str(), handshake = buf.trim(); "MPD client initialized");

        if version < MIN_SUPPORTED_VERSION {
            status_warn!(
                "MPD version '{version}' is lower than supported. Minimum supported protocol version is '{MIN_SUPPORTED_VERSION}'. Some features may work incorrectly."
            );
        }

        let mut client = Self {
            name,
            rx,
            stream,
            addr,
            password,
            version,
            partition,
            autocreate_partition,
            config: None,
            supported_commands: HashSet::new(),
        };

        if let Some(MpdPassword(ref password)) = client.password.clone() {
            debug!("Used password auth to MPD");
            client.password(password)?;
        }

        if let Some(partition) = client.partition.clone() {
            debug!(partition = partition.as_str(); "Using partition");
            match client.switch_to_partition(&partition) {
                Ok(()) => {}
                Err(MpdError::Mpd(MpdFailureResponse {
                    code: ErrorCode::NoExist,
                    ..
                })) if autocreate_partition => {
                    client.new_partition(&partition)?;
                    client.switch_to_partition(&partition)?;
                }
                err @ Err(_) => err?,
            }
        }

        client.supported_commands = client.commands()?.0.into_iter().collect();
        client.binary_limit(2u64.pow(18))?;

        Ok(client)
    }

    pub fn reconnect(&mut self, read_timeout: Duration, write_timeout: Duration) -> MpdResult<()> {
        debug!(name = self.name, addr:? = self.addr; "trying to reconnect");
        *self = Self::init(
            self.addr.clone(),
            self.password.clone(),
            self.name,
            self.partition.clone(),
            self.autocreate_partition,
            (read_timeout, write_timeout),
        )?;
        Ok(())
    }

    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    /// Give a catalog operation its own deadline without changing normal MPD reads.
    pub fn with_read_timeout<T>(
        &mut self,
        timeout: Option<Duration>,
        operation: impl FnOnce(&mut Self) -> MpdResult<T>,
    ) -> MpdResult<T> {
        let Some(timeout) = timeout else {
            return operation(self);
        };
        let previous = self.stream.read_timeout()?;
        let raised = match previous {
            None => false,
            Some(prev) if prev >= timeout => false,
            Some(_) => {
                self.set_read_timeout(Some(timeout))?;
                true
            }
        };
        let result = operation(self);
        if raised {
            let restored = self.set_read_timeout(previous);
            if result.is_ok() {
                restored?;
            }
        }
        result
    }
}

impl SocketClient for Client<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        Write::write_all(&mut self.stream, bytes)
    }

    fn read(&mut self) -> &mut impl BufRead {
        &mut self.rx
    }

    fn clear_read_buf(&mut self) -> Result<()> {
        log::trace!("Reinitialized read buffer");
        self.rx = BufReader::new(self.stream.try_clone()?);
        Ok(())
    }

    fn close(&mut self) -> std::io::Result<()> {
        self.stream.shutdown_both()
    }

    fn version(&self) -> Version {
        self.version
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        mpd::mpd_client::{AlbumArtOrder, LikedSongsEdit},
        shared::mpd_client_ext::MpdClientExt,
    };

    fn pair() -> (Client<'static>, UnixStream) {
        let (stream, peer) = UnixStream::pair().expect("socket pair");
        let stream = TcpOrUnixStream::Unix(stream);
        let client = Client {
            name: "test",
            rx: BufReader::new(stream.try_clone().expect("clone socket")),
            stream,
            addr: MpdAddress::default(),
            password: None,
            version: MIN_SUPPORTED_VERSION,
            partition: None,
            autocreate_partition: false,
            config: None,
            supported_commands: HashSet::new(),
        };
        (client, peer)
    }

    #[test]
    fn failed_idle_setup_releases_the_request_worker() {
        let (client, _peer) = pair();
        let (_request_tx, request_rx) = crossbeam::channel::unbounded();
        let (event_tx, event_rx) = crossbeam::channel::unbounded();
        // Unix sockets reject zero timeouts before the initial idle command.
        let config = crate::config::Config {
            mpd_idle_read_timeout_ms: Some(Duration::ZERO),
            ..Default::default()
        };
        let _worker = crate::core::client::init(request_rx, event_tx, client, config.into())
            .expect("start client");
        assert!(matches!(
            event_rx.recv_timeout(Duration::from_secs(2)),
            Ok(crate::AppEvent::LostConnection)
        ));
    }

    #[test]
    fn a_late_cover_does_not_answer_the_next_command() {
        let (mut client, _peer) = pair();
        client
            .set_read_timeout(Some(Duration::from_millis(10)))
            .expect("set timeout");
        assert!(matches!(
            client.find_album_art("fixture.flac", AlbumArtOrder::EmbeddedFirst),
            Err(MpdError::TimedOut(_))
        ));
    }

    #[test]
    fn album_art_falls_back_to_the_other_source_when_missing() {
        let (mut client, mut peer) = pair();
        peer.write_all(b"ACK [50@0] {readpicture} No such file\nsize: 3\nbinary: 3\nabc\nOK\n")
            .expect("artwork responses");
        assert_eq!(
            client
                .find_album_art("fixture.flac", AlbumArtOrder::EmbeddedFirst)
                .expect("read artwork"),
            Some(b"abc".to_vec())
        );
        peer.write_all(b"OK\n").expect("no artwork");
        assert_eq!(
            client
                .find_album_art("fixture.flac", AlbumArtOrder::EmbeddedOnly)
                .expect("read artwork"),
            None
        );
    }

    #[test]
    fn failed_search_resets_diacritics_before_the_next_request() {
        let (mut client, mut peer) = pair();
        client
            .supported_commands
            .insert("stringnormalization".into());
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set timeout");
        // A failed list stops at search. The next OK belongs to the cleanup,
        // and the following response must reach the next search.
        peer.write_all(b"ACK [50@1] {search} missing object\nOK\nfile: song.flac\nOK\n")
            .expect("responses");
        assert!(
            matches!(client.search(&[], true), Err(MpdError::Mpd(e)) if e.command_list_index == 1)
        );
        let songs = client.search(&[], false).expect("next search");
        assert_eq!(songs.len(), 1);
        drop(client);
        let mut sent = String::new();
        std::io::Read::read_to_string(&mut peer, &mut sent).expect("commands");
        assert!(
            sent.contains(
                "command_list_end\nstringnormalization disable strip_diacritics\nsearch "
            )
        );
    }

    #[test]
    fn every_decoder_is_sorted() {
        let (mut client, mut peer) = pair();
        peer.write_all(
            b"plugin: mad\nsuffix: mp3\nsuffix: mp2\nplugin: ogg\nsuffix: oga\nsuffix: ogg\nsuffix: abc\nOK\n",
        )
        .expect("decoders");
        let decoders = client.decoders().expect("read decoders").0;
        assert_eq!(decoders[0].suffixes, ["mp2", "mp3"]);
        assert_eq!(decoders[1].suffixes, ["abc", "oga", "ogg"]);
    }

    #[test]
    fn missing_stickers_are_empty_but_timeouts_are_errors() {
        let (mut client, mut peer) = pair();
        peer.write_all(
            b"sticker: like=2\nlist_OK\nACK [50@1] {sticker} no such song\nsticker: rating=8\nlist_OK\nOK\n",
        )
        .expect("sticker responses");
        let uris = ["a", "b", "c"].map(str::to_owned);
        let stickers = client.fetch_song_stickers(uris.to_vec()).expect("stickers");
        assert_eq!(stickers["a"]["like"], "2");
        assert!(stickers["b"].is_empty());
        assert_eq!(stickers["c"]["rating"], "8");

        client
            .set_read_timeout(Some(Duration::from_millis(10)))
            .expect("set timeout");
        assert!(matches!(
            client.fetch_song_stickers(uris.to_vec()),
            Err(MpdError::TimedOut(_))
        ));
    }

    #[test]
    fn absolute_paths_join_the_playlist_within_the_command_list() {
        let (mut client, mut peer) = pair();
        client
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("set timeout");
        peer.write_all(b"OK\n").expect("one answer for the list");
        client
            .add_to_playlist_multiple("mix", vec!["/music/a.flac".into(), "b.flac".into()])
            .expect("add songs");
        drop(client);
        let mut sent = String::new();
        std::io::Read::read_to_string(&mut peer, &mut sent).expect("commands");
        assert_eq!(
            sent,
            "command_list_begin\nplaylistadd \"mix\" \"file:///music/a.flac\"\n\
             playlistadd \"mix\" \"b.flac\"\ncommand_list_end\n"
        );
    }

    #[test]
    fn creating_a_playlist_keeps_literal_paths_and_existing_uris() {
        let (mut client, mut peer) = pair();
        peer.write_all(b"OK\n").expect("one answer for the list");
        client
            .create_playlist(
                "mix",
                vec![
                    "/music/été #1 100%.flac".into(),
                    "file:///music/b.flac".into(),
                    "mpd:/music/c.flac".into(),
                    "album/d.flac".into(),
                ],
            )
            .expect("create playlist");
        drop(client);
        let mut sent = String::new();
        std::io::Read::read_to_string(&mut peer, &mut sent).expect("commands");
        assert_eq!(
            sent,
            concat!(
                "command_list_begin\nsave \"mix\"\nplaylistclear \"mix\"\n",
                "playlistadd \"mix\" \"file:///music/été #1 100%.flac\"\n",
                "playlistadd \"mix\" \"file:///music/b.flac\"\n",
                "playlistadd \"mix\" \"mpd:/music/c.flac\"\n",
                "playlistadd \"mix\" \"album/d.flac\"\ncommand_list_end\n"
            )
        );
    }

    #[test]
    fn rspc_creates_a_playlist_with_one_selection_command() {
        let (mut client, mut peer) = pair();
        client.supported_commands.insert("rspc_identity".into());
        peer.write_all(b"OK\n").expect("one reply");
        client
            .create_playlist(
                "Local Playlists/my \"mix\"",
                vec!["mpd:a b".into(), "mpd:c".into()],
            )
            .expect("create playlist");
        drop(client);
        let mut sent = String::new();
        std::io::Read::read_to_string(&mut peer, &mut sent).expect("commands");
        assert_eq!(
            sent,
            "rspc_playlist_create \"Local Playlists/my \\\"mix\\\"\" \"mpd:a b\" \"mpd:c\"\n"
        );
    }

    #[test]
    fn mixed_playlist_selections_send_no_commands() {
        let (mut client, mut peer) = pair();
        client.supported_commands.insert("rspc_identity".into());
        client
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("timeout");
        for (name, first, last) in [
            ("mix", "spotify:track:a", "mpd:b"),
            ("mix", "spotify:track:a", "spotify:album:b"),
            ("Local Playlists/mix", "mpd:a", "spotify:track:b"),
        ] {
            let songs = vec![first.to_owned(), last.to_owned()];
            assert!(
                client
                    .add_to_playlist_multiple(name, songs.clone())
                    .is_err()
            );
            assert!(client.create_playlist(name, songs).is_err());
        }
        drop(client);
        let mut sent = String::new();
        std::io::Read::read_to_string(&mut peer, &mut sent).expect("commands");
        assert!(sent.is_empty(), "{sent}");
    }

    #[test]
    fn a_rejected_command_abandons_its_command_list() {
        let (mut client, mut peer) = pair();
        client
            .add_to_playlist_multiple("mix", vec!["a.flac".into(), "b\nclear".into()])
            .expect_err("a path on two lines");
        assert!(client.clear().is_err(), "the list must not go on");
        let mut sent = String::new();
        std::io::Read::read_to_string(&mut peer, &mut sent).expect("commands");
        assert_eq!(sent, "command_list_begin\nplaylistadd \"mix\" \"a.flac\"\n");
    }

    #[test]
    fn a_complete_artwork_chunk_does_not_request_the_end_offset() {
        let (mut client, mut peer) = pair();
        peer.write_all(
            b"size: 3\nbinary: 3\nabc\nOK\nACK [2@0] {readpicture} offset outside file\n",
        )
        .expect("artwork response");
        assert_eq!(
            client
                .read_picture("fixture.flac")
                .expect("read artwork")
                .as_deref(),
            Some(b"abc".as_slice())
        );
    }

    #[test]
    fn like_command_sends_the_selection() {
        let (mut client, mut peer) = pair();
        peer.write_all(b"library_added: 2\nOK\n").expect("reply");
        let uris = vec![
            "spotify:track:first".to_owned(),
            "spotify:track:second".to_owned(),
        ];
        assert_eq!(
            client
                .edit_liked_tracks(&uris, LikedSongsEdit::Add)
                .expect("like tracks"),
            (2, 0)
        );
        let mut command = String::new();
        BufReader::new(peer)
            .read_line(&mut command)
            .expect("read command");
        assert_eq!(
            command,
            "rspc_library_add \"spotify:track:first\" \"spotify:track:second\"\n"
        );
    }

    #[test]
    fn toggling_validates_every_batch_before_writing() {
        let (mut client, mut peer) = pair();
        peer.write_all(
            b"library_added: 1\nlibrary_removed: 0\nOK\nACK [2@0] {rspc_library_toggle} Spotify tracks only\n",
        )
        .expect("replies for a partial batch");
        let mut uris: Vec<_> = (0..1000)
            .map(|index| format!("spotify:track:{index}"))
            .collect();
        uris.push("mpd:local.flac".into());
        assert!(
            client
                .edit_liked_tracks(&uris, LikedSongsEdit::Toggle)
                .is_err()
        );
        peer.set_nonblocking(true).expect("nonblocking peer");
        assert_eq!(
            std::io::Read::read(&mut peer, &mut [0])
                .expect_err("invalid selections must not send a partial batch")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn unliking_sends_uris_and_validates_every_batch_before_writing() {
        let (mut client, mut peer) = pair();
        peer.write_all(b"library_removed: 2\nOK\n").expect("reply");
        let uris = vec!["spotify:track:first".into(), "spotify:track:second".into()];
        assert_eq!(
            client
                .edit_liked_tracks(&uris, LikedSongsEdit::Remove)
                .expect("unlike tracks"),
            (0, 2)
        );
        let mut command = String::new();
        BufReader::new(&mut peer)
            .read_line(&mut command)
            .expect("read command");
        assert_eq!(
            command,
            "rspc_library_remove \"spotify:track:first\" \"spotify:track:second\"\n"
        );
        let mut invalid = vec!["spotify:track:first".into(); 1000];
        invalid.push("mpd:local.flac".into());
        assert!(
            client
                .edit_liked_tracks(&invalid, LikedSongsEdit::Remove)
                .is_err()
        );
        peer.set_nonblocking(true).expect("nonblocking peer");
        let mut bytes = [0];
        assert_eq!(
            std::io::Read::read(&mut peer, &mut bytes)
                .expect_err("invalid selections must not send a partial batch")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn catalog_deadline_is_restored_after_success_and_failure() {
        let (mut client, _peer) = pair();
        let ordinary = Some(Duration::from_secs(5));
        client
            .set_read_timeout(ordinary)
            .expect("set ordinary timeout");
        client
            .with_read_timeout(Some(Duration::from_secs(20)), |client| {
                assert_eq!(client.stream.read_timeout()?, Some(Duration::from_secs(20)));
                Ok(())
            })
            .expect("complete scoped operation");
        assert_eq!(
            client.stream.read_timeout().expect("read socket timeout"),
            ordinary
        );
        let failed: MpdResult<()> = client.with_read_timeout(Some(Duration::from_secs(20)), |_| {
            Err(MpdError::Generic("test error".into()))
        });
        assert!(failed.is_err());
        assert_eq!(
            client.stream.read_timeout().expect("read socket timeout"),
            ordinary
        );
        client
            .with_catalog_timeout(|client| {
                assert_eq!(
                    client.stream.read_timeout()?,
                    ordinary,
                    "native MPD keeps its deadline"
                );
                Ok(())
            })
            .expect("complete scoped operation");
        client.supported_commands.insert("rspc_identity".into());
        client
            .with_catalog_timeout(|client| {
                assert_eq!(
                    client.stream.read_timeout()?,
                    Some(Duration::from_secs(300))
                );
                Ok(())
            })
            .expect("complete scoped operation");
        assert_eq!(
            client.stream.read_timeout().expect("read socket timeout"),
            ordinary
        );
    }
}
