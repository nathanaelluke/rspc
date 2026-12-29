//! What sounds: the current song, the end of the last one while they overlap, and
//! the volume. Songs write samples into it, and an output thread takes them out.
mod output;

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex};
use std::{
    collections::VecDeque,
    f32::consts::FRAC_PI_2,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering::Relaxed},
        mpsc,
    },
    time::Duration,
};

pub const CHANNELS: usize = 2;

/// How writing, or waiting until everything has been played, ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Interrupted,
    /// Another song has taken over.
    Replaced,
}

/// The end of the last song.
struct Fade {
    generation: u64,
    samples: VecDeque<f32>,
    /// Frames since the new song sounds. A song that still loads must not be
    /// faded in.
    position: usize,
    started: bool,
    length: usize,
}

#[derive(Default)]
struct Songs {
    /// Changes with every song and every seek, so that late samples are refused.
    generation: u64,
    samples: VecDeque<f32>,
    fade: Option<Fade>,
}

pub struct Mixer {
    songs: Mutex<Songs>,
    /// The output has taken samples, or a writer should look what changed.
    changed: Condvar,
    rate: AtomicU32,
    volume: AtomicU8,
    paused: AtomicBool,
    closed: AtomicBool,
    /// Play into nothing, for tests and the demo.
    pub silent: bool,
    pub device: Mutex<Option<String>>,
    reopen: AtomicBool,
    output: Mutex<Option<std::thread::JoinHandle<()>>>,
}

fn next_frame(samples: &mut VecDeque<f32>) -> Option<(f32, f32)> {
    Some((samples.pop_front()?, samples.pop_front()?))
}

impl Mixer {
    pub fn new(device: Option<String>, silent: bool) -> Arc<Self> {
        Arc::new(Self {
            songs: Mutex::default(),
            changed: Condvar::new(),
            rate: AtomicU32::new(44_100),
            volume: AtomicU8::new(100),
            paused: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            silent: silent || std::env::var("RSPC_AUDIO_BACKEND").is_ok_and(|name| name == "null"),
            device: Mutex::new(device),
            reopen: AtomicBool::new(false),
            output: Mutex::new(None),
        })
    }

    /// Open the audio device unless it is open already.
    pub fn open(self: &Arc<Self>) -> Result<()> {
        let mut output = self.output.lock();
        if output.is_none() {
            let (ready, opened) = mpsc::channel();
            let mixer = Arc::clone(self);
            let thread = std::thread::spawn(move || output::run(&mixer, &ready));
            opened.recv().context("the audio output crashed")??;
            *output = Some(thread);
        }
        Ok(())
    }

    pub fn close(&self) {
        self.closed.store(true, Relaxed);
        self.cut();
        if let Some(thread) = self.output.lock().take() {
            let _ = thread.join();
        }
    }

    pub fn use_device(&self, device: Option<String>) {
        *self.device.lock() = device;
        self.reopen.store(true, Relaxed);
    }

    pub fn rate(&self) -> u32 {
        self.rate.load(Relaxed)
    }

    /// Samples with another rate are useless.
    fn set_rate(&self, rate: u32) {
        if self.rate.swap(rate, Relaxed) != rate {
            let mut songs = self.songs.lock();
            songs.samples.clear();
            songs.fade = None;
            self.wake();
        }
    }

    pub fn volume(&self) -> u8 {
        self.volume.load(Relaxed)
    }

    pub fn set_volume(&self, volume: u8) {
        self.volume.store(volume.min(100), Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Relaxed);
    }

    /// Let writers check whether they have been interrupted.
    pub fn wake(&self) {
        self.changed.notify_all();
    }

    pub fn generation(&self) -> u64 {
        self.songs.lock().generation
    }

    /// Drop all sound, and return the number that the next samples need.
    pub fn cut(&self) -> u64 {
        self.cut_songs(&mut self.songs.lock())
    }

    /// The same, unless another song has taken over.
    pub fn cut_own(&self, generation: u64) -> Option<u64> {
        let mut songs = self.songs.lock();
        (songs.generation == generation).then(|| self.cut_songs(&mut songs))
    }

    fn cut_songs(&self, songs: &mut Songs) -> u64 {
        songs.generation += 1;
        songs.samples.clear();
        songs.fade = None;
        self.wake();
        songs.generation
    }

    /// Fade from the current song to the next, and return the number that the
    /// samples of the next one need.
    pub fn crossfade(&self, seconds: u8) -> u64 {
        let mut songs = self.songs.lock();
        songs.fade = (songs.generation > 0).then(|| Fade {
            generation: songs.generation,
            samples: std::mem::take(&mut songs.samples),
            position: 0,
            started: false,
            length: usize::from(seconds) * self.rate() as usize,
        });
        songs.generation += 1;
        self.wake();
        songs.generation
    }

    /// Refuse what a song still writes, whether it is the current one or the last.
    pub fn retire(&self, generation: u64) {
        let mut songs = self.songs.lock();
        if songs.generation == generation {
            self.cut_songs(&mut songs);
        } else if songs.fade.as_ref().map(|fade| fade.generation) == Some(generation) {
            songs.fade = None;
            self.wake();
        }
    }

    /// The number of samples to have in advance.
    fn capacity(&self) -> usize {
        self.rate() as usize * CHANNELS * 3 / 2
    }

    /// Add stereo samples of a song. Waits while there are enough.
    pub fn write(
        &self,
        generation: u64,
        mut samples: &[f32],
        interrupted: impl Fn() -> bool,
    ) -> Outcome {
        let mut songs = self.songs.lock();
        while !samples.is_empty() {
            if self.closed.load(Relaxed) {
                return Outcome::Replaced;
            }
            if interrupted() {
                return Outcome::Interrupted;
            }
            let queue = if songs.generation == generation {
                &mut songs.samples
            } else {
                match &mut songs.fade {
                    Some(fade) if fade.generation == generation => &mut fade.samples,
                    _ => return Outcome::Replaced,
                }
            };
            let room = self.capacity().saturating_sub(queue.len());
            let (now, later) = samples.split_at(room.min(samples.len()));
            queue.extend(now);
            samples = later;
            if room == 0 {
                self.changed.wait_for(&mut songs, Duration::from_millis(25));
            }
        }
        Outcome::Done
    }

    /// Wait until a song has been played to its end.
    pub fn finish(&self, generation: u64, interrupted: impl Fn() -> bool) -> Outcome {
        let mut songs = self.songs.lock();
        loop {
            if self.closed.load(Relaxed) || songs.generation != generation {
                return Outcome::Replaced;
            }
            if interrupted() {
                return Outcome::Interrupted;
            }
            if songs.samples.is_empty() {
                return Outcome::Done;
            }
            self.changed.wait_for(&mut songs, Duration::from_millis(25));
        }
    }

    /// Milliseconds until a sample that is written now can be heard.
    pub fn delay(&self) -> u64 {
        let frames = self.songs.lock().samples.len() / CHANNELS;
        frames as u64 * 1000 / u64::from(self.rate())
    }

    /// Take the next stereo samples for the output.
    fn read(&self, out: &mut [f32]) {
        if self.paused.load(Relaxed) || self.closed.load(Relaxed) {
            out.fill(0.0);
            return;
        }
        // Loudness is not linear.
        let gain = (f32::from(self.volume()) / 100.0).powi(2);
        let mut songs = self.songs.lock();
        let songs = &mut *songs;
        for sample in out.as_chunks_mut::<CHANNELS>().0 {
            let next = next_frame(&mut songs.samples);
            let (mut left, mut right) = next.unwrap_or_default();
            if let Some(fade) = &mut songs.fade {
                fade.started |= next.is_some();
                let (old_left, old_right) = next_frame(&mut fade.samples).unwrap_or_default();
                let progress = fade.position as f32 / fade.length as f32;
                let (rising, falling) = (progress * FRAC_PI_2).sin_cos();
                left = left * rising + old_left * falling;
                right = right * rising + old_right * falling;
                fade.position += usize::from(fade.started);
                if fade.position >= fade.length {
                    songs.fade = None;
                }
            }
            *sample = [left, right].map(|sample| (sample * gain).clamp(-1.0, 1.0));
        }
        self.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: usize = 44_100 * CHANNELS;

    fn read(mixer: &Mixer, samples: usize) -> Vec<f32> {
        let mut out = vec![0.0; samples];
        mixer.read(&mut out);
        out
    }
    fn write(mixer: &Mixer, generation: u64, sample: f32, count: usize) -> bool {
        mixer.write(generation, &vec![sample; count], || false) == Outcome::Done
    }

    #[test]
    fn a_crossfade_waits_for_the_next_song() {
        let mixer = Mixer::new(None, true);
        let old = mixer.cut();
        assert!(write(&mixer, old, 0.5, SECOND));
        let new = mixer.crossfade(1);
        // The old song keeps its volume while the new one loads.
        assert!(read(&mixer, 4000).iter().all(|sample| *sample == 0.5));
        assert!(write(&mixer, old, 0.5, 4000));
        assert!(write(&mixer, new, -0.5, SECOND + 400));
        assert!(read(&mixer, 200)[0] > 0.45);
        let rest = read(&mixer, SECOND);
        assert!((rest[SECOND - 1] + 0.5).abs() < 0.05);
        assert!(!write(&mixer, old, 0.5, 4), "the old song is over");
    }

    #[test]
    fn samples_from_before_a_seek_are_refused() {
        let mixer = Mixer::new(None, true);
        let old = mixer.cut();
        assert!(write(&mixer, old, 0.25, 882));
        assert_eq!(mixer.delay(), 10);
        let new = mixer.cut_own(old).unwrap();
        assert_eq!(mixer.cut_own(old), None);
        assert!(!write(&mixer, old, 0.25, 4));
        assert!(write(&mixer, new, 0.75, 4));
        assert_eq!(read(&mixer, 4), [0.75; 4]);
    }

    #[test]
    fn retiring_a_song_frees_its_writer_and_leaves_the_other_alone() {
        for fading in [false, true] {
            let mixer = Mixer::new(None, true);
            let song = mixer.cut();
            assert!(write(&mixer, song, 0.5, mixer.capacity()));
            let other = fading.then(|| mixer.crossfade(1));
            std::thread::scope(|scope| {
                let writer = scope.spawn(|| write(&mixer, song, 0.5, 2));
                std::thread::sleep(Duration::from_millis(40));
                assert!(!writer.is_finished());
                mixer.retire(song);
                assert!(!writer.join().unwrap());
            });
            assert_eq!(mixer.generation(), other.unwrap_or(song + 1));
        }
    }
}
