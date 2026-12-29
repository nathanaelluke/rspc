use super::*;
use crate::playback::{AudioEvent, AudioUpdate};
use std::{path::Path, time::Duration};
use tokio::sync::mpsc;

pub fn write_wav(path: &Path, seconds: f32) {
    let samples = (seconds * 44_100.0) as u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + samples * 4).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    wav.extend(44_100_u32.to_le_bytes());
    wav.extend((44_100_u32 * 4).to_le_bytes());
    wav.extend(b"\x04\0\x10\0data");
    wav.extend((samples * 4).to_le_bytes());
    for sample in 0..samples * 2 {
        let level = ((sample / 2) as f32 * 0.06).sin() * 12_000.0;
        wav.extend((level as i16).to_le_bytes());
    }
    std::fs::write(path, wav).unwrap();
}

struct Fixture {
    dir: tempfile::TempDir,
    audio: AudioEngine,
    updates: mpsc::UnboundedReceiver<AudioUpdate>,
}

impl Fixture {
    fn new() -> Self {
        let (sender, updates) = mpsc::unbounded_channel();
        Self {
            dir: tempfile::tempdir().unwrap(),
            audio: AudioEngine::new(true, sender),
            updates,
        }
    }

    async fn play(&self, seconds: f32, request: u64, crossfade: u8) {
        let path = self.dir.path().join(format!("{request}.wav"));
        write_wav(&path, seconds);
        self.play_uri(&format!("mpd:{}", path.display()), request, crossfade)
            .await;
    }

    async fn play_uri(&self, uri: &str, request: u64, crossfade: u8) {
        let settings = PlayerSettings::default();
        let play = self
            .audio
            .play_local(&settings, None, uri, request, 0, crossfade);
        play.await.unwrap();
    }

    /// The next event that is not only the current position.
    async fn next(&mut self) -> AudioUpdate {
        let next = async {
            loop {
                let (request, event) = self.updates.recv().await.unwrap();
                if !matches!(event, AudioEvent::Position(position) if position > 0) {
                    break (request, event);
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(4), next)
            .await
            .expect("the player reports something")
    }

    async fn expect_start(&mut self, request: u64) {
        let position = 0;
        let playing = true;
        let started = AudioEvent::State { position, playing };
        assert_eq!(self.next().await, (request, started));
    }
}

impl AudioEngine {
    pub(crate) fn use_stubborn_soloist(&self, settings: &PlayerSettings) -> Arc<SoloistPlayer> {
        let player = Arc::new(SoloistPlayer::stubborn());
        *self.soloist.lock() = Some((settings.clone(), player.clone()));
        player
    }
}

#[tokio::test]
async fn a_file_plays_to_its_end() {
    let mut player = Fixture::new();
    player.play(0.1, 1, 0).await;
    player.expect_start(1).await;
    assert_eq!(player.next().await, (1, AudioEvent::Ended));
}

#[tokio::test]
async fn seeking_works_while_paused_and_shortly_before_the_end() {
    let mut player = Fixture::new();
    // The mixer already has all of it, so the decoder only waits for the end.
    player.play(0.6, 1, 0).await;
    player.expect_start(1).await;
    player.audio.set_paused(true).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    player.audio.seek(0).await.unwrap();
    assert_eq!(player.next().await, (1, AudioEvent::Position(0)));
    player.audio.set_paused(false).await.unwrap();
    assert_eq!(player.next().await, (1, AudioEvent::Ended));
}

#[tokio::test]
async fn a_song_that_fades_out_reports_nothing() {
    let mut player = Fixture::new();
    player.play(2.0, 1, 0).await;
    player.expect_start(1).await;
    player.play(0.3, 2, 1).await;
    player.expect_start(2).await;
    assert_eq!(player.next().await, (2, AudioEvent::Ended));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_web_stream_plays_and_stops_without_an_error() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut player = Fixture::new();
    let wav = player.dir.path().join("stream.wav");
    write_wav(&wav, 3.0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}/live", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        client.read_u8().await.unwrap();
        let _ = client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
        let _ = client.write_all(&std::fs::read(wav).unwrap()).await;
        std::future::pending::<()>().await;
    });
    player.play_uri(&uri, 1, 0).await;
    player.expect_start(1).await;
    player.audio.stop().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok((_, event)) = player.updates.try_recv() {
        assert!(matches!(event, AudioEvent::Position(_)), "{event:?}");
    }
    server.abort();
}

#[tokio::test]
async fn a_soloist_that_does_not_stop_is_closed() {
    let player = Fixture::new();
    let settings = PlayerSettings::default();
    let soloist = player.audio.use_stubborn_soloist(&settings);
    let play = player
        .audio
        .play_soloist(&settings, "spotify:track:one", 1, 0);
    play.await.unwrap();
    assert!(!player.audio.can_crossfade());
    player.play(0.1, 2, 0).await;
    soloist.assert_shutdown();
    assert!(player.audio.can_crossfade());
}
