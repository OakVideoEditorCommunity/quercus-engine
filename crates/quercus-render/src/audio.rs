// Quercus Video Editor - Non-Linear Video Editor
// Copyright (C) 2026 Quercus Team
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! Audio loudness analysis and the sequence master-bus effect setting.
//!
//! [`measure_loudness`] and [`measure_loudness_with_layout`] approximate
//! EBU R128 / ITU-R BS.1770 integrated loudness from an interleaved f32
//! buffer: K-weighting (high shelf + high pass), 400 ms blocks with 75 %
//! overlap, the -70 LUFS absolute gate and the -10 dB relative gate, then
//! the gated mean power. It is a measurement approximation, not a certified
//! R128 meter:
//!
//! - [`measure_loudness`] uses uniform 1.0 channel weights because it takes
//!   only a channel count; [`measure_loudness_with_layout`] applies
//!   BS.1770-4 per-channel weights (LFE = 0.0, surround Ls/Rs = 1.41,
//!   front/center = 1.0) from an FFmpeg native channel-layout bitmask;
//! - the reported peak is a 4x oversampled cubic-interpolation peak, not a
//!   spec-compliant 4x FIR true-peak meter;
//! - a buffer shorter than one 400 ms block is measured as one block
//!   instead of producing no measurement.
//!
//! The module also owns the persisted master-bus chain shape. Bus effects
//! live in the project's settings map under
//! [`AUDIO_BUS_EFFECTS_SETTING`], keyed by sequence identity, so preview,
//! export and the render worker all read the same chain and it survives a
//! project save.

use std::collections::HashMap;

use quercus_node::value::NodeValue;
use serde::{Deserialize, Serialize};

use crate::ticket::MontageAudioEffect;

/// Sample a scalar audio envelope at absolute sequence time.
pub fn audio_envelope_at(
	track: Option<&quercus_node::keyframe::KeyframeTrack>,
	fallback: f64,
	time: quercus_core::Rational,
) -> f64 {
	match track.and_then(|track| track.value_at(time)) {
		Some(NodeValue::Float(value)) => value,
		_ => fallback,
	}
}

/// Project-settings key holding the per-sequence master-bus chains.
///
/// The value is a JSON object `{"<sequence identity>": [effect, ...]}`.
/// An absent key (the common case) means no bus processing.
pub const AUDIO_BUS_EFFECTS_SETTING: &str = "quercus.audio.bus_effects";

/// Result of [`measure_loudness`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LoudnessMeasurement {
	/// Gated integrated loudness in LUFS. `f64::NEG_INFINITY` for silence
	/// (or invalid/empty input).
	pub integrated_lufs: f64,
	/// Approximate true peak in dBFS. `f64::NEG_INFINITY` for silence.
	pub peak_dbfs: f64,
}

/// Gain adjustment computed by [`normalization_gain`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LoudnessNormalization {
	/// Gain adjustment in dB (`target_lufs - measured.integrated_lufs`,
	/// reduced when `max_true_peak_dbfs` clamps the boost).
	pub gain_db: f64,
	/// Linear gain multiplier (`10^(gain_db / 20)`).
	pub linear_gain: f64,
	/// `true` when `max_true_peak_dbfs` capped the gain below the
	/// unconstrained target delta.
	pub peak_clamped: bool,
}

/// Compute the gain adjustment needed to normalize `measured` to
/// `target_lufs`, optionally capping gain so the predicted true peak stays
/// at or below `max_true_peak_dbfs`.
///
/// For two-pass export workflows, measure the target range with
/// [`measure_loudness`], compute the adjustment here (or call
/// `EditorSession::normalize_loudness`), apply it to the clip or master
/// bus, and then run export.
///
/// Returns `None` for silent/unmeasurable audio (`!integrated_lufs.is_finite()`),
/// non-finite `target_lufs` or `max_true_peak_dbfs`, non-finite `peak_dbfs`
/// when peak-guarding is enabled, or when the resulting linear gain overflows
/// or underflows to zero.
pub fn normalization_gain(
	measured: LoudnessMeasurement,
	target_lufs: f64,
	max_true_peak_dbfs: Option<f64>,
) -> Option<LoudnessNormalization> {
	if !measured.integrated_lufs.is_finite() || !target_lufs.is_finite() {
		return None;
	}
	let raw_gain_db = target_lufs - measured.integrated_lufs;
	let (gain_db, peak_clamped) = match max_true_peak_dbfs {
		None => (raw_gain_db, false),
		Some(ceiling_dbfs) => {
			if !ceiling_dbfs.is_finite() || !measured.peak_dbfs.is_finite() {
				return None;
			}
			let max_gain_db = ceiling_dbfs - measured.peak_dbfs;
			if raw_gain_db > max_gain_db {
				(max_gain_db, true)
			} else {
				(raw_gain_db, false)
			}
		}
	};
	if !gain_db.is_finite() {
		return None;
	}
	let linear_gain = 10f64.powf(gain_db / 20.0);
	if !linear_gain.is_finite() || linear_gain <= 0.0 {
		return None;
	}
	Some(LoudnessNormalization {
		gain_db,
		linear_gain,
		peak_clamped,
	})
}

/// One stored bus-effect parameter (only finite scalar values are
/// persisted; the built-in bus effects are all float-parameter kernels).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct StoredBusParam {
	input: String,
	value: f64,
}

/// One stored bus effect. Kept separate from [`MontageAudioEffect`] so the
/// setting has a plain JSON shape independent of the node-value wire enum.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct StoredBusEffect {
	#[serde(default)]
	type_id: String,
	#[serde(default = "stored_enabled_default")]
	enabled: bool,
	#[serde(default)]
	params: Vec<StoredBusParam>,
}

fn stored_enabled_default() -> bool {
	true
}

impl StoredBusEffect {
	/// Build the persisted form of a bus effect.
	///
	/// Copies `effect` into the plain-JSON [`StoredBusEffect`] shape: the type id
	/// and enabled flag are kept, and only finite scalar parameter values survive
	/// (non-finite or non-scalar values are dropped). Keeping a separate shape
	/// decouples the saved setting from the node-value wire enum.
	fn from_effect(effect: &MontageAudioEffect) -> Self {
		StoredBusEffect {
			type_id: effect.type_id.clone(),
			enabled: effect.enabled,
			params: effect
				.params
				.iter()
				.filter_map(|(input, value)| {
					let value = value.to_double();
					value.is_finite().then(|| StoredBusParam {
						input: input.clone(),
						value,
					})
				})
				.collect(),
		}
	}

	fn to_effect(&self) -> MontageAudioEffect {
		MontageAudioEffect {
			type_id: self.type_id.clone(),
			enabled: self.enabled,
			params: self
				.params
				.iter()
				.map(|param| (param.input.clone(), NodeValue::Float(param.value)))
				.collect(),
			..Default::default()
		}
	}
}

type StoredBuses = HashMap<String, Vec<StoredBusEffect>>;

fn parse_buses(text: &str) -> StoredBuses {
	serde_json::from_str(text).unwrap_or_default()
}

/// Load the master-bus chain for `sequence` from a project settings map.
///
/// Malformed or legacy settings degrade to an empty chain; the function
/// never fails and never mutates the map.
pub fn load_bus_effects(
	settings: &HashMap<String, String>,
	sequence: u64,
) -> Vec<MontageAudioEffect> {
	let Some(text) = settings.get(AUDIO_BUS_EFFECTS_SETTING) else {
		return Vec::new();
	};
	parse_buses(text)
		.get(&sequence.to_string())
		.map(|effects| effects.iter().map(StoredBusEffect::to_effect).collect())
		.unwrap_or_default()
}

/// Store (or clear) the master-bus chain for `sequence` in a project
/// settings map.
///
/// An empty chain removes the sequence entry; when no sequence has a
/// chain left the setting key itself is removed so a project without bus
/// processing keeps its settings map unchanged.
pub fn store_bus_effects(
	settings: &mut HashMap<String, String>,
	sequence: u64,
	effects: &[MontageAudioEffect],
) -> Result<(), String> {
	let mut buses = settings
		.get(AUDIO_BUS_EFFECTS_SETTING)
		.map(|text| parse_buses(text))
		.unwrap_or_default();
	let key = sequence.to_string();
	if effects.is_empty() {
		buses.remove(&key);
	} else {
		buses.insert(
			key,
			effects.iter().map(StoredBusEffect::from_effect).collect(),
		);
	}
	if buses.is_empty() {
		settings.remove(AUDIO_BUS_EFFECTS_SETTING);
	} else {
		let text = serde_json::to_string(&buses)
			.map_err(|e| format!("serialize audio bus effects: {e}"))?;
		settings.insert(AUDIO_BUS_EFFECTS_SETTING.to_string(), text);
	}
	Ok(())
}

/// Approximate true peak of an interleaved buffer: the sample peak and the
/// 4x cubic (Catmull-Rom) interpolated points between neighbouring
/// samples. Returns linear amplitude, `0.0` for empty/silent input.
fn true_peak(samples: &[f32], channels: usize) -> f64 {
	let frames = samples.len() / channels;
	if frames == 0 {
		return 0.0;
	}
	let sample_at = |channel: usize, frame: isize| -> f64 {
		let frame = frame.clamp(0, frames as isize - 1) as usize;
		f64::from(samples[frame * channels + channel])
	};
	let mut peak = 0.0f64;
	for channel in 0..channels {
		for frame in 0..frames {
			peak = peak.max(sample_at(channel, frame as isize).abs());
		}
		// Cubic interpolation between every pair of samples catches most
		// inter-sample overshoot that a sample-peak meter misses.
		for frame in 0..frames.saturating_sub(1) {
			let p0 = sample_at(channel, frame as isize - 1);
			let p1 = sample_at(channel, frame as isize);
			let p2 = sample_at(channel, frame as isize + 1);
			let p3 = sample_at(channel, frame as isize + 2);
			for step in 1..4 {
				let t = step as f64 / 4.0;
				let value = 0.5
					* ((2.0 * p1)
						+ (-p0 + p2) * t
						+ (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t * t
						+ (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t * t * t);
				peak = peak.max(value.abs());
			}
		}
	}
	peak
}

/// One biquad section in transposed direct form II.
#[derive(Clone, Copy, Debug)]
struct Biquad {
	b0: f64,
	b1: f64,
	b2: f64,
	a1: f64,
	a2: f64,
	z1: f64,
	z2: f64,
}

impl Biquad {
	/// Construct a biquad from its coefficients.
	///
	/// `b0`, `b1`, `b2` are the feed-forward coefficients and `a1`, `a2` the
	/// feedback ones, with `a0` assumed already normalized to 1 (the K-weighting
	/// builder divides by `a0` before calling). Both state variables start at zero.
	/// The section runs in transposed direct form II (see `process`), so the
	/// coefficients must come from a stable filter design.
	fn new(b0: f64, b1: f64, b2: f64, a1: f64, a2: f64) -> Self {
		Biquad {
			b0,
			b1,
			b2,
			a1,
			a2,
			z1: 0.0,
			z2: 0.0,
		}
	}

	fn process(&mut self, x: f64) -> f64 {
		let y = self.b0 * x + self.z1;
		self.z1 = self.b1 * x - self.a1 * y + self.z2;
		self.z2 = self.b2 * x - self.a2 * y;
		y
	}
}

/// BS.1770 K-weighting stages for `rate` (the pyloudnorm formulation of
/// the ITU high-shelf + high-pass pair, which reduces to the published
/// 48 kHz coefficients).
fn k_weighting(rate: f64) -> (Biquad, Biquad) {
	let rate = rate.max(1.0);
	let pi = std::f64::consts::PI;

	// Stage 1: +4 dB high shelf at ~1.68 kHz.
	let f0 = 1681.974_450_955_533;
	let gain_db = 3.999_843_853_973_347;
	let q = 0.707_175_236_955_419_6;
	let k = (pi * f0 / rate).tan();
	let vh = 10f64.powf(gain_db / 20.0);
	let vb = vh.powf(0.499_666_774_154_541_6);
	let a0 = 1.0 + k / q + k * k;
	let shelf = Biquad::new(
		(vh + vb * k / q + k * k) / a0,
		2.0 * (k * k - vh) / a0,
		(vh - vb * k / q + k * k) / a0,
		2.0 * (k * k - 1.0) / a0,
		(1.0 - k / q + k * k) / a0,
	);

	// Stage 2: 38 Hz high pass.
	let f0 = 38.135_470_876_024_44;
	let q = 0.500_327_037_323_877_3;
	let k = (pi * f0 / rate).tan();
	let a0 = 1.0 + k / q + k * k;
	let high_pass = Biquad::new(
		1.0 / a0,
		-2.0 / a0,
		1.0 / a0,
		2.0 * (k * k - 1.0) / a0,
		(1.0 - k / q + k * k) / a0,
	);

	(shelf, high_pass)
}

/// FFmpeg native channel-mask bits for ITU-R BS.1770-4 loudness weighting.
const AV_CH_LOW_FREQUENCY: u64 = 1 << 3;
const AV_CH_BACK_LEFT: u64 = 1 << 4;
const AV_CH_BACK_RIGHT: u64 = 1 << 5;
const AV_CH_SIDE_LEFT: u64 = 1 << 9;
const AV_CH_SIDE_RIGHT: u64 = 1 << 10;
const AV_CH_LOW_FREQUENCY_2: u64 = 1 << 35;

/// Derive ITU-R BS.1770-4 per-channel power weights in FFmpeg native ascending
/// bit order for `channel_layout`: LFE channels get `0.0` (excluded from
/// integrated loudness), surround left/right (`BL`/`BR`/`SL`/`SR`) get `1.41`
/// (~+1.5 dB), and front/center/other channels get `1.0`.
fn bs1770_channel_weights(channel_layout: u64) -> Vec<f64> {
	let mut weights = Vec::with_capacity(channel_layout.count_ones() as usize);
	let mut remaining = channel_layout;
	while remaining != 0 {
		let bit = remaining & remaining.wrapping_neg();
		let weight = if (bit & (AV_CH_LOW_FREQUENCY | AV_CH_LOW_FREQUENCY_2)) != 0 {
			0.0
		} else if (bit & (AV_CH_BACK_LEFT | AV_CH_BACK_RIGHT | AV_CH_SIDE_LEFT | AV_CH_SIDE_RIGHT))
			!= 0
		{
			1.41
		} else {
			1.0
		};
		weights.push(weight);
		remaining &= remaining - 1;
	}
	weights
}

/// Approximate integrated loudness (LUFS) and true peak (dBFS) of an
/// interleaved f32 buffer with uniform channel weights (`1.0`).
///
/// `samples` is interleaved by `channels`; `rate` is the sample rate in
/// Hz. The buffer is K-weighted, split into 400 ms blocks with 75 %
/// overlap, absolute-gated at -70 LUFS and relative-gated at -10 dB below
/// the absolute-gated mean, then the surviving block powers are averaged.
/// Silence returns `f64::NEG_INFINITY` for both fields.
pub fn measure_loudness(samples: &[f32], rate: u32, channels: u16) -> LoudnessMeasurement {
	let channels = channels as usize;
	if channels == 0 {
		return LoudnessMeasurement {
			integrated_lufs: f64::NEG_INFINITY,
			peak_dbfs: f64::NEG_INFINITY,
		};
	}
	let weights = vec![1.0f64; channels];
	measure_loudness_weighted(samples, rate, &weights)
}

/// Approximate integrated loudness (LUFS) and true peak (dBFS) of an
/// interleaved f32 buffer using ITU-R BS.1770-4 channel weights derived from
/// an FFmpeg native `channel_layout` bitmask.
///
/// Channels follow FFmpeg's ascending bit order (`0x3` = stereo, `0x60F` =
/// 5.1 side, `0x3F` = 5.1 back): LFE channels are excluded from integrated
/// loudness (`G_i = 0.0`) while still included in `peak_dbfs`, surround
/// channels (`BL`/`BR`/`SL`/`SR`) carry `G_i = 1.41` (+1.5 dB), and
/// front/center channels carry `G_i = 1.0`. Mono (`0x4`) and stereo (`0x3`)
/// match [`measure_loudness`] identically.
pub fn measure_loudness_with_layout(
	samples: &[f32],
	rate: u32,
	channel_layout: u64,
) -> LoudnessMeasurement {
	if channel_layout == 0 {
		return LoudnessMeasurement {
			integrated_lufs: f64::NEG_INFINITY,
			peak_dbfs: f64::NEG_INFINITY,
		};
	}
	let weights = bs1770_channel_weights(channel_layout);
	measure_loudness_weighted(samples, rate, &weights)
}

fn measure_loudness_weighted(samples: &[f32], rate: u32, weights: &[f64]) -> LoudnessMeasurement {
	let channels = weights.len();
	if channels == 0 || rate == 0 || samples.len() < channels {
		return LoudnessMeasurement {
			integrated_lufs: f64::NEG_INFINITY,
			peak_dbfs: f64::NEG_INFINITY,
		};
	}
	let frames = samples.len() / channels;
	let rate_f = f64::from(rate);
	let peak = true_peak(samples, channels);
	let peak_dbfs = if peak > 0.0 {
		20.0 * peak.log10()
	} else {
		f64::NEG_INFINITY
	};

	// K-weight each weighted channel into a planar buffer for block analysis.
	let (shelf_coeffs, high_pass_coeffs) = k_weighting(rate_f);
	let mut planar = vec![Vec::new(); channels];
	for (channel, &weight) in weights.iter().enumerate() {
		if weight <= 0.0 {
			continue;
		}
		let mut shelf = shelf_coeffs;
		let mut high_pass = high_pass_coeffs;
		let mut lane = Vec::with_capacity(frames);
		for frame in 0..frames {
			let x = f64::from(samples[frame * channels + channel]);
			lane.push(high_pass.process(shelf.process(x)));
		}
		planar[channel] = lane;
	}

	let block_frames = (rate_f * 0.4).round().max(1.0) as usize;
	let hop = (block_frames / 4).max(1);
	// A short buffer is one block, not "no measurement".
	let starts: Vec<usize> = if frames < block_frames {
		vec![0]
	} else {
		(0..=frames - block_frames).step_by(hop).collect()
	};
	let block_len = if frames < block_frames {
		frames
	} else {
		block_frames
	};
	if block_len == 0 {
		return LoudnessMeasurement {
			integrated_lufs: f64::NEG_INFINITY,
			peak_dbfs,
		};
	}

	let mut powers = Vec::with_capacity(starts.len());
	for start in starts {
		let end = (start + block_len).min(frames);
		let mut sum = 0.0f64;
		for (channel, &weight) in weights.iter().enumerate() {
			if weight <= 0.0 {
				continue;
			}
			let mut square_sum = 0.0f64;
			for value in &planar[channel][start..end] {
				square_sum += value * value;
			}
			sum += weight * (square_sum / (end - start) as f64);
		}
		powers.push(sum);
	}

	let block_loudness = |power: f64| -> f64 {
		if power <= 0.0 {
			f64::NEG_INFINITY
		} else {
			-0.691 + 10.0 * power.log10()
		}
	};
	// Absolute gate at -70 LUFS.
	let absolute: Vec<f64> = powers
		.iter()
		.copied()
		.filter(|power| block_loudness(*power) > -70.0)
		.collect();
	if absolute.is_empty() {
		return LoudnessMeasurement {
			integrated_lufs: f64::NEG_INFINITY,
			peak_dbfs,
		};
	}
	let mean_absolute = absolute.iter().sum::<f64>() / absolute.len() as f64;
	let relative_gate = block_loudness(mean_absolute) - 10.0;
	let gated: Vec<f64> = absolute
		.into_iter()
		.filter(|power| block_loudness(*power) > relative_gate)
		.collect();
	let integrated = if gated.is_empty() {
		f64::NEG_INFINITY
	} else {
		block_loudness(gated.iter().sum::<f64>() / gated.len() as f64)
	};
	LoudnessMeasurement {
		integrated_lufs: integrated,
		peak_dbfs,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sine(frequency: f64, amplitude: f64, rate: u32, seconds: f64) -> Vec<f32> {
		let frames = (f64::from(rate) * seconds) as usize;
		(0..frames)
			.map(|frame| {
				let t = frame as f64 / f64::from(rate);
				(amplitude * (std::f64::consts::TAU * frequency * t).sin()) as f32
			})
			.collect()
	}

	#[test]
	fn known_sine_has_sane_lufs_and_peak() {
		let rate = 48_000;
		let samples = sine(1_000.0, 0.5, rate, 2.0);
		let measured = measure_loudness(&samples, rate, 1);
		assert!(
			measured.integrated_lufs > -20.0 && measured.integrated_lufs < 0.0,
			"1 kHz -6 dBFS sine integrated loudness is sane: {}",
			measured.integrated_lufs
		);
		assert!(
			(measured.peak_dbfs + 6.02).abs() < 0.5,
			"-6 dBFS sine true peak should stay near -6 dBFS, got {}",
			measured.peak_dbfs
		);
	}

	#[test]
	fn silence_is_negative_infinity() {
		let measured = measure_loudness(&vec![0.0f32; 48_000], 48_000, 2);
		assert_eq!(measured.integrated_lufs, f64::NEG_INFINITY);
		assert_eq!(measured.peak_dbfs, f64::NEG_INFINITY);
		// Invalid geometry is also silence, not a panic.
		let measured = measure_loudness(&[], 0, 0);
		assert_eq!(measured.integrated_lufs, f64::NEG_INFINITY);
		let zero_layout = measure_loudness_with_layout(&vec![0.5f32; 48_000], 48_000, 0);
		assert_eq!(zero_layout.integrated_lufs, f64::NEG_INFINITY);
		assert_eq!(zero_layout.peak_dbfs, f64::NEG_INFINITY);
	}

	#[test]
	fn measure_loudness_with_layout_applies_bs1770_51_weights() {
		let rate = 48_000;
		let tone = sine(1_000.0, 0.25, rate, 1.0);
		let frames = tone.len();

		// Stereo matches measure_loudness identically.
		let mut stereo = Vec::with_capacity(frames * 2);
		for &s in &tone {
			stereo.extend_from_slice(&[s, s]);
		}
		assert_eq!(
			measure_loudness_with_layout(&stereo, rate, 0x3),
			measure_loudness(&stereo, rate, 2)
		);

		let single_ch_51 = |active_ch: usize| -> Vec<f32> {
			let mut buf = vec![0.0f32; frames * 6];
			for (f, &s) in tone.iter().enumerate() {
				buf[f * 6 + active_ch] = s;
			}
			buf
		};

		// Test both FFmpeg 5.1 side (0x60F) and 5.1 back (0x3F).
		for layout in [0x60Fu64, 0x3Fu64] {
			// Channel 0 (FL): weight 1.0.
			let fl = measure_loudness_with_layout(&single_ch_51(0), rate, layout);
			// Channel 3 (LFE): weight 0.0 (excluded from LUFS, still metered by true peak).
			let lfe = measure_loudness_with_layout(&single_ch_51(3), rate, layout);
			assert_eq!(lfe.integrated_lufs, f64::NEG_INFINITY);
			assert!(
				(lfe.peak_dbfs - fl.peak_dbfs).abs() < 0.01,
				"LFE must still contribute to true peak"
			);
			// Channel 4 (Ls / BL or SL): weight 1.41 (+1.492 dB vs FL).
			let ls = measure_loudness_with_layout(&single_ch_51(4), rate, layout);
			let expected_delta = 10.0 * 1.41f64.log10();
			assert!(
				((ls.integrated_lufs - fl.integrated_lufs) - expected_delta).abs() < 1e-6,
				"layout 0x{layout:x}: surround delta {} != {expected_delta}",
				ls.integrated_lufs - fl.integrated_lufs
			);
		}
	}

	#[test]
	fn normalization_gain_hits_target_and_guards_true_peak() {
		let rate = 48_000;
		let samples = sine(1_000.0, 0.1, rate, 2.0);
		let measured = measure_loudness(&samples, rate, 1);

		for target in [-14.0, -23.0] {
			let norm = normalization_gain(measured, target, Some(-1.0)).expect("normalizes");
			assert!(!norm.peak_clamped);
			assert!((norm.gain_db - (target - measured.integrated_lufs)).abs() < 1e-12);
			let scaled: Vec<f32> = samples
				.iter()
				.map(|&s| (f64::from(s) * norm.linear_gain) as f32)
				.collect();
			let after = measure_loudness(&scaled, rate, 1);
			assert!(
				(after.integrated_lufs - target).abs() < 0.05,
				"expected ~{target} LUFS after scaling, got {}",
				after.integrated_lufs
			);
			assert!(after.peak_dbfs <= -1.0 + 0.05);
		}

		// True-peak ceiling constrains excessive boost.
		let dynamic = LoudnessMeasurement {
			integrated_lufs: -24.0,
			peak_dbfs: -2.5,
		};
		let clamped = normalization_gain(dynamic, -14.0, Some(-1.0)).expect("clamped");
		assert!(clamped.peak_clamped);
		assert!((clamped.gain_db - 1.5).abs() < 1e-12);
		assert!((clamped.linear_gain - 10f64.powf(1.5 / 20.0)).abs() < 1e-12);

		// Without ceiling, full boost is returned.
		let unclamped = normalization_gain(dynamic, -14.0, None).expect("unclamped");
		assert!(!unclamped.peak_clamped);
		assert!((unclamped.gain_db - 10.0).abs() < 1e-12);

		// Peak already above ceiling pulls gain down to respect ceiling.
		let hot = LoudnessMeasurement {
			integrated_lufs: -16.0,
			peak_dbfs: 0.0,
		};
		let pulled_down = normalization_gain(hot, -14.0, Some(-1.0)).expect("pulled down");
		assert!(pulled_down.peak_clamped);
		assert!((pulled_down.gain_db + 1.0).abs() < 1e-12);
	}

	#[test]
	fn normalization_gain_rejects_silence_and_non_finite_inputs() {
		let silence = LoudnessMeasurement {
			integrated_lufs: f64::NEG_INFINITY,
			peak_dbfs: f64::NEG_INFINITY,
		};
		assert_eq!(normalization_gain(silence, -14.0, Some(-1.0)), None);

		let valid = LoudnessMeasurement {
			integrated_lufs: -20.0,
			peak_dbfs: -6.0,
		};
		assert_eq!(normalization_gain(valid, f64::NAN, Some(-1.0)), None);
		assert_eq!(normalization_gain(valid, f64::INFINITY, Some(-1.0)), None);
		assert_eq!(
			normalization_gain(valid, f64::NEG_INFINITY, Some(-1.0)),
			None
		);
		assert_eq!(normalization_gain(valid, -14.0, Some(f64::NAN)), None);
		assert_eq!(normalization_gain(valid, -14.0, Some(f64::INFINITY)), None);
		assert_eq!(
			normalization_gain(valid, -14.0, Some(f64::NEG_INFINITY)),
			None
		);
		assert_eq!(
			normalization_gain(
				LoudnessMeasurement {
					integrated_lufs: -20.0,
					peak_dbfs: f64::NAN,
				},
				-14.0,
				Some(-1.0),
			),
			None
		);
		assert_eq!(
			normalization_gain(
				LoudnessMeasurement {
					integrated_lufs: -20.0,
					peak_dbfs: f64::INFINITY,
				},
				-14.0,
				Some(-1.0),
			),
			None
		);
		assert_eq!(
			normalization_gain(
				LoudnessMeasurement {
					integrated_lufs: -20.0,
					peak_dbfs: f64::NEG_INFINITY,
				},
				-14.0,
				Some(-1.0),
			),
			None
		);
		// Overflow / underflow to zero are rejected.
		assert_eq!(normalization_gain(valid, 10_000.0, None), None);
		assert_eq!(normalization_gain(valid, -10_000.0, None), None);
	}

	#[test]
	fn bus_setting_round_trips_and_clears() {
		let mut settings = HashMap::new();
		let effect = MontageAudioEffect {
			type_id: "org.olivevideoeditor.Olive.limiter".into(),
			enabled: true,
			params: vec![
				("ceiling_db".into(), NodeValue::Float(-1.0)),
				("release_ms".into(), NodeValue::Float(50.0)),
			],
			..Default::default()
		};
		store_bus_effects(&mut settings, 42, &[effect.clone()]).expect("store");
		assert!(settings.contains_key(AUDIO_BUS_EFFECTS_SETTING));
		let loaded = load_bus_effects(&settings, 42);
		assert_eq!(loaded, vec![effect]);
		assert!(load_bus_effects(&settings, 43).is_empty());

		store_bus_effects(&mut settings, 42, &[]).expect("clear");
		assert!(!settings.contains_key(AUDIO_BUS_EFFECTS_SETTING));
		assert!(load_bus_effects(&settings, 42).is_empty());
	}
}

#[cfg(test)]
mod envelope_tests {
	use super::audio_envelope_at;
	use quercus_core::Rational;
	use quercus_node::keyframe::{Interpolation, Keyframe, KeyframeTrack};
	use quercus_node::value::NodeValue;

	#[test]
	fn samples_audio_envelope_in_sequence_time() {
		let sample = |t| Rational::new(t, 1);
		let fallback = 2.0;
		assert_eq!(audio_envelope_at(None, fallback, sample(3)), fallback);
		assert_eq!(
			audio_envelope_at(Some(&KeyframeTrack::default()), fallback, sample(3)),
			fallback
		);
		for mode in [
			Interpolation::Hold,
			Interpolation::Linear,
			Interpolation::Bezier,
		] {
			let mut track = KeyframeTrack::default();
			for (t, value) in [(2, 1.0), (4, 0.0)] {
				track.set_key(Keyframe {
					time: sample(t),
					value: NodeValue::Float(value),
					interpolation: mode,
					bezier_in: (-0.2, 0.1),
					bezier_out: (0.3, 0.1),
				});
			}
			let at = |t| audio_envelope_at(Some(&track), fallback, sample(t));
			assert_eq!(at(1), 1.0);
			assert_eq!(at(5), 0.0);
			assert_eq!(at(3), track.value_at(sample(3)).unwrap().to_double());
			if mode == Interpolation::Linear {
				assert_eq!(at(3), 0.5);
			}
		}
	}
}
