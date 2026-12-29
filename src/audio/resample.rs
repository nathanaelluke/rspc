//! Changes the sample rate with a windowed sinc of 32 taps. Every stream goes
//! through this once at most, from its own rate to that of the output.
use std::f64::consts::PI;

const HALF_TAPS: usize = 16;

#[derive(Default)]
pub struct Resampler {
    rates: (u32, u32),
    /// The next place to read in `history`, in frames.
    phase: f64,
    history: Vec<[f32; 2]>,
}

impl Resampler {
    pub fn reset(&mut self) {
        self.history.clear();
    }

    /// Append interleaved samples as stereo with another rate and volume.
    pub fn process(
        &mut self,
        input: &[f32],
        channels: usize,
        rates: (u32, u32),
        gain: f32,
        out: &mut Vec<f32>,
    ) {
        if self.rates != rates {
            self.rates = rates;
            self.reset();
        }
        let frames = input
            .chunks_exact(channels)
            .map(|frame| [frame[0], frame[1.min(channels - 1)]]);
        let (from, to) = rates;
        if from == to {
            out.extend(frames.flatten().map(|sample| sample * gain));
            return;
        }
        if self.history.is_empty() {
            let Some(first) = frames.clone().next() else {
                return;
            };
            self.history.resize(HALF_TAPS, first);
            self.phase = HALF_TAPS as f64;
        }
        self.history.extend(frames);

        let step = f64::from(from) / f64::from(to);
        // A lower rate cannot carry the highest frequencies.
        let cutoff = if to < from { 0.94 / step } else { 0.98 };
        let end = (self.history.len() - HALF_TAPS) as f64;
        while self.phase < end {
            let center = self.phase as usize;
            let start = center + 1 - HALF_TAPS;
            let mut sum = [0.0; 2];
            let mut weights = 0.0;
            for (tap, frame) in self.history[start..].iter().take(2 * HALF_TAPS).enumerate() {
                let weight = windowed_sinc((start + tap) as f64 - self.phase, cutoff);
                sum[0] += f64::from(frame[0]) * weight;
                sum[1] += f64::from(frame[1]) * weight;
                weights += weight;
            }
            let scale = f64::from(gain) / weights;
            out.extend(sum.map(|sum| (sum * scale) as f32));
            self.phase += step;
        }
        let used = self.phase as usize - HALF_TAPS;
        self.history.drain(..used);
        self.phase -= used as f64;
    }
}

/// A sinc in a Blackman-Harris window, which rejects about 92 dB.
fn windowed_sinc(x: f64, cutoff: f64) -> f64 {
    let half = HALF_TAPS as f64;
    if x.abs() >= half {
        return 0.0;
    }
    let sinc = if x.abs() < 1e-9 {
        cutoff
    } else {
        (PI * cutoff * x).sin() / (PI * x)
    };
    let angle = PI * (x + half) / half;
    let window = 0.35875 - 0.48829 * angle.cos() + 0.14128 * (2.0 * angle).cos()
        - 0.01168 * (3.0 * angle).cos();
    sinc * window
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resample(input: &[f32], rates: (u32, u32)) -> Vec<f32> {
        let mut out = Vec::new();
        let mut resampler = Resampler::default();
        for part in input.chunks(1022) {
            resampler.process(part, 2, rates, 1.0, &mut out);
        }
        out
    }

    #[test]
    fn equal_rates_change_nothing() {
        let input = [0.125, -0.375, 0.5, -0.75, 0.25, 0.0];
        assert_eq!(resample(&input, (48_000, 48_000)), input);
    }

    #[test]
    fn a_constant_stays_the_same_at_every_rate() {
        for rates in [(44_100, 48_000), (96_000, 48_000), (48_000, 44_100)] {
            let out = resample(&[0.4; 8192], rates);
            let expected = 8192 * rates.1 as usize / rates.0 as usize;
            assert!(out.len().abs_diff(expected) < 100);
            assert!(out.iter().all(|sample| (sample - 0.4).abs() < 1e-4));
        }
    }

    #[test]
    fn frequencies_above_the_new_limit_disappear() {
        let sine = |i: usize| (2.0 * PI * 36_000.0 * i as f64 / 96_000.0).sin() as f32;
        let input: Vec<_> = (0..8192).map(|i| sine(i / 2)).collect();
        let out = resample(&input, (96_000, 48_000));
        assert!(out[128..].iter().all(|sample| sample.abs() < 0.002));
    }
}
