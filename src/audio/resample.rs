//! Streaming 32-tap Blackman-Harris windowed-sinc stereo resampler.
//!
//! Performs bit-exact passthrough when `src_rate == dst_rate` and applies an
//! anti-aliasing low-pass cutoff when downsampling (e.g., 96 kHz -> 48 kHz)
//! so each audio stream is resampled at most once into the mixer's native rate.
use std::f64::consts::PI;

const HALF_TAPS: usize = 16;
const TAPS: usize = HALF_TAPS * 2;
const HISTORY_CAP: usize = 256;

/// Streaming windowed-sinc stereo resampler with optional linear gain.
pub(in crate::audio) struct SincResampler {
    src_rate: u32,
    dst_rate: u32,
    /// Fractional read cursor inside `history` (measured in source frames).
    phase: f64,
    history: Vec<[f32; 2]>,
    primed: bool,
}

impl Default for SincResampler {
    fn default() -> Self {
        Self::new()
    }
}

impl SincResampler {
    pub(in crate::audio) fn new() -> Self {
        Self {
            src_rate: 0,
            dst_rate: 0,
            phase: 0.0,
            history: Vec::with_capacity(HISTORY_CAP),
            primed: false,
        }
    }

    pub(in crate::audio) fn reset(&mut self) {
        self.phase = 0.0;
        self.history.clear();
        self.primed = false;
    }

    /// Resample interleaved `f32` frames (`channels >= 1`) from `src_rate` to
    /// `dst_rate`, applying linear `gain`, and append stereo frames to `out`.
    pub(in crate::audio) fn process_interleaved(
        &mut self,
        input: &[f32],
        channels: usize,
        src_rate: u32,
        dst_rate: u32,
        gain: f32,
        out: &mut Vec<f32>,
    ) {
        let channels = channels.max(1);
        let total_frames = input.len() / channels;
        if total_frames == 0 || src_rate == 0 || dst_rate == 0 {
            return;
        }
        let frame_at = |i: usize| -> [f32; 2] {
            let base = i * channels;
            if channels == 1 {
                let s = input[base];
                [s, s]
            } else {
                [input[base], input[base + 1]]
            }
        };

        if src_rate == dst_rate {
            if self.src_rate != src_rate || self.dst_rate != dst_rate {
                self.reset();
                self.src_rate = src_rate;
                self.dst_rate = dst_rate;
            }
            out.reserve(total_frames * 2);
            if (gain - 1.0).abs() < 1e-6 {
                for i in 0..total_frames {
                    let f = frame_at(i);
                    out.push(f[0]);
                    out.push(f[1]);
                }
            } else {
                for i in 0..total_frames {
                    let f = frame_at(i);
                    out.push((f[0] * gain).clamp(-1.0, 1.0));
                    out.push((f[1] * gain).clamp(-1.0, 1.0));
                }
            }
            return;
        }

        if self.src_rate != src_rate || self.dst_rate != dst_rate {
            self.reset();
            self.src_rate = src_rate;
            self.dst_rate = dst_rate;
        }

        if !self.primed {
            let first = frame_at(0);
            self.history.clear();
            self.history.resize(HALF_TAPS, first);
            self.phase = HALF_TAPS as f64;
            self.primed = true;
        }

        self.history.reserve(total_frames);
        for i in 0..total_frames {
            self.history.push(frame_at(i));
        }

        let step = f64::from(src_rate) / f64::from(dst_rate);
        // Low-pass cutoff prevents aliasing when downsampling while keeping passband flat.
        let cutoff = if dst_rate < src_rate {
            (f64::from(dst_rate) / f64::from(src_rate)) * 0.94
        } else {
            0.98
        };

        let max_phase = (self.history.len().saturating_sub(HALF_TAPS)) as f64;
        let est_out = ((max_phase - self.phase).max(0.0) / step) as usize + 2;
        out.reserve(est_out * 2);

        while self.phase < max_phase {
            let center = self.phase.floor() as usize;
            let frac = self.phase - center as f64;
            let start = center - (HALF_TAPS - 1);
            let mut acc_l = 0.0_f64;
            let mut acc_r = 0.0_f64;
            let mut weight_sum = 0.0_f64;
            for k in 0..TAPS {
                let offset = (k as f64) - ((HALF_TAPS - 1) as f64) - frac;
                let w = windowed_sinc(offset, cutoff);
                let sample = self.history[start + k];
                acc_l += f64::from(sample[0]) * w;
                acc_r += f64::from(sample[1]) * w;
                weight_sum += w;
            }
            let scale = if weight_sum.abs() > 1e-12 {
                f64::from(gain) / weight_sum
            } else {
                f64::from(gain)
            };
            out.push((acc_l * scale).clamp(-1.0, 1.0) as f32);
            out.push((acc_r * scale).clamp(-1.0, 1.0) as f32);
            self.phase += step;
        }

        let drop_frames = (self.phase.floor() as usize).saturating_sub(HALF_TAPS);
        if drop_frames > 0 {
            self.history.drain(..drop_frames);
            self.phase -= drop_frames as f64;
        }
    }
}

#[inline]
fn windowed_sinc(x: f64, cutoff: f64) -> f64 {
    let half = HALF_TAPS as f64;
    if x.abs() >= half {
        return 0.0;
    }
    let sinc = if x.abs() < 1e-9 {
        cutoff
    } else {
        let arg = PI * cutoff * x;
        arg.sin() / (PI * x)
    };
    // 4-term Blackman-Harris window (~92 dB sidelobe rejection).
    let n = (x + half) / (2.0 * half);
    let a0 = 0.35875;
    let a1 = 0.48829;
    let a2 = 0.14128;
    let a3 = 0.01168;
    let w = a0 - a1 * (2.0 * PI * n).cos() + a2 * (4.0 * PI * n).cos() - a3 * (6.0 * PI * n).cos();
    sinc * w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_rate_is_bit_exact_passthrough() {
        let mut r = SincResampler::new();
        let input = [0.125_f32, -0.375, 0.5, -0.75, 0.25, 0.0];
        let mut out = Vec::new();
        r.process_interleaved(&input, 2, 48_000, 48_000, 1.0, &mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn preserves_dc_across_44100_to_48000_and_96000_to_48000() {
        for (src, dst) in [(44_100, 48_000), (96_000, 48_000), (48_000, 44_100)] {
            let mut r = SincResampler::new();
            let input = vec![0.4_f32; 4096 * 2];
            let mut out = Vec::new();
            r.process_interleaved(&input, 2, src, dst, 1.0, &mut out);
            assert!(out.len() > 1000, "{src}->{dst}");
            for &s in &out[64..out.len() - 64] {
                assert!((s - 0.4).abs() < 1e-4, "{src}->{dst}: got {s}");
            }
        }
    }

    #[test]
    fn downsampling_96khz_to_48khz_attenuates_ultrasonic_aliasing() {
        let mut r = SincResampler::new();
        let frames = 4096;
        // 36 kHz sine wave at 96 kHz — well above 48 kHz Nyquist (24 kHz).
        let mut input = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = (2.0 * PI * 36_000.0 * (i as f64) / 96_000.0).sin() as f32;
            input.push(v);
            input.push(v);
        }
        let mut out = Vec::new();
        r.process_interleaved(&input, 2, 96_000, 48_000, 1.0, &mut out);
        // Steady-state output after filter settling must be heavily attenuated (>55 dB).
        let peak = out[128..out.len() - 128]
            .iter()
            .fold(0.0_f32, |m, &x| m.max(x.abs()));
        assert!(
            peak < 0.002,
            "expected strong stopband attenuation, peak={peak}"
        );
    }
}
