//! Clip audio-state queries for editor UIs.

use std::ffi::c_void;

use crate::node::NodeId;
use crate::types::TimeRange;

use super::{EditorSession, KeyframeInterpolation, ParameterKeyframe, Rational};

/// One clip audio effect-chain entry.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipAudioEffect {
	/// Built-in effect type id.
	pub type_id: String,
	/// Whether the effect is enabled.
	pub enabled: bool,
	/// Static Volume value, when the entry carries one.
	pub volume: Option<f64>,
	/// Static Pan value, when the entry carries one.
	pub pan: Option<f64>,
	/// All static scalar parameters the entry carries, keyed by input id.
	pub params: Vec<(String, f64)>,
	/// Optional explicit sidechain source audio track id (used by `Ducking`).
	/// `None` uses the legacy sequence-accumulator fallback.
	pub sidechain_track: Option<NodeId>,
}

/// The engine's loudness measurement POD. Layout matches
/// `QuercusLoudness` in the engine C ABI.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QuercusLoudness {
	/// Gated integrated loudness in LUFS (`-inf` for silence).
	pub integrated_lufs: f64,
	/// Approximate true peak in dBFS (`-inf` for silence).
	pub peak_dbfs: f64,
}

/// A loudness measurement in LUFS/dBFS. Alias of the C-compatible POD.
pub type LoudnessMeasurement = QuercusLoudness;

/// Result of normalizing a sequence or clip to a target integrated loudness.
/// Layout matches `QuercusLoudnessNormalization` in the engine C ABI.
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

/// A loudness-normalization result. Alias of the C-compatible POD.
pub type LoudnessNormalization = QuercusLoudnessNormalization;

/// One entry of the current sequence's master-bus effect chain.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioBusEffect {
	/// Built-in effect type id.
	pub type_id: String,
	/// Whether the effect is enabled.
	pub enabled: bool,
	/// All static scalar parameters the entry carries, keyed by input id.
	pub params: Vec<(String, f64)>,
}

/// One entry of an audio track's or submix bus's effect chain.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackAudioEffect {
	/// Built-in effect type id.
	pub type_id: String,
	/// Whether the effect is enabled.
	pub enabled: bool,
	/// All static scalar parameters the entry carries, keyed by input id.
	pub params: Vec<(String, f64)>,
	/// Optional explicit sidechain source audio track id (used by `Ducking`).
	/// `None` uses the legacy sequence-accumulator fallback on tracks, or
	/// bypasses on submix buses.
	pub sidechain_track: Option<NodeId>,
}

/// One named single-layer audio submix / group bus on the current sequence.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioSubmixBus {
	/// Stable non-zero identifier unique within the owning sequence.
	pub id: u32,
	/// Human-readable submix bus name.
	pub name: String,
	/// Linear bus gain (`0.0..=4.0`, `1.0` = unity).
	pub gain: f64,
	/// Stereo balance pan (`-1.0..=1.0`, `0.0` = centre).
	pub pan: f64,
	/// Whether the submix bus is muted (`muted` overrides `solo`).
	pub muted: bool,
	/// Whether the submix bus is soloed.
	pub solo: bool,
	/// Ordered submix-level audio effect chain.
	pub effects: Vec<TrackAudioEffect>,
}

/// Per-clip audio mix state.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct ClipAudioState {
	/// Gain (1.0 = unity).
	pub gain: f64,
	/// Stereo pan (-1..1).
	pub pan: f64,
	/// Linear fade-in duration.
	pub fade_in: Rational,
	/// Linear fade-out duration.
	pub fade_out: Rational,
	/// Ordered effect chain.
	pub effects: Vec<ClipAudioEffect>,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct QuercusClipAudioState {
	gain: f64,
	pan: f64,
	fade_in_num: i64,
	fade_in_den: i64,
	fade_out_num: i64,
	fade_out_den: i64,
	effect_count: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct QuercusClipAudioEffectInfo {
	type_id: [u8; 128],
	enabled: bool,
}

impl Default for QuercusClipAudioEffectInfo {
	fn default() -> Self {
		Self {
			type_id: [0u8; 128],
			enabled: true,
		}
	}
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct QuercusAudioSubmixInfo {
	id: u32,
	name: [u8; 128],
	gain: f64,
	pan: f64,
	muted: bool,
	solo: bool,
	effect_count: i32,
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

#[cfg_attr(
	all(windows, feature = "engine-cdylib"),
	windows,
	link(
		name = "quercus_engine.dll.lib",
		kind = "dylib",
		modifiers = "+verbatim"
	)
)]
#[cfg_attr(
	all(not(windows), feature = "engine-cdylib"),
	link(name = "quercus_engine", kind = "dylib")
)]
unsafe extern "C" {
	fn quercus_editor_clip_audio_state(
		session: *const c_void,
		clip: u64,
		out: *mut QuercusClipAudioState,
	) -> bool;
	fn quercus_editor_clip_audio_effect_info(
		session: *const c_void,
		clip: u64,
		index: i32,
		out: *mut QuercusClipAudioEffectInfo,
	) -> bool;
	fn quercus_editor_clip_audio_effect_param(
		session: *const c_void,
		clip: u64,
		index: i32,
		input: *const u8,
		input_len: usize,
		out: *mut f64,
	) -> bool;
	fn quercus_editor_measure_loudness(
		session: *const c_void,
		range: *const TimeRange,
		out: *mut QuercusLoudness,
	) -> bool;
	fn quercus_editor_normalize_loudness(
		session: *const c_void,
		range: *const TimeRange,
		target_lufs: f64,
		has_peak_ceiling: bool,
		max_true_peak_dbfs: f64,
		out: *mut QuercusLoudnessNormalization,
	) -> bool;
	fn quercus_editor_normalize_clip_loudness(
		session: *const c_void,
		clip: u64,
		target_lufs: f64,
		has_peak_ceiling: bool,
		max_true_peak_dbfs: f64,
		out: *mut QuercusLoudnessNormalization,
	) -> bool;
	fn quercus_editor_audio_bus_effect_count(session: *const c_void) -> i32;
	fn quercus_editor_audio_bus_effect_info(
		session: *const c_void,
		index: i32,
		out: *mut QuercusClipAudioEffectInfo,
	) -> bool;
	fn quercus_editor_audio_bus_effect_param(
		session: *const c_void,
		index: i32,
		input: *const u8,
		input_len: usize,
		out: *mut f64,
	) -> bool;
	fn quercus_editor_add_audio_bus_effect(
		session: *const c_void,
		type_id: *const u8,
		type_id_len: usize,
		index: i32,
	) -> bool;
	fn quercus_editor_remove_audio_bus_effect(session: *const c_void, index: i32) -> bool;
	fn quercus_editor_set_audio_bus_effect_enabled(
		session: *const c_void,
		index: i32,
		enabled: bool,
	) -> bool;
	fn quercus_editor_set_audio_bus_effect_param(
		session: *const c_void,
		index: i32,
		input_id: *const u8,
		input_id_len: usize,
		value: f64,
	) -> bool;
	fn quercus_editor_upsert_clip_audio_keyframe(
		session: *const c_void,
		clip: u64,
		effect_index: i32,
		input_id: *const u8,
		input_id_len: usize,
		time_num: i64,
		time_den: i64,
		value: f64,
		interpolation: i32,
		in_x: f64,
		in_y: f64,
		out_x: f64,
		out_y: f64,
	) -> bool;
	fn quercus_editor_remove_clip_audio_keyframe(
		session: *const c_void,
		clip: u64,
		effect_index: i32,
		input_id: *const u8,
		input_id_len: usize,
		time_num: i64,
		time_den: i64,
	) -> bool;
	fn quercus_editor_track_audio_effect_count(session: *const c_void, track: u64) -> i32;
	fn quercus_editor_track_audio_effect_info(
		session: *const c_void,
		track: u64,
		index: i32,
		out: *mut QuercusClipAudioEffectInfo,
	) -> bool;
	fn quercus_editor_track_audio_effect_param(
		session: *const c_void,
		track: u64,
		index: i32,
		input: *const u8,
		input_len: usize,
		out: *mut f64,
	) -> bool;
	fn quercus_editor_add_track_audio_effect(
		session: *const c_void,
		track: u64,
		type_id: *const u8,
		type_id_len: usize,
		index: i32,
	) -> bool;
	fn quercus_editor_remove_track_audio_effect(
		session: *const c_void,
		track: u64,
		index: i32,
	) -> bool;
	fn quercus_editor_set_track_audio_effect_enabled(
		session: *const c_void,
		track: u64,
		index: i32,
		enabled: bool,
	) -> bool;
	fn quercus_editor_set_track_audio_effect_param(
		session: *const c_void,
		track: u64,
		index: i32,
		input_id: *const u8,
		input_id_len: usize,
		value: f64,
	) -> bool;
	fn quercus_editor_clip_audio_effect_sidechain_track(
		session: *const c_void,
		clip: u64,
		index: i32,
		out_track: *mut u64,
	) -> bool;
	fn quercus_editor_set_clip_audio_effect_sidechain_track(
		session: *const c_void,
		clip: u64,
		index: i32,
		sidechain_track: u64,
	) -> bool;
	fn quercus_editor_track_audio_effect_sidechain_track(
		session: *const c_void,
		track: u64,
		index: i32,
		out_track: *mut u64,
	) -> bool;
	fn quercus_editor_set_track_audio_effect_sidechain_track(
		session: *const c_void,
		track: u64,
		index: i32,
		sidechain_track: u64,
	) -> bool;
	fn quercus_editor_audio_submix_count(session: *const c_void) -> i32;
	fn quercus_editor_audio_submix_info(
		session: *const c_void,
		index: i32,
		out: *mut QuercusAudioSubmixInfo,
	) -> bool;
	fn quercus_editor_create_audio_submix(
		session: *const c_void,
		name: *const u8,
		name_len: usize,
		out_id: *mut u32,
	) -> bool;
	fn quercus_editor_remove_audio_submix(session: *const c_void, submix_id: u32) -> bool;
	fn quercus_editor_rename_audio_submix(
		session: *const c_void,
		submix_id: u32,
		name: *const u8,
		name_len: usize,
	) -> bool;
	fn quercus_editor_set_audio_submix_state(
		session: *const c_void,
		submix_id: u32,
		gain: f64,
		pan: f64,
		muted: bool,
		solo: bool,
	) -> bool;
	fn quercus_editor_track_audio_submix(
		session: *const c_void,
		track: u64,
		out_submix_id: *mut u32,
	) -> bool;
	fn quercus_editor_set_track_audio_submix(
		session: *const c_void,
		track: u64,
		submix_id: u32,
	) -> bool;
	fn quercus_editor_audio_submix_effect_info(
		session: *const c_void,
		submix_id: u32,
		index: i32,
		out: *mut QuercusClipAudioEffectInfo,
	) -> bool;
	fn quercus_editor_audio_submix_effect_param(
		session: *const c_void,
		submix_id: u32,
		index: i32,
		input_id: *const u8,
		input_id_len: usize,
		out_value: *mut f64,
	) -> bool;
	fn quercus_editor_add_audio_submix_effect(
		session: *const c_void,
		submix_id: u32,
		type_id: *const u8,
		type_id_len: usize,
		index: i32,
	) -> bool;
	fn quercus_editor_remove_audio_submix_effect(
		session: *const c_void,
		submix_id: u32,
		index: i32,
	) -> bool;
	fn quercus_editor_set_audio_submix_effect_enabled(
		session: *const c_void,
		submix_id: u32,
		index: i32,
		enabled: bool,
	) -> bool;
	fn quercus_editor_set_audio_submix_effect_param(
		session: *const c_void,
		submix_id: u32,
		index: i32,
		input_id: *const u8,
		input_id_len: usize,
		value: f64,
	) -> bool;
	fn quercus_editor_audio_submix_effect_sidechain_track(
		session: *const c_void,
		submix_id: u32,
		index: i32,
		out_track: *mut u64,
	) -> bool;
	fn quercus_editor_set_audio_submix_effect_sidechain_track(
		session: *const c_void,
		submix_id: u32,
		index: i32,
		sidechain_track: u64,
	) -> bool;
}

/// Known static parameter input ids for each built-in audio effect type.
fn audio_effect_param_inputs(type_id: &str) -> &'static [&'static str] {
	match type_id {
		"org.olivevideoeditor.Olive.volume" => &["volume_in"],
		"org.olivevideoeditor.Olive.pan" => &["panning_in"],
		"org.olivevideoeditor.Olive.eq" => &["low_gain_db", "mid_gain_db", "high_gain_db"],
		"org.olivevideoeditor.Olive.compressor" => &[
			"threshold_db",
			"ratio",
			"attack_ms",
			"release_ms",
			"makeup_db",
		],
		"org.olivevideoeditor.Olive.limiter" => &["ceiling_db", "release_ms"],
		"org.olivevideoeditor.Olive.gate" => {
			&["threshold_db", "attack_ms", "release_ms", "hold_ms"]
		}
		"org.olivevideoeditor.Olive.ducking" => {
			&["threshold_db", "amount_db", "attack_ms", "release_ms"]
		}
		_ => &[],
	}
}

/// Query all whitelisted static scalar parameters of an audio effect entry.
fn read_audio_effect_params(
	type_id: &str,
	mut get: impl FnMut(&str) -> Option<f64>,
) -> Vec<(String, f64)> {
	let mut params = Vec::new();
	for input in audio_effect_param_inputs(type_id) {
		if let Some(value) = get(input) {
			params.push(((*input).to_string(), value));
		}
	}
	params
}

/// Decode a NUL-terminated type id out of [`QuercusClipAudioEffectInfo`].
fn decode_effect_type_id(info: &QuercusClipAudioEffectInfo) -> String {
	let end = info
		.type_id
		.iter()
		.position(|&byte| byte == 0)
		.unwrap_or(info.type_id.len());
	String::from_utf8_lossy(&info.type_id[..end]).into_owned()
}

impl EditorSession {
	/// Read the audio mix state and effect chain of one clip.
	///
	/// `clip` is the clip node's id. Returns `None` when the engine refuses
	/// the query — an invalid/stale node id, a node that is not a clip block
	/// (so no clip behavior to read), or a null session — and `Some` with:
	/// `gain` (1.0 = unity), `pan` (-1..1), `fade_in`/`fade_out` as linear
	/// durations converted from the engine's numerator/denominator pair into
	/// [`Rational`], and the ordered effect chain.
	///
	/// Each effect entry mirrors [`Self::audio_bus_effects`]: type id decoded
	/// from the fixed buffer up to the first NUL, the `enabled` flag, and the
	/// whitelisted static params only. `volume` and `pan` are convenience
	/// copies of the `volume_in`/`panning_in` entries when present, and
	/// `None` otherwise. An entry whose info query fails, or a param whose
	/// query fails, is skipped rather than aborting the whole read, so a
	/// partially unreadable chain still returns the entries that did resolve.
	pub fn clip_audio(&self, clip: NodeId) -> Option<ClipAudioState> {
		let mut raw = QuercusClipAudioState::default();
		unsafe { quercus_editor_clip_audio_state(self.ptr, clip.raw(), &mut raw) }.then_some(())?;
		let mut effects = Vec::new();
		for index in 0..raw.effect_count.max(0) {
			let mut info = QuercusClipAudioEffectInfo::default();
			if !unsafe {
				quercus_editor_clip_audio_effect_info(self.ptr, clip.raw(), index, &mut info)
			} {
				continue;
			}
			let type_id = decode_effect_type_id(&info);
			let params = read_audio_effect_params(&type_id, |input| {
				let mut value = 0.0f64;
				unsafe {
					quercus_editor_clip_audio_effect_param(
						self.ptr,
						clip.raw(),
						index,
						input.as_ptr(),
						input.len(),
						&mut value,
					)
				}
				.then_some(value)
			});
			let volume = params
				.iter()
				.find(|(input, _)| input == "volume_in")
				.map(|(_, value)| *value);
			let pan = params
				.iter()
				.find(|(input, _)| input == "panning_in")
				.map(|(_, value)| *value);
			let sidechain_track = self.clip_audio_effect_sidechain_track(clip, index as usize);
			effects.push(ClipAudioEffect {
				type_id,
				enabled: info.enabled,
				volume,
				pan,
				params,
				sidechain_track,
			});
		}
		Some(ClipAudioState {
			gain: raw.gain,
			pan: raw.pan,
			fade_in: Rational::new(raw.fade_in_num, raw.fade_in_den),
			fade_out: Rational::new(raw.fade_out_num, raw.fade_out_den),
			effects,
		})
	}

	/// Mixes `range` through the normal preview-audio path and measures
	/// its approximate integrated LUFS and true peak. Returns `None` when
	/// the session has no current sequence or the audio render fails.
	pub fn measure_loudness(&self, range: TimeRange) -> Option<LoudnessMeasurement> {
		let mut out = QuercusLoudness::default();
		unsafe { quercus_editor_measure_loudness(self.ptr, &range, &mut out) }.then_some(out)
	}

	/// Measures the current sequence over `range` on unclipped post-bus samples
	/// and applies the gain adjustment needed to reach `target_lufs` on the
	/// master bus as one undo entry.
	///
	/// When `max_true_peak_dbfs` is `Some(ceiling)`, gain is capped so the
	/// predicted true peak stays at or below `ceiling` (`peak_clamped = true`).
	/// Re-normalizing updates an existing trailing master-bus `Volume` effect in
	/// place rather than stacking duplicates. Because export reads the same
	/// master-bus chain, two-pass export normalization works by calling this
	/// over the exact export range (with matching sequence and export sample
	/// rate / channel layout) before export; for export-only normalization, call
	/// `undo()` afterwards only when `result.applied` is `true`. Returns `None`
	/// for silent/unmeasurable audio, non-finite target/ceiling, `f32` gain
	/// overflow/underflow, no current sequence, or a failed render.
	pub fn normalize_loudness(
		&self,
		range: TimeRange,
		target_lufs: f64,
		max_true_peak_dbfs: Option<f64>,
	) -> Option<LoudnessNormalization> {
		let mut out = QuercusLoudnessNormalization::default();
		unsafe {
			quercus_editor_normalize_loudness(
				self.ptr,
				&range,
				target_lufs,
				max_true_peak_dbfs.is_some(),
				max_true_peak_dbfs.unwrap_or(0.0),
				&mut out,
			)
		}
		.then_some(out)
	}

	/// Measures a single `clip` over its timeline span on unclipped samples and
	/// adjusts its clip audio gain (`0..=4`) toward `target_lufs` as one undo
	/// entry.
	///
	/// The clip is rendered in isolation using its owning sequence's sample rate
	/// and channel layout (ignoring track mute/solo and master-bus effects;
	/// standalone clips fall back to the current sequence or 48 kHz stereo).
	/// Disabled clips, clips with animated `audio_gain_keyframes`, and clips with
	/// enabled non-linear audio effects (`Compressor`, `Limiter`, `Gate`,
	/// `Ducking`, or unknown effects) are rejected — use
	/// [`Self::normalize_loudness`] on the sequence master bus instead. When
	/// `max_true_peak_dbfs` is `Some(ceiling)`, boost is capped so the predicted
	/// true peak stays at or below `ceiling`. Returned `gain_db` and
	/// `linear_gain` report the effective gain actually applied (accounting for
	/// the clip's `0..=4` gain limit), and `applied` indicates whether an undo
	/// entry was pushed. Returns `None` for invalid/non-clip or disabled nodes,
	/// animated clip gain, enabled non-linear clip effects, silent or audio-less
	/// clips, non-finite target/ceiling, `f32` gain underflow, or render failure.
	pub fn normalize_clip_loudness(
		&self,
		clip: NodeId,
		target_lufs: f64,
		max_true_peak_dbfs: Option<f64>,
	) -> Option<LoudnessNormalization> {
		let mut out = QuercusLoudnessNormalization::default();
		unsafe {
			quercus_editor_normalize_clip_loudness(
				self.ptr,
				clip.raw(),
				target_lufs,
				max_true_peak_dbfs.is_some(),
				max_true_peak_dbfs.unwrap_or(0.0),
				&mut out,
			)
		}
		.then_some(out)
	}

	/// Read the current sequence's master-bus effect chain.
	///
	/// Returns one [`AudioBusEffect`] per chain entry in chain order, or an
	/// empty vector when the session has no current sequence (the engine
	/// reports a count of 0). Each entry carries its built-in effect type id
	/// (decoded lossily from the engine's fixed 128-byte buffer, up to the
	/// first NUL), its `enabled` flag, and its static scalar parameters as
	/// `(input id, value)` pairs. Only a per-type whitelist of inputs is
	/// queried — `volume_in`; `panning_in`; `low_gain_db`/`mid_gain_db`/
	/// `high_gain_db`; the compressor's threshold/ratio/attack/release/
	/// makeup; the limiter's ceiling/release; the gate's threshold/attack/
	/// release/hold; the ducking's threshold/amount/attack/release — so an
	/// unknown type id (an entry added while the renderer does not know it)
	/// yields an entry with no params, and a single failed parameter query
	/// simply omits that pair. Entries whose info query fails are skipped,
	/// which can make the returned vector shorter than the engine chain —
	/// the index for [`Self::set_audio_bus_effect_param`] is the engine's,
	/// not this vector's.
	pub fn audio_bus_effects(&self) -> Vec<AudioBusEffect> {
		let count = unsafe { quercus_editor_audio_bus_effect_count(self.ptr) }.max(0);
		let mut effects = Vec::new();
		for index in 0..count {
			let mut info = QuercusClipAudioEffectInfo::default();
			if !unsafe { quercus_editor_audio_bus_effect_info(self.ptr, index, &mut info) } {
				continue;
			}
			let type_id = decode_effect_type_id(&info);
			let params = read_audio_effect_params(&type_id, |input| {
				let mut value = 0.0f64;
				unsafe {
					quercus_editor_audio_bus_effect_param(
						self.ptr,
						index,
						input.as_ptr(),
						input.len(),
						&mut value,
					)
				}
				.then_some(value)
			});
			effects.push(AudioBusEffect {
				type_id,
				enabled: info.enabled,
				params,
			});
		}
		effects
	}

	/// Appends an effect to the current sequence's master-bus chain at
	/// `index` (clamped to the chain length) as one undo entry.
	pub fn add_audio_bus_effect(&self, type_id: &str, index: usize) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe {
			quercus_editor_add_audio_bus_effect(self.ptr, type_id.as_ptr(), type_id.len(), index)
		}
	}

	/// Removes one entry of the current sequence's master-bus chain.
	pub fn remove_audio_bus_effect(&self, index: usize) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe { quercus_editor_remove_audio_bus_effect(self.ptr, index) }
	}

	/// Enable or disable one entry of the current sequence's master-bus
	/// effect chain, as one undo row.
	///
	/// `index` is the entry's position in the chain (see
	/// [`Self::audio_bus_effects`]); a disabled entry is skipped by the
	/// mixer without being removed from the chain, so the indices of the
	/// following entries are unaffected. `enabled` is written verbatim.
	///
	/// Returns `false` when `index` does not fit in `i32`, the session has
	/// no current sequence, the current node is not a sequence, or `index`
	/// is past the end of the chain; `true` otherwise, including the no-op
	/// case where the entry already had that state (no undo row is pushed
	/// then).
	pub fn set_audio_bus_effect_enabled(&self, index: usize, enabled: bool) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe { quercus_editor_set_audio_bus_effect_enabled(self.ptr, index, enabled) }
	}

	/// Set one static (non-keyframed) scalar parameter of a master-bus
	/// effect entry.
	///
	/// `index` indexes the current sequence's master-bus chain (the order
	/// returned by [`Self::audio_bus_effects`]); `input_id` is the effect
	/// input name, e.g. `volume_in`, `panning_in`, `low_gain_db`,
	/// `threshold_db` or `release_ms` (surrounding whitespace is trimmed).
	/// `value` is in the input's own unit (gain for `volume_in`, -1..1 for
	/// pan, dB for the `*_db` inputs, ms for the `*_ms` inputs) and must be
	/// finite — NaN/inf is rejected, not clamped. The write replaces the
	/// entry's static value and is recorded as one undo row; an input id the
	/// entry does not carry yet is appended as a new static value.
	///
	/// Returns `false` (this API has no error type) when `index` does not
	/// fit in `i32`, the session has no current sequence, the current node
	/// is not a sequence, `index` is past the end of the chain, `input_id`
	/// is empty, or `value` is not finite. Returns `true` when the value was
	/// stored or already equal — an unchanged value is a successful no-op
	/// that pushes no undo row.
	pub fn set_audio_bus_effect_param(&self, index: usize, input_id: &str, value: f64) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe {
			quercus_editor_set_audio_bus_effect_param(
				self.ptr,
				index,
				input_id.as_ptr(),
				input_id.len(),
				value,
			)
		}
	}

	/// Read an audio track's effect chain.
	///
	/// Returns one [`TrackAudioEffect`] per chain entry in chain order, or an
	/// empty vector when `track` is invalid, not an audio track, or has no
	/// track-level effects. Each entry carries its built-in effect type id,
	/// `enabled` flag, and whitelisted static scalar parameters (identical to
	/// [`Self::audio_bus_effects`]).
	pub fn track_audio_effects(&self, track: NodeId) -> Vec<TrackAudioEffect> {
		let count =
			unsafe { quercus_editor_track_audio_effect_count(self.ptr, track.raw()) }.max(0);
		let mut effects = Vec::new();
		for index in 0..count {
			let mut info = QuercusClipAudioEffectInfo::default();
			if !unsafe {
				quercus_editor_track_audio_effect_info(self.ptr, track.raw(), index, &mut info)
			} {
				effects.push(TrackAudioEffect {
					type_id: String::new(),
					enabled: false,
					params: Vec::new(),
					sidechain_track: None,
				});
				continue;
			}
			let type_id = decode_effect_type_id(&info);
			let params = read_audio_effect_params(&type_id, |input| {
				let mut value = 0.0f64;
				unsafe {
					quercus_editor_track_audio_effect_param(
						self.ptr,
						track.raw(),
						index,
						input.as_ptr(),
						input.len(),
						&mut value,
					)
				}
				.then_some(value)
			});
			let sidechain_track = self.track_audio_effect_sidechain_track(track, index as usize);
			effects.push(TrackAudioEffect {
				type_id,
				enabled: info.enabled,
				params,
				sidechain_track,
			});
		}
		effects
	}

	/// Appends an effect to an audio track's effect chain at `index` (clamped
	/// to the chain length) as one undo entry.
	///
	/// Returns `false` when `index` does not fit in `i32`, `track` is not an
	/// audio track, or `type_id` is empty, `>= 128` bytes, or contains
	/// XML-incompatible characters (control characters or Unicode
	/// non-characters).
	pub fn add_track_audio_effect(&self, track: NodeId, type_id: &str, index: usize) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe {
			quercus_editor_add_track_audio_effect(
				self.ptr,
				track.raw(),
				type_id.as_ptr(),
				type_id.len(),
				index,
			)
		}
	}

	/// Removes one entry of an audio track's effect chain as one undo entry.
	///
	/// Returns `false` when `index` does not fit in `i32`, `track` is not an
	/// audio track, or `index` is out of range.
	pub fn remove_track_audio_effect(&self, track: NodeId, index: usize) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe { quercus_editor_remove_track_audio_effect(self.ptr, track.raw(), index) }
	}

	/// Enables or disables one entry of an audio track's effect chain as one
	/// undo entry. Writing the already stored state is a no-op that pushes no
	/// undo entry and returns `true`.
	pub fn set_track_audio_effect_enabled(
		&self,
		track: NodeId,
		index: usize,
		enabled: bool,
	) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe {
			quercus_editor_set_track_audio_effect_enabled(self.ptr, track.raw(), index, enabled)
		}
	}

	/// Sets one static scalar parameter of an audio track's effect entry as
	/// one undo entry. Writing the already stored value is a no-op that pushes
	/// no undo entry and returns `true`.
	///
	/// Returns `false` when `index` does not fit in `i32`, `track` is not an
	/// audio track, `index` is out of range, `input_id` is empty or contains
	/// XML-incompatible characters (control characters or Unicode
	/// non-characters), or `value` is not finite.
	pub fn set_track_audio_effect_param(
		&self,
		track: NodeId,
		index: usize,
		input_id: &str,
		value: f64,
	) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe {
			quercus_editor_set_track_audio_effect_param(
				self.ptr,
				track.raw(),
				index,
				input_id.as_ptr(),
				input_id.len(),
				value,
			)
		}
	}

	/// Returns stored keys in absolute sequence time order, including keys
	/// outside the clip span and keys on disabled effects. Values are Float
	/// PODs in `key.value.pod.unwrap().f[0]`. Handles are relative offsets.
	///
	/// Use `None` with `"audio_gain"`, or a zero-based effect index with
	/// `"volume_in"` (Volume) or `"panning_in"` (Pan). Whitespace is trimmed.
	/// A static target returns `Some(vec![])`. Invalid targets, indices that
	/// overflow `i32`, and malformed keyframes return `None`.
	pub fn clip_audio_keyframes(
		&self,
		clip: NodeId,
		effect_index: Option<usize>,
		input_id: &str,
	) -> Option<Vec<ParameterKeyframe>> {
		let index = effect_index
			.map(i32::try_from)
			.transpose()
			.ok()?
			.unwrap_or(-1);
		super::params::read_clip_audio_keyframes(self, clip, index, input_id)
	}

	/// Inserts or replaces one audio keyframe on a clip's base gain or built-in
	/// audio effect parameter, as one undo entry.
	///
	/// `effect_index` selects the target: `None` (ABI `-1`) targets base clip
	/// gain (`input_id = "audio_gain"`, value in `0.0..=4.0`), and `Some(index)`
	/// targets `clip.audio_effects[index]` (built-in Volume `"volume_in"` with
	/// value `>= 0.0`, or Pan `"panning_in"` with value in `-1.0..=1.0`).
	/// `time` is an absolute sequence rational with `den > 0` and `num >= 0`
	/// (`0/1` and times outside the clip span are accepted so keyframes survive
	/// trimming). `bezier_in` and `bezier_out` are finite relative Bezier handle
	/// offsets.
	///
	/// Returns `false` when `effect_index` overflows `i32` or the engine rejects
	/// any parameter, leaving the project, undo stack and observers unchanged.
	pub fn upsert_clip_audio_keyframe(
		&self,
		clip: NodeId,
		effect_index: Option<usize>,
		input_id: &str,
		time: Rational,
		value: f64,
		interpolation: KeyframeInterpolation,
		bezier_in: (f64, f64),
		bezier_out: (f64, f64),
	) -> bool {
		let effect_index = match effect_index {
			None => -1,
			Some(index) => match i32::try_from(index) {
				Ok(index) => index,
				Err(_) => return false,
			},
		};
		unsafe {
			quercus_editor_upsert_clip_audio_keyframe(
				self.ptr,
				clip.raw(),
				effect_index,
				input_id.as_ptr(),
				input_id.len(),
				time.num,
				time.den,
				value,
				i32::from(interpolation),
				bezier_in.0,
				bezier_in.1,
				bezier_out.0,
				bezier_out.1,
			)
		}
	}

	/// Removes one audio keyframe at exact rational `time` from a clip's base
	/// gain or built-in audio effect parameter, as one undo entry.
	///
	/// `effect_index` selects base clip gain (`None`, ABI `-1`) or an entry of
	/// `clip.audio_effects` (`Some(index)`). Removing the last keyframe of an
	/// effect parameter prunes its empty track entry, and undo restores the
	/// complete track including Bezier handles.
	///
	/// Returns `false` when `effect_index` overflows `i32`, any argument is
	/// invalid, or the target track or keyframe time does not exist (no empty
	/// undo entry is pushed).
	pub fn remove_clip_audio_keyframe(
		&self,
		clip: NodeId,
		effect_index: Option<usize>,
		input_id: &str,
		time: Rational,
	) -> bool {
		let effect_index = match effect_index {
			None => -1,
			Some(index) => match i32::try_from(index) {
				Ok(index) => index,
				Err(_) => return false,
			},
		};
		unsafe {
			quercus_editor_remove_clip_audio_keyframe(
				self.ptr,
				clip.raw(),
				effect_index,
				input_id.as_ptr(),
				input_id.len(),
				time.num,
				time.den,
			)
		}
	}

	/// Reads the explicit sidechain source track id of one clip audio effect
	/// entry.
	///
	/// Returns `None` when the effect uses the legacy sequence-accumulator
	/// fallback, when `clip` is invalid or not a clip, or when `index` is out
	/// of range.
	pub fn clip_audio_effect_sidechain_track(&self, clip: NodeId, index: usize) -> Option<NodeId> {
		let Ok(index) = i32::try_from(index) else {
			return None;
		};
		let mut raw = 0u64;
		if !unsafe {
			quercus_editor_clip_audio_effect_sidechain_track(self.ptr, clip.raw(), index, &mut raw)
		} || raw == 0
		{
			return None;
		}
		Some(NodeId::from_raw(raw))
	}

	/// Sets or clears the explicit sidechain source track of one clip audio
	/// effect entry as one undo entry.
	///
	/// Passing `None` clears the routing back to the legacy sequence-accumulator
	/// fallback. Passing `Some(target)` requires the effect to be `Ducking`,
	/// `clip` to live on a sequence track, and `target` to be a different audio
	/// track in the same sequence. Writing the already stored value is a no-op
	/// that pushes no undo entry and returns `true`.
	pub fn set_clip_audio_effect_sidechain_track(
		&self,
		clip: NodeId,
		index: usize,
		sidechain_track: Option<NodeId>,
	) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		let raw_target = match sidechain_track {
			None => 0,
			Some(id) => {
				if !id.is_valid() || id.raw() == 0 {
					return false;
				}
				id.raw()
			}
		};
		unsafe {
			quercus_editor_set_clip_audio_effect_sidechain_track(
				self.ptr,
				clip.raw(),
				index,
				raw_target,
			)
		}
	}

	/// Reads the explicit sidechain source track id of one audio-track effect
	/// entry.
	///
	/// Returns `None` when the effect uses the legacy sequence-accumulator
	/// fallback, when `track` is invalid or not an audio track, or when `index`
	/// is out of range.
	pub fn track_audio_effect_sidechain_track(
		&self,
		track: NodeId,
		index: usize,
	) -> Option<NodeId> {
		let Ok(index) = i32::try_from(index) else {
			return None;
		};
		let mut raw = 0u64;
		if !unsafe {
			quercus_editor_track_audio_effect_sidechain_track(
				self.ptr,
				track.raw(),
				index,
				&mut raw,
			)
		} || raw == 0
		{
			return None;
		}
		Some(NodeId::from_raw(raw))
	}

	/// Sets or clears the explicit sidechain source track of one audio-track
	/// effect entry as one undo entry.
	///
	/// Passing `None` clears the routing back to the legacy sequence-accumulator
	/// fallback. Passing `Some(target)` requires the effect to be `Ducking` and
	/// `target` to be a different audio track in the same sequence. Writing the
	/// already stored value is a no-op that pushes no undo entry and returns
	/// `true`.
	pub fn set_track_audio_effect_sidechain_track(
		&self,
		track: NodeId,
		index: usize,
		sidechain_track: Option<NodeId>,
	) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		let raw_target = match sidechain_track {
			None => 0,
			Some(id) => {
				if !id.is_valid() || id.raw() == 0 {
					return false;
				}
				id.raw()
			}
		};
		unsafe {
			quercus_editor_set_track_audio_effect_sidechain_track(
				self.ptr,
				track.raw(),
				index,
				raw_target,
			)
		}
	}

	/// Read all single-layer audio submix / group buses on the current
	/// sequence.
	pub fn audio_submixes(&self) -> Vec<AudioSubmixBus> {
		let count = unsafe { quercus_editor_audio_submix_count(self.ptr) }.max(0);
		let mut submixes = Vec::with_capacity(count as usize);
		for index in 0..count {
			let mut info = QuercusAudioSubmixInfo::default();
			if !unsafe { quercus_editor_audio_submix_info(self.ptr, index, &mut info) } {
				continue;
			}
			let end = info
				.name
				.iter()
				.position(|&byte| byte == 0)
				.unwrap_or(info.name.len());
			let name = String::from_utf8_lossy(&info.name[..end]).into_owned();
			let effect_count = info.effect_count.max(0);
			let mut effects = Vec::with_capacity(effect_count as usize);
			for fx_idx in 0..effect_count {
				let mut fx_info = QuercusClipAudioEffectInfo::default();
				if !unsafe {
					quercus_editor_audio_submix_effect_info(self.ptr, info.id, fx_idx, &mut fx_info)
				} {
					continue;
				}
				let type_id = decode_effect_type_id(&fx_info);
				let params = read_audio_effect_params(&type_id, |input| {
					let mut value = 0.0f64;
					unsafe {
						quercus_editor_audio_submix_effect_param(
							self.ptr,
							info.id,
							fx_idx,
							input.as_ptr(),
							input.len(),
							&mut value,
						)
					}
					.then_some(value)
				});
				let sidechain_track =
					self.audio_submix_effect_sidechain_track(info.id, fx_idx as usize);
				effects.push(TrackAudioEffect {
					type_id,
					enabled: fx_info.enabled,
					params,
					sidechain_track,
				});
			}
			submixes.push(AudioSubmixBus {
				id: info.id,
				name,
				gain: info.gain,
				pan: info.pan,
				muted: info.muted,
				solo: info.solo,
				effects,
			});
		}
		submixes
	}

	/// Look up one audio submix bus on the current sequence by id.
	pub fn audio_submix(&self, submix_id: u32) -> Option<AudioSubmixBus> {
		if submix_id == 0 {
			return None;
		}
		self.audio_submixes()
			.into_iter()
			.find(|bus| bus.id == submix_id)
	}

	/// Creates a new named single-layer audio submix bus on the current
	/// sequence as one undo entry, returning its stable non-zero id.
	pub fn create_audio_submix(&self, name: &str) -> Option<u32> {
		let mut id = 0u32;
		let ok = unsafe {
			quercus_editor_create_audio_submix(self.ptr, name.as_ptr(), name.len(), &mut id)
		};
		(ok && id != 0).then_some(id)
	}

	/// Removes an audio submix bus and unassigns all audio tracks routed to it
	/// as one atomic undo entry.
	pub fn remove_audio_submix(&self, submix_id: u32) -> bool {
		unsafe { quercus_editor_remove_audio_submix(self.ptr, submix_id) }
	}

	/// Renames an audio submix bus on the current sequence as one undo entry.
	pub fn rename_audio_submix(&self, submix_id: u32, name: &str) -> bool {
		unsafe {
			quercus_editor_rename_audio_submix(self.ptr, submix_id, name.as_ptr(), name.len())
		}
	}

	/// Sets an audio submix bus's gain (`0.0..=4.0`), pan (`-1.0..=1.0`),
	/// muted, and solo flags as one undo entry.
	pub fn set_audio_submix_state(
		&self,
		submix_id: u32,
		gain: f64,
		pan: f64,
		muted: bool,
		solo: bool,
	) -> bool {
		unsafe {
			quercus_editor_set_audio_submix_state(self.ptr, submix_id, gain, pan, muted, solo)
		}
	}

	/// Sets only an audio submix bus's linear gain (`0.0..=4.0`) as one undo
	/// entry.
	pub fn set_audio_submix_gain(&self, submix_id: u32, gain: f64) -> bool {
		let Some(bus) = self.audio_submix(submix_id) else {
			return false;
		};
		self.set_audio_submix_state(submix_id, gain, bus.pan, bus.muted, bus.solo)
	}

	/// Sets only an audio submix bus's stereo balance pan (`-1.0..=1.0`) as
	/// one undo entry.
	pub fn set_audio_submix_pan(&self, submix_id: u32, pan: f64) -> bool {
		let Some(bus) = self.audio_submix(submix_id) else {
			return false;
		};
		self.set_audio_submix_state(submix_id, bus.gain, pan, bus.muted, bus.solo)
	}

	/// Sets only an audio submix bus's muted flag as one undo entry.
	pub fn set_audio_submix_muted(&self, submix_id: u32, muted: bool) -> bool {
		let Some(bus) = self.audio_submix(submix_id) else {
			return false;
		};
		self.set_audio_submix_state(submix_id, bus.gain, bus.pan, muted, bus.solo)
	}

	/// Sets only an audio submix bus's solo flag as one undo entry.
	pub fn set_audio_submix_solo(&self, submix_id: u32, solo: bool) -> bool {
		let Some(bus) = self.audio_submix(submix_id) else {
			return false;
		};
		self.set_audio_submix_state(submix_id, bus.gain, bus.pan, bus.muted, solo)
	}

	/// Reads an audio track's assigned submix bus id (`None` = direct to
	/// master).
	pub fn track_audio_submix(&self, track: NodeId) -> Option<u32> {
		let mut submix_id = 0u32;
		if !unsafe { quercus_editor_track_audio_submix(self.ptr, track.raw(), &mut submix_id) }
			|| submix_id == 0
		{
			return None;
		}
		Some(submix_id)
	}

	/// Assigns or clears an audio track's single-layer submix bus routing as
	/// one undo entry. Passing `None` routes directly to the master bus.
	pub fn set_track_audio_submix(&self, track: NodeId, submix_id: Option<u32>) -> bool {
		let raw = match submix_id {
			None => 0,
			Some(0) => return false,
			Some(id) => id,
		};
		unsafe { quercus_editor_set_track_audio_submix(self.ptr, track.raw(), raw) }
	}

	/// Appends an audio effect to a submix bus at `index` (clamped to the
	/// chain length) as one undo entry.
	pub fn add_audio_submix_effect(&self, submix_id: u32, type_id: &str, index: usize) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe {
			quercus_editor_add_audio_submix_effect(
				self.ptr,
				submix_id,
				type_id.as_ptr(),
				type_id.len(),
				index,
			)
		}
	}

	/// Removes one entry of an audio submix bus's effect chain as one undo
	/// entry.
	pub fn remove_audio_submix_effect(&self, submix_id: u32, index: usize) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe { quercus_editor_remove_audio_submix_effect(self.ptr, submix_id, index) }
	}

	/// Enables or disables one entry of an audio submix bus's effect chain as
	/// one undo entry.
	pub fn set_audio_submix_effect_enabled(
		&self,
		submix_id: u32,
		index: usize,
		enabled: bool,
	) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe {
			quercus_editor_set_audio_submix_effect_enabled(self.ptr, submix_id, index, enabled)
		}
	}

	/// Sets one static scalar parameter of an audio submix bus effect entry as
	/// one undo entry.
	pub fn set_audio_submix_effect_param(
		&self,
		submix_id: u32,
		index: usize,
		input_id: &str,
		value: f64,
	) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		unsafe {
			quercus_editor_set_audio_submix_effect_param(
				self.ptr,
				submix_id,
				index,
				input_id.as_ptr(),
				input_id.len(),
				value,
			)
		}
	}

	/// Reads the explicit sidechain source track id of one audio submix effect
	/// entry, or `None` when none is configured.
	pub fn audio_submix_effect_sidechain_track(
		&self,
		submix_id: u32,
		index: usize,
	) -> Option<NodeId> {
		let Ok(index) = i32::try_from(index) else {
			return None;
		};
		let mut raw = 0u64;
		if !unsafe {
			quercus_editor_audio_submix_effect_sidechain_track(self.ptr, submix_id, index, &mut raw)
		} || raw == 0
		{
			return None;
		}
		Some(NodeId::from_raw(raw))
	}

	/// Sets or clears the explicit sidechain source track of one audio submix
	/// effect entry as one undo entry.
	pub fn set_audio_submix_effect_sidechain_track(
		&self,
		submix_id: u32,
		index: usize,
		sidechain_track: Option<NodeId>,
	) -> bool {
		let Ok(index) = i32::try_from(index) else {
			return false;
		};
		let raw_target = match sidechain_track {
			None => 0,
			Some(id) => {
				if !id.is_valid() || id.raw() == 0 {
					return false;
				}
				id.raw()
			}
		};
		unsafe {
			quercus_editor_set_audio_submix_effect_sidechain_track(
				self.ptr, submix_id, index, raw_target,
			)
		}
	}
}
