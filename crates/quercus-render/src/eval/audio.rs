#[path = "retime.rs"]
mod retime;
#[path = "routing.rs"]
mod routing;
use super::*;

/// Render the audio montage over `params.range` (M12 P1): every clip
/// overlapping the range is decoded (interleaved f32 at the output rate
/// and layout) and mixed with its gain; uncovered parts stay silent. The
/// mixed output is clamped to [-1, 1].
pub fn render_audio_samples(
	params: &crate::ticket::AudioTicketParams,
) -> Result<crate::ticket::TicketPayload> {
	let (rate, layout, channels, total_frames) = audio_layout(params)?;
	let mut acc = vec![0.0f32; total_frames.saturating_mul(channels as usize)];
	mix_audio_montage(params, rate, channels, total_frames, &mut acc)?;
	Ok(crate::ticket::TicketPayload::Audio(
		crate::ticket::AudioSamples {
			samples: acc,
			sample_rate: rate,
			channel_layout: layout,
			channel_count: channels,
		},
	))
}

/// Round a rational sequence time to the nearest absolute sample index at
/// `rate` Hz (matching [`audio_layout`] and the decode side's
/// `round(time * rate)` grid). Non-finite times fall back to `0`.
pub(crate) fn round_sample(time: Rational, rate: u32) -> i64 {
	let sample = (time.to_f64() * f64::from(rate)).round();
	if sample.is_finite() {
		sample as i64
	} else {
		0
	}
}

/// Clamp a non-finite `f32` audio sample into finite bounds (`NaN` -> `0.0`,
/// `±Inf` -> `±f32::MAX`) so downstream multiplicative stages (such as hard
/// pan `* 0.0`) or delivery clamping never introduce or leak `NaN`.
#[inline]
fn sanitize_f32(value: f32) -> f32 {
	if value.is_nan() {
		0.0
	} else if value.is_infinite() {
		if value.is_sign_positive() {
			f32::MAX
		} else {
			-f32::MAX
		}
	} else {
		value
	}
}

/// Convert a computed `f64` sample into a finite `f32`, clamping overflow to
/// `±f32::MAX` and mapping `NaN` to `0.0`.
#[inline]
fn finite_f32_sample(value: f64) -> f32 {
	if value.is_nan() {
		0.0
	} else {
		value.clamp(-f64::from(f32::MAX), f64::from(f32::MAX)) as f32
	}
}

/// The output layout an audio render produces: `(sample_rate,
/// channel_layout, channel_count, total_sample_frames)`.
fn audio_layout(params: &crate::ticket::AudioTicketParams) -> Result<(i32, u64, i32, usize)> {
	let rate = params.sample_rate.max(1);
	let channels = params.channel_layout.count_ones().max(1) as i32;
	let duration = params.range.out() - params.range.in_();
	let seconds = if duration.denominator() == 0 {
		0.0
	} else {
		duration.numerator() as f64 / duration.denominator() as f64
	};
	if seconds <= 0.0 || seconds > 3600.0 {
		return Err(Error::Invalid);
	}

	// Anchor each chunk to the absolute sample grid (`round(out·rate) -
	// round(in·rate)`) instead of rounding the duration: at fractional
	// frame rates (29.97 fps → 1601.6 samples/frame) a duration-round
	// would emit 1602 samples for every chunk and accumulate ~12 extra
	// samples per second, slowly desyncing audio from video. Per-chunk
	// anchoring keeps the total exact and matches the decode side
	// (`FFmpegDecoder::retrieve_audio_to` fills `round(out·rate) -
	// round(in·rate)` samples).
	let rate_u32 = rate as u32;
	let range_start = round_sample(params.range.in_(), rate_u32);
	let range_end = round_sample(params.range.out(), rate_u32);
	let total_frames = range_end.saturating_sub(range_start).max(0) as usize;
	Ok((rate, params.channel_layout, channels, total_frames))
}

/// The byte length (interleaved f32, little-endian) an audio render of
/// `params` writes into a shm slot — the worker's slot-geometry check
/// (M15 S3). Mirrors [`render_audio_samples_into`]'s layout math.
/// Return the required little-endian f32 byte length for an audio render.
pub fn audio_samples_byte_len(params: &crate::ticket::AudioTicketParams) -> Result<usize> {
	let (_rate, _layout, channels, total_frames) = audio_layout(params)?;
	Ok(total_frames
		.saturating_mul(channels as usize)
		.saturating_mul(4))
}

/// Apply one clip's audio parameters to a decoded interleaved chunk.
///
/// Order (audio-post Phase 1): per-frame gain (static or keyframe-animated),
/// stereo balance pan (unity at centre), linear fade-in/fade-out anchored at
/// the clip's timeline in/out, then the clip's audio effect chain in
/// source-first order. `first_sample` is the absolute sequence output sample
/// index of frame 0 at `rate` Hz (every frame evaluates at
/// `Rational::new(first_sample + frame, rate)`); `channels` is the output
/// channel count. Base pan affects the first two channels only (mono output is
/// unpanned; extra channels only get the gain/fade/effects).
///
/// `sidechain` is the already-mixed sequence accumulator over the same
/// frame window (the previous clips in montage order, interleaved exactly
/// like `buf`). Ducking effects read it; all other effects ignore it.
/// Future clips never contribute because they have not been mixed yet.
#[cfg(test)]
pub(crate) fn process_clip_audio(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	clip: &crate::ticket::MontageClip,
	first_sample: i64,
	rate: i32,
	sidechain: Option<&[f32]>,
) {
	let resolver = SidechainResolver::Legacy(sidechain);
	process_clip_audio_with_resolver(buf, frames, channels, clip, first_sample, rate, &resolver);
}

enum SidechainResolver<'a> {
	Legacy(Option<&'a [f32]>),
	Explicit {
		own_bus: Option<usize>,
		bus_count: usize,
		acc: &'a [f32],
		detector_bufs: &'a [Option<Vec<f32>>],
		evaluated: &'a [bool],
		start_sample: usize,
		sample_count: usize,
	},
}

impl<'a> SidechainResolver<'a> {
	fn resolve(&self, effect: &crate::ticket::MontageAudioEffect) -> Option<&'a [f32]> {
		match self {
			Self::Legacy(sc) => *sc,
			Self::Explicit {
				own_bus,
				bus_count,
				acc,
				detector_bufs,
				evaluated,
				start_sample,
				sample_count,
			} => match effect.sidechain {
				None => {
					let end = start_sample.saturating_add(*sample_count);
					Some(acc.get(*start_sample..end).unwrap_or(&[]))
				}
				Some(crate::ticket::AudioSidechainSource::Silent) => Some(&[]),
				Some(crate::ticket::AudioSidechainSource::Track(src)) => {
					if Some(src) == *own_bus {
						let _ = quercus_core::debug::log(
							quercus_core::debug::Level::Warning,
							&format!(
								"audio ducking sidechain self-reference on track bus {src}; using silent sidechain"
							),
						);
						return Some(&[]);
					}
					if src >= *bus_count {
						let _ = quercus_core::debug::log(
							quercus_core::debug::Level::Warning,
							&format!(
								"audio ducking sidechain track bus {src} out of bounds (bus_count={bus_count}); using silent sidechain"
							),
						);
						return Some(&[]);
					}
					if let Some(buf) = detector_bufs.get(src).and_then(|b| b.as_deref()) {
						let end = start_sample.saturating_add(*sample_count);
						Some(buf.get(*start_sample..end).unwrap_or(&[]))
					} else {
						if !evaluated.get(src).copied().unwrap_or(false) {
							let _ = quercus_core::debug::log(
								quercus_core::debug::Level::Warning,
								&format!(
									"audio ducking sidechain cycle back-edge from track bus {src} to {own_bus:?}; using silent sidechain"
								),
							);
						}
						Some(&[])
					}
				}
			},
		}
	}
}

fn process_clip_audio_with_resolver(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	clip: &crate::ticket::MontageClip,
	first_sample: i64,
	rate: i32,
	sidechain: &SidechainResolver<'_>,
) {
	let channels = channels.max(1);
	let rate_u32 = rate.max(1) as u32;
	let rate_i64 = i64::from(rate_u32);
	let rate_f64 = f64::from(rate_u32);
	let static_gain = if clip.gain.is_finite() {
		f64::from(clip.gain)
	} else {
		1.0
	};
	let animated_gain = !clip.gain_keyframes.is_empty();
	let pan = if clip.pan.is_finite() {
		clip.pan.clamp(-1.0, 1.0) as f64
	} else {
		0.0
	};
	// Stereo balance law: centre (0) is unity on both channels (so the
	// default clip is not quieter than the old gain-only path); panning
	// attenuates the opposite channel with a cosine taper and isolates it
	// completely at hard left/right. This is intentionally not the
	// -3 dB-centre constant-power law, which would make every default
	// stereo clip 3 dB quieter.
	let (left_pan, right_pan) = if pan > 0.0 {
		((pan * std::f64::consts::FRAC_PI_2).cos(), 1.0)
	} else if pan < 0.0 {
		(1.0, (-pan * std::f64::consts::FRAC_PI_2).cos())
	} else {
		(1.0, 1.0)
	};
	let in_time = clip
		.fade_span
		.map_or(clip.in_time, |span| span.in_())
		.to_f64();
	let out_time = clip
		.fade_span
		.map_or(clip.out_time, |span| span.out())
		.to_f64();
	let fade_in = clip.fade_in.to_f64();
	let fade_out = clip.fade_out.to_f64();
	let fade_in = if fade_in.is_finite() && fade_in > 0.0 {
		fade_in
	} else {
		0.0
	};
	let fade_out = if fade_out.is_finite() && fade_out > 0.0 {
		fade_out
	} else {
		0.0
	};

	for frame in 0..frames {
		let sample_index = first_sample.saturating_add(frame as i64);
		let mut factor = if animated_gain {
			let time = Rational::new(sample_index, rate_i64);
			let raw =
				crate::audio::audio_envelope_at(Some(&clip.gain_keyframes), static_gain, time);
			if raw.is_finite() { raw } else { static_gain }.clamp(0.0, 4.0)
		} else {
			static_gain
		};
		if fade_in > 0.0 || fade_out > 0.0 {
			let t = sample_index as f64 / rate_f64;
			if fade_in > 0.0 {
				factor *= ((t - in_time) / fade_in).clamp(0.0, 1.0);
			}
			if fade_out > 0.0 {
				factor *= ((out_time - t) / fade_out).clamp(0.0, 1.0);
			}
		}
		let base = frame * channels;
		if channels >= 2 {
			buf[base] = finite_f32_sample(f64::from(sanitize_f32(buf[base])) * (factor * left_pan));
			buf[base + 1] =
				finite_f32_sample(f64::from(sanitize_f32(buf[base + 1])) * (factor * right_pan));
			for channel in 2..channels {
				buf[base + channel] =
					finite_f32_sample(f64::from(sanitize_f32(buf[base + channel])) * factor);
			}
		} else {
			buf[base] = finite_f32_sample(f64::from(sanitize_f32(buf[base])) * factor);
		}
	}

	for effect in &clip.audio_effects {
		if !effect.enabled {
			continue;
		}
		if effect.type_id == quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID {
			if let Some(track) = effect
				.keyframe_track(quercus_node::block::AUDIO_VOLUME_INPUT)
				.filter(|track| !track.is_empty())
			{
				apply_animated_volume(buf, frames, channels, effect, track, first_sample, rate_u32);
				continue;
			}
		} else if effect.type_id == quercus_node::block::AUDIO_EFFECT_PAN_TYPE_ID {
			if let Some(track) = effect
				.keyframe_track(quercus_node::block::AUDIO_PAN_INPUT)
				.filter(|track| !track.is_empty())
			{
				apply_animated_pan(buf, frames, channels, effect, track, first_sample, rate_u32);
				continue;
			}
		}
		let sc = if effect.type_id == quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID {
			sidechain.resolve(effect)
		} else {
			None
		};
		apply_audio_effect(buf, frames, channels, effect, rate_f64, sc);
	}
}

/// Evaluate a keyframe-animated Volume audio effect per output sample frame.
///
/// Mirrors `quercus_node::nodes::volume::VolumeNode::process_samples`: every
/// channel of a frame is scaled by the frame's evaluated `volume_in` factor
/// (clamped to `>= 0.0`, with the static explicit `volume_in` parameter or
/// `1.0` as fallback for missing/non-finite samples).
fn apply_animated_volume(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	effect: &crate::ticket::MontageAudioEffect,
	track: &quercus_node::keyframe::KeyframeTrack,
	first_sample: i64,
	rate: u32,
) {
	let fallback = effect_param(effect, quercus_node::block::AUDIO_VOLUME_INPUT, 1.0);
	let rate_i64 = i64::from(rate);
	for frame in 0..frames {
		let time = Rational::new(first_sample.saturating_add(frame as i64), rate_i64);
		let raw = crate::audio::audio_envelope_at(Some(track), fallback, time);
		let volume = if raw.is_finite() { raw } else { fallback }.max(0.0);
		let base = frame * channels;
		for channel in 0..channels {
			buf[base + channel] =
				finite_f32_sample(f64::from(sanitize_f32(buf[base + channel])) * volume);
		}
	}
}

/// Evaluate a keyframe-animated Pan audio effect per output sample frame.
///
/// Mirrors `quercus_node::nodes::pan::PanNode::process_samples`: positive pan
/// attenuates channel 0 by `1.0 - p`, negative pan attenuates channel 1 (when
/// present) by `1.0 - |p|`, and extra channels pass through unchanged. Values
/// are clamped to `-1.0..=1.0`, falling back to the static explicit
/// `panning_in` parameter or `0.0` when non-finite.
fn apply_animated_pan(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	effect: &crate::ticket::MontageAudioEffect,
	track: &quercus_node::keyframe::KeyframeTrack,
	first_sample: i64,
	rate: u32,
) {
	let fallback = effect_param(effect, quercus_node::block::AUDIO_PAN_INPUT, 0.0);
	let rate_i64 = i64::from(rate);
	for frame in 0..frames {
		let time = Rational::new(first_sample.saturating_add(frame as i64), rate_i64);
		let raw = crate::audio::audio_envelope_at(Some(track), fallback, time);
		let pan = if raw.is_finite() { raw } else { fallback }.clamp(-1.0, 1.0);
		let base = frame * channels;
		if pan > 0.0 {
			buf[base] = finite_f32_sample(f64::from(sanitize_f32(buf[base])) * (1.0 - pan));
		} else if pan < 0.0 && channels >= 2 {
			buf[base + 1] =
				finite_f32_sample(f64::from(sanitize_f32(buf[base + 1])) * (1.0 - pan.abs()));
		}
	}
}

/// Read a scalar effect parameter with a finite fallback.
///
/// `input` is the parameter input id looked up on `effect`; the value is
/// returned as an `f64` only when present and finite, otherwise `default`.
/// Used by the audio effect kernels so a missing or NaN/inf parameter
/// never poisons the mix.
fn effect_param(effect: &crate::ticket::MontageAudioEffect, input: &str, default: f64) -> f64 {
	effect
		.param(input)
		.map(|value| value.to_double())
		.filter(|value| value.is_finite())
		.unwrap_or(default)
}

/// Three-band EQ: delegates to [`quercus_node::nodes::audio_dsp::process_eq_interleaved`].
fn apply_eq(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	effect: &crate::ticket::MontageAudioEffect,
	rate: f64,
) {
	use quercus_node::nodes::audio_dsp::{self, EqParams};
	let params = EqParams {
		low_gain_db: effect_param(effect, quercus_node::block::AUDIO_EQ_LOW_GAIN_INPUT, 0.0),
		mid_gain_db: effect_param(effect, quercus_node::block::AUDIO_EQ_MID_GAIN_INPUT, 0.0),
		high_gain_db: effect_param(effect, quercus_node::block::AUDIO_EQ_HIGH_GAIN_INPUT, 0.0),
	};
	audio_dsp::process_eq_interleaved(buf, frames, channels, rate, params);
}

/// Feed-forward compressor: delegates to
/// [`quercus_node::nodes::audio_dsp::process_compressor_interleaved`].
fn apply_compressor(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	effect: &crate::ticket::MontageAudioEffect,
	rate: f64,
) {
	use quercus_node::nodes::audio_dsp::{self, CompressorParams};
	let defaults = CompressorParams::default();
	let params = CompressorParams {
		threshold_db: effect_param(
			effect,
			quercus_node::block::AUDIO_COMP_THRESHOLD_INPUT,
			defaults.threshold_db,
		),
		ratio: effect_param(
			effect,
			quercus_node::block::AUDIO_COMP_RATIO_INPUT,
			defaults.ratio,
		),
		attack_ms: effect_param(
			effect,
			quercus_node::block::AUDIO_COMP_ATTACK_INPUT,
			defaults.attack_ms,
		),
		release_ms: effect_param(
			effect,
			quercus_node::block::AUDIO_COMP_RELEASE_INPUT,
			defaults.release_ms,
		),
		makeup_db: effect_param(
			effect,
			quercus_node::block::AUDIO_COMP_MAKEUP_INPUT,
			defaults.makeup_db,
		),
	};
	audio_dsp::process_compressor_interleaved(buf, frames, channels, rate, params);
}

/// Brick-wall peak limiter: delegates to
/// [`quercus_node::nodes::audio_dsp::process_limiter_interleaved`].
fn apply_limiter(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	effect: &crate::ticket::MontageAudioEffect,
	rate: f64,
) {
	use quercus_node::nodes::audio_dsp::{self, LimiterParams};
	let defaults = LimiterParams::default();
	let params = LimiterParams {
		ceiling_db: effect_param(
			effect,
			quercus_node::block::AUDIO_LIMITER_CEILING_INPUT,
			defaults.ceiling_db,
		),
		release_ms: effect_param(
			effect,
			quercus_node::block::AUDIO_LIMITER_RELEASE_INPUT,
			defaults.release_ms,
		),
	};
	audio_dsp::process_limiter_interleaved(buf, frames, channels, rate, params);
}

/// Sample-peak noise gate: delegates to
/// [`quercus_node::nodes::audio_dsp::process_gate_interleaved`].
fn apply_gate(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	effect: &crate::ticket::MontageAudioEffect,
	rate: f64,
) {
	use quercus_node::nodes::audio_dsp::{self, GateParams};
	let defaults = GateParams::default();
	let params = GateParams {
		threshold_db: effect_param(
			effect,
			quercus_node::block::AUDIO_GATE_THRESHOLD_INPUT,
			defaults.threshold_db,
		),
		attack_ms: effect_param(
			effect,
			quercus_node::block::AUDIO_GATE_ATTACK_INPUT,
			defaults.attack_ms,
		),
		release_ms: effect_param(
			effect,
			quercus_node::block::AUDIO_GATE_RELEASE_INPUT,
			defaults.release_ms,
		),
		hold_ms: effect_param(
			effect,
			quercus_node::block::AUDIO_GATE_HOLD_INPUT,
			defaults.hold_ms,
		),
	};
	audio_dsp::process_gate_interleaved(buf, frames, channels, rate, params);
}

/// Sidechain ducker: delegates to
/// [`quercus_node::nodes::audio_dsp::process_ducking_interleaved`].
///
/// The sidechain is the montage accumulator at the clip's position, not
/// the clip's own signal and not a future clip. It is therefore only
/// available during montage mixing; on the master bus (which has no
/// sidechain) the effect is bypassed with a one-shot warning.
fn apply_ducking(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	effect: &crate::ticket::MontageAudioEffect,
	rate: f64,
	sidechain: Option<&[f32]>,
) {
	let Some(sidechain) = sidechain else {
		warn_unsupported_once(
			&effect.type_id,
			"needs a clip-position accumulator sidechain (not available on the master bus)",
		);
		return;
	};
	use quercus_node::nodes::audio_dsp::{self, DuckingParams};
	let defaults = DuckingParams::default();
	let params = DuckingParams {
		threshold_db: effect_param(
			effect,
			quercus_node::block::AUDIO_DUCKING_THRESHOLD_INPUT,
			defaults.threshold_db,
		),
		amount_db: effect_param(
			effect,
			quercus_node::block::AUDIO_DUCKING_AMOUNT_INPUT,
			defaults.amount_db,
		),
		attack_ms: effect_param(
			effect,
			quercus_node::block::AUDIO_DUCKING_ATTACK_INPUT,
			defaults.attack_ms,
		),
		release_ms: effect_param(
			effect,
			quercus_node::block::AUDIO_DUCKING_RELEASE_INPUT,
			defaults.release_ms,
		),
	};
	audio_dsp::process_ducking_interleaved(buf, frames, channels, rate, params, sidechain);
}

/// Apply one built-in audio effect to an interleaved chunk in place.
///
/// Dispatch is by `effect.type_id`: `EQ`, `Compressor`, `Limiter`, `Gate`
/// and `Ducking` call the shared DSP kernels in
/// [`quercus_node::nodes::audio_dsp`]; `Volume`/`Pan` drive their node
/// behavior through the factory, so the mixer and node graph share one
/// implementation for every built-in audio effect. A disabled effect is
/// bypassed, and an unknown type id passes the chunk through with a
/// one-shot warning ([`warn_unsupported_once`]).
///
/// `buf` holds `frames * channels` interleaved F32 samples and is modified
/// in place; `frames` is a frame count (not a sample count); `rate` is the
/// sample rate in Hz (the kernels clamp it to at least 1); `sidechain` is
/// the montage accumulator over the clip window and is required only by
/// `Ducking` — the master bus passes `None`.
pub(crate) fn apply_audio_effect(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	effect: &crate::ticket::MontageAudioEffect,
	rate: f64,
	sidechain: Option<&[f32]>,
) {
	apply_effect_with_output(
		buf,
		frames,
		channels,
		effect,
		rate,
		sidechain,
		finite_f32_sample,
	)
}

// Saturate intermediate clip samples, preserving the signal for later
// effects. A track bus instead silences overflow before summing tracks.
fn apply_effect_with_output(
	buf: &mut [f32],
	frames: usize,
	channels: usize,
	effect: &crate::ticket::MontageAudioEffect,
	rate: f64,
	sidechain: Option<&[f32]>,
	convert: fn(f64) -> f32,
) {
	if !effect.enabled {
		return;
	}
	if effect.type_id == quercus_node::block::AUDIO_EFFECT_EQ_TYPE_ID {
		apply_eq(buf, frames, channels, effect, rate);
		return;
	}
	if effect.type_id == quercus_node::block::AUDIO_EFFECT_COMPRESSOR_TYPE_ID {
		apply_compressor(buf, frames, channels, effect, rate);
		return;
	}
	if effect.type_id == quercus_node::block::AUDIO_EFFECT_LIMITER_TYPE_ID {
		apply_limiter(buf, frames, channels, effect, rate);
		return;
	}
	if effect.type_id == quercus_node::block::AUDIO_EFFECT_GATE_TYPE_ID {
		apply_gate(buf, frames, channels, effect, rate);
		return;
	}
	if effect.type_id == quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID {
		apply_ducking(buf, frames, channels, effect, rate, sidechain);
		return;
	}
	let (param_input, default) = match effect.type_id.as_str() {
		quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID => {
			(quercus_node::block::AUDIO_VOLUME_INPUT, 1.0)
		}
		quercus_node::block::AUDIO_EFFECT_PAN_TYPE_ID => {
			(quercus_node::block::AUDIO_PAN_INPUT, 0.0)
		}
		other => {
			warn_unsupported_once(other, "not a built-in float-parameter audio effect");
			return;
		}
	};
	let Some((core, behavior)) =
		quercus_node::factory::Factory::global().create_any(&effect.type_id)
	else {
		warn_unsupported_once(&effect.type_id, "no node factory entry");
		return;
	};
	let value = effect
		.param(param_input)
		.map(|value| value.to_double())
		.filter(|value| value.is_finite())
		.unwrap_or(default);

	// Interleaved f32 -> planar F32 SampleBuffer for the node kernel.
	let mut input = quercus_node::value::SampleBuffer {
		format: quercus_core::SampleFormat::F32Planar,
		channels,
		sample_count: frames,
		data: vec![0u8; channels * frames * 4],
	};
	for channel in 0..channels {
		for frame in 0..frames {
			input.set_sample_value(
				channel,
				frame,
				f64::from(sanitize_f32(buf[frame * channels + channel])),
			);
		}
	}
	let mut output = input.clone();
	let mut inputs = NodeValueRow::new();
	inputs.insert("samples_in".to_string(), NodeValue::Samples(input));
	inputs.insert(param_input.to_string(), NodeValue::Float(value));
	let range = TimeRange::new(
		Rational::new(0, 1),
		quercus_core::Rational::from_double(frames as f64 / rate.max(1.0)),
	);
	behavior.process_samples(&core, &inputs, range, &mut output);
	for channel in 0..channels {
		for frame in 0..frames {
			buf[frame * channels + channel] = convert(output.sample_value(channel, frame));
		}
	}
}

enum ClipSidechain<'a> {
	DestAcc,
	Acc(&'a [f32]),
	Explicit {
		own_bus: Option<usize>,
		bus_count: usize,
		acc: &'a [f32],
		detector_bufs: &'a [Option<Vec<f32>>],
		evaluated: &'a [bool],
	},
}

/// Decode, process and accumulate one montage clip into `dest`.
///
/// Returns `Ok(true)` when at least one decoded sample frame was mixed into
/// `dest`.
fn mix_clip_into(
	clip: &crate::ticket::MontageClip,
	params: &crate::ticket::AudioTicketParams,
	rate: i32,
	channels: usize,
	total_frames: usize,
	dest: &mut [f32],
	sidechain: ClipSidechain<'_>,
) -> Result<bool> {
	let rate_u32 = rate.max(1) as u32;
	let range_start = round_sample(params.range.in_(), rate_u32);
	// Overlap of the clip with the requested range.
	let in_time = params.range.in_().max(clip.in_time);
	let out_time = params.range.out().min(clip.out_time);
	if out_time <= in_time {
		return Ok(false);
	}
	// Anchor every overlap to the absolute output sample grid matching
	// `audio_layout` and the decode side (`round(time * rate)`), so
	// adjacent chunks at fractional frame boundaries stitch with zero
	// drift and evaluate keyframes at exact integer sample positions.
	let clip_start = round_sample(in_time, rate_u32);
	let clip_end = round_sample(out_time, rate_u32);
	if clip_end <= clip_start {
		return Ok(false);
	}
	let start_frame = clip_start.saturating_sub(range_start).max(0) as usize;
	let end_frame = clip_end.saturating_sub(range_start).max(0) as usize;
	if start_frame >= total_frames || end_frame <= start_frame {
		return Ok(false);
	}
	let frames = (end_frame - start_frame).min(total_frames - start_frame);
	if frames == 0 {
		return Ok(false);
	}

	// Anchor source media sample positions to the exact same integer sample
	// grid as the output window (`round_sample(media_in, rate) + first_sample
	// - round_sample(clip.in_time, rate)`), so full renders and arbitrary
	// fractional-boundary chunk renders always read identical source samples
	// with zero off-by-one skips or resampler resets.
	let first_sample = clip_start.max(range_start);
	let clip_origin_sample = round_sample(clip.in_time, rate_u32);
	let media_origin_sample = round_sample(clip.media_in, rate_u32);
	let signed_media_start =
		media_origin_sample.saturating_add(first_sample.saturating_sub(clip_origin_sample));
	let frames_i64 = i64::try_from(frames).unwrap_or(i64::MAX);
	let signed_media_end = signed_media_start.saturating_add(frames_i64);
	if signed_media_end <= 0 {
		// Entire overlap lies before source sample 0 (pure leading silence).
		return Ok(false);
	}
	let leading_silence_frames = if signed_media_start < 0 {
		usize::try_from(signed_media_start.saturating_neg())
			.unwrap_or(frames)
			.min(frames)
	} else {
		0
	};
	let decode_frames = frames - leading_silence_frames;
	if decode_frames == 0 {
		return Ok(false);
	}
	let decode_media_start = signed_media_start.max(0);
	let rate_i64 = i64::from(rate_u32);
	let decode_frames_i64 = i64::try_from(decode_frames).unwrap_or(i64::MAX);
	let media_start = Rational::new(decode_media_start, rate_i64);
	let media_end = Rational::new(
		decode_media_start.saturating_add(decode_frames_i64),
		rate_i64,
	);
	let channels_usize = channels;
	let mut buf = vec![0.0f32; frames * channels_usize];
	let decoder = open_decoder(&clip.filename, clip.stream_index)?;
	let range = TimeRange::new(media_start, media_end);
	let decode_slice = &mut buf[leading_silence_frames * channels_usize..];
	// Decode the native layout first. Asking the decoder for stereo here
	// would irreversibly combine channels before the user's routing matrix.
	let status = if let Some((layout, gains)) = &clip.routing {
		let inputs = layout.count_ones() as usize;
		if inputs == 0 || gains.len() % inputs != 0 || gains.len() > 8 * inputs {
			return Err(Error::Failed("Invalid channel layout".into()));
		}
		let mut native = vec![
			0f32;
			decode_frames
				.checked_mul(inputs)
				.ok_or_else(|| Error::Failed("Audio buffer overflow".into()))?
		];
		let status = decoder
			.retrieve_audio(&mut native, &range, rate, *layout)
			.map_err(|e| Error::Failed(format!("native audio decode: {e:?}")))?;
		if !routing::route_samples(
			&native,
			decode_slice,
			inputs,
			gains.len() / inputs,
			gains,
			channels_usize,
		) {
			return Err(Error::Failed("Invalid channel routing".into()));
		}
		status
	} else {
		decoder
			.retrieve_audio(decode_slice, &range, rate, params.channel_layout)
			.map_err(|e| Error::Failed(format!("footage audio decode: {e:?}")))?
	};
	let written = match status {
		RetrieveAudioStatus::Success => frames,
		_ => 0,
	};
	// Gain, stereo balance pan, clip fades and the audio effect chain
	// all run through the shared per-clip processor anchored at the
	// absolute sequence sample index `first_sample`. Ducking reads either
	// the explicit post-track-FX detector buffer or the already-mixed
	// sequence accumulator over this clip's window.
	let start_sample = start_frame * channels;
	let sample_count = written * channels;
	let resolver = match sidechain {
		ClipSidechain::DestAcc => SidechainResolver::Legacy(Some(
			dest.get(start_sample..start_sample + sample_count)
				.unwrap_or(&[]),
		)),
		ClipSidechain::Acc(sc) => SidechainResolver::Legacy(Some(
			sc.get(start_sample..start_sample + sample_count)
				.unwrap_or(&[]),
		)),
		ClipSidechain::Explicit {
			own_bus,
			bus_count,
			acc,
			detector_bufs,
			evaluated,
		} => SidechainResolver::Explicit {
			own_bus,
			bus_count,
			acc,
			detector_bufs,
			evaluated,
			start_sample,
			sample_count,
		},
	};
	process_clip_audio_with_resolver(
		&mut buf,
		written,
		channels,
		clip,
		first_sample,
		rate,
		&resolver,
	);
	// Mix into the accumulator.
	for i in 0..sample_count {
		dest[start_sample + i] = finite_f32_sample(
			f64::from(sanitize_f32(dest[start_sample + i])) + f64::from(sanitize_f32(buf[i])),
		);
	}
	Ok(true)
}

/// Sort dependencies first. A cycle silences only the back edges within
/// that component, never the output feeding an unrelated consumer.
/// Both Kosaraju passes use explicit stacks for deeply linked projects.
fn detector_order(edges: &[Vec<usize>]) -> Vec<usize> {
	let mut reverse = vec![Vec::new(); edges.len()];
	for (src, targets) in edges.iter().enumerate() {
		for &dst in targets {
			reverse[dst].push(src)
		}
	}
	let mut seen = vec![false; edges.len()];
	let mut finish = Vec::new();
	for root in (0..edges.len()).rev() {
		if seen[root] {
			continue;
		}
		let mut stack = vec![(root, 0)];
		seen[root] = true;
		while let Some((u, i)) = stack.last_mut() {
			if let Some(&v) = edges[*u].get(*i) {
				*i += 1;
				if !seen[v] {
					seen[v] = true;
					stack.push((v, 0))
				}
			} else {
				finish.push(*u);
				stack.pop();
			}
		}
	}
	let mut order = Vec::with_capacity(edges.len());
	for root in finish.into_iter().rev() {
		if !seen[root] {
			continue;
		}
		let start = order.len();
		let mut stack = vec![root];
		seen[root] = false;
		while let Some(u) = stack.pop() {
			order.push(u);
			for &v in &reverse[u] {
				if seen[v] {
					seen[v] = false;
					stack.push(v)
				}
			}
		}
		order[start..].sort_unstable();
	}
	order
}

/// Evaluate a montage containing explicit sidechain `Ducking` routing using
/// component topological sort over `params.track_buses` (Post-track-FX detectors).
fn mix_audio_montage_explicit(
	params: &crate::ticket::AudioTicketParams,
	rate: i32,
	ch: usize,
	total_frames: usize,
	acc: &mut [f32],
) -> Result<()> {
	use std::collections::BTreeSet;

	let montage_len = params.montage.len();
	let bus_count = params.track_buses.len();

	// Claim clips per bus in original bus order so malformed overlapping ranges
	// never double-decode any clip.
	let mut claimed = vec![false; montage_len];
	let mut bus_clips: Vec<Vec<usize>> = Vec::with_capacity(bus_count);
	for bus in &params.track_buses {
		let start = bus.clip_start.min(montage_len);
		let end = bus.clip_end.min(montage_len);
		let mut indices = Vec::new();
		for ci in start..end {
			if !claimed[ci] {
				claimed[ci] = true;
				indices.push(ci);
			}
		}
		bus_clips.push(indices);
	}
	let unclaimed_clips: Vec<usize> = (0..montage_len).filter(|&ci| !claimed[ci]).collect();

	// Build dependency graph and explicit consumer refcounts.
	let mut adj: Vec<Vec<usize>> = vec![Vec::new(); bus_count];

	let mut explicit_sources_per_bus: Vec<Vec<usize>> = vec![Vec::new(); bus_count];
	let mut remaining_consumers: Vec<usize> = vec![0; bus_count];

	let submix_count = params.submix_buses.len();
	let mut explicit_sources_per_submix: Vec<Vec<usize>> = vec![Vec::new(); submix_count];
	for (si, submix) in params.submix_buses.iter().enumerate() {
		let mut submix_srcs: BTreeSet<usize> = BTreeSet::new();
		for effect in &submix.effects {
			if !effect.enabled
				|| effect.type_id != quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID
			{
				continue;
			}
			if let Some(crate::ticket::AudioSidechainSource::Track(src)) = effect.sidechain {
				if src < bus_count {
					submix_srcs.insert(src);
				}
			}
		}
		for &src in &submix_srcs {
			remaining_consumers[src] += 1;
		}
		explicit_sources_per_submix[si] = submix_srcs.into_iter().collect();
	}

	for dst in 0..bus_count {
		if bus_clips[dst].is_empty() {
			continue;
		}
		let mut explicit_srcs: BTreeSet<usize> = BTreeSet::new();
		let mut has_legacy_ducking = false;
		let mut scan_effect = |effect: &crate::ticket::MontageAudioEffect| {
			if !effect.enabled
				|| effect.type_id != quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID
			{
				return;
			}
			match effect.sidechain {
				Some(crate::ticket::AudioSidechainSource::Track(src)) => {
					if src != dst && src < bus_count {
						explicit_srcs.insert(src);
					}
				}
				Some(crate::ticket::AudioSidechainSource::Silent) => {}
				None => {
					has_legacy_ducking = true;
				}
			}
		};
		for effect in &params.track_buses[dst].effects {
			scan_effect(effect);
		}
		for &ci in &bus_clips[dst] {
			for effect in &params.montage[ci].audio_effects {
				scan_effect(effect);
			}
		}

		for &src in &explicit_srcs {
			remaining_consumers[src] += 1;
		}
		explicit_sources_per_bus[dst] = explicit_srcs.iter().copied().collect();

		let mut all_deps = explicit_srcs;
		if has_legacy_ducking {
			for src in 0..dst {
				all_deps.insert(src);
			}
		}
		for src in all_deps {
			adj[src].push(dst);
		}
	}

	let order = detector_order(&adj);
	let mut prefix = 0;
	let mut detector_bufs: Vec<Option<Vec<f32>>> = vec![None; bus_count];
	let mut submix_bufs: Vec<Option<Vec<f32>>> = vec![None; submix_count];
	let mut evaluated = vec![false; bus_count];
	let mut reusable_buf: Vec<f32> = Vec::new();

	for bus_idx in order {
		let clip_indices = &bus_clips[bus_idx];
		let bus = &params.track_buses[bus_idx];
		if !clip_indices.is_empty() {
			let mut track_buf = if !reusable_buf.is_empty() {
				let mut buf = std::mem::take(&mut reusable_buf);
				buf.fill(0.0);
				buf
			} else {
				vec![0.0f32; acc.len()]
			};
			let mut wrote_any = false;
			for &ci in clip_indices {
				if mix_clip_into(
					&params.montage[ci],
					params,
					rate,
					ch,
					total_frames,
					&mut track_buf,
					ClipSidechain::Explicit {
						own_bus: Some(bus_idx),
						bus_count,
						acc,
						detector_bufs: &detector_bufs,
						evaluated: &evaluated,
					},
				)? {
					wrote_any = true;
				}
			}
			if wrote_any {
				let resolver = SidechainResolver::Explicit {
					own_bus: Some(bus_idx),
					bus_count,
					acc,
					detector_bufs: &detector_bufs,
					evaluated: &evaluated,
					start_sample: 0,
					sample_count: track_buf.len(),
				};
				for effect in &bus.effects {
					let sc = if effect.enabled
						&& effect.type_id == quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID
					{
						resolver.resolve(effect)
					} else {
						None
					};
					apply_effect_with_output(
						&mut track_buf,
						total_frames,
						ch,
						effect,
						rate as f64,
						sc,
						|v| {
							let sample = v as f32;
							if sample.is_finite() {
								sample
							} else {
								0.
							}
						},
					);
				}
				detector_bufs[bus_idx] = Some(track_buf);
			} else {
				reusable_buf = track_buf;
			}
		}
		evaluated[bus_idx] = true;
		// Legacy detectors see exactly the preceding ungrouped tracks in
		// timeline order; grouped tracks accumulate strictly into their single
		// submix buffer (never into `acc` here) to guarantee zero double-mix.
		while prefix < bus_count && evaluated[prefix] {
			if let Some(buf) = &detector_bufs[prefix] {
				if let Some(submix_idx) = params.track_buses[prefix]
					.submix_bus
					.filter(|&s| s < submix_count)
				{
					let dest =
						submix_bufs[submix_idx].get_or_insert_with(|| vec![0.0f32; acc.len()]);
					for (dst, src) in dest.iter_mut().zip(buf) {
						*dst = finite_f32_sample(
							f64::from(sanitize_f32(*dst)) + f64::from(sanitize_f32(*src)),
						);
					}
				} else {
					for (dst, src) in acc.iter_mut().zip(buf) {
						*dst = finite_f32_sample(
							f64::from(sanitize_f32(*dst)) + f64::from(sanitize_f32(*src)),
						);
					}
				}
			}
			if remaining_consumers[prefix] == 0 {
				if let Some(buf) = detector_bufs[prefix].take() {
					reusable_buf = buf;
				}
			}
			prefix += 1;
		}
		for &src in &explicit_sources_per_bus[bus_idx] {
			remaining_consumers[src] = remaining_consumers[src].saturating_sub(1);
			if src < prefix && remaining_consumers[src] == 0 {
				if let Some(freed) = detector_bufs[src].take() {
					if reusable_buf.is_empty() {
						reusable_buf = freed;
					}
				}
			}
		}
	}

	// Defensively mix any clips not covered by `track_buses`.
	for ci in unclaimed_clips {
		if reusable_buf.is_empty() {
			reusable_buf.resize(acc.len(), 0.0);
		} else {
			reusable_buf.fill(0.0);
		}
		if mix_clip_into(
			&params.montage[ci],
			params,
			rate,
			ch,
			total_frames,
			&mut reusable_buf,
			ClipSidechain::Explicit {
				own_bus: None,
				bus_count,
				acc,
				detector_bufs: &detector_bufs,
				evaluated: &evaluated,
			},
		)? {
			for (dst, src) in acc.iter_mut().zip(reusable_buf.iter()) {
				*dst = finite_f32_sample(
					f64::from(sanitize_f32(*dst)) + f64::from(sanitize_f32(*src)),
				);
			}
		}
	}

	// Single-layer submix pass: each active submix applies gain/pan (matching
	// clip stereo balance pan, preserving mono & ch 2.. for surround), runs its
	// ordered effect chain (with optional explicit track sidechain), and mixes
	// into the master accumulator once.
	for (submix_idx, submix) in params.submix_buses.iter().enumerate() {
		if let Some(mut submix_buf) = submix_bufs[submix_idx].take() {
			let gain = if submix.gain.is_finite() {
				f64::from(submix.gain).clamp(0.0, 4.0)
			} else {
				1.0
			};
			let pan = if submix.pan.is_finite() {
				f64::from(submix.pan).clamp(-1.0, 1.0)
			} else {
				0.0
			};
			if gain != 1.0 || pan != 0.0 {
				let (left_pan, right_pan) = if pan > 0.0 {
					((pan * std::f64::consts::FRAC_PI_2).cos(), 1.0)
				} else if pan < 0.0 {
					(1.0, (-pan * std::f64::consts::FRAC_PI_2).cos())
				} else {
					(1.0, 1.0)
				};
				for frame in 0..total_frames {
					let base = frame * ch;
					if ch >= 2 {
						submix_buf[base] = finite_f32_sample(
							f64::from(sanitize_f32(submix_buf[base])) * (gain * left_pan),
						);
						submix_buf[base + 1] = finite_f32_sample(
							f64::from(sanitize_f32(submix_buf[base + 1])) * (gain * right_pan),
						);
						for channel in 2..ch {
							submix_buf[base + channel] = finite_f32_sample(
								f64::from(sanitize_f32(submix_buf[base + channel])) * gain,
							);
						}
					} else {
						submix_buf[base] =
							finite_f32_sample(f64::from(sanitize_f32(submix_buf[base])) * gain);
					}
				}
			}
			for effect in &submix.effects {
				let sc = if effect.enabled
					&& effect.type_id == quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID
				{
					match effect.sidechain {
						None => None,
						Some(crate::ticket::AudioSidechainSource::Silent) => Some(&[][..]),
						Some(crate::ticket::AudioSidechainSource::Track(src)) => {
							if src >= bus_count {
								Some(&[][..])
							} else {
								Some(
									detector_bufs
										.get(src)
										.and_then(|b| b.as_deref())
										.unwrap_or(&[]),
								)
							}
						}
					}
				} else {
					None
				};
				apply_effect_with_output(
					&mut submix_buf,
					total_frames,
					ch,
					effect,
					rate as f64,
					sc,
					|v| {
						let sample = v as f32;
						if sample.is_finite() {
							sample
						} else {
							0.
						}
					},
				);
			}
			for (dst, src) in acc.iter_mut().zip(submix_buf.iter()) {
				*dst = finite_f32_sample(
					f64::from(sanitize_f32(*dst)) + f64::from(sanitize_f32(*src)),
				);
			}
		}
		for &src in &explicit_sources_per_submix[submix_idx] {
			remaining_consumers[src] = remaining_consumers[src].saturating_sub(1);
			if remaining_consumers[src] == 0 {
				detector_bufs[src].take();
			}
		}
	}

	Ok(())
}

/// Mix the audio montage into `acc` (`total_frames * channels` samples,
/// zero-initialized by the caller). Shared by the heap
/// [`render_audio_samples`] and the shm-slot [`render_audio_samples_into`]
/// paths so the decode/mix logic exists once.
pub(crate) fn mix_audio_montage(
	params: &crate::ticket::AudioTicketParams,
	rate: i32,
	channels: i32,
	total_frames: usize,
	acc: &mut [f32],
) -> Result<()> {
	if params.montage.iter().any(|c| c.nested_clock.is_some()) {
		return retime::mix(params, rate, channels, total_frames, acc);
	}
	let history = quercus_node::block::track_preroll(
		params
			.track_buses
			.iter()
			.filter(|b| b.clip_start < b.clip_end.min(params.montage.len()))
			.flat_map(|b| &b.effects)
			.chain(params.submix_buses.iter().flat_map(|b| &b.effects))
			.filter(|e| e.enabled)
			.map(|e| e.type_id.as_str()),
	);
	let pre = (history.min(params.range.in_()).to_f64() * rate as f64).floor() as usize;
	if pre == 0 || total_frames == 0 {
		return mix_audio_window(params, rate, channels, total_frames, acc);
	}
	let mut expanded = params.clone();
	expanded.range = TimeRange::new(
		params.range.in_() - Rational::new(pre as i64, rate as i64),
		params.range.out(),
	);
	let frames = total_frames.checked_add(pre).ok_or(Error::NoMem)?;
	let ch = channels.max(1) as usize;
	let mut scratch = vec![0.; frames.checked_mul(ch).ok_or(Error::NoMem)?];
	mix_audio_window(&expanded, rate, channels, frames, &mut scratch)?;
	acc[..total_frames * ch].copy_from_slice(&scratch[pre * ch..]);
	Ok(())
}

fn mix_audio_window(
	params: &crate::ticket::AudioTicketParams,
	rate: i32,
	channels: i32,
	total_frames: usize,
	acc: &mut [f32],
) -> Result<()> {
	let ch = channels.max(1) as usize;
	let montage_len = params.montage.len();

	if params.has_explicit_sidechain() || params.has_submix_buses() {
		mix_audio_montage_explicit(params, rate, ch, total_frames, acc)?;
	} else if !params.has_active_track_buses() {
		// Fast path: when no track bus has an active, in-range clip slice with
		// at least one enabled effect, mix directly into `acc` with zero extra
		// buffer allocations.
		for clip in &params.montage {
			mix_clip_into(
				clip,
				params,
				rate,
				ch,
				total_frames,
				acc,
				ClipSidechain::DestAcc,
			)?;
		}
	} else {
		// Defensively normalize and sort active buses: clamp bounds to
		// `montage_len` and advance a single monotonic `clip_idx` cursor so
		// malformed overlapping ranges never panic or double-mix any clip.
		let mut active_buses: Vec<(usize, usize, &[crate::ticket::MontageAudioEffect])> = params
			.track_buses
			.iter()
			.filter_map(|bus| {
				let start = bus.clip_start.min(montage_len);
				let end = bus.clip_end.min(montage_len);
				if start < end && bus.effects.iter().any(|e| e.enabled) {
					Some((start, end, bus.effects.as_slice()))
				} else {
					None
				}
			})
			.collect();
		active_buses.sort_by_key(|(start, end, _)| (*start, *end));

		let mut track_buf: Vec<f32> = Vec::new();
		let mut clip_idx = 0usize;
		for (bus_start, bus_end, effects) in active_buses {
			while clip_idx < bus_start {
				mix_clip_into(
					&params.montage[clip_idx],
					params,
					rate,
					ch,
					total_frames,
					acc,
					ClipSidechain::DestAcc,
				)?;
				clip_idx += 1;
			}
			let start = bus_start.max(clip_idx);
			if start >= bus_end {
				continue;
			}
			if track_buf.is_empty() {
				track_buf.resize(acc.len(), 0.0);
			} else {
				track_buf.fill(0.0);
			}
			let mut wrote_any = false;
			for clip in &params.montage[start..bus_end] {
				if mix_clip_into(
					clip,
					params,
					rate,
					ch,
					total_frames,
					&mut track_buf,
					ClipSidechain::Acc(acc),
				)? {
					wrote_any = true;
				}
			}
			clip_idx = bus_end;
			// All built-in audio effects are zero-preserving and stateless per
			// chunk, so an empty track buffer is mathematically silent.
			if wrote_any {
				for effect in effects {
					apply_effect_with_output(
						&mut track_buf,
						total_frames,
						ch,
						effect,
						rate as f64,
						Some(acc),
						|v| {
							let sample = v as f32;
							if sample.is_finite() {
								sample
							} else {
								0.
							}
						},
					);
				}
				for (dst, src) in acc.iter_mut().zip(track_buf.iter()) {
					*dst = finite_f32_sample(
						f64::from(sanitize_f32(*dst)) + f64::from(sanitize_f32(*src)),
					);
				}
			}
		}
		while clip_idx < montage_len {
			mix_clip_into(
				&params.montage[clip_idx],
				params,
				rate,
				ch,
				total_frames,
				acc,
				ClipSidechain::DestAcc,
			)?;
			clip_idx += 1;
		}
	}

	finish_mix(params, acc, ch, rate);
	Ok(())
}

fn finish_mix(params: &crate::ticket::AudioTicketParams, acc: &mut [f32], ch: usize, rate: i32) {
	// Master bus: the sequence-level chain runs on the fully mixed
	// accumulator, then the playback/delivery full-scale clamp.
	apply_bus_effects(acc, ch, &params.bus_effects, rate as f64);
	// Clamp to [-1, 1]: overlapping clips sum linearly and can exceed
	// full scale, and the playback sink (cpal) forwards samples without
	// any clamping of its own. Loudness normalization sets `unclipped`
	// to measure true peak on post-bus, pre-delivery-clamp floats. Non-finite
	// samples (NaN/Inf) are sanitized to 0.0 in both modes.
	if !params.unclipped {
		for sample in acc.iter_mut() {
			*sample = sanitize_f32(*sample).clamp(-1.0, 1.0);
		}
	} else {
		for sample in acc.iter_mut() {
			*sample = sanitize_f32(*sample);
		}
	}
}

/// Apply a master-bus chain to the mixed interleaved accumulator.
///
/// The chain supports the built-in `Volume`, `Pan`, `EQ`, `Compressor`,
/// `Limiter` and `Gate` kernels. `Ducking` is a clip-position sidechain
/// effect and is bypassed on the bus (there is no detector signal after
/// the final mix).
///
/// `acc` holds `frames * channels` interleaved F32 samples and is modified
/// in place; `channels` is floored to 1 so the frame count cannot divide by
/// zero; `effects` run in chain order with each stage feeding the next;
/// `rate` is the sample rate in Hz. Called by [`mix_audio_montage`] after
/// the per-clip mixing and before the full-scale clamp.
pub(crate) fn apply_bus_effects(
	acc: &mut [f32],
	channels: usize,
	effects: &[crate::ticket::MontageAudioEffect],
	rate: f64,
) {
	let channels = channels.max(1);
	let frames = acc.len() / channels;
	for effect in effects {
		apply_audio_effect(acc, frames, channels, effect, rate, None);
	}
}

/// Render the audio montage over `params.range` directly into `dst` as
/// little-endian f32 bytes (M15 S3 worker seam): the render worker passes
/// a shared-memory slot slice as `dst`, so the samples land in the slot
/// with no staging allocation. `dst.len()` must hold
/// `frame_count * channels * 4` bytes.
/// Render the audio montage over `params.range` directly into `dst` as
/// little-endian f32 bytes (M15 S3 worker seam): the render worker passes
/// a shared-memory slot slice as `dst`, so the samples land in the slot
/// with no staging allocation. `dst.len()` must hold
/// `frame_count * channels * 4` bytes.
pub fn render_audio_samples_into(
	params: &crate::ticket::AudioTicketParams,
	dst: &mut [u8],
) -> Result<()> {
	let (rate, _layout, channels, total_frames) = audio_layout(params)?;
	let need = total_frames
		.saturating_mul(channels as usize)
		.saturating_mul(4);
	if dst.len() < need {
		return Err(Error::NoMem);
	}
	let mut acc = vec![0.0f32; total_frames.saturating_mul(channels as usize)];
	mix_audio_montage(params, rate, channels, total_frames, &mut acc)?;
	// Interleaved f32 -> little-endian bytes in the slot.
	for (out, sample) in dst[..need].chunks_exact_mut(4).zip(&acc) {
		out.copy_from_slice(&sample.to_le_bytes());
	}
	Ok(())
}
