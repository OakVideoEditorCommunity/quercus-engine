//! Clip audio-state queries used by the editor UI.

use super::EditorSessionHandle;
use crate::codec::str_arg;
use quercus_core::Rational;
use quercus_node::block::ClipBlockBehavior;
use quercus_node::id::NodeId;

/// C mirror of one clip's audio mix settings.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct QuercusClipAudioState {
	/// Gain (1.0 = unity).
	pub gain: f64,
	/// Stereo pan (-1..1).
	pub pan: f64,
	/// Fade-in numerator.
	pub fade_in_num: i64,
	/// Fade-in denominator.
	pub fade_in_den: i64,
	/// Fade-out numerator.
	pub fade_out_num: i64,
	/// Fade-out denominator.
	pub fade_out_den: i64,
	/// Number of entries in the audio effect chain.
	pub effect_count: i32,
}

/// C mirror of one audio effect-chain entry.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct QuercusClipAudioEffectInfo {
	/// NUL-terminated effect type id.
	pub type_id: [u8; 128],
	/// Whether the effect is enabled.
	pub enabled: bool,
}

impl Default for QuercusClipAudioEffectInfo {
	fn default() -> Self {
		Self {
			type_id: [0u8; 128],
			enabled: true,
		}
	}
}

/// C mirror of one sequence single-layer audio submix bus.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct QuercusAudioSubmixInfo {
	/// Stable non-zero submix bus id within the sequence.
	pub id: u32,
	/// NUL-terminated UTF-8 bus name.
	pub name: [u8; 128],
	/// Linear bus gain (`0.0..=4.0`, `1.0` = unity).
	pub gain: f64,
	/// Stereo balance pan (`-1.0..=1.0`, `0.0` = centre).
	pub pan: f64,
	/// Whether the submix bus is muted.
	pub muted: bool,
	/// Whether the submix bus is soloed.
	pub solo: bool,
	/// Number of entries in the submix bus audio effect chain.
	pub effect_count: i32,
}

impl Default for QuercusAudioSubmixInfo {
	fn default() -> Self {
		Self {
			id: 0,
			name: [0u8; 128],
			gain: 1.0,
			pan: 0.0,
			muted: false,
			solo: false,
			effect_count: 0,
		}
	}
}

/// Reads a clip's audio mix core: gain, pan, fade-in/out and a snapshot of
/// its effect chain.
///
/// Returns `None` for a `0`/malformed `clip` identity, an identity that is not
/// a node in the session's project, or a node without clip behavior (for
/// example a folder or sequence). The effect chain is cloned, so mutations to
/// the project after this call do not affect the returned vector. Shared by
/// the `quercus_editor_clip_audio_*` queries in this module.
fn clip_core(
	session: &EditorSessionHandle,
	clip: u64,
) -> Option<(
	f64,
	f64,
	Rational,
	Rational,
	Vec<quercus_node::block::ClipAudioEffect>,
)> {
	let clip = NodeId::from_identity(clip)?;
	let project = session.project();
	let guard = project.lock().unwrap_or_else(|e| e.into_inner());
	let entry = guard.graph.get(clip)?;
	let behavior = entry
		.behavior
		.as_any()
		.and_then(|a| a.downcast_ref::<ClipBlockBehavior>())?;
	Some((
		behavior.core.audio_gain,
		behavior.core.audio_pan,
		behavior.core.audio_fade_in,
		behavior.core.audio_fade_out,
		behavior.core.audio_effects.clone(),
	))
}

/// Reads a clip's gain/pan/fade fields and effect count into `out`.
///
/// `out` is overwritten with the clip's current audio mix settings: `gain`
/// (`1.0` = unity), `pan` (`-1..1`), the fade-in/fade-out durations as
/// rational numerator/denominator pairs in timeline seconds, and the number
/// of entries in the clip's audio effect chain. A null `out` or a node that is
/// not a clip fails without writing.
///
/// # Returns
///
/// `true` when `out` was filled; `false` for a null/invalid session or clip,
/// a `0`/malformed clip identity, a null `out`, or a node with no clip
/// behavior.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out` must be
/// null or point to one writable [`QuercusClipAudioState`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_clip_audio_state(
	session: *const EditorSessionHandle,
	clip: u64,
	out: *mut QuercusClipAudioState,
) -> bool {
	let (Some(session), Some(out)) = (unsafe { session.as_ref() }, unsafe { out.as_mut() }) else {
		return false;
	};
	let Some((gain, pan, fade_in, fade_out, effects)) = clip_core(session, clip) else {
		return false;
	};
	*out = QuercusClipAudioState {
		gain,
		pan,
		fade_in_num: fade_in.numerator(),
		fade_in_den: fade_in.denominator(),
		fade_out_num: fade_out.numerator(),
		fade_out_den: fade_out.denominator(),
		effect_count: effects.len() as i32,
	};
	true
}

/// Reads one clip audio effect-chain entry's type id and enabled flag.
///
/// `index` is the zero-based position in the clip's audio effect chain. On
/// success `out.type_id` is NUL-filled and then holds the NUL-terminated type
/// id, and `out.enabled` mirrors the chain entry.
///
/// # Returns
///
/// `false` for a null/invalid session or clip, a negative or out-of-range
/// `index`, a null `out`, or a type id that does not fit the 128-byte
/// `type_id` buffer (it must be shorter, to leave room for the NUL).
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out` must be
/// null or point to one writable [`QuercusClipAudioEffectInfo`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_clip_audio_effect_info(
	session: *const EditorSessionHandle,
	clip: u64,
	index: i32,
	out: *mut QuercusClipAudioEffectInfo,
) -> bool {
	let (Some(session), Some(out)) = (unsafe { session.as_ref() }, unsafe { out.as_mut() }) else {
		return false;
	};
	if index < 0 {
		return false;
	}
	let Some((_, _, _, _, effects)) = clip_core(session, clip) else {
		return false;
	};
	let Some(effect) = effects.get(index as usize) else {
		return false;
	};
	let bytes = effect.type_id.as_bytes();
	if bytes.len() >= out.type_id.len() {
		return false;
	}
	out.type_id.fill(0);
	out.type_id[..bytes.len()].copy_from_slice(bytes);
	out.enabled = effect.enabled;
	true
}

/// Reads a static scalar parameter of one entry in a clip's audio effect
/// chain into `out`.
///
/// `index` is the zero-based chain position and `input` names the parameter
/// (e.g. `volume_in` for the built-in `Volume` kernel). The stored node value
/// is converted to `f64` the same way the mixer converts it.
///
/// # Returns
///
/// `false` for a null/invalid session or clip, a negative or out-of-range
/// `index`, a null/non-UTF-8 `input`, a parameter that is not stored on the
/// effect, or a null `out`. Parameters never written explicitly are absent
/// (the mixer's built-in defaults, such as Volume 1.0 / Pan 0.0, are not
/// reported).
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, `input` must be
/// null or point to `input_len` readable bytes of valid UTF-8, and `out` must
/// be null or point to one writable `f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_clip_audio_effect_param(
	session: *const EditorSessionHandle,
	clip: u64,
	index: i32,
	input: *const u8,
	input_len: usize,
	out: *mut f64,
) -> bool {
	let (Some(session), Some(input), Some(out)) = (
		unsafe { session.as_ref() },
		unsafe { str_arg(input, input_len) },
		unsafe { out.as_mut() },
	) else {
		return false;
	};
	if index < 0 {
		return false;
	}
	let Some((_, _, _, _, effects)) = clip_core(session, clip) else {
		return false;
	};
	let Some(effect) = effects.get(index as usize) else {
		return false;
	};
	let Some(value) = effect.param(input) else {
		return false;
	};
	*out = value.to_double();
	true
}

/// Convenience used by tests / UI for a clip's typed effect chain.
pub fn clip_audio_effects(
	project: &crate::editor_commands::ProjectRef,
	clip: NodeId,
) -> Option<Vec<quercus_node::block::ClipAudioEffect>> {
	let guard = project.lock().unwrap_or_else(|e| e.into_inner());
	let entry = guard.graph.get(clip)?;
	let behavior = entry
		.behavior
		.as_any()
		.and_then(|a| a.downcast_ref::<ClipBlockBehavior>())?;
	Some(behavior.core.audio_effects.clone())
}

/// C mirror of the loudness measurement result.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct QuercusLoudness {
	/// Gated integrated loudness in LUFS (`-inf` for silence).
	pub integrated_lufs: f64,
	/// Approximate true peak in dBFS (`-inf` for silence).
	pub peak_dbfs: f64,
}

/// C mirror of a loudness-normalization result.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QuercusLoudnessNormalization {
	/// Gated integrated loudness measured before normalization (LUFS).
	pub measured_lufs: f64,
	/// Approximate true peak measured before normalization (dBFS).
	pub measured_peak_dbfs: f64,
	/// Gain adjustment actually applied in dB.
	pub gain_db: f64,
	/// Linear gain multiplier actually applied (`10^(gain_db / 20)`).
	pub linear_gain: f64,
	/// Whether the optional true-peak ceiling constrained the boost.
	pub peak_clamped: bool,
	/// Whether a gain change was actually applied and pushed to the undo stack
	/// (`false` on a successful no-op such as unity gain or an already-capped clip).
	pub applied: bool,
}

/// The session's current sequence, or `None` when none is selected.
fn current_sequence(session: &EditorSessionHandle) -> Option<NodeId> {
	let state = session.inner.lock().unwrap_or_else(|e| e.into_inner());
	state
		.current_sequence
		.valid()
		.then_some(state.current_sequence)
}

/// Measure the current sequence's integrated loudness over `range`.
///
/// The range is mixed through the normal preview-audio path (the same
/// montage, clip effects and master-bus chain playback/export use) and
/// then evaluated with [`quercus_render::audio::measure_loudness`].
/// `range` is a pointer to a [`QuercusTimeRange`]; `out` receives the
/// [`QuercusLoudness`] POD. Returns false for a null/invalid session,
/// range or output, no current sequence, or a failed audio render.
///
/// [`QuercusTimeRange`]: crate::coretypes::QuercusTimeRange
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, `range` must be
/// null or point to one readable [`crate::coretypes::QuercusTimeRange`], and
/// `out` must be null or point to one writable [`QuercusLoudness`]. The
/// session must not be used concurrently from another thread during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_measure_loudness(
	session: *const EditorSessionHandle,
	range: *const crate::coretypes::QuercusTimeRange,
	out: *mut QuercusLoudness,
) -> bool {
	use crate::handle::NativeMirror;
	let (Some(session), Some(range), Some(out)) = (
		unsafe { session.as_ref() },
		unsafe { range.as_ref() },
		unsafe { out.as_mut() },
	) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	let range = range.to_native();
	let project = session.project();
	let Ok(audio) = crate::preview_audio::render_sequence_audio(project, sequence, range) else {
		return false;
	};
	let measured = quercus_render::audio::measure_loudness(
		&audio.samples,
		audio.sample_rate.max(1) as u32,
		audio.channel_count.max(1) as u16,
	);
	*out = QuercusLoudness {
		integrated_lufs: measured.integrated_lufs,
		peak_dbfs: measured.peak_dbfs,
	};
	true
}

/// Whether scaling `measured_peak_dbfs` by `linear_gain` stays finite and
/// non-zero in the `f32` render pipeline (guards against `peak * gain`
/// underflowing quiet samples to silence or overflowing hot mixes to `+inf`).
fn scaled_peak_representable_f32(measured_peak_dbfs: f64, linear_gain: f64) -> bool {
	if !measured_peak_dbfs.is_finite() || !linear_gain.is_finite() || linear_gain <= 0.0 {
		return false;
	}
	let peak_linear = 10f64.powf(measured_peak_dbfs / 20.0);
	if !peak_linear.is_finite() || peak_linear <= 0.0 {
		return false;
	}
	let scaled = (peak_linear * linear_gain) as f32;
	scaled.is_finite() && scaled > 0.0
}

/// Measure the current sequence over `range` on unclipped post-bus samples and
/// apply the loudness-normalization gain to its master bus (as one undo entry
/// when not already inside an outer undo group).
///
/// When `has_peak_ceiling` is `true`, the gain is capped so the predicted true
/// peak stays at or below `max_true_peak_dbfs`. For two-pass export workflows,
/// call this over the exact export range (with matching sequence and export
/// sample rate / channel layout) before export so `ExportTask` inherits the
/// normalized master bus; if export-only normalization is desired and no outer
/// undo group is open, call undo afterwards only when `out->applied` is `true`.
/// `out` may be null; when non-null it is initialized via a raw write only on
/// success and left untouched on failure.
///
/// # Returns
///
/// `false` for a null/invalid session or range, no current sequence, non-finite
/// `target_lufs` or active `max_true_peak_dbfs`, silent/unmeasurable audio,
/// `f32` gain or scaled-peak overflow/underflow, or a failed audio render/command.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, `range` must be null
/// or point to one readable [`crate::coretypes::QuercusTimeRange`], and `out`
/// must be null or point to one writable (possibly uninitialized)
/// [`QuercusLoudnessNormalization`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_normalize_loudness(
	session: *const EditorSessionHandle,
	range: *const crate::coretypes::QuercusTimeRange,
	target_lufs: f64,
	has_peak_ceiling: bool,
	max_true_peak_dbfs: f64,
	out: *mut QuercusLoudnessNormalization,
) -> bool {
	use crate::handle::NativeMirror;
	std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let (Some(session), Some(range)) = (unsafe { session.as_ref() }, unsafe { range.as_ref() })
		else {
			return false;
		};
		let ceiling = has_peak_ceiling.then_some(max_true_peak_dbfs);
		if !target_lufs.is_finite() || ceiling.is_some_and(|c| !c.is_finite()) {
			return false;
		}
		let Some(sequence) = current_sequence(session) else {
			return false;
		};
		let range = range.to_native();
		let project = session.project();
		let Ok(audio) =
			crate::preview_audio::render_sequence_audio_unclipped(project.clone(), sequence, range)
		else {
			return false;
		};
		let measured = quercus_render::audio::measure_loudness(
			&audio.samples,
			audio.sample_rate.max(1) as u32,
			audio.channel_count.max(1) as u16,
		);
		let Some(norm) = quercus_render::audio::normalization_gain(measured, target_lufs, ceiling)
		else {
			return false;
		};
		if !scaled_peak_representable_f32(measured.peak_dbfs, norm.linear_gain) {
			return false;
		}
		let Ok(applied) =
			crate::editor_commands::apply_audio_bus_gain(&project, sequence, norm.linear_gain)
		else {
			return false;
		};
		if !out.is_null() {
			let (gain_db, linear_gain) = if applied {
				(norm.gain_db, norm.linear_gain)
			} else {
				(0.0, 1.0)
			};
			unsafe {
				out.write(QuercusLoudnessNormalization {
					measured_lufs: measured.integrated_lufs,
					measured_peak_dbfs: measured.peak_dbfs,
					gain_db,
					linear_gain,
					peak_clamped: norm.peak_clamped,
					applied,
				});
			}
		}
		true
	}))
	.unwrap_or(false)
}

/// Measure one clip over its timeline span on unclipped samples and adjust its
/// audio gain (`0..=4`) toward `target_lufs` (as one undo entry when not
/// already inside an outer undo group).
///
/// The clip is rendered in isolation at its owning sequence's sample rate and
/// channel layout (ignoring track mute/solo and master-bus effects; standalone
/// clips fall back to the current sequence or 48 kHz stereo). Disabled clips,
/// clips with animated `audio_gain_keyframes`, and clips with enabled
/// non-linear audio effects (`Compressor`, `Limiter`, `Gate`, `Ducking`, or
/// unknown effects) are rejected — use [`quercus_editor_normalize_loudness`] on
/// the sequence master bus instead.
///
/// When `has_peak_ceiling` is `true`, the boost is capped so the predicted true
/// peak stays at or below `max_true_peak_dbfs`. `out` may be null; when non-null
/// it is initialized via a raw write only on success with the measured loudness,
/// the effective gain actually applied (reflecting the `0..=4` clip gain limit),
/// and whether an undoable change was pushed (`applied`).
///
/// # Returns
///
/// `false` for a null/invalid session or clip, non-finite `target_lufs` or
/// active `max_true_peak_dbfs`, a disabled clip, a clip with non-empty
/// `audio_gain_keyframes`, a clip with enabled non-linear effects, a clip with
/// no audible footage/silence, `f32` gain or scaled-peak overflow/underflow, or
/// a failed render/command.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out` must be
/// null or point to one writable (possibly uninitialized)
/// [`QuercusLoudnessNormalization`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_normalize_clip_loudness(
	session: *const EditorSessionHandle,
	clip: u64,
	target_lufs: f64,
	has_peak_ceiling: bool,
	max_true_peak_dbfs: f64,
	out: *mut QuercusLoudnessNormalization,
) -> bool {
	std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let (Some(session), Some(clip)) =
			(unsafe { session.as_ref() }, NodeId::from_identity(clip))
		else {
			return false;
		};
		let ceiling = has_peak_ceiling.then_some(max_true_peak_dbfs);
		if !target_lufs.is_finite() || ceiling.is_some_and(|c| !c.is_finite()) {
			return false;
		}
		let project = session.project();
		let has_gain_keyframes = {
			let guard = project.lock().unwrap_or_else(|e| e.into_inner());
			guard
				.graph
				.get(clip)
				.and_then(|e| e.behavior.as_any())
				.and_then(|a| a.downcast_ref::<ClipBlockBehavior>())
				.is_some_and(|c| !c.core.audio_gain_keyframes.is_empty())
		};
		if has_gain_keyframes {
			return false;
		}
		let sequence = current_sequence(session);
		let Ok((audio, old_gain)) =
			crate::preview_audio::render_clip_audio(project.clone(), sequence, clip)
		else {
			return false;
		};
		if !old_gain.is_finite() || old_gain <= 0.0 {
			return false;
		}
		let measured = quercus_render::audio::measure_loudness(
			&audio.samples,
			audio.sample_rate.max(1) as u32,
			audio.channel_count.max(1) as u16,
		);
		let Some(norm) = quercus_render::audio::normalization_gain(measured, target_lufs, ceiling)
		else {
			return false;
		};
		// shortcut: clip audio_gain is capped at 4.0 (+12.04 dB) by BlockCore/MontageAudio;
		// upgrade to clip Volume effect or master-bus normalization if > +12 dB clip boost is needed.
		let old_gain_f32 = old_gain as f32;
		let desired_gain = old_gain * norm.linear_gain;
		if !desired_gain.is_finite() || desired_gain <= 0.0 {
			return false;
		}
		let new_gain = desired_gain.clamp(0.0, 4.0);
		let new_gain_f32 = new_gain as f32;
		if !new_gain_f32.is_finite() || new_gain_f32 <= 0.0 {
			return false;
		}
		let (applied, applied_linear, applied_db) = if new_gain_f32 == old_gain_f32 {
			// Effective f32 render gain is unchanged: keep stored f64 audio_gain untouched.
			(false, 1.0, 0.0)
		} else {
			let effective_gain = f64::from(new_gain_f32);
			let applied_linear = effective_gain / old_gain;
			let applied_db = 20.0 * applied_linear.log10();
			if !applied_linear.is_finite()
				|| !applied_db.is_finite()
				|| !scaled_peak_representable_f32(measured.peak_dbfs, applied_linear)
			{
				return false;
			}
			let Ok(applied) = crate::editor_commands::set_clip_gain_with_label(
				&project,
				clip,
				effective_gain,
				"Normalize Clip Loudness",
				Some(old_gain),
			) else {
				return false;
			};
			if applied {
				(true, applied_linear, applied_db)
			} else {
				(false, 1.0, 0.0)
			}
		};
		if !out.is_null() {
			unsafe {
				out.write(QuercusLoudnessNormalization {
					measured_lufs: measured.integrated_lufs,
					measured_peak_dbfs: measured.peak_dbfs,
					gain_db: applied_db,
					linear_gain: applied_linear,
					peak_clamped: norm.peak_clamped,
					applied,
				});
			}
		}
		true
	}))
	.unwrap_or(false)
}

/// Number of entries in the current sequence's master-bus effect chain.
///
/// Returns 0 for a null session or no current sequence, so `0` also covers
/// "no sequence selected" rather than only an empty chain.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI; it is dereferenced
/// only for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_audio_bus_effect_count(
	session: *const EditorSessionHandle,
) -> i32 {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return 0;
	};
	let Some(sequence) = current_sequence(session) else {
		return 0;
	};
	crate::editor_commands::audio_bus_effects(&session.project(), sequence).len() as i32
}

/// Reads one master-bus effect entry's type id and enabled flag into `out`.
///
/// `index` is the zero-based position in the current sequence's master-bus
/// chain. On success `out.type_id` is NUL-filled and then holds the
/// NUL-terminated type id, and `out.enabled` mirrors the chain entry.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, a negative or
/// out-of-range `index`, a null `out`, or a type id that does not fit the
/// 128-byte `type_id` buffer (it must be shorter, to leave room for the NUL).
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out` must be
/// null or point to one writable [`QuercusClipAudioEffectInfo`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_audio_bus_effect_info(
	session: *const EditorSessionHandle,
	index: i32,
	out: *mut QuercusClipAudioEffectInfo,
) -> bool {
	let (Some(session), Some(out)) = (unsafe { session.as_ref() }, unsafe { out.as_mut() }) else {
		return false;
	};
	if index < 0 {
		return false;
	}
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	let effects = crate::editor_commands::audio_bus_effects(&session.project(), sequence);
	let Some(effect) = effects.get(index as usize) else {
		return false;
	};
	let bytes = effect.type_id.as_bytes();
	if bytes.len() >= out.type_id.len() {
		return false;
	}
	out.type_id.fill(0);
	out.type_id[..bytes.len()].copy_from_slice(bytes);
	out.enabled = effect.enabled;
	true
}

/// Reads one static scalar parameter of a master-bus effect entry into `out`.
///
/// `index` is the zero-based position in the current sequence's master-bus
/// chain and `input` names the parameter; the stored node value is converted
/// to `f64` (the same conversion the mixer uses).
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, a negative or
/// out-of-range `index`, a null/non-UTF-8 `input`, a parameter that is not
/// stored on the effect, or a null `out` (nothing is written). Parameters
/// never written explicitly are absent (the mixer's built-in defaults, such
/// as Volume 1.0 / Pan 0.0, are not reported).
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, `input` must be
/// null or point to `input_len` readable bytes of valid UTF-8, and `out` must
/// be null or point to one writable `f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_audio_bus_effect_param(
	session: *const EditorSessionHandle,
	index: i32,
	input: *const u8,
	input_len: usize,
	out: *mut f64,
) -> bool {
	let (Some(session), Some(input), Some(out)) = (
		unsafe { session.as_ref() },
		unsafe { str_arg(input, input_len) },
		unsafe { out.as_mut() },
	) else {
		return false;
	};
	if index < 0 {
		return false;
	}
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	let Some(value) = crate::editor_commands::audio_bus_effect_param(
		&session.project(),
		sequence,
		index as usize,
		input,
	) else {
		return false;
	};
	*out = value;
	true
}

/// Appends an effect to the current sequence's master-bus chain at `index`
/// (clamped to the chain length) as one undo entry.
///
/// `index` is the zero-based insertion position; values past the end append.
/// The type id is trimmed and stored even when the renderer does not know it
/// yet: unknown entries are bypassed with a warning rather than rejected, so
/// adding a not-yet-supported effect is non-destructive. The new entry starts
/// enabled with no parameters.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, a null/non-UTF-8
/// `type_id`, an empty (or whitespace-only) type id, or a negative `index`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `type_id` must
/// be null or point to `type_id_len` readable bytes of valid UTF-8. The
/// session must not be used concurrently from another thread during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_add_audio_bus_effect(
	session: *const EditorSessionHandle,
	type_id: *const u8,
	type_id_len: usize,
	index: i32,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(type_id) = (unsafe { str_arg(type_id, type_id_len) }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::add_audio_bus_effect(&session.project(), sequence, type_id, index)
		.is_ok()
}

/// Removes one entry of the current sequence's master-bus effect chain.
///
/// `index` is the zero-based chain position and must be in `0..chain_len`.
/// The removal is recorded as one "Remove Master Audio Effect" undo entry;
/// on failure no undo entry is recorded.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, a negative
/// `index`, or an `index` at/after the chain length.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and it must not be
/// used concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_remove_audio_bus_effect(
	session: *const EditorSessionHandle,
	index: i32,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::remove_audio_bus_effect(&session.project(), sequence, index).is_ok()
}

/// Enables or disables one entry of the current sequence's master-bus chain.
///
/// `index` is the zero-based chain position; a disabled effect stays in the
/// chain but is bypassed by the mixer. The change is recorded as one
/// "Set Master Audio Effect Enabled" undo entry; writing the already stored
/// state records nothing.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, a negative or
/// out-of-range `index`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and it must not be
/// used concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_audio_bus_effect_enabled(
	session: *const EditorSessionHandle,
	index: i32,
	enabled: bool,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::set_audio_bus_effect_enabled(
		&session.project(),
		sequence,
		index,
		enabled,
	)
	.is_ok()
}

/// Sets one static float parameter of a master-bus effect entry, as one undo
/// entry.
///
/// `index` is the zero-based position in the current sequence's master-bus
/// chain and `input_id` names the parameter (leading/trailing whitespace is
/// trimmed; an empty id is rejected). Recording a value that is already stored
/// records no undo entry. The parameter is stored as a float node value, so a
/// non-finite `value` is rejected.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, a negative or
/// out-of-range `index`, a null/non-UTF-8 `input_id`, an empty input id, or a
/// non-finite `value`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `input_id` must
/// be null or point to `input_id_len` readable bytes of valid UTF-8. The
/// session must not be used concurrently from another thread during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_audio_bus_effect_param(
	session: *const EditorSessionHandle,
	index: i32,
	input_id: *const u8,
	input_id_len: usize,
	value: f64,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(input_id) = (unsafe { str_arg(input_id, input_id_len) }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::set_audio_bus_effect_param(
		&session.project(),
		sequence,
		index,
		input_id,
		value,
	)
	.is_ok()
}

/// Number of entries in an audio track's effect chain.
///
/// Returns 0 for a null session, a `0`/malformed track identity, or a node
/// that is not an audio track.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI; it is dereferenced
/// only for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_track_audio_effect_count(
	session: *const EditorSessionHandle,
	track: u64,
) -> i32 {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return 0;
	};
	let Some(track) = NodeId::from_identity(track) else {
		return 0;
	};
	crate::editor_commands::track_audio_effect_count(&session.project(), track)
		.map(|count| i32::try_from(count).unwrap_or(i32::MAX))
		.unwrap_or(0)
}

/// Reads one audio-track effect entry's type id and enabled flag into `out`.
///
/// `index` is the zero-based position in `track`'s audio effect chain. On
/// success `out.type_id` is NUL-filled and then holds the NUL-terminated type
/// id, and `out.enabled` mirrors the chain entry.
///
/// # Returns
///
/// `false` for a null/invalid session, a non-audio or invalid `track`, a
/// negative or out-of-range `index`, a null `out`, or a type id that contains
/// an interior NUL or does not fit the 128-byte `type_id` buffer (leaving room
/// for the NUL).
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out` must be
/// null or point to one writable [`QuercusClipAudioEffectInfo`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_track_audio_effect_info(
	session: *const EditorSessionHandle,
	track: u64,
	index: i32,
	out: *mut QuercusClipAudioEffectInfo,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	if out.is_null() {
		return false;
	}
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(track) = NodeId::from_identity(track) else {
		return false;
	};
	let Ok(Some(info)) =
		crate::editor_commands::with_track_audio_effects(&session.project(), track, |effects| {
			let effect = effects.get(index)?;
			let bytes = effect.type_id.as_bytes();
			let mut info = QuercusClipAudioEffectInfo {
				enabled: effect.enabled,
				..Default::default()
			};
			if bytes.len() >= info.type_id.len() || bytes.contains(&0) {
				return None;
			}
			info.type_id[..bytes.len()].copy_from_slice(bytes);
			Some(info)
		})
	else {
		return false;
	};
	unsafe { out.write(info) };
	true
}

/// Reads one static scalar parameter of an audio-track effect entry into `out`.
///
/// `index` is the zero-based position in `track`'s audio effect chain and
/// `input` names the parameter; the stored node value is converted to `f64`
/// the same way the mixer converts it.
///
/// # Returns
///
/// `false` for a null/invalid session, a non-audio or invalid `track`, a
/// negative or out-of-range `index`, a null/non-UTF-8 `input`, a parameter
/// that is not stored on the effect, or a null `out` (nothing is written).
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, `input` must be
/// null or point to `input_len` readable bytes of valid UTF-8, and `out` must
/// be null or point to one writable `f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_track_audio_effect_param(
	session: *const EditorSessionHandle,
	track: u64,
	index: i32,
	input: *const u8,
	input_len: usize,
	out: *mut f64,
) -> bool {
	let (Some(session), Some(input)) = (unsafe { session.as_ref() }, unsafe {
		str_arg(input, input_len)
	}) else {
		return false;
	};
	if out.is_null() {
		return false;
	}
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(track) = NodeId::from_identity(track) else {
		return false;
	};
	let Some(value) =
		crate::editor_commands::track_audio_effect_param(&session.project(), track, index, input)
	else {
		return false;
	};
	unsafe { out.write(value) };
	true
}

/// Appends an effect to an audio track's effect chain at `index` (clamped to
/// the chain length) as one undo entry.
///
/// `index` is the zero-based insertion position; values past the end append.
/// The type id is trimmed and stored even when the renderer does not know it
/// yet (unknown entries are bypassed with a warning). The new entry starts
/// enabled with no parameters.
///
/// # Returns
///
/// `false` for a null/invalid session, a non-audio or invalid `track`, a
/// null/non-UTF-8 `type_id`, an empty (or whitespace-only), `>= 128`-byte, or
/// XML-incompatible `type_id` (control characters or Unicode non-characters),
/// or a negative `index`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `type_id` must
/// be null or point to `type_id_len` readable bytes of valid UTF-8. The
/// session must not be used concurrently from another thread during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_add_track_audio_effect(
	session: *const EditorSessionHandle,
	track: u64,
	type_id: *const u8,
	type_id_len: usize,
	index: i32,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(type_id) = (unsafe { str_arg(type_id, type_id_len) }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(track) = NodeId::from_identity(track) else {
		return false;
	};
	crate::editor_commands::add_track_audio_effect(&session.project(), track, type_id, index)
		.is_ok()
}

/// Removes one entry of an audio track's effect chain as one undo entry.
///
/// `index` is the zero-based chain position and must be in `0..chain_len`.
///
/// # Returns
///
/// `false` for a null/invalid session, a non-audio or invalid `track`, a
/// negative `index`, or an `index` at/after the chain length.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and it must not be
/// used concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_remove_track_audio_effect(
	session: *const EditorSessionHandle,
	track: u64,
	index: i32,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(track) = NodeId::from_identity(track) else {
		return false;
	};
	crate::editor_commands::remove_track_audio_effect(&session.project(), track, index).is_ok()
}

/// Enables or disables one entry of an audio track's effect chain as one undo
/// entry. Writing the state already stored is a no-op and records no undo
/// entry.
///
/// # Returns
///
/// `false` for a null/invalid session, a non-audio or invalid `track`, or a
/// negative or out-of-range `index`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and it must not be
/// used concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_track_audio_effect_enabled(
	session: *const EditorSessionHandle,
	track: u64,
	index: i32,
	enabled: bool,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(track) = NodeId::from_identity(track) else {
		return false;
	};
	crate::editor_commands::set_track_audio_effect_enabled(
		&session.project(),
		track,
		index,
		enabled,
	)
	.is_ok()
}

/// Sets one static float parameter of an audio-track effect entry as one undo
/// entry. Writing the value already stored is a no-op and records no undo
/// entry.
///
/// # Returns
///
/// `false` for a null/invalid session, a non-audio or invalid `track`, a
/// negative or out-of-range `index`, a null/non-UTF-8 `input_id`, an empty or
/// XML-incompatible `input_id` (control characters or Unicode non-characters),
/// or a non-finite `value`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `input_id` must
/// be null or point to `input_id_len` readable bytes of valid UTF-8. The
/// session must not be used concurrently from another thread during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_track_audio_effect_param(
	session: *const EditorSessionHandle,
	track: u64,
	index: i32,
	input_id: *const u8,
	input_id_len: usize,
	value: f64,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(input_id) = (unsafe { str_arg(input_id, input_id_len) }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(track) = NodeId::from_identity(track) else {
		return false;
	};
	crate::editor_commands::set_track_audio_effect_param(
		&session.project(),
		track,
		index,
		input_id,
		value,
	)
	.is_ok()
}

/// Reads the explicit sidechain source track id of one clip audio effect entry
/// into `out_track`.
///
/// Writes `0` into `*out_track` when the effect uses the legacy
/// sequence-accumulator fallback, or the non-zero sidechain track identity
/// when an explicit sidechain track is configured.
///
/// # Returns
///
/// `false` for a null/invalid session or clip, a negative or out-of-range
/// `index`, or a null `out_track` (nothing is written).
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out_track` must
/// be null or point to one writable `u64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_clip_audio_effect_sidechain_track(
	session: *const EditorSessionHandle,
	clip: u64,
	index: i32,
	out_track: *mut u64,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	if out_track.is_null() {
		return false;
	}
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(clip) = NodeId::from_identity(clip) else {
		return false;
	};
	let Ok(sidechain) =
		crate::editor_commands::clip_audio_effect_sidechain_track(&session.project(), clip, index)
	else {
		return false;
	};
	unsafe {
		out_track.write(sidechain.map(|id| id.identity()).unwrap_or(0));
	}
	true
}

/// Sets or clears the explicit sidechain source track of one clip audio effect
/// entry as one undo entry.
///
/// Passing `sidechain_track == 0` clears the routing back to the legacy
/// sequence-accumulator fallback. A non-zero `sidechain_track` requires the
/// effect to be `Ducking`, `clip` to live on a sequence track, and
/// `sidechain_track` to name a different audio track in the same sequence.
/// Writing the already stored value is a no-op and records no undo entry.
///
/// # Returns
///
/// `false` for a null/invalid session or clip, a negative or out-of-range
/// `index`, a non-ducking effect when `sidechain_track != 0`, or an invalid,
/// non-audio, self, or cross-sequence `sidechain_track`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and must not be used
/// concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_clip_audio_effect_sidechain_track(
	session: *const EditorSessionHandle,
	clip: u64,
	index: i32,
	sidechain_track: u64,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(clip) = NodeId::from_identity(clip) else {
		return false;
	};
	let target = if sidechain_track == 0 {
		None
	} else {
		let Some(id) = NodeId::from_identity(sidechain_track) else {
			return false;
		};
		Some(id)
	};
	crate::editor_commands::set_clip_audio_effect_sidechain_track(
		&session.project(),
		clip,
		index,
		target,
	)
	.is_ok()
}

/// Reads the explicit sidechain source track id of one audio-track effect entry
/// into `out_track`.
///
/// Writes `0` into `*out_track` when the effect uses the legacy
/// sequence-accumulator fallback, or the non-zero sidechain track identity
/// when an explicit sidechain track is configured.
///
/// # Returns
///
/// `false` for a null/invalid session, a non-audio or invalid `track`, a
/// negative or out-of-range `index`, or a null `out_track` (nothing is
/// written).
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out_track` must
/// be null or point to one writable `u64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_track_audio_effect_sidechain_track(
	session: *const EditorSessionHandle,
	track: u64,
	index: i32,
	out_track: *mut u64,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	if out_track.is_null() {
		return false;
	}
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(track) = NodeId::from_identity(track) else {
		return false;
	};
	let Ok(sidechain) = crate::editor_commands::track_audio_effect_sidechain_track(
		&session.project(),
		track,
		index,
	) else {
		return false;
	};
	unsafe {
		out_track.write(sidechain.map(|id| id.identity()).unwrap_or(0));
	}
	true
}

/// Sets or clears the explicit sidechain source track of one audio-track effect
/// entry as one undo entry.
///
/// Passing `sidechain_track == 0` clears the routing back to the legacy
/// sequence-accumulator fallback. A non-zero `sidechain_track` requires the
/// effect to be `Ducking` and `sidechain_track` to name a different audio
/// track in the same sequence. Writing the already stored value is a no-op and
/// records no undo entry.
///
/// # Returns
///
/// `false` for a null/invalid session, a non-audio or invalid `track`, a
/// negative or out-of-range `index`, a non-ducking effect when
/// `sidechain_track != 0`, or an invalid, non-audio, self, or cross-sequence
/// `sidechain_track`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and must not be used
/// concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_track_audio_effect_sidechain_track(
	session: *const EditorSessionHandle,
	track: u64,
	index: i32,
	sidechain_track: u64,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(track) = NodeId::from_identity(track) else {
		return false;
	};
	let target = if sidechain_track == 0 {
		None
	} else {
		let Some(id) = NodeId::from_identity(sidechain_track) else {
			return false;
		};
		Some(id)
	};
	crate::editor_commands::set_track_audio_effect_sidechain_track(
		&session.project(),
		track,
		index,
		target,
	)
	.is_ok()
}

/// Counts the single-layer audio submix buses on the session's current
/// sequence.
///
/// # Returns
///
/// The number of submix buses, or `0` for a null/invalid session or when no
/// current sequence is selected.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI; it is dereferenced
/// only for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_audio_submix_count(
	session: *const EditorSessionHandle,
) -> i32 {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return 0;
	};
	let Some(sequence) = current_sequence(session) else {
		return 0;
	};
	crate::editor_commands::audio_submix_count(&session.project(), sequence)
		.map(|count| i32::try_from(count).unwrap_or(i32::MAX))
		.unwrap_or(0)
}

/// Reads one audio submix bus snapshot by zero-based list index into `out`.
///
/// `index` is the position in the current sequence's submix bus list. On
/// success `out` is overwritten with the bus's stable id, NUL-terminated name,
/// gain, pan, mute/solo flags, and effect count.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, a negative or
/// out-of-range `index`, a null `out`, or a bus name that does not fit the
/// 128-byte NUL-terminated buffer.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out` must be
/// null or point to one writable [`QuercusAudioSubmixInfo`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_audio_submix_info(
	session: *const EditorSessionHandle,
	index: i32,
	out: *mut QuercusAudioSubmixInfo,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	if out.is_null() {
		return false;
	}
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	let Ok(Some(info)) =
		crate::editor_commands::with_audio_submixes(&session.project(), sequence, |submixes| {
			let bus = submixes.get(index)?;
			let bytes = bus.name.as_bytes();
			let mut info = QuercusAudioSubmixInfo {
				id: bus.id,
				gain: bus.gain,
				pan: bus.pan,
				muted: bus.muted,
				solo: bus.solo,
				effect_count: i32::try_from(bus.audio_effects.len()).unwrap_or(i32::MAX),
				..Default::default()
			};
			if bytes.len() >= info.name.len() || bytes.contains(&0) {
				return None;
			}
			info.name[..bytes.len()].copy_from_slice(bytes);
			Some(info)
		})
	else {
		return false;
	};
	unsafe {
		out.write(info);
	}
	true
}

/// Creates a new named single-layer audio submix bus on the current sequence
/// as one undo entry.
///
/// When `out_id` is non-null, writes the newly assigned non-zero submix bus id
/// into `*out_id` on success.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, a null/non-UTF-8
/// `name`, or an empty, overly long (`>= 128` bytes), or XML-incompatible name.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, `name` must be null
/// or point to `name_len` readable bytes of valid UTF-8, and `out_id` must be
/// null or point to one writable `u32`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_create_audio_submix(
	session: *const EditorSessionHandle,
	name: *const u8,
	name_len: usize,
	out_id: *mut u32,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(name) = (unsafe { str_arg(name, name_len) }) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	let Ok(id) = crate::editor_commands::create_audio_submix(&session.project(), sequence, name)
	else {
		return false;
	};
	if !out_id.is_null() {
		unsafe {
			out_id.write(id);
		}
	}
	true
}

/// Removes an audio submix bus and unassigns all audio tracks routed to it as
/// one atomic undo entry.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, or an unknown/zero
/// `submix_id`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and must not be used
/// concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_remove_audio_submix(
	session: *const EditorSessionHandle,
	submix_id: u32,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::remove_audio_submix(&session.project(), sequence, submix_id).is_ok()
}

/// Renames an audio submix bus on the current sequence as one undo entry.
///
/// Writing the name already stored is a no-op and records no undo entry.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, an unknown/zero
/// `submix_id`, a null/non-UTF-8 `name`, or an empty, overly long (`>= 128`
/// bytes), or XML-incompatible name.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `name` must be
/// null or point to `name_len` readable bytes of valid UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_rename_audio_submix(
	session: *const EditorSessionHandle,
	submix_id: u32,
	name: *const u8,
	name_len: usize,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(name) = (unsafe { str_arg(name, name_len) }) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::rename_audio_submix(&session.project(), sequence, submix_id, name)
		.is_ok()
}

/// Sets an audio submix bus's gain, stereo balance pan, mute, and solo flags
/// as one undo entry.
///
/// `gain` must be finite in `0.0..=4.0` and `pan` must be finite in
/// `-1.0..=1.0`. Writing values already stored is a no-op and records no undo
/// entry.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, an unknown/zero
/// `submix_id`, or out-of-range/non-finite `gain` or `pan`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and must not be used
/// concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_audio_submix_state(
	session: *const EditorSessionHandle,
	submix_id: u32,
	gain: f64,
	pan: f64,
	muted: bool,
	solo: bool,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::set_audio_submix_state(
		&session.project(),
		sequence,
		submix_id,
		gain,
		pan,
		muted,
		solo,
	)
	.is_ok()
}

/// Reads an audio track's assigned submix bus id into `out_submix_id`.
///
/// Writes `0` into `*out_submix_id` when the track routes directly to the
/// master bus, or the non-zero submix bus id when assigned.
///
/// # Returns
///
/// `false` for a null/invalid session, a non-audio or invalid `track`, or a
/// null `out_submix_id` (nothing is written).
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out_submix_id`
/// must be null or point to one writable `u32`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_track_audio_submix(
	session: *const EditorSessionHandle,
	track: u64,
	out_submix_id: *mut u32,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	if out_submix_id.is_null() {
		return false;
	}
	let Some(track) = NodeId::from_identity(track) else {
		return false;
	};
	let Ok(submix) = crate::editor_commands::track_audio_submix(&session.project(), track) else {
		return false;
	};
	unsafe {
		out_submix_id.write(submix.unwrap_or(0));
	}
	true
}

/// Assigns or clears an audio track's single-layer submix bus routing as one
/// undo entry.
///
/// Passing `submix_id == 0` clears the assignment so the track routes directly
/// to the master bus. A non-zero `submix_id` must exist on the track's owning
/// sequence. Writing the already stored assignment is a no-op and records no
/// undo entry.
///
/// # Returns
///
/// `false` for a null/invalid session, a non-audio or invalid `track`, or an
/// unknown non-zero `submix_id`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and must not be used
/// concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_track_audio_submix(
	session: *const EditorSessionHandle,
	track: u64,
	submix_id: u32,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(track) = NodeId::from_identity(track) else {
		return false;
	};
	let target = (submix_id != 0).then_some(submix_id);
	crate::editor_commands::set_track_audio_submix(&session.project(), track, target).is_ok()
}

/// Reads one audio submix effect entry's type id and enabled flag into `out`.
///
/// `index` is the zero-based position in the submix bus's audio effect chain.
/// On success `out.type_id` is NUL-filled and holds the NUL-terminated type id,
/// and `out.enabled` mirrors the chain entry.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, an unknown/zero
/// `submix_id`, a negative or out-of-range `index`, a null `out`, or a type id
/// that does not fit the 128-byte buffer.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out` must be
/// null or point to one writable [`QuercusClipAudioEffectInfo`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_audio_submix_effect_info(
	session: *const EditorSessionHandle,
	submix_id: u32,
	index: i32,
	out: *mut QuercusClipAudioEffectInfo,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	if out.is_null() {
		return false;
	}
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	let Ok(Some(info)) =
		crate::editor_commands::with_audio_submix(&session.project(), sequence, submix_id, |bus| {
			let effect = bus.audio_effects.get(index)?;
			let bytes = effect.type_id.as_bytes();
			let mut info = QuercusClipAudioEffectInfo {
				enabled: effect.enabled,
				..Default::default()
			};
			if bytes.len() >= info.type_id.len() || bytes.contains(&0) {
				return None;
			}
			info.type_id[..bytes.len()].copy_from_slice(bytes);
			Some(info)
		})
	else {
		return false;
	};
	unsafe {
		out.write(info);
	}
	true
}

/// Reads one static scalar parameter of an audio submix effect entry into
/// `out_value`.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, an unknown/zero
/// `submix_id`, a negative or out-of-range `index`, a null/non-UTF-8 or
/// XML-incompatible `input_id`, a null `out_value`, or a parameter not stored
/// on that entry.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, `input_id` must be
/// null or point to `input_id_len` readable bytes of valid UTF-8, and
/// `out_value` must be null or point to one writable `f64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_audio_submix_effect_param(
	session: *const EditorSessionHandle,
	submix_id: u32,
	index: i32,
	input_id: *const u8,
	input_id_len: usize,
	out_value: *mut f64,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	if out_value.is_null() {
		return false;
	}
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(input_id) = (unsafe { str_arg(input_id, input_id_len) }) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	let Some(value) = crate::editor_commands::audio_submix_effect_param(
		&session.project(),
		sequence,
		submix_id,
		index,
		input_id,
	) else {
		return false;
	};
	unsafe {
		out_value.write(value);
	}
	true
}

/// Attaches an audio effect to a submix bus at `index` as one undo entry.
///
/// `index` is clamped to the chain length. Unknown type ids are stored and
/// bypassed with a warning during mixing.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, an unknown/zero
/// `submix_id`, a negative `index`, or a null, non-UTF-8, empty, overly long
/// (`>= 128` bytes), or XML-incompatible `type_id`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `type_id` must
/// be null or point to `type_id_len` readable bytes of valid UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_add_audio_submix_effect(
	session: *const EditorSessionHandle,
	submix_id: u32,
	type_id: *const u8,
	type_id_len: usize,
	index: i32,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(type_id) = (unsafe { str_arg(type_id, type_id_len) }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::add_audio_submix_effect(
		&session.project(),
		sequence,
		submix_id,
		type_id,
		index,
	)
	.is_ok()
}

/// Removes one entry of an audio submix bus's effect chain as one undo entry.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, an unknown/zero
/// `submix_id`, or a negative or out-of-range `index`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and must not be used
/// concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_remove_audio_submix_effect(
	session: *const EditorSessionHandle,
	submix_id: u32,
	index: i32,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::remove_audio_submix_effect(
		&session.project(),
		sequence,
		submix_id,
		index,
	)
	.is_ok()
}

/// Enables or disables one entry of an audio submix bus's effect chain as one
/// undo entry.
///
/// Writing the state already stored is a no-op and records no undo entry.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, an unknown/zero
/// `submix_id`, or a negative or out-of-range `index`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and must not be used
/// concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_audio_submix_effect_enabled(
	session: *const EditorSessionHandle,
	submix_id: u32,
	index: i32,
	enabled: bool,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::set_audio_submix_effect_enabled(
		&session.project(),
		sequence,
		submix_id,
		index,
		enabled,
	)
	.is_ok()
}

/// Sets one static float parameter of an audio submix effect entry as one undo
/// entry.
///
/// Writing the value already stored is a no-op and records no undo entry.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, an unknown/zero
/// `submix_id`, a negative or out-of-range `index`, a null/non-UTF-8 or
/// XML-incompatible `input_id`, or a non-finite `value`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `input_id` must
/// be null or point to `input_id_len` readable bytes of valid UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_audio_submix_effect_param(
	session: *const EditorSessionHandle,
	submix_id: u32,
	index: i32,
	input_id: *const u8,
	input_id_len: usize,
	value: f64,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Some(input_id) = (unsafe { str_arg(input_id, input_id_len) }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	crate::editor_commands::set_audio_submix_effect_param(
		&session.project(),
		sequence,
		submix_id,
		index,
		input_id,
		value,
	)
	.is_ok()
}

/// Reads the explicit sidechain source track id of one audio submix effect
/// entry into `out_track`.
///
/// Writes `0` into `*out_track` when no explicit sidechain track is configured,
/// or the non-zero sidechain track identity when set.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, an unknown/zero
/// `submix_id`, a negative or out-of-range `index`, or a null `out_track`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and `out_track` must
/// be null or point to one writable `u64`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_audio_submix_effect_sidechain_track(
	session: *const EditorSessionHandle,
	submix_id: u32,
	index: i32,
	out_track: *mut u64,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	if out_track.is_null() {
		return false;
	}
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	let Ok(sidechain) = crate::editor_commands::audio_submix_effect_sidechain_track(
		&session.project(),
		sequence,
		submix_id,
		index,
	) else {
		return false;
	};
	unsafe {
		out_track.write(sidechain.map(|id| id.identity()).unwrap_or(0));
	}
	true
}

/// Sets or clears the explicit sidechain source track of one audio submix
/// effect entry as one undo entry.
///
/// Passing `sidechain_track == 0` clears the explicit sidechain routing. A
/// non-zero `sidechain_track` requires the effect to be `Ducking` and
/// `sidechain_track` to name an audio track in the current sequence.
///
/// # Returns
///
/// `false` for a null/invalid session, no current sequence, an unknown/zero
/// `submix_id`, a negative or out-of-range `index`, a non-ducking effect when
/// `sidechain_track != 0`, or an invalid, non-audio, or cross-sequence
/// `sidechain_track`.
///
/// # Safety
///
/// `session` must be null or a live handle from this ABI, and must not be used
/// concurrently from another thread for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_audio_submix_effect_sidechain_track(
	session: *const EditorSessionHandle,
	submix_id: u32,
	index: i32,
	sidechain_track: u64,
) -> bool {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return false;
	};
	let Ok(index) = usize::try_from(index) else {
		return false;
	};
	let Some(sequence) = current_sequence(session) else {
		return false;
	};
	let target = if sidechain_track == 0 {
		None
	} else {
		let Some(id) = NodeId::from_identity(sidechain_track) else {
			return false;
		};
		Some(id)
	};
	crate::editor_commands::set_audio_submix_effect_sidechain_track(
		&session.project(),
		sequence,
		submix_id,
		index,
		target,
	)
	.is_ok()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::coretypes::QuercusTimeRange;
	use crate::editor::{quercus_editor_new, quercus_editor_release};
	use crate::handle::NativeMirror;
	use quercus_codec::encoder::create_from_params;
	use quercus_codec::encodingparams::EncodingParams as CodecParams;
	use quercus_core::TimeRange;
	use quercus_node::footage::FootageBehavior;
	use quercus_node::sequence::SequenceBehavior;
	use quercus_node::track::{TrackBehavior, TrackListBehavior, TrackType};
	use std::mem::MaybeUninit;
	use std::path::PathBuf;

	struct TempWav(PathBuf);

	impl Drop for TempWav {
		fn drop(&mut self) {
			let _ = std::fs::remove_file(&self.0);
		}
	}

	#[test]
	fn waveform_can_stop_between_audio_chunks_and_retry() {
		let wav = write_stereo_sine_wav_seconds("wave_cancel", 48_000, 0.25, 2);
		let path = wav.0.to_str().unwrap();
		let mut checks = 0;
		let stopped = crate::audio_analysis::extract_waveform(path, 0, 256, || {
			checks += 1;
			checks == 2
		});
		assert!(stopped.is_err());
		assert_eq!(checks, 2);
		let complete = crate::audio_analysis::extract_waveform(path, 0, 256, || false).unwrap();
		assert_eq!(complete.points.len(), 375 * 2);
		let prefix =
			crate::audio_analysis::extract_prefix(path, 0, 256, Some(1), || false).unwrap();
		assert_eq!(prefix.points.len(), 188 * 2);
	}

	fn write_stereo_sine_wav(tag: &str, rate: i32, amp: f32) -> TempWav {
		write_stereo_sine_wav_seconds(tag, rate, amp, 1)
	}

	fn write_stereo_sine_wav_seconds(tag: &str, rate: i32, amp: f32, seconds: i32) -> TempWav {
		let path = std::env::temp_dir().join(format!(
			"quercus_engine_audio_norm_{tag}_{}.wav",
			std::process::id()
		));
		let path_str = path.to_string_lossy().into_owned();
		let mut filename = [0u8; 1024];
		let bytes = path_str.as_bytes();
		filename[..bytes.len()].copy_from_slice(bytes);
		let params = CodecParams {
			filename,
			format: quercus_codec::exportformat::Format::WAV as i32,
			audio_enabled: 1,
			audio_codec: quercus_codec::exportcodec::Codec::PCM as i32,
			audio_sample_rate: rate,
			audio_channel_layout: 0x3,
			audio_sample_format: quercus_core::SampleFormat::F32,
			..Default::default()
		};
		let enc = create_from_params(&params).expect("wav encoder");
		enc.open().expect("open wav");
		let mut samples = Vec::with_capacity(rate as usize * 2);
		for frame in 0..rate as usize {
			let v = (frame as f32 * 1_000.0 * std::f32::consts::TAU / rate as f32).sin() * amp;
			samples.push(v);
			samples.push(v);
		}
		for _ in 0..seconds {
			enc.write_audio(&samples, rate).expect("write wav");
		}
		let _ = enc.flush();
		enc.close();
		TempWav(path)
	}

	fn attach_wav_clip(
		project: &crate::editor_commands::ProjectRef,
		sequence: NodeId,
		wav_path: &std::path::Path,
	) -> NodeId {
		let mut guard = project.lock().unwrap_or_else(|e| e.into_inner());
		let (fc, fb) = FootageBehavior::create();
		let footage = guard.graph.add_node(fc, fb);
		if let Some(f) = guard
			.graph
			.get_mut(footage)
			.and_then(|e| e.behavior.as_any_mut())
			.and_then(|a| a.downcast_mut::<FootageBehavior>())
		{
			f.filename = wav_path.to_string_lossy().into_owned();
			f.streams.push(quercus_node::footage::StreamInfo {
				index: 0,
				is_video: false,
				video: None,
				audio: None,
				duration: Rational::new(1, 1),
			});
		}
		let (cc, cb) = quercus_node::block::clip_create();
		let clip = guard.graph.add_node(cc, cb);
		if let Some(c) = guard
			.graph
			.get_mut(clip)
			.and_then(|e| e.behavior.as_any_mut())
			.and_then(|a| a.downcast_mut::<ClipBlockBehavior>())
		{
			c.core.range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 1));
		}
		let _ = guard.graph.connect(
			footage,
			clip,
			quercus_node::block::clip_input::TEXTURE_INPUT,
			-1,
		);
		let audio_track = guard
			.graph
			.get(sequence)
			.and_then(|e| e.behavior.as_any())
			.and_then(|a| a.downcast_ref::<SequenceBehavior>())
			.and_then(|seq| {
				seq.track_lists.iter().find_map(|&list_id| {
					let list = guard
						.graph
						.get(list_id)
						.and_then(|e| e.behavior.as_any())
						.and_then(|a| a.downcast_ref::<TrackListBehavior>())?;
					(list.kind == TrackType::Audio)
						.then(|| list.tracks.first().copied())
						.flatten()
				})
			})
			.expect("audio track");
		if let Some(t) = guard
			.graph
			.get_mut(audio_track)
			.and_then(|e| e.behavior.as_any_mut())
			.and_then(|a| a.downcast_mut::<TrackBehavior>())
		{
			t.blocks.push(clip);
		}
		clip
	}

	#[test]
	fn normalize_ffi_rejects_null_and_non_finite_inputs() {
		let range = QuercusTimeRange::from_native(&TimeRange::new(
			Rational::new(0, 1),
			Rational::new(1, 1),
		));
		let mut out = QuercusLoudnessNormalization::default();
		unsafe {
			assert!(!quercus_editor_normalize_loudness(
				std::ptr::null(),
				&range,
				-14.0,
				true,
				-1.0,
				&mut out,
			));
			assert!(!quercus_editor_normalize_loudness(
				std::ptr::null(),
				std::ptr::null(),
				f64::NAN,
				false,
				0.0,
				std::ptr::null_mut(),
			));
			assert!(!quercus_editor_normalize_clip_loudness(
				std::ptr::null(),
				0,
				-14.0,
				true,
				-1.0,
				&mut out,
			));
			assert!(!quercus_editor_normalize_clip_loudness(
				std::ptr::null(),
				1,
				f64::INFINITY,
				false,
				0.0,
				std::ptr::null_mut(),
			));
		}
	}

	#[test]
	fn normalize_ffi_out_pointer_contract_disabled_clip_and_cross_sequence_params() {
		let _undo_lock = crate::editor_commands::test_lock();
		quercus_undo::global::clear().unwrap();

		let session_ptr = quercus_editor_new();
		assert!(!session_ptr.is_null());
		let session = unsafe { &*session_ptr };
		let project = session.project();

		let seq_a = crate::editor_commands::create_sequence(&project, "Stereo48k");
		let seq_b = crate::editor_commands::create_sequence(&project, "Mono44k");
		{
			let mut guard = project.lock().unwrap_or_else(|e| e.into_inner());
			if let Some(seq) = guard
				.graph
				.get_mut(seq_b)
				.and_then(|e| e.behavior.as_any_mut())
				.and_then(|a| a.downcast_mut::<SequenceBehavior>())
			{
				seq.audio_params = vec![quercus_node::value::AudioParams {
					sample_rate: 44_100,
					channel_layout: 0x4, // mono
					..Default::default()
				}];
			}
		}
		// Keep seq_a (48kHz stereo) as the active session sequence.
		{
			let mut state = session.inner.lock().unwrap_or_else(|e| e.into_inner());
			state.current_sequence = seq_a;
		}

		let wav = write_stereo_sine_wav("ffi_contract", 48_000, 0.1);
		let clip_a = attach_wav_clip(&project, seq_a, &wav.0);
		let clip_b = attach_wav_clip(&project, seq_b, &wav.0);

		let range = QuercusTimeRange::from_native(&TimeRange::new(
			Rational::new(0, 1),
			Rational::new(1, 1),
		));
		let sentinel = QuercusLoudnessNormalization {
			measured_lufs: -99.0,
			measured_peak_dbfs: -88.0,
			gain_db: 77.0,
			linear_gain: 66.0,
			peak_clamped: true,
			applied: true,
		};

		// 1. Failure leaves sentinel `out` untouched.
		let mut out = sentinel;
		assert!(!unsafe {
			quercus_editor_normalize_loudness(session_ptr, &range, f64::NAN, false, 0.0, &mut out)
		});
		assert_eq!(out, sentinel);

		// 2. Success with `out == null` returns true.
		assert!(unsafe {
			quercus_editor_normalize_loudness(
				session_ptr,
				&range,
				-14.0,
				true,
				-1.0,
				std::ptr::null_mut(),
			)
		});
		assert!(quercus_undo::global::undo().is_ok());

		// 3. Success writing into uninitialized `MaybeUninit` works without UB.
		let mut uninit = MaybeUninit::<QuercusLoudnessNormalization>::uninit();
		assert!(unsafe {
			quercus_editor_normalize_loudness(
				session_ptr,
				&range,
				-14.0,
				true,
				-1.0,
				uninit.as_mut_ptr(),
			)
		});
		let written = unsafe { uninit.assume_init() };
		assert!(written.applied);
		assert!(!written.peak_clamped);
		assert!(written.gain_db > 0.0);
		assert!(quercus_undo::global::undo().is_ok());

		// 4. Disabled clip is rejected and leaves sentinel `out` untouched.
		{
			let mut guard = project.lock().unwrap_or_else(|e| e.into_inner());
			if let Some(c) = guard
				.graph
				.get_mut(clip_a)
				.and_then(|e| e.behavior.as_any_mut())
				.and_then(|a| a.downcast_mut::<ClipBlockBehavior>())
			{
				c.core.enabled = false;
			}
		}
		let mut disabled_out = sentinel;
		assert!(!unsafe {
			quercus_editor_normalize_clip_loudness(
				session_ptr,
				clip_a.identity(),
				-14.0,
				true,
				-1.0,
				&mut disabled_out,
			)
		});
		assert_eq!(disabled_out, sentinel);

		// 5. Cross-sequence clip in mono seq_b uses seq_b's mono layout (correlated stereo
		//    0.1 downmixes to ~0.1414 -> -17.0 dBFS peak vs -20.0 dBFS in stereo seq_a)
		//    and marks Project.modified = true.
		{
			let mut guard = project.lock().unwrap_or_else(|e| e.into_inner());
			guard.modified = false;
		}
		let mut clip_b_out = MaybeUninit::<QuercusLoudnessNormalization>::uninit();
		assert!(unsafe {
			quercus_editor_normalize_clip_loudness(
				session_ptr,
				clip_b.identity(),
				-14.0,
				true,
				-1.0,
				clip_b_out.as_mut_ptr(),
			)
		});
		let clip_b_res = unsafe { clip_b_out.assume_init() };
		assert!(clip_b_res.applied);
		assert!(
			(clip_b_res.measured_peak_dbfs - (-17.0)).abs() < 0.5,
			"expected mono downmix peak near -17 dBFS from seq_b, got {}",
			clip_b_res.measured_peak_dbfs
		);
		assert!(project.lock().unwrap_or_else(|e| e.into_inner()).modified);

		// 6. Non-exact-f32 clip gain (0.8) normalized to its own current LUFS is a no-op:
		//    must keep exact stored 0.8_f64, report applied == false, and leave Project.modified false.
		{
			let mut guard = project.lock().unwrap_or_else(|e| e.into_inner());
			if let Some(c) = guard
				.graph
				.get_mut(clip_b)
				.and_then(|e| e.behavior.as_any_mut())
				.and_then(|a| a.downcast_mut::<ClipBlockBehavior>())
			{
				c.core.audio_gain = 0.8;
			}
		}
		let (buf_08, _) =
			crate::preview_audio::render_clip_audio(project.clone(), Some(seq_a), clip_b)
				.expect("render 0.8 clip");
		let lufs_08 = quercus_render::audio::measure_loudness(
			&buf_08.samples,
			buf_08.sample_rate.max(1) as u32,
			buf_08.channel_count.max(1) as u16,
		)
		.integrated_lufs;
		quercus_undo::global::clear().expect("clear undo stack");
		let undo_before = quercus_undo::global::count().expect("undo count");
		{
			let mut guard = project.lock().unwrap_or_else(|e| e.into_inner());
			guard.modified = false;
		}
		let mut noop_08 = MaybeUninit::<QuercusLoudnessNormalization>::uninit();
		assert!(unsafe {
			quercus_editor_normalize_clip_loudness(
				session_ptr,
				clip_b.identity(),
				lufs_08,
				false,
				0.0,
				noop_08.as_mut_ptr(),
			)
		});
		let noop_08 = unsafe { noop_08.assume_init() };
		assert!(!noop_08.applied);
		assert_eq!(noop_08.gain_db, 0.0);
		assert_eq!(noop_08.linear_gain, 1.0);
		assert_eq!(
			quercus_undo::global::count().expect("undo count"),
			undo_before
		);
		assert!(!project.lock().unwrap_or_else(|e| e.into_inner()).modified);
		let stored_gain = project
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.graph
			.get(clip_b)
			.and_then(|e| e.behavior.as_any())
			.and_then(|a| a.downcast_ref::<ClipBlockBehavior>())
			.map(|c| c.core.audio_gain);
		assert_eq!(stored_gain, Some(0.8));

		unsafe { quercus_editor_release(session_ptr) };
	}

	#[test]
	fn scaled_peak_representable_f32_rejects_sample_underflow_and_overflow() {
		// Amplitude 0.1 (-20 dBFS) * min positive f32 subnormal underflows to 0.0 in f32.
		assert!(!scaled_peak_representable_f32(
			-20.0,
			f64::from(f32::from_bits(1))
		));
		// Amplitude 2.0 (+6.02 dBFS) * 2e38 overflows to +inf in f32.
		assert!(!scaled_peak_representable_f32(20.0 * 2.0_f64.log10(), 2e38));
		// Normal gain stays finite and non-zero.
		assert!(scaled_peak_representable_f32(-20.0, 2.0));
	}

	#[test]
	fn track_audio_effect_ffi_boundary_and_roundtrip() {
		let _undo_lock = crate::editor_commands::test_lock();
		quercus_undo::global::clear().unwrap();

		let vol = quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID;
		let input = quercus_node::block::AUDIO_VOLUME_INPUT;
		let bad_utf8: [u8; 2] = [0xFF, 0xFE];
		let mut info = QuercusClipAudioEffectInfo::default();
		let mut param_out = 99.0_f64;

		// Null session / null out / invalid ids.
		unsafe {
			assert_eq!(
				quercus_editor_track_audio_effect_count(std::ptr::null(), 1),
				0
			);
			assert!(!quercus_editor_track_audio_effect_info(
				std::ptr::null(),
				1,
				0,
				&mut info
			));
			assert!(!quercus_editor_track_audio_effect_param(
				std::ptr::null(),
				1,
				0,
				input.as_ptr(),
				input.len(),
				&mut param_out
			));
			assert!(!quercus_editor_add_track_audio_effect(
				std::ptr::null(),
				1,
				vol.as_ptr(),
				vol.len(),
				0
			));
			assert!(!quercus_editor_remove_track_audio_effect(
				std::ptr::null(),
				1,
				0
			));
			assert!(!quercus_editor_set_track_audio_effect_enabled(
				std::ptr::null(),
				1,
				0,
				false
			));
			assert!(!quercus_editor_set_track_audio_effect_param(
				std::ptr::null(),
				1,
				0,
				input.as_ptr(),
				input.len(),
				0.5
			));
		}

		let session_ptr = quercus_editor_new();
		assert!(!session_ptr.is_null());
		let session = unsafe { &*session_ptr };
		let project = session.project();
		let seq = crate::editor_commands::create_sequence(&project, "Track FFI");
		let audio_idx = crate::editor_commands::add_track(&project, seq, TrackType::Audio).unwrap();
		let video_idx = crate::editor_commands::add_track(&project, seq, TrackType::Video).unwrap();
		let (audio_track, video_track) = {
			let g = project.lock().unwrap_or_else(|e| e.into_inner());
			(
				crate::editor_commands::track_ids(&g.graph, seq, TrackType::Audio)[audio_idx],
				crate::editor_commands::track_ids(&g.graph, seq, TrackType::Video)[video_idx],
			)
		};

		unsafe {
			// Invalid / non-audio track rejected.
			assert_eq!(quercus_editor_track_audio_effect_count(session_ptr, 0), 0);
			assert_eq!(
				quercus_editor_track_audio_effect_count(session_ptr, video_track.identity()),
				0
			);
			assert!(!quercus_editor_add_track_audio_effect(
				session_ptr,
				video_track.identity(),
				vol.as_ptr(),
				vol.len(),
				0
			));
			assert!(!quercus_editor_add_track_audio_effect(
				session_ptr,
				0,
				vol.as_ptr(),
				vol.len(),
				0
			));

			// Invalid UTF-8, empty type_id, negative index rejected.
			assert!(!quercus_editor_add_track_audio_effect(
				session_ptr,
				audio_track.identity(),
				bad_utf8.as_ptr(),
				bad_utf8.len(),
				0
			));
			assert!(!quercus_editor_add_track_audio_effect(
				session_ptr,
				audio_track.identity(),
				b"   ".as_ptr(),
				3,
				0
			));
			assert!(!quercus_editor_add_track_audio_effect(
				session_ptr,
				audio_track.identity(),
				vol.as_ptr(),
				vol.len(),
				-1
			));

			// Valid add + info + param + enable + remove.
			assert!(quercus_editor_add_track_audio_effect(
				session_ptr,
				audio_track.identity(),
				vol.as_ptr(),
				vol.len(),
				0
			));
			assert_eq!(
				quercus_editor_track_audio_effect_count(session_ptr, audio_track.identity()),
				1
			);

			// Null out, negative/oob index rejected.
			assert!(!quercus_editor_track_audio_effect_info(
				session_ptr,
				audio_track.identity(),
				0,
				std::ptr::null_mut()
			));
			assert!(!quercus_editor_track_audio_effect_info(
				session_ptr,
				audio_track.identity(),
				-1,
				&mut info
			));
			assert!(!quercus_editor_track_audio_effect_info(
				session_ptr,
				audio_track.identity(),
				2,
				&mut info
			));

			assert!(quercus_editor_track_audio_effect_info(
				session_ptr,
				audio_track.identity(),
				0,
				&mut info
			));
			let end = info
				.type_id
				.iter()
				.position(|&b| b == 0)
				.unwrap_or(info.type_id.len());
			assert_eq!(&info.type_id[..end], vol.as_bytes());
			assert!(info.enabled);

			// Invalid param writes (NaN, Inf, bad UTF-8, empty, negative/oob).
			assert!(!quercus_editor_set_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				input.as_ptr(),
				input.len(),
				f64::NAN
			));
			assert!(!quercus_editor_set_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				input.as_ptr(),
				input.len(),
				f64::INFINITY
			));
			assert!(!quercus_editor_set_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				bad_utf8.as_ptr(),
				bad_utf8.len(),
				0.5
			));
			assert!(!quercus_editor_set_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				b"".as_ptr(),
				0,
				0.5
			));
			assert!(!quercus_editor_set_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				-1,
				input.as_ptr(),
				input.len(),
				0.5
			));
			assert!(!quercus_editor_set_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				5,
				input.as_ptr(),
				input.len(),
				0.5
			));

			// Valid param write + read + null out check.
			assert!(quercus_editor_set_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				input.as_ptr(),
				input.len(),
				0.4
			));
			assert!(!quercus_editor_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				input.as_ptr(),
				input.len(),
				std::ptr::null_mut()
			));
			assert!(!quercus_editor_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				bad_utf8.as_ptr(),
				bad_utf8.len(),
				&mut param_out
			));
			assert!(quercus_editor_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				input.as_ptr(),
				input.len(),
				&mut param_out
			));
			assert!((param_out - 0.4).abs() < 1e-12);

			// Toggle enabled + remove + oob checks.
			assert!(!quercus_editor_set_track_audio_effect_enabled(
				session_ptr,
				audio_track.identity(),
				-1,
				false
			));
			assert!(quercus_editor_set_track_audio_effect_enabled(
				session_ptr,
				audio_track.identity(),
				0,
				false
			));
			assert!(quercus_editor_track_audio_effect_info(
				session_ptr,
				audio_track.identity(),
				0,
				&mut info
			));
			assert!(!info.enabled);

			assert!(!quercus_editor_remove_track_audio_effect(
				session_ptr,
				audio_track.identity(),
				-1
			));
			assert!(!quercus_editor_remove_track_audio_effect(
				session_ptr,
				audio_track.identity(),
				5
			));
			assert!(quercus_editor_remove_track_audio_effect(
				session_ptr,
				audio_track.identity(),
				0
			));
			assert_eq!(
				quercus_editor_track_audio_effect_count(session_ptr, audio_track.identity()),
				0
			);

			// Overlong (>= 128 bytes), interior-NUL, and other XML-incompatible
			// type_ids / input_ids are rejected at the C ABI boundary; 127 bytes succeeds.
			let len_128 = "a".repeat(128);
			assert!(!quercus_editor_add_track_audio_effect(
				session_ptr,
				audio_track.identity(),
				len_128.as_ptr(),
				len_128.len(),
				0
			));
			let with_nul = b"org.olivevideoeditor.Olive.vol\0ume";
			assert!(!quercus_editor_add_track_audio_effect(
				session_ptr,
				audio_track.identity(),
				with_nul.as_ptr(),
				with_nul.len(),
				0
			));
			let bad_xml_ids = [
				"bad\x01id",
				"bad\x0Bid",
				"bad\x0Cid",
				"bad\x1Fid",
				"bad\tid",
				"bad\nid",
				"bad\rid",
				"bad\x7Fid",
				"bad\u{0085}id",
				"bad\u{FDD0}id",
				"bad\u{FFFE}id",
				"bad\u{FFFF}id",
				"bad\u{10FFFF}id",
			];
			for bad_id in bad_xml_ids {
				assert!(
					!quercus_editor_add_track_audio_effect(
						session_ptr,
						audio_track.identity(),
						bad_id.as_ptr(),
						bad_id.len(),
						0
					),
					"FFI add_track_audio_effect must reject {bad_id:?}"
				);
			}
			let len_127 = "b".repeat(127);
			assert!(quercus_editor_add_track_audio_effect(
				session_ptr,
				audio_track.identity(),
				len_127.as_ptr(),
				len_127.len(),
				0
			));
			for bad_id in bad_xml_ids
				.iter()
				.copied()
				.chain(std::iter::once("bad\0param"))
			{
				assert!(
					!quercus_editor_set_track_audio_effect_param(
						session_ptr,
						audio_track.identity(),
						0,
						bad_id.as_ptr(),
						bad_id.len(),
						0.5
					),
					"FFI set_track_audio_effect_param must reject {bad_id:?}"
				);
				assert!(
					!quercus_editor_track_audio_effect_param(
						session_ptr,
						audio_track.identity(),
						0,
						bad_id.as_ptr(),
						bad_id.len(),
						&mut param_out
					),
					"FFI track_audio_effect_param must reject {bad_id:?}"
				);
			}
			assert!(quercus_editor_set_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				input.as_ptr(),
				input.len(),
				0.75
			));

			// Uninitialized out-pointers filled with 0xAA (invalid bool bit-pattern)
			// must stay untouched on failure and receive valid values on success without UB.
			let mut uninit_info = std::mem::MaybeUninit::<QuercusClipAudioEffectInfo>::uninit();
			std::ptr::write_bytes(uninit_info.as_mut_ptr(), 0xAA, 1);
			assert!(!quercus_editor_track_audio_effect_info(
				session_ptr,
				audio_track.identity(),
				99,
				uninit_info.as_mut_ptr()
			));
			let raw_info_bytes = std::slice::from_raw_parts(
				uninit_info.as_ptr().cast::<u8>(),
				std::mem::size_of::<QuercusClipAudioEffectInfo>(),
			);
			assert!(
				raw_info_bytes.iter().all(|&b| b == 0xAA),
				"failed info query must leave out untouched"
			);

			assert!(quercus_editor_track_audio_effect_info(
				session_ptr,
				audio_track.identity(),
				0,
				uninit_info.as_mut_ptr()
			));
			let init_info = uninit_info.assume_init();
			assert_eq!(&init_info.type_id[..127], len_127.as_bytes());
			assert_eq!(init_info.type_id[127], 0);
			assert!(init_info.enabled);

			let mut uninit_param = std::mem::MaybeUninit::<f64>::uninit();
			std::ptr::write_bytes(uninit_param.as_mut_ptr(), 0xAA, 1);
			assert!(!quercus_editor_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				b"missing".as_ptr(),
				7,
				uninit_param.as_mut_ptr()
			));
			let raw_param_bytes = std::slice::from_raw_parts(
				uninit_param.as_ptr().cast::<u8>(),
				std::mem::size_of::<f64>(),
			);
			assert!(
				raw_param_bytes.iter().all(|&b| b == 0xAA),
				"failed param query must leave out untouched"
			);

			assert!(quercus_editor_track_audio_effect_param(
				session_ptr,
				audio_track.identity(),
				0,
				input.as_ptr(),
				input.len(),
				uninit_param.as_mut_ptr()
			));
			assert!((uninit_param.assume_init() - 0.75).abs() < 1e-12);

			// Legacy/tampered .ove entries with >= 128-byte or interior-NUL type_ids
			// are rejected by quercus_editor_track_audio_effect_info without touching out.
			{
				let mut g = project.lock().unwrap_or_else(|e| e.into_inner());
				let track = g
					.graph
					.get_mut(audio_track)
					.unwrap()
					.behavior
					.as_any_mut()
					.unwrap()
					.downcast_mut::<quercus_node::track::TrackBehavior>()
					.unwrap();
				track
					.audio_effects
					.push(quercus_node::block::ClipAudioEffect::new(&len_128));
				track
					.audio_effects
					.push(quercus_node::block::ClipAudioEffect::new("bad\0id"));
			}
			std::ptr::write_bytes(uninit_info.as_mut_ptr(), 0xAA, 1);
			assert!(!quercus_editor_track_audio_effect_info(
				session_ptr,
				audio_track.identity(),
				1,
				uninit_info.as_mut_ptr()
			));
			assert!(!quercus_editor_track_audio_effect_info(
				session_ptr,
				audio_track.identity(),
				2,
				uninit_info.as_mut_ptr()
			));
			let raw_info_bytes = std::slice::from_raw_parts(
				uninit_info.as_ptr().cast::<u8>(),
				std::mem::size_of::<QuercusClipAudioEffectInfo>(),
			);
			assert!(raw_info_bytes.iter().all(|&b| b == 0xAA));

			quercus_editor_release(session_ptr);
		}
		quercus_undo::global::clear().unwrap();
	}

	#[test]
	fn normalize_clip_loudness_rejects_animated_gain_while_master_bus_succeeds() {
		let _undo_lock = crate::editor_commands::test_lock();
		quercus_undo::global::clear().unwrap();

		let session_ptr = quercus_editor_new();
		assert!(!session_ptr.is_null());
		let session = unsafe { &*session_ptr };
		let project = session.project();
		let seq = crate::editor_commands::create_sequence(&project, "NormAnim");
		{
			let mut state = session.inner.lock().unwrap_or_else(|e| e.into_inner());
			state.current_sequence = seq;
		}
		let wav = write_stereo_sine_wav("animated_clip_norm", 48_000, 0.1);
		let clip = attach_wav_clip(&project, seq, &wav.0);

		let gain_input = quercus_node::block::AUDIO_GAIN_INPUT;
		assert!(unsafe {
			crate::editor::quercus_editor_upsert_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				-1,
				gain_input.as_ptr(),
				gain_input.len(),
				0,
				1,
				0.5,
				1,
				0.0,
				0.0,
				0.0,
				0.0,
			)
		});
		quercus_undo::global::clear().unwrap();
		let undo_before = quercus_undo::global::count().unwrap();
		let rev_before = quercus_undo::global::index().unwrap();
		{
			project.lock().unwrap_or_else(|e| e.into_inner()).modified = false;
		}

		let sentinel = QuercusLoudnessNormalization {
			measured_lufs: -99.0,
			measured_peak_dbfs: -88.0,
			gain_db: 77.0,
			linear_gain: 66.0,
			peak_clamped: true,
			applied: true,
		};
		let mut out = sentinel;
		assert!(!unsafe {
			quercus_editor_normalize_clip_loudness(
				session_ptr,
				clip.identity(),
				-14.0,
				true,
				-1.0,
				&mut out,
			)
		});
		assert_eq!(
			out, sentinel,
			"failed normalization must leave out untouched"
		);
		assert_eq!(quercus_undo::global::count().unwrap(), undo_before);
		assert_eq!(quercus_undo::global::index().unwrap(), rev_before);
		assert!(!project.lock().unwrap_or_else(|e| e.into_inner()).modified);

		// Master-bus normalization on the same sequence remains unaffected.
		let range = QuercusTimeRange::from_native(&TimeRange::new(
			Rational::new(0, 1),
			Rational::new(1, 1),
		));
		let mut bus_out = MaybeUninit::<QuercusLoudnessNormalization>::uninit();
		assert!(unsafe {
			quercus_editor_normalize_loudness(
				session_ptr,
				&range,
				-14.0,
				true,
				-1.0,
				bus_out.as_mut_ptr(),
			)
		});
		let bus_out = unsafe { bus_out.assume_init() };
		assert!(bus_out.applied);
		assert!(quercus_undo::global::undo().is_ok());

		// Removing the last gain keyframe re-enables single-clip normalization.
		assert!(unsafe {
			crate::editor::quercus_editor_remove_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				-1,
				gain_input.as_ptr(),
				gain_input.len(),
				0,
				1,
			)
		});
		let mut clip_out = MaybeUninit::<QuercusLoudnessNormalization>::uninit();
		assert!(unsafe {
			quercus_editor_normalize_clip_loudness(
				session_ptr,
				clip.identity(),
				-14.0,
				true,
				-1.0,
				clip_out.as_mut_ptr(),
			)
		});
		assert!(unsafe { clip_out.assume_init() }.applied);

		unsafe { quercus_editor_release(session_ptr) };
		quercus_undo::global::clear().unwrap();
	}

	#[test]
	fn audio_effect_move_preserves_keyframes_and_rejects_bad_buffers() {
		use crate::editor::quercus_editor_move_clip_audio_effect as slide;
		use crate::editor_params::{
			QuercusParamKeyframe, quercus_editor_clip_audio_effect_keys as read,
		};
		use quercus_node::block::{
			AUDIO_EFFECT_PAN_TYPE_ID, AUDIO_EFFECT_VOLUME_TYPE_ID, AUDIO_VOLUME_INPUT,
		};
		use quercus_undo::global;
		let _lock = crate::editor_commands::test_lock();
		global::clear().unwrap();
		let ptr = quercus_editor_new();
		assert!(!ptr.is_null());
		let project = unsafe { &*ptr }.project();
		let seq = crate::editor_commands::create_sequence(&project, "Automation");
		let wav = write_stereo_sine_wav("audio_keys_ffi", 48000, 0.3);
		let clip = attach_wav_clip(&project, seq, &wav.0);
		let id = clip.identity();
		let lane = AUDIO_VOLUME_INPUT;
		let keys = |index, buf: &mut [QuercusParamKeyframe]| unsafe {
			read(
				ptr,
				id,
				index,
				lane.as_ptr(),
				lane.len(),
				buf.as_mut_ptr(),
				buf.len(),
			)
		};
		for (index, kind) in [AUDIO_EFFECT_VOLUME_TYPE_ID, AUDIO_EFFECT_PAN_TYPE_ID]
			.into_iter()
			.enumerate()
		{
			crate::editor_commands::add_clip_audio_effect(&project, clip, kind, index).unwrap();
		}
		let gain = quercus_node::block::AUDIO_GAIN_INPUT;
		let gain_keys = |index, buf: &mut [QuercusParamKeyframe]| unsafe {
			read(
				ptr,
				id,
				index,
				gain.as_ptr(),
				gain.len(),
				buf.as_mut_ptr(),
				buf.len(),
			)
		};
		assert_eq!(gain_keys(-1, &mut []), 0);
		assert_eq!(gain_keys(-2, &mut []), -1);
		crate::editor_commands::upsert_clip_audio_keyframe(
			&project,
			clip,
			None,
			gain,
			Rational::new(1, 5),
			0.375,
			quercus_node::keyframe::Interpolation::Bezier,
			(-0.01, 0.2),
			(0.01, 0.3),
		)
		.unwrap();
		assert_eq!(gain_keys(-1, &mut []), 1);
		// SAFETY: the session and input are live. A null output queries the count.
		assert_eq!(
			unsafe {
				read(
					ptr,
					id,
					-1,
					gain.as_ptr(),
					gain.len(),
					std::ptr::null_mut(),
					1,
				)
			},
			1
		);
		let mut base = [QuercusParamKeyframe::default()];
		assert_eq!(gain_keys(-1, &mut base), 1);
		assert_eq!(base[0].value.pod.f[0], 0.375);
		assert_eq!((base[0].time.num, base[0].time.den), (1, 5));
		assert_eq!(base[0].bezier_in_y, 0.2);
		assert_eq!(gain_keys(0, &mut []), 0);
		global::undo().unwrap();
		assert_eq!(gain_keys(-1, &mut []), 0);
		assert_eq!(keys(0, &mut []), 0);
		assert_eq!(keys(-1, &mut []), -1);
		assert_eq!(keys(2, &mut []), -1);
		for t in 0..2 {
			crate::editor_commands::upsert_clip_audio_keyframe(
				&project,
				clip,
				Some(0),
				lane,
				Rational::new(t, 10),
				0.25 + 0.5 * t as f64,
				quercus_node::keyframe::Interpolation::Bezier,
				(-0.01, 0.2),
				(0.01, 0.3),
			)
			.unwrap();
		}
		let before = global::index().unwrap();
		let mut buf = [QuercusParamKeyframe::default(); 2];
		buf[0].interpolation = 99;
		unsafe {
			assert_eq!(
				read(
					ptr,
					id,
					0,
					lane.as_ptr(),
					lane.len(),
					std::ptr::null_mut(),
					0
				),
				2
			);
			assert_eq!(
				read(ptr, id, 0, std::ptr::null(), 0, buf.as_mut_ptr(), 2),
				-1
			);
			assert!(!slide(ptr, id, 0, 2));
			assert!(!slide(ptr, id, -1, 0));
			assert!(slide(ptr, id, 0, 0));
			assert_eq!(global::index().unwrap(), before);
			assert!(slide(ptr, id, 0, 1));
		}
		assert_eq!(global::index().unwrap(), before + 1);
		assert_eq!(keys(0, &mut buf), 0);
		assert_eq!(keys(1, &mut buf[..1]), 2);
		assert_eq!(buf[0].interpolation, 99);
		let mut check = |index| {
			assert_eq!(keys(index, &mut buf), 2);
			assert_eq!(buf.map(|k| (k.time.num, k.time.den)), [(0, 1), (1, 10)]);
			assert_eq!(buf.map(|k| k.value.pod.f[0]), [0.25, 0.75]);
			assert!(buf.iter().all(|k| k.value.has_pod
				&& k.interpolation == 2
				&& k.bezier_in_y == 0.2
				&& k.bezier_out_y == 0.3));
		};
		check(1);
		global::undo().unwrap();
		check(0);
		global::redo().unwrap();
		check(1);
		global::clear().unwrap();
		unsafe { quercus_editor_release(ptr) };
	}

	#[test]
	fn sidechain_track_ffi_boundary_and_roundtrip() {
		let _undo_lock = crate::editor_commands::test_lock();
		quercus_undo::global::clear().unwrap();

		let mut out = 0xDEAD_BEEF_u64;
		// Null session / null out checks leave out untouched.
		unsafe {
			assert!(!quercus_editor_clip_audio_effect_sidechain_track(
				std::ptr::null(),
				1,
				0,
				&mut out
			));
			assert!(!quercus_editor_track_audio_effect_sidechain_track(
				std::ptr::null(),
				1,
				0,
				&mut out
			));
			assert!(!quercus_editor_set_clip_audio_effect_sidechain_track(
				std::ptr::null(),
				1,
				0,
				2
			));
			assert!(!quercus_editor_set_track_audio_effect_sidechain_track(
				std::ptr::null(),
				1,
				0,
				2
			));
		}
		assert_eq!(out, 0xDEAD_BEEF);

		let session_ptr = quercus_editor_new();
		assert!(!session_ptr.is_null());
		let session = unsafe { &*session_ptr };
		let project = session.project();
		let seq_a = crate::editor_commands::create_sequence(&project, "SidechainFFI_A");
		let seq_b = crate::editor_commands::create_sequence(&project, "SidechainFFI_B");
		let a0_idx = crate::editor_commands::add_track(&project, seq_a, TrackType::Audio).unwrap();
		let a1_idx = crate::editor_commands::add_track(&project, seq_a, TrackType::Audio).unwrap();
		let v0_idx = crate::editor_commands::add_track(&project, seq_a, TrackType::Video).unwrap();
		let b0_idx = crate::editor_commands::add_track(&project, seq_b, TrackType::Audio).unwrap();

		let (t_music, t_dialogue, t_video, t_other_seq) = {
			let g = project.lock().unwrap_or_else(|e| e.into_inner());
			(
				crate::editor_commands::track_ids(&g.graph, seq_a, TrackType::Audio)[a0_idx],
				crate::editor_commands::track_ids(&g.graph, seq_a, TrackType::Audio)[a1_idx],
				crate::editor_commands::track_ids(&g.graph, seq_a, TrackType::Video)[v0_idx],
				crate::editor_commands::track_ids(&g.graph, seq_b, TrackType::Audio)[b0_idx],
			)
		};

		let wav = write_stereo_sine_wav("sidechain_ffi", 48_000, 0.3);
		let clip = attach_wav_clip(&project, seq_a, &wav.0);
		let duck = quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID;
		let vol = quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID;

		// Note: attach_wav_clip puts clip on the first audio track of seq_a (`t_first`).
		let t_first = {
			let g = project.lock().unwrap_or_else(|e| e.into_inner());
			crate::editor_commands::track_ids(&g.graph, seq_a, TrackType::Audio)[0]
		};
		let target_for_clip = if t_first == t_dialogue {
			t_music
		} else {
			t_dialogue
		};

		crate::editor_commands::add_track_audio_effect(&project, t_music, vol, 0).unwrap();
		crate::editor_commands::add_track_audio_effect(&project, t_music, duck, 1).unwrap();
		crate::editor_commands::add_clip_audio_effect(&project, clip, vol, 0).unwrap();
		crate::editor_commands::add_clip_audio_effect(&project, clip, duck, 1).unwrap();

		unsafe {
			// Null out pointers and negative/oob indices fail without writing.
			out = 0xCAFE_u64;
			assert!(!quercus_editor_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				1,
				std::ptr::null_mut()
			));
			assert!(!quercus_editor_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				1,
				std::ptr::null_mut()
			));
			assert!(!quercus_editor_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				-1,
				&mut out
			));
			assert!(!quercus_editor_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				9,
				&mut out
			));
			assert!(!quercus_editor_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				-1,
				&mut out
			));
			assert!(!quercus_editor_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				9,
				&mut out
			));
			assert_eq!(out, 0xCAFE);

			// Initially 0 (legacy fallback).
			assert!(quercus_editor_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				1,
				&mut out
			));
			assert_eq!(out, 0);
			out = 77;
			assert!(quercus_editor_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				1,
				&mut out
			));
			assert_eq!(out, 0);

			// Reject non-ducking, self, video, cross-sequence, invalid sentinel.
			assert!(!quercus_editor_set_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				0,
				t_dialogue.identity()
			));
			assert!(!quercus_editor_set_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				1,
				t_music.identity()
			));
			assert!(!quercus_editor_set_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				1,
				t_video.identity()
			));
			assert!(!quercus_editor_set_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				1,
				t_other_seq.identity()
			));
			assert!(!quercus_editor_set_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				1,
				NodeId::INVALID.identity()
			));
			assert!(!quercus_editor_set_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				0,
				target_for_clip.identity()
			));
			assert!(!quercus_editor_set_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				1,
				t_first.identity()
			));
			assert!(!quercus_editor_set_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				1,
				t_video.identity()
			));
			assert!(!quercus_editor_set_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				1,
				t_other_seq.identity()
			));

			// Valid round-trip for both track and clip.
			assert!(quercus_editor_set_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				1,
				t_dialogue.identity()
			));
			assert!(quercus_editor_set_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				1,
				target_for_clip.identity()
			));
			assert!(quercus_editor_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				1,
				&mut out
			));
			assert_eq!(out, t_dialogue.identity());
			assert!(quercus_editor_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				1,
				&mut out
			));
			assert_eq!(out, target_for_clip.identity());

			// Passing 0 clears back to legacy fallback.
			assert!(quercus_editor_set_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				1,
				0
			));
			assert!(quercus_editor_set_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				1,
				0
			));
			assert!(quercus_editor_track_audio_effect_sidechain_track(
				session_ptr,
				t_music.identity(),
				1,
				&mut out
			));
			assert_eq!(out, 0);
			assert!(quercus_editor_clip_audio_effect_sidechain_track(
				session_ptr,
				clip.identity(),
				1,
				&mut out
			));
			assert_eq!(out, 0);

			quercus_editor_release(session_ptr);
		}
		quercus_undo::global::clear().unwrap();
	}
}
