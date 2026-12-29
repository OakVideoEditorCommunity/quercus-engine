//! Keyframe count, POD data and string-value queries.

use super::{EditorParamHandle, QuercusParamKeyframe};
use crate::codec::copy_str_out;
use crate::handle::NativeMirror;

/// Returns the number of keys on one parameter element track. Returns zero for
/// invalid arguments and for an absent or empty track.
///
/// # Safety
/// `params` must be null or a live parameter snapshot handle created by this ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_keyframe_count(
	params: *const EditorParamHandle,
	param: i32,
	element: i32,
) -> i32 {
	if params.is_null() || param < 0 {
		return 0;
	}
	unsafe { &*params }
		.snapshot
		.params
		.get(param as usize)
		.and_then(|param| param.tracks.iter().find(|(index, _)| *index == element))
		.map(|track| track.1.len() as i32)
		.unwrap_or(0)
}

/// Copies one keyframe, including interpolation and relative Bezier handles.
/// Returns false without writing for invalid arguments or an out-of-range key.
///
/// # Safety
/// `params` must be live and `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_keyframe_at(
	params: *const EditorParamHandle,
	param: i32,
	element: i32,
	index: i32,
	out: *mut QuercusParamKeyframe,
) -> bool {
	if params.is_null() || out.is_null() || param < 0 || index < 0 {
		return false;
	}
	let Some(key) = unsafe { &*params }
		.snapshot
		.params
		.get(param as usize)
		.and_then(|param| param.tracks.iter().find(|(index, _)| *index == element))
		.and_then(|track| track.1.get(index as usize))
	else {
		return false;
	};
	unsafe { *out = QuercusParamKeyframe::from_native(key) };
	true
}

/// Copies a keyframe's string value. Returns `-1` for invalid arguments or when
/// the key has no string representation.
///
/// # Safety
/// `params` must be live; a non-null `buf` must be writable for `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_keyframe_text_at(
	params: *const EditorParamHandle,
	param: i32,
	element: i32,
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	if params.is_null() || param < 0 || index < 0 {
		return -1;
	}
	unsafe { &*params }
		.snapshot
		.params
		.get(param as usize)
		.and_then(|param| param.tracks.iter().find(|(track, _)| *track == element))
		.and_then(|track| track.1.get(index as usize))
		.and_then(|key| key.value.text.as_deref())
		.map(|text| copy_str_out(text, buf, buf_len))
		.unwrap_or(-1)
}

/// Read a clip effect automation lane by effect position and UTF-8 input name.
/// As for key insertion/removal, index -1 with "audio_gain" addresses clip gain.
/// Returns -1 for invalid targets and the required length otherwise. A null
/// or undersized destination receives no writes. Keys use absolute sequence seconds.
///
/// # Safety
/// The session must be null or live throughout the call. Input must be null
/// or readable for input_len bytes. Non-null out must point to capacity
/// writable, aligned, non-aliasing elements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_clip_audio_effect_keys(
	session: *const super::EditorSessionHandle,
	clip: u64,
	index: i32,
	input: *const u8,
	input_len: usize,
	out: *mut QuercusParamKeyframe,
	capacity: usize,
) -> i32 {
	use quercus_node::{block::ClipBlockBehavior, id::NodeId, value::ValueType};
	let (Some(session), Some(clip), Some(input)) = (
		unsafe { session.as_ref() },
		NodeId::from_identity(clip),
		unsafe { crate::codec::str_arg(input, input_len) },
	) else {
		return -1;
	};
	if input.is_empty() {
		return -1;
	}
	let project = session.project();
	let guard = project.lock().unwrap_or_else(|e| e.into_inner());
	let Some(block) = guard
		.graph
		.get(clip)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|a| a.downcast_ref::<ClipBlockBehavior>())
	else {
		return -1;
	};
	let track = if index == -1 && input == quercus_node::block::AUDIO_GAIN_INPUT {
		&block.core.audio_gain_keyframes
	} else {
		let Some(effect) = usize::try_from(index)
			.ok()
			.and_then(|i| block.core.audio_effects.get(i))
		else {
			return -1;
		};
		let Some(track) = effect.keyframe_track(input) else {
			return 0;
		};
		track
	};
	let keys = track.keys();
	let Ok(n) = i32::try_from(keys.len()) else {
		return -1;
	};
	if !out.is_null() && capacity >= keys.len() {
		for (i, key) in keys.iter().enumerate() {
			let value = crate::editor_params::snapshot::capture_key(ValueType::Float, key);
			unsafe { out.add(i).write(QuercusParamKeyframe::from_native(&value)) };
		}
	}
	n
}
