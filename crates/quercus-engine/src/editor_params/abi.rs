//! C ABI for immutable parameter and keyframe snapshots.

use std::ffi::c_void;

use quercus_node::id::NodeId;
use quercus_node::value::QuercusNodeValue;

use crate::codec::{copy_str_out, str_arg};
use crate::coretypes::QuercusRational;
use crate::editor::EditorSessionHandle;
use crate::editor_params::snapshot::{
	Param, ParamKeyframe, ParamProperty, ParamSnapshot, ParamValue, build,
	build_clip_audio_keyframes,
};
use crate::handle::NativeMirror;

/// Opaque immutable parameter snapshot with independent refcounting.
mod keyframes;
pub use keyframes::*;

pub struct EditorParamHandle {
	snapshot: ParamSnapshot,
}

crate::export_handle!(
	EditorParamHandle,
	quercus_editor_params_add_ref,
	quercus_editor_params_release
);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
/// POD parameter metadata. Strings and nested collections use indexed queries.
pub struct QuercusParam {
	pub value_type: i32,
	pub flags: u32,
	pub property_count: i32,
	pub value_count: i32,
	pub track_count: i32,
}

impl NativeMirror for QuercusParam {
	type Native = Param;

	fn from_native(param: &Param) -> Self {
		Self {
			value_type: param.value_type,
			flags: param.flags,
			property_count: param.properties.len() as i32,
			value_count: param.values.len() as i32,
			track_count: param.tracks.len() as i32,
		}
	}

	fn to_native(&self) -> Param {
		Param {
			input_id: String::new(),
			label: String::new(),
			value_type: self.value_type,
			flags: self.flags,
			properties: Vec::new(),
			values: Vec::new(),
			tracks: Vec::new(),
		}
	}
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
/// POD/string value carrier. `has_text` selects the matching text query.
pub struct QuercusParamValue {
	pub has_pod: bool,
	pub pod: QuercusNodeValue,
	pub has_text: bool,
}

impl Default for QuercusParamValue {
	fn default() -> Self {
		Self {
			has_pod: false,
			pod: QuercusNodeValue::none(),
			has_text: false,
		}
	}
}

impl NativeMirror for QuercusParamValue {
	type Native = ParamValue;

	fn from_native(value: &ParamValue) -> Self {
		Self {
			has_pod: value.pod.is_some(),
			pod: value.pod.unwrap_or_else(QuercusNodeValue::none),
			has_text: value.text.is_some(),
		}
	}

	fn to_native(&self) -> ParamValue {
		ParamValue {
			pod: self.has_pod.then_some(self.pod),
			text: None,
		}
	}
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
/// One input property. The key is retrieved as a bounded string.
pub struct QuercusParamProperty {
	pub value: QuercusParamValue,
}

impl NativeMirror for QuercusParamProperty {
	type Native = ParamProperty;

	fn from_native(property: &ParamProperty) -> Self {
		Self {
			value: QuercusParamValue::from_native(&property.value),
		}
	}

	fn to_native(&self) -> ParamProperty {
		ParamProperty {
			key: String::new(),
			value: self.value.to_native(),
		}
	}
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
/// One keyframe with interpolation mode and relative bezier handles.
pub struct QuercusParamKeyframe {
	pub time: QuercusRational,
	pub value: QuercusParamValue,
	pub interpolation: i32,
	pub bezier_in_x: f64,
	pub bezier_in_y: f64,
	pub bezier_out_x: f64,
	pub bezier_out_y: f64,
}

impl Default for QuercusParamKeyframe {
	fn default() -> Self {
		Self {
			time: QuercusRational::default(),
			value: QuercusParamValue::default(),
			interpolation: 0,
			bezier_in_x: 0.0,
			bezier_in_y: 0.0,
			bezier_out_x: 0.0,
			bezier_out_y: 0.0,
		}
	}
}

impl NativeMirror for QuercusParamKeyframe {
	type Native = ParamKeyframe;

	fn from_native(key: &ParamKeyframe) -> Self {
		Self {
			time: key.time,
			value: QuercusParamValue::from_native(&key.value),
			interpolation: key.interpolation,
			bezier_in_x: key.bezier_in.0,
			bezier_in_y: key.bezier_in.1,
			bezier_out_x: key.bezier_out.0,
			bezier_out_y: key.bezier_out.1,
		}
	}

	fn to_native(&self) -> ParamKeyframe {
		ParamKeyframe {
			time: self.time,
			value: self.value.to_native(),
			interpolation: self.interpolation,
			bezier_in: (self.bezier_in_x, self.bezier_in_y),
			bezier_out: (self.bezier_out_x, self.bezier_out_y),
		}
	}
}

/// Captures a node's visible parameters. Returns null for a null session or
/// stale node ID. The returned handle is released with `quercus_editor_params_release`.
///
/// `session` is the live session handle the app got from the C ABI, `node` is
/// the node's raw identity (validated with `NodeId::from_identity`). On
/// success the session's project is cloned and a snapshot handle is boxed for
/// the FFI; the caller owns it and must release it exactly once with
/// `quercus_editor_params_release`. Failure paths (null session, invalid
/// identity, snapshot build error) return a null pointer rather than an error
/// code.
///
/// # Safety
///
/// `session` must be either null or a live, non-null session handle created by
/// this ABI, valid for the duration of the call; the handle is only read (its
/// project is cloned), not consumed. The returned pointer must not be used
/// after `quercus_editor_params_release`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_snapshot(
	session: *const EditorSessionHandle,
	node: u64,
) -> *mut EditorParamHandle {
	if session.is_null() {
		return std::ptr::null_mut();
	}
	let Some(node) = NodeId::from_identity(node) else {
		return std::ptr::null_mut();
	};
	let project = unsafe { &*session }
		.inner
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.project
		.clone();
	build(&project, node)
		.map(|snapshot| {
			crate::handle::into_ffi(EditorParamHandle { snapshot }) as *mut EditorParamHandle
		})
		.unwrap_or(std::ptr::null_mut())
}

/// Captures the stored keys for base `audio_gain` (index -1), Volume
/// `volume_in` or Pan `panning_in` (zero-based effect index), even if disabled.
/// Surrounding whitespace is trimmed. Invalid targets return null. A valid
/// target always has one Float parameter at index 0, scalar element -1, with
/// zero or more keys in time order. Release with `quercus_editor_params_release`.
///
/// # Safety
/// `session` must be null or a live editor session. A non-null `input_id`
/// must be readable for `input_id_len` bytes for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_clip_audio_keyframes_snapshot(
	session: *const c_void,
	clip: u64,
	effect_index: i32,
	input_id: *const u8,
	input_id_len: usize,
) -> *mut c_void {
	let Some(session) = (unsafe { session.cast::<EditorSessionHandle>().as_ref() }) else {
		return std::ptr::null_mut();
	};
	let Some(clip) = NodeId::from_identity(clip) else {
		return std::ptr::null_mut();
	};
	let effect_index = match effect_index {
		-1 => None,
		0.. => Some(effect_index as usize),
		_ => return std::ptr::null_mut(),
	};
	let Some(input_id) = (unsafe { str_arg(input_id, input_id_len) }) else {
		return std::ptr::null_mut();
	};
	let project = session
		.inner
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.project
		.clone();
	build_clip_audio_keyframes(&project, clip, effect_index, input_id)
		.map(|snapshot| {
			crate::handle::into_ffi(EditorParamHandle { snapshot })
				.cast_mut()
				.cast()
		})
		.unwrap_or(std::ptr::null_mut())
}

/// Returns the undo revision captured by this parameter snapshot, or zero for null.
///
/// # Safety
/// `params` must be null or a live parameter snapshot handle created by this ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_revision(params: *const EditorParamHandle) -> i64 {
	unsafe { params.as_ref() }
		.map(|p| p.snapshot.revision)
		.unwrap_or(0)
}

/// Returns the number of visible declared parameters, or zero for a null handle.
///
/// # Safety
/// `params` must be null or a live parameter snapshot handle created by this ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_count(params: *const EditorParamHandle) -> i32 {
	unsafe { params.as_ref() }
		.map(|p| p.snapshot.params.len() as i32)
		.unwrap_or(0)
}

/// Copies metadata for one parameter. Returns false without writing when the
/// handle/output is null or the index is out of range.
///
/// # Safety
/// `params` must be live and `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_at(
	params: *const EditorParamHandle,
	index: i32,
	out: *mut QuercusParam,
) -> bool {
	if params.is_null() || out.is_null() || index < 0 {
		return false;
	}
	let Some(param) = unsafe { &*params }.snapshot.params.get(index as usize) else {
		return false;
	};
	unsafe { *out = QuercusParam::from_native(param) };
	true
}

/// Copies a parameter's stable input ID as bounded UTF-8, or returns `-1` for
/// null/invalid indices.
///
/// # Safety
/// `params` must be live; a non-null `buf` must be writable for `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_input_at(
	params: *const EditorParamHandle,
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	if params.is_null() || index < 0 {
		return -1;
	}
	unsafe { &*params }
		.snapshot
		.params
		.get(index as usize)
		.map(|param| copy_str_out(&param.input_id, buf, buf_len))
		.unwrap_or(-1)
}

/// Copies a parameter's behavior-provided display label as bounded UTF-8.
/// Returns `-1` for null/invalid indices. App language packs are not applied.
///
/// # Safety
/// `params` must be live; a non-null `buf` must be writable for `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_label_at(
	params: *const EditorParamHandle,
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	if params.is_null() || index < 0 {
		return -1;
	}
	unsafe { &*params }
		.snapshot
		.params
		.get(index as usize)
		.map(|param| copy_str_out(&param.label, buf, buf_len))
		.unwrap_or(-1)
}

/// Returns the element at `index` in a parameter's static-value list, or
/// `i32::MIN` for null/invalid arguments. This avoids imposing an array-size limit.
///
/// # Safety
/// `params` must be null or a live parameter snapshot handle created by this ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_value_element_at(
	params: *const EditorParamHandle,
	param: i32,
	index: i32,
) -> i32 {
	if params.is_null() || param < 0 || index < 0 {
		return i32::MIN;
	}
	unsafe { &*params }
		.snapshot
		.params
		.get(param as usize)
		.and_then(|param| param.values.get(index as usize))
		.map(|value| value.0)
		.unwrap_or(i32::MIN)
}

/// Returns the element at `index` in a parameter's keyframe-track list, or
/// `i32::MIN` for null/invalid arguments.
///
/// # Safety
/// `params` must be null or a live parameter snapshot handle created by this ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_track_element_at(
	params: *const EditorParamHandle,
	param: i32,
	index: i32,
) -> i32 {
	if params.is_null() || param < 0 || index < 0 {
		return i32::MIN;
	}
	unsafe { &*params }
		.snapshot
		.params
		.get(param as usize)
		.and_then(|param| param.tracks.get(index as usize))
		.map(|track| track.0)
		.unwrap_or(i32::MIN)
}

/// Copies one property and its POD/string value. Returns false without writing
/// when arguments are null or either index is out of range.
///
/// # Safety
/// `params` must be live and `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_property_at(
	params: *const EditorParamHandle,
	param: i32,
	property: i32,
	out: *mut QuercusParamProperty,
) -> bool {
	if params.is_null() || out.is_null() || param < 0 || property < 0 {
		return false;
	}
	let Some(value) = unsafe { &*params }
		.snapshot
		.params
		.get(param as usize)
		.and_then(|param| param.properties.get(property as usize))
	else {
		return false;
	};
	unsafe { *out = QuercusParamProperty::from_native(value) };
	true
}

/// Copies a property key such as `combo_option` or `ui_group` as bounded UTF-8.
/// Returns `-1` for null/invalid indices.
///
/// # Safety
/// `params` must be live; a non-null `buf` must be writable for `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_property_key_at(
	params: *const EditorParamHandle,
	param: i32,
	property: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	if params.is_null() || param < 0 || property < 0 {
		return -1;
	}
	unsafe { &*params }
		.snapshot
		.params
		.get(param as usize)
		.and_then(|param| param.properties.get(property as usize))
		.map(|property| copy_str_out(&property.key, buf, buf_len))
		.unwrap_or(-1)
}

/// Copies a property's string value. Returns `-1` for invalid indices or when
/// the property has no string representation.
///
/// # Safety
/// `params` must be live; a non-null `buf` must be writable for `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_property_text_at(
	params: *const EditorParamHandle,
	param: i32,
	property: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	if params.is_null() || param < 0 || property < 0 {
		return -1;
	}
	unsafe { &*params }
		.snapshot
		.params
		.get(param as usize)
		.and_then(|param| param.properties.get(property as usize))
		.and_then(|property| property.value.text.as_deref())
		.map(|text| copy_str_out(text, buf, buf_len))
		.unwrap_or(-1)
}

/// Copies a static value for one parameter element (`-1` for scalar inputs).
/// Returns false without writing for invalid arguments or an absent element.
///
/// # Safety
/// `params` must be live and `out` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_value_at(
	params: *const EditorParamHandle,
	param: i32,
	element: i32,
	out: *mut QuercusParamValue,
) -> bool {
	if params.is_null() || out.is_null() || param < 0 {
		return false;
	}
	let Some(value) = unsafe { &*params }
		.snapshot
		.params
		.get(param as usize)
		.and_then(|param| param.values.iter().find(|(index, _)| *index == element))
	else {
		return false;
	};
	unsafe { *out = QuercusParamValue::from_native(&value.1) };
	true
}

/// Copies a static value's string representation. Returns `-1` for invalid
/// arguments or when that element has no string value.
///
/// # Safety
/// `params` must be live; a non-null `buf` must be writable for `buf_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_params_value_text_at(
	params: *const EditorParamHandle,
	param: i32,
	element: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	if params.is_null() || param < 0 {
		return -1;
	}
	unsafe { &*params }
		.snapshot
		.params
		.get(param as usize)
		.and_then(|param| param.values.iter().find(|(index, _)| *index == element))
		.and_then(|value| value.1.text.as_deref())
		.map(|text| copy_str_out(text, buf, buf_len))
		.unwrap_or(-1)
}
