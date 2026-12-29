//! Turns a file or stream into samples for the mixer.
use super::{
    super::{
        mixer::{Mixer, Outcome},
        resample::Resampler,
    },
    Control, Start,
    tags::each_revision,
};
use crate::{
    config::Normalization,
    playback::{AudioEvent, Updates},
};
use anyhow::{Context, Result, anyhow};
use std::{
    io::ErrorKind,
    time::{Duration, Instant},
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_NULL, CODEC_TYPE_OPUS, Decoder},
    errors::Error,
    formats::{FormatReader, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream},
    probe::{Hint, ProbeResult},
    units::TimeBase,
};

pub fn probe(source: Box<dyn MediaSource>) -> Result<ProbeResult> {
    let stream = MediaSourceStream::new(source, Default::default());
    symphonia::default::get_probe()
        .format(
            &Hint::new(),
            stream,
            &Default::default(),
            &Default::default(),
        )
        .context("this audio format is not supported")
}

/// Symphonia has no decoder for Opus.
enum Codec {
    Usual(Box<dyn Decoder>),
    Opus(Box<opus_decoder::OpusDecoder>, usize),
}

/// An opened file or stream.
pub struct Source {
    format: Box<dyn FormatReader>,
    codec: Codec,
    track: u32,
    time_base: Option<TimeBase>,
    seekable: bool,
    /// In decibels.
    replay_gain: Option<f32>,
}

/// Decoded samples with their number of channels and their rate.
type Samples = (Vec<f32>, usize, u32);

impl Source {
    pub fn open(source: Box<dyn MediaSource>, seekable: bool) -> Result<Self> {
        let mut probed = probe(source)?;
        let mut gains = [None; 2];
        each_revision(&mut probed, |revision| {
            for tag in revision.tags() {
                let (place, name) = match tag.key.to_ascii_lowercase().as_str() {
                    "replaygain_track_gain" | "r128_track_gain" => (0, tag),
                    "replaygain_album_gain" | "r128_album_gain" => (1, tag),
                    _ => continue,
                };
                gains[place] = gains[place].or(decibels(&name.value.to_string()));
            }
        });
        let track = (probed.format.tracks().iter())
            .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
            .context("there is no audio in it")?;
        let audio = &track.codec_params;
        let codec = if audio.codec == CODEC_TYPE_OPUS {
            let channels = audio.channels.map_or(2, |channels| channels.count());
            let channels = channels.clamp(1, 2);
            let decoder = opus_decoder::OpusDecoder::new(48_000, channels);
            let decoder = decoder.map_err(|error| anyhow!("cannot decode Opus: {error}"))?;
            Codec::Opus(Box::new(decoder), channels)
        } else {
            let decoder = symphonia::default::get_codecs().make(audio, &Default::default());
            Codec::Usual(decoder.context("this audio format is not supported")?)
        };
        Ok(Self {
            track: track.id,
            time_base: audio.time_base,
            codec,
            seekable,
            replay_gain: gains[0].or(gains[1]),
            format: probed.format,
        })
    }

    /// How much louder or quieter to play.
    pub fn gain(&self, normalization: Option<Normalization>) -> f32 {
        gain(self.replay_gain, normalization)
    }

    fn seek(&mut self, position: u64) {
        let to = SeekTo::Time {
            time: (position as f64 / 1000.0).into(),
            track_id: Some(self.track),
        };
        let _ = self.format.seek(SeekMode::Accurate, to);
        self.reset();
    }

    fn reset(&mut self) {
        match &mut self.codec {
            Codec::Usual(decoder) => decoder.reset(),
            Codec::Opus(decoder, _) => decoder.reset(),
        }
    }

    /// The next samples with their position in milliseconds. Nothing at the end.
    fn next(&mut self) -> Result<Option<(Samples, Option<u64>)>> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof => {
                    return Ok(None);
                }
                Err(Error::ResetRequired) => {
                    self.reset();
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if packet.track_id() != self.track {
                continue;
            }
            let samples = match &mut self.codec {
                Codec::Usual(decoder) => match decoder.decode(&packet) {
                    Ok(audio) => {
                        let spec = *audio.spec();
                        let mut samples = SampleBuffer::<f32>::new(audio.capacity() as u64, spec);
                        samples.copy_interleaved_ref(audio);
                        (samples.samples().to_vec(), spec.channels.count(), spec.rate)
                    }
                    Err(Error::DecodeError(_)) => continue,
                    Err(error) => return Err(error.into()),
                },
                Codec::Opus(decoder, channels) => {
                    let most = opus_decoder::OpusDecoder::MAX_FRAME_SIZE_48K * *channels;
                    let mut samples = vec![0.0; most];
                    let frames = decoder.decode_float(packet.buf(), &mut samples, false);
                    samples.truncate(frames.unwrap_or(0) * *channels);
                    (samples, *channels, 48_000)
                }
            };
            if !samples.0.is_empty() {
                let time = self.time_base.map(|base| base.calc_time(packet.ts()));
                let position = time.map(|time| time.seconds * 1000 + (time.frac * 1000.0) as u64);
                return Ok(Some((samples, position)));
            }
        }
    }
}

/// Read a tag such as `-6.42 dB`.
fn decibels(text: &str) -> Option<f32> {
    let number = text.trim_end_matches(|ch: char| ch.is_ascii_alphabetic() || ch.is_whitespace());
    let number = number.trim().parse().ok()?;
    (-30.0..=30.0).contains(&number).then_some(number)
}

fn gain(replay_gain: Option<f32>, normalization: Option<Normalization>) -> f32 {
    let normalization = normalization.unwrap_or(Normalization::Normal);
    let (Some(gain), Some(more)) = (replay_gain, normalization.pregain()) else {
        return 1.0;
    };
    10_f32.powf((gain + more) / 20.0).clamp(0.1, 4.0)
}

/// A song while it is decoded.
pub struct Song<'a> {
    pub source: Source,
    pub start: Start,
    pub gain: f32,
    pub resampler: Resampler,
    /// When the player last heard about it.
    pub reported: Option<Instant>,
    pub control: &'a Control,
    pub mixer: &'a Mixer,
    pub updates: &'a Updates,
}

impl Song<'_> {
    pub fn play(mut self) -> Result<()> {
        if self.start.position > 0 && self.source.seekable {
            self.source.seek(self.start.position);
        }
        let mut samples = Vec::new();
        while !self.control.is_stopped() {
            let seek_to = self.control.seek_to.lock().take();
            if let Some(position) = seek_to
                && !self.seek(position)
            {
                return Ok(());
            }
            let outcome = if let Some((decoded, position)) = self.source.next()? {
                if let Some(position) = position {
                    self.start.position = position.saturating_sub(self.mixer.delay());
                }
                self.report();
                let (decoded, channels, rate) = decoded;
                let rates = (rate, self.mixer.rate());
                samples.clear();
                self.resampler
                    .process(&decoded, channels, rates, self.gain, &mut samples);
                let interrupted = || self.control.is_interrupted();
                self.mixer
                    .write(self.start.generation, &samples, interrupted)
            } else {
                self.report();
                if !self.control.is_audible() {
                    return Ok(());
                }
                let interrupted = || self.control.is_interrupted();
                let outcome = self.mixer.finish(self.start.generation, interrupted);
                if outcome == Outcome::Done {
                    self.send(AudioEvent::Ended);
                    return Ok(());
                }
                outcome
            };
            if outcome == Outcome::Replaced {
                return Ok(());
            }
        }
        Ok(())
    }

    fn send(&self, event: AudioEvent) {
        if self.control.is_audible() {
            let _ = self.updates.send((self.start.request, event));
        }
    }

    /// Tell that the song has started, and later where it is.
    fn report(&mut self) {
        let position = self.start.position;
        match self.reported {
            None => self.send(AudioEvent::State {
                position,
                playing: true,
            }),
            Some(at) if at.elapsed() < Duration::from_millis(500) => return,
            Some(_) => self.send(AudioEvent::Position(position)),
        }
        self.reported = Some(Instant::now());
    }

    /// Returns false if another song has taken over.
    fn seek(&mut self, position: u64) -> bool {
        if !self.source.seekable || !self.control.is_audible() {
            return true;
        }
        let Some(generation) = self.mixer.cut_own(self.start.generation) else {
            return false;
        };
        self.source.seek(position);
        self.start.generation = generation;
        self.start.position = position;
        self.resampler.reset();
        self.send(AudioEvent::Position(position));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_gain_follows_the_normalization() {
        assert_eq!(decibels("-6.0 dB"), Some(-6.0));
        assert_eq!(decibels("+1.5dB"), Some(1.5));
        assert_eq!(decibels("loud"), None);
        assert_eq!(gain(None, None), 1.0);
        assert_eq!(gain(Some(-6.0), Some(Normalization::Off)), 1.0);
        let of = |normalization| gain(Some(-6.0), Some(normalization));
        assert!((of(Normalization::Normal) - 0.501).abs() < 0.001);
        assert!(of(Normalization::Quiet) < of(Normalization::Normal));
        assert!(of(Normalization::Normal) < of(Normalization::Loud));
    }
}
