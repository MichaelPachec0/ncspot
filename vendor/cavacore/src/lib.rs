//! A rust rewrite of the [core processing engine] of cava.
//!
//! [core processing engine]: https://github.com/karlstav/cava/blob/master/CAVACORE.md
use std::sync::Arc;

use bounded_integer::BoundedU32;
use realfft::{num_complex::Complex, FftNum, RealFftPlanner, RealToComplex};

mod builder;
mod error;

pub use builder::{CavaBuilder, DEFAULT_NOISE_REDUCTION};
pub use error::Error;

/// A helper type to restrict the sample rate within the given range.
pub type SampleRate = BoundedU32<1, 384_000>;

#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Channels {
    Mono = 1,
    Stereo,
}

pub struct Cava {
    bars_per_channel: usize,
    sample_rate: u32,
    enable_autosens: bool,
    init_sens: bool,
    sens: f64,
    framerate: f64,
    frame_skip: f64,
    noise_reduction: f64,

    left: AudioData<f64>,
    right: Option<AudioData<f64>>,

    bass_hann_window: Box<[f64]>,
    mid_hann_window: Box<[f64]>,
    treble_hann_window: Box<[f64]>,

    input_buffer: Box<[f64]>,
    buffer_lower_cut_off: Box<[u32]>,
    buffer_upper_cut_off: Box<[u32]>,
    eq: Box<[f64]>,

    bass_cut_off_bar: i32,
    treble_cut_off_bar: i32,

    cava_fall: Box<[f64]>,
    cava_mem: Box<[f64]>,
    cava_peak: Box<[f64]>,
    prev_cava_out: Box<[f64]>,
}

impl Cava {
    pub fn make_output(&self) -> Box<[f64]> {
        let amount_channels = if self.right.is_some() { 2 } else { 1 };
        let total_amount_bars = self.bars_per_channel * amount_channels;

        vec![0.; total_amount_bars].into_boxed_slice()
    }

    pub fn execute(&mut self, input: &[f64], output: &mut [f64]) {
        if input.is_empty() {
            self.frame_skip += 1.;
        } else {
            self.framerate -= self.framerate / 64.;

            let amount_audio_channels = if self.right.is_some() { 2. } else { 1. };

            self.framerate += (self.sample_rate as f64 * amount_audio_channels * self.frame_skip)
                / input.len() as f64
                / 64.;

            self.frame_skip = 1.;

            let input_buffer_len = self.input_buffer.len();
            self.input_buffer
                .copy_within(..input_buffer_len - input.len(), input.len());
            // newest sample first, as C cavacore fills its buffer
            for (dst, src) in self.input_buffer[..input.len()]
                .iter_mut()
                .zip(input.iter().rev())
            {
                *dst = *src;
            }
        }

        // fill the bass, mid and treble buffers
        if let Some(right) = self.right.as_mut() {
            // bass
            for i in 0..self.left.in_bass.len() {
                right.in_bass[i] = self.input_buffer[i * 2] * self.bass_hann_window[i];
                self.left.in_bass[i] = self.input_buffer[i * 2 + 1] * self.bass_hann_window[i];
            }

            // mid
            for i in 0..self.left.in_mid.len() {
                right.in_mid[i] = self.input_buffer[i * 2] * self.mid_hann_window[i];
                self.left.in_mid[i] = self.input_buffer[i * 2 + 1] * self.mid_hann_window[i];
            }

            // treble
            for i in 0..self.left.in_treble.len() {
                right.in_treble[i] = self.input_buffer[i * 2] * self.treble_hann_window[i];
                self.left.in_treble[i] = self.input_buffer[i * 2 + 1] * self.treble_hann_window[i];
            }

            right
                .p_bass
                .process(&mut right.in_bass, &mut right.out_bass)
                .unwrap();
            right
                .p_mid
                .process(&mut right.in_mid, &mut right.out_mid)
                .unwrap();
            right
                .p_treble
                .process(&mut right.in_treble, &mut right.out_treble)
                .unwrap();
        } else {
            // bass
            for i in 0..self.left.in_bass.len() {
                self.left.in_bass[i] = self.input_buffer[i] * self.bass_hann_window[i];
            }

            // mid
            for i in 0..self.left.in_mid.len() {
                self.left.in_mid[i] = self.input_buffer[i] * self.mid_hann_window[i];
            }

            // treble
            for i in 0..self.left.in_treble.len() {
                self.left.in_treble[i] = self.input_buffer[i] * self.treble_hann_window[i];
            }
        }

        // fft goes brrrrrrr
        self.left
            .p_bass
            .process(&mut self.left.in_bass, &mut self.left.out_bass)
            .unwrap();
        self.left
            .p_mid
            .process(&mut self.left.in_mid, &mut self.left.out_mid)
            .unwrap();
        self.left
            .p_treble
            .process(&mut self.left.in_treble, &mut self.left.out_treble)
            .unwrap();

        // separate frequency bands
        for n in 0..self.bars_per_channel {
            let mut tmp_l = 0.;
            let mut tmp_r = 0.;

            // add upp FFT values within bands
            for i in self.buffer_lower_cut_off[n] as usize..=self.buffer_upper_cut_off[n] as usize {
                if n <= self.bass_cut_off_bar as usize {
                    tmp_l += self.left.out_bass[i].norm();
                    if let Some(right) = &self.right {
                        tmp_r += right.out_bass[i].norm();
                    }
                } else if (self.bass_cut_off_bar as usize..=self.treble_cut_off_bar as usize)
                    .contains(&n)
                {
                    tmp_l += self.left.out_mid[i].norm();
                    if let Some(right) = &self.right {
                        tmp_r += right.out_mid[i].norm();
                    }
                } else if (self.treble_cut_off_bar as usize) < n {
                    tmp_l += self.left.out_treble[i].norm();
                    if let Some(right) = &self.right {
                        tmp_r += right.out_treble[i].norm();
                    }
                }
            }

            // getting average multiply with eq
            tmp_l /= self.buffer_upper_cut_off[n] as f64 - self.buffer_lower_cut_off[n] as f64 + 1.;
            tmp_l *= self.eq[n];
            output[n] = tmp_l;

            if self.right.is_some() {
                tmp_r /=
                    self.buffer_upper_cut_off[n] as f64 - self.buffer_lower_cut_off[n] as f64 + 1.;
                tmp_r *= self.eq[n];
                output[n + self.bars_per_channel] = tmp_r;
            }
        }

        // applying sens or getting max value
        if self.enable_autosens {
            for val in output.iter_mut() {
                *val *= self.sens;
            }
        }

        // process [smoothing]
        let mut is_overshooting = false;
        // THONK: eeeh... what happens if noise_reduction equals zero??
        let gravity_mod = {
            let gravity_mod = (60. / self.framerate).powf(2.5) * 1.54 / self.noise_reduction;

            gravity_mod.max(1.)
        };

        let amount_channels = if self.right.is_some() { 2 } else { 1 };
        for (n, out) in output
            .iter_mut()
            .enumerate()
            .take(self.bars_per_channel * amount_channels)
        {
            // [smoothing]: falloff
            if *out < self.prev_cava_out[n] && self.noise_reduction > 0.1 {
                *out = self.cava_peak[n] * (1. - (self.cava_fall[n].powf(2.) * gravity_mod));

                if *out < 0.0 {
                    *out = 0.0;
                }
                self.cava_fall[n] += 0.028;
            } else {
                self.cava_peak[n] = *out;
                self.cava_fall[n] = 0.;
            }
            self.prev_cava_out[n] = *out;

            // [smoothing]: integral
            *out += self.cava_mem[n] * self.noise_reduction;
            self.cava_mem[n] = *out;
            if self.enable_autosens {
                // damp the memory the more, the nearer the bar is to the top, as C cavacore
                let diff = (1. - *out).max(0.);
                let div = 1. / (diff + 1.);
                self.cava_mem[n] *= 1. - div / 20.;

                // check if we overshoot target height
                if *out > 1. {
                    is_overshooting = true;
                }
            }
        }

        // calculating automatic sense adjustment
        if self.enable_autosens {
            if is_overshooting {
                self.sens *= 0.98;
                self.init_sens = false;
            } else {
                let is_silent = input.iter().all(|&v| v == 0.);
                if !is_silent {
                    self.sens *= 1.002;
                    if self.init_sens {
                        self.sens *= 1.1;
                    }
                }
            }
        }
    }
}

impl CavaBuilder {
    pub fn build(&self) -> Result<Cava, Vec<Error>> {
        self.sanity_check()?;

        let bars_per_channel = self.bars_per_channel;
        let sample_rate = self.sample_rate;
        let enable_autosens = self.enable_autosens;
        let init_sens = true;
        let sens = 1.;
        let framerate = 75.;
        let frame_skip = 1.;
        let noise_reduction = self.noise_reduction;

        let treble_buffer_size = self.compute_treble_buffer_size();
        let (left, right): (AudioData<f64>, Option<AudioData<f64>>) = {
            let left = AudioData::new(treble_buffer_size);
            let right = match self.audio_channels {
                Channels::Mono => None,
                Channels::Stereo => Some(AudioData::new(treble_buffer_size)),
            };
            (left, right)
        };

        let bass_hann_window = compute_hann_window(left.in_bass.len());
        let mid_hann_window = compute_hann_window(left.in_mid.len());
        let treble_hann_window = compute_hann_window(left.in_treble.len());

        let input_buffer =
            vec![0.0; left.in_bass.len() * self.audio_channels as usize].into_boxed_slice();

        let mut buffer_lower_cut_off = vec![0; bars_per_channel + 1].into_boxed_slice();
        let mut buffer_upper_cut_off = vec![0; bars_per_channel + 1].into_boxed_slice();
        let mut eq = vec![0.; bars_per_channel + 1].into_boxed_slice();
        let mut cut_off_frequency = vec![0f64; bars_per_channel + 1].into_boxed_slice();

        let total_amount_bars = bars_per_channel * self.audio_channels as usize;
        let cava_fall = vec![0.0; total_amount_bars].into_boxed_slice();
        let cava_mem = vec![0.0; total_amount_bars].into_boxed_slice();
        let cava_peak = vec![0.0; total_amount_bars].into_boxed_slice();
        let prev_cava_out = vec![0.0; total_amount_bars].into_boxed_slice();

        // process: calculate cutoff frequencies and eq
        let bass_cut_off = 100.;
        let treble_cut_off = 500.;

        // calculate frequency constant (used to distribute bars across the frequency band)
        let frequency_constant = (self.freq_range.start as f64 / self.freq_range.end as f64)
            .log10()
            / (1. / (self.bars_per_channel as f64 + 1.) - 1.);

        let mut relative_cut_off = vec![0.; self.bars_per_channel + 1].into_boxed_slice();
        let mut bass_cut_off_bar = -1;
        let mut treble_cut_off_bar = -1;
        let mut first_bar = true;
        let mut first_treble_bar = 0;
        let mut bar_buffer = vec![0; self.bars_per_channel + 1];

        for n in 0..bars_per_channel + 1 {
            let mut bar_distribution_coefficient = -frequency_constant;
            bar_distribution_coefficient +=
                (n as f64 + 1.) / (bars_per_channel as f64 + 1.) * frequency_constant;

            cut_off_frequency[n] =
                self.freq_range.end as f64 * 10f64.powf(bar_distribution_coefficient);

            if n > 0 {
                // what?
                let condition = cut_off_frequency[n - 1] >= cut_off_frequency[n]
                    && cut_off_frequency[n - 1] > bass_cut_off;

                if condition {
                    cut_off_frequency[n] = cut_off_frequency[n - 1]
                        + (cut_off_frequency[n - 1] - cut_off_frequency[n - 2]);
                }
            }

            relative_cut_off[n] = cut_off_frequency[n] / (self.sample_rate as f64 / 2.);

            // some random magic?
            eq[n] = cut_off_frequency[n].powf(1.);
            eq[n] /= 2f64.powf(29.);
            eq[n] /= (left.in_bass.len() as f64).log2();

            if cut_off_frequency[n] < bass_cut_off {
                // BASS
                bar_buffer[n] = 1;
                buffer_lower_cut_off[n] =
                    (relative_cut_off[n] * (left.in_bass.len() as u32 / 2) as f64) as u32;
                bass_cut_off_bar += 1;
                treble_cut_off_bar += 1;
                if bass_cut_off_bar > 0 {
                    first_bar = false;
                }

                if buffer_lower_cut_off[n] > left.in_bass.len() as u32 / 2 {
                    buffer_lower_cut_off[n] = left.in_bass.len() as u32 / 2;
                }
            } else if cut_off_frequency[n] > bass_cut_off && cut_off_frequency[n] < treble_cut_off {
                // MID
                bar_buffer[n] = 2;
                buffer_lower_cut_off[n] =
                    (relative_cut_off[n] * (left.in_mid.len() as u32 / 2) as f64) as u32;
                treble_cut_off_bar += 1;

                if (treble_cut_off_bar - bass_cut_off_bar) == 1 {
                    first_bar = true;
                    if n > 0 {
                        buffer_upper_cut_off[n - 1] =
                            (relative_cut_off[n] * (left.in_bass.len() as u32 / 2) as f64) as u32;
                    }
                } else {
                    first_bar = false;
                }

                if buffer_lower_cut_off[n] > left.in_mid.len() as u32 / 2 {
                    buffer_lower_cut_off[n] = left.in_mid.len() as u32 / 2;
                }
            } else {
                // TREBLE
                bar_buffer[n] = 3;
                buffer_lower_cut_off[n] =
                    (relative_cut_off[n] * (left.in_treble.len() as u32 / 2) as f64) as u32;
                first_treble_bar += 1;
                if first_treble_bar == 1 {
                    first_bar = true;
                    if n > 0 {
                        buffer_upper_cut_off[n - 1] =
                            (relative_cut_off[n] * (left.in_mid.len() as u32 / 2) as f64) as u32;
                    }
                } else {
                    first_bar = false;
                }

                if buffer_lower_cut_off[n] > left.in_treble.len() as u32 / 2 {
                    buffer_lower_cut_off[n] = left.in_treble.len() as u32 / 2;
                }
            }

            if n > 0 {
                if !first_bar {
                    buffer_upper_cut_off[n - 1] = buffer_lower_cut_off[n].saturating_sub(1);

                    if buffer_lower_cut_off[n] <= buffer_lower_cut_off[n - 1] {
                        let mut room_for_more = false;

                        if bar_buffer[n] == 1 {
                            if buffer_lower_cut_off[n - 1] + 1 < left.in_bass.len() as u32 / 2 + 1 {
                                room_for_more = true;
                            }
                        } else if bar_buffer[n] == 2 {
                            if buffer_lower_cut_off[n - 1] + 1 < left.in_mid.len() as u32 / 2 + 1 {
                                room_for_more = true;
                            }
                        } else if bar_buffer[n] == 3
                            && buffer_lower_cut_off[n - 1] + 1 < left.in_treble.len() as u32 / 2 + 1
                        {
                            room_for_more = true;
                        }

                        if room_for_more {
                            // push the spectrum up
                            buffer_lower_cut_off[n] = buffer_lower_cut_off[n - 1] + 1;
                            buffer_upper_cut_off[n - 1] = buffer_lower_cut_off[n] - 1;

                            // calculate new cut off frequency
                            if bar_buffer[n] == 1 {
                                relative_cut_off[n] = buffer_lower_cut_off[n] as f64
                                    / (left.in_bass.len() as f64 / 2.);
                            } else if bar_buffer[n] == 2 {
                                relative_cut_off[n] = buffer_lower_cut_off[n] as f64
                                    / (left.in_mid.len() as f64 / 2.);
                            } else if bar_buffer[n] == 3 {
                                relative_cut_off[n] = buffer_lower_cut_off[n] as f64
                                    / (left.in_treble.len() as f64 / 2.);
                            }

                            cut_off_frequency[n] =
                                relative_cut_off[n] * (self.sample_rate as f64 / 2.);
                        }
                    }
                } else if buffer_upper_cut_off[n - 1] <= buffer_lower_cut_off[n - 1] {
                    buffer_upper_cut_off[n - 1] = buffer_lower_cut_off[n - 1] + 1;
                }
            }
        }

        Ok(Cava {
            bars_per_channel,
            sample_rate,
            enable_autosens,
            init_sens,
            sens,
            framerate,
            frame_skip,
            noise_reduction,
            left,
            right,
            bass_hann_window,
            mid_hann_window,
            treble_hann_window,
            input_buffer,
            buffer_lower_cut_off,
            buffer_upper_cut_off,
            eq,
            bass_cut_off_bar,
            treble_cut_off_bar,
            cava_fall,
            cava_mem,
            cava_peak,
            prev_cava_out,
        })
    }
}

struct AudioData<F: FftNum> {
    p_bass: Arc<dyn RealToComplex<F>>,
    p_mid: Arc<dyn RealToComplex<F>>,
    p_treble: Arc<dyn RealToComplex<F>>,

    out_bass: Vec<Complex<F>>,
    out_mid: Vec<Complex<F>>,
    out_treble: Vec<Complex<F>>,

    in_bass: Vec<F>,
    in_mid: Vec<F>,
    in_treble: Vec<F>,
}

impl<F: FftNum> AudioData<F> {
    pub fn new(treble_buffer_size: usize) -> Self {
        let mut planner = RealFftPlanner::new();

        let bass = planner.plan_fft_forward(treble_buffer_size * 8);
        let mid = planner.plan_fft_forward(treble_buffer_size * 4);
        let treble = planner.plan_fft_forward(treble_buffer_size);

        let out_bass = bass.make_output_vec();
        let out_mid = mid.make_output_vec();
        let out_treble = treble.make_output_vec();

        let in_bass = bass.make_input_vec();
        let in_mid = mid.make_input_vec();
        let in_treble = treble.make_input_vec();

        Self {
            p_bass: bass,
            p_mid: mid,
            p_treble: treble,

            out_bass,
            out_mid,
            out_treble,

            in_bass,
            in_mid,
            in_treble,
        }
    }
}

fn compute_hann_window(buffer_size: usize) -> Box<[f64]> {
    let mut hann_window = Vec::with_capacity(buffer_size);

    for i in 0..buffer_size {
        let multiplier =
            0.5 * (1. - (2. * std::f64::consts::PI * i as f64 / (buffer_size as f64 - 1.)).cos());
        hann_window.push(multiplier);
    }

    hann_window.into_boxed_slice()
}

#[cfg(test)]
mod tests {
    mod damping {
        use crate::{Cava, CavaBuilder};
        use std::num::NonZeroUsize;

        /// A cava with 16 bars per channel.
        fn build(autosens: bool) -> Cava {
            CavaBuilder::default()
                .bars_per_channel(NonZeroUsize::new(16).unwrap())
                .enable_autosens(autosens)
                .build()
                .unwrap()
        }

        /// One `execute` of a stereo 1 kHz tone at half the 16-bit range.
        fn feed_tone(cava: &mut Cava) -> Box<[f64]> {
            let mut out = cava.make_output();
            let input: Vec<f64> = (0..2 * 4096)
                .map(|i| {
                    let t = (i / 2) as f64 / 44_100.;
                    16_384. * (2. * std::f64::consts::PI * 1_000. * t).sin()
                })
                .collect();
            cava.execute(&input, &mut out);
            out
        }

        /// A cava with 16 bars per channel after one `execute` on a stereo 1 kHz tone.
        fn run(autosens: bool) -> (Cava, Box<[f64]>) {
            let mut cava = build(autosens);
            let out = feed_tone(&mut cava);
            (cava, out)
        }

        fn top(out: &[f64]) -> f64 {
            out.iter().copied().fold(0., f64::max)
        }

        /// A fresh autosens cava after its first `execute` of the tone, with `sens` set so the
        /// output peaks at `peak` (from a fresh state the output is the analysis times
        /// `sens`), and the `sens` it started from.
        fn peaking_at(peak: f64) -> (Cava, Box<[f64]>, f64) {
            let (_, out) = run(true);
            let mut cava = build(true);
            let sens = peak / top(&out);
            cava.sens = sens;
            let out = feed_tone(&mut cava);
            (cava, out, sens)
        }

        #[test]
        fn autosens_damps_the_memory_like_c() {
            let (cava, out) = run(true);
            assert!(out.iter().any(|v| *v > 0.), "{out:?}");
            for (n, (mem, v)) in cava.cava_mem.iter().zip(out.iter()).enumerate() {
                // C cavacore 0.9.1: diff = 1 - out, at least 0; div = 1 / (diff + 1);
                // cava_mem[n] = out * (1 - div / 20), the output itself left undamped.
                let div = 1. / ((1. - v).max(0.) + 1.);
                let want = v * (1. - div / 20.);
                assert!(
                    (mem - want).abs() <= 1e-12 * want.abs().max(1.),
                    "bar {n}: {mem} != {want}"
                );
            }
        }

        #[test]
        fn damping_above_the_top_counts_the_distance_as_zero() {
            let (cava, out, _) = peaking_at(1.02);
            assert!((top(&out) - 1.02).abs() < 1e-9, "{out:?}");
            for (n, (mem, v)) in cava.cava_mem.iter().zip(out.iter()).enumerate() {
                if *v > 1. {
                    // diff = max(1 - out, 0) = 0, so div = 1.
                    let want = v * (1. - 1. / 20.);
                    assert!((mem - want).abs() <= 1e-12, "bar {n}: {mem} != {want}");
                }
            }
        }

        #[test]
        fn overshoot_is_decided_on_the_undamped_output() {
            // The output tops 1 while its damped memory, 1.02 * 0.95, stays under it: C
            // cavacore 0.9.1 still counts that as an overshoot and lowers the sensitivity.
            let (cava, out, sens) = peaking_at(1.02);
            assert!(cava.cava_mem.iter().all(|m| *m < 1.), "{:?}", cava.cava_mem);
            assert!(out.iter().any(|v| *v > 1.), "{out:?}");
            let want = sens * 0.98;
            assert!((cava.sens - want).abs() <= 1e-12, "{} != {want}", cava.sens);
            assert!(!cava.init_sens);
        }

        #[test]
        fn without_autosens_the_memory_is_the_output() {
            let (cava, out) = run(false);
            assert!(out.iter().any(|v| *v > 0.), "{out:?}");
            assert_eq!(&cava.cava_mem[..], &out[..]);
        }
    }

    mod audio_data {
        use crate::AudioData;

        #[test]
        fn buffer_size() {
            let treble_buffer_size = 128 * 4;

            let audio_data: AudioData<f32> = AudioData::new(treble_buffer_size);

            assert_eq!(audio_data.in_bass.len(), treble_buffer_size * 8);
            assert_eq!(audio_data.in_mid.len(), treble_buffer_size * 4);
            assert_eq!(audio_data.in_treble.len(), treble_buffer_size);
        }
    }
}
