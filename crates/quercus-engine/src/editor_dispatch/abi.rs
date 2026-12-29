//! Native C ABI for semantic editor commands (no serialization).
//!
//! The SDK has a mirror of every `repr(C)` type in this file. Their field order,
//! integer widths and operation numbers must change in lockstep. New operations
//! should be appended rather than inserted so existing numeric opcodes stay stable.

use crate::codec::copy_str_out;
use crate::editor::EditorSessionHandle;
use crate::node::QUERCUS_NODE_ID_INVALID;
use quercus_codec::proxymanager;
use quercus_node::value;
use quercus_undo::global;
use std::ptr;

use super::{EditResult, WireClipboardClip, execute};

mod command;
use command::command;

#[repr(u32)]
#[derive(Clone, Copy, Debug)]
/// Numeric operation selector accepted by [`quercus_editor_edit`].
pub enum QuercusEditOp {
	AddTrack,
	RemoveTrack,
	SetTrackHeight,
	SetTrackMuted,
	SetTrackLocked,
	CreateSequence,
	SetSequenceParameters,
	SetSequencePlayhead,
	CreateFolder,
	CreateTextFootage,
	ImportFootage,
	EnsureSequencesMounted,
	ReprobeUnprobedFootage,
	CreateAdjustmentLayer,
	PlaceFootageClip,
	PlaceNestedSequenceClip,
	PlaceTextClip,
	PlaceGeneratorClip,
	PlaceFootageClipsLinked,
	AddTransitionAtSeam,
	AddTransitionAtEdge,
	AddDefaultTransition,
	SetTransitionLength,
	SplitClip,
	SplitClipsPreservingLinks,
	TrimClip,
	RippleTrimClip,
	RollEdit,
	SlideClip,
	SlipClip,
	MoveClip,
	MoveClipToTrack,
	MoveClipWithLinks,
	SetClipsLinked,
	DeleteClip,
	RippleDeleteClip,
	DeleteArea,
	RollClipEdgeTo,
	MarkerAdd,
	MarkerRemove,
	WorkareaSet,
	WorkareaSetUndoable,
	RemoveNode,
	Connect,
	Disconnect,
	SetContextPosition,
	CopyClips,
	PasteClips,
	SetBlocksEnabled,
	SetClipsSpeed,
	RenameBlocks,
	DuplicateClips,
	PasteClipsInsert,
	NestClips,
	EffectInsert,
	EffectRemove,
	EffectMove,
	EffectSetEnabled,
	SetNodeStandardValue,
	UpsertNodeKeyframe,
	RemoveNodeKeyframe,
	SetNodeValueAtTime,
	PushNodeButton,
	SetNodeTextValue,
	ReplaceFootage,
	DeleteEntry,
	SetFootageProxyParams,
	ClearFootageProxyParams,
	CreateSequenceFromFootage,
	DeleteProxy,
	SetProxyEnabled,
	SetMulticamEnabled,
	SwitchMulticam,
	CreateMulticamSequence,
	CreateNode,
	SetTrackSolo,
	UpsertClipAudioKeyframe,
	RemoveClipAudioKeyframe,
	SetNodeExtrapolation,
	/// Move a mounted bin item to a folder (a = item, b = folder).
	MoveEntry,
	/// First audio stream, a = footage, values = row-major mix matrix or empty for default.
	SetAudioRouting,
	/// Match linked audio to the current camera (a = host video clip).
	AlignMulticamAudio,
}

impl QuercusEditOp {
	/// Validates an opcode received from outside Rust and maps it to the matching
	/// [`QuercusEditOp`].
	///
	/// The numeric values follow the enum's declaration order: 0 = `AddTrack` through
	/// 81 = `AlignMulticamAudio`, contiguous and append-only (the SDK mirror depends on the
	/// numbering, so new operations must be appended, never inserted). Returns `None`
	/// for any value outside that range; the FFI entry point turns that into an error
	/// result instead of dispatching.
	fn from_u32(value: u32) -> Option<Self> {
		Some(match value {
			0 => Self::AddTrack,
			1 => Self::RemoveTrack,
			2 => Self::SetTrackHeight,
			3 => Self::SetTrackMuted,
			4 => Self::SetTrackLocked,
			5 => Self::CreateSequence,
			6 => Self::SetSequenceParameters,
			7 => Self::SetSequencePlayhead,
			8 => Self::CreateFolder,
			9 => Self::CreateTextFootage,
			10 => Self::ImportFootage,
			11 => Self::EnsureSequencesMounted,
			12 => Self::ReprobeUnprobedFootage,
			13 => Self::CreateAdjustmentLayer,
			14 => Self::PlaceFootageClip,
			15 => Self::PlaceNestedSequenceClip,
			16 => Self::PlaceTextClip,
			17 => Self::PlaceGeneratorClip,
			18 => Self::PlaceFootageClipsLinked,
			19 => Self::AddTransitionAtSeam,
			20 => Self::AddTransitionAtEdge,
			21 => Self::AddDefaultTransition,
			22 => Self::SetTransitionLength,
			23 => Self::SplitClip,
			24 => Self::SplitClipsPreservingLinks,
			25 => Self::TrimClip,
			26 => Self::RippleTrimClip,
			27 => Self::RollEdit,
			28 => Self::SlideClip,
			29 => Self::SlipClip,
			30 => Self::MoveClip,
			31 => Self::MoveClipToTrack,
			32 => Self::MoveClipWithLinks,
			33 => Self::SetClipsLinked,
			34 => Self::DeleteClip,
			35 => Self::RippleDeleteClip,
			36 => Self::DeleteArea,
			37 => Self::RollClipEdgeTo,
			38 => Self::MarkerAdd,
			39 => Self::MarkerRemove,
			40 => Self::WorkareaSet,
			41 => Self::WorkareaSetUndoable,
			42 => Self::RemoveNode,
			43 => Self::Connect,
			44 => Self::Disconnect,
			45 => Self::SetContextPosition,
			46 => Self::CopyClips,
			47 => Self::PasteClips,
			48 => Self::SetBlocksEnabled,
			49 => Self::SetClipsSpeed,
			50 => Self::RenameBlocks,
			51 => Self::DuplicateClips,
			52 => Self::PasteClipsInsert,
			53 => Self::NestClips,
			54 => Self::EffectInsert,
			55 => Self::EffectRemove,
			56 => Self::EffectMove,
			57 => Self::EffectSetEnabled,
			58 => Self::SetNodeStandardValue,
			59 => Self::UpsertNodeKeyframe,
			60 => Self::RemoveNodeKeyframe,
			61 => Self::SetNodeValueAtTime,
			62 => Self::PushNodeButton,
			63 => Self::SetNodeTextValue,
			64 => Self::ReplaceFootage,
			65 => Self::DeleteEntry,
			66 => Self::SetFootageProxyParams,
			67 => Self::ClearFootageProxyParams,
			68 => Self::CreateSequenceFromFootage,
			69 => Self::DeleteProxy,
			70 => Self::SetProxyEnabled,
			71 => Self::SetMulticamEnabled,
			72 => Self::SwitchMulticam,
			73 => Self::CreateMulticamSequence,
			74 => Self::CreateNode,
			75 => Self::SetTrackSolo,
			76 => Self::UpsertClipAudioKeyframe,
			77 => Self::RemoveClipAudioKeyframe,
			78 => Self::SetNodeExtrapolation,
			79 => Self::MoveEntry,
			80 => Self::SetAudioRouting,
			81 => Self::AlignMulticamAudio,
			_ => return None,
		})
	}
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
/// One requested track in a linked audio/video placement.
pub struct QuercusTrackPlacement {
	pub kind: i32,
	pub index: usize,
}

#[repr(C)]
#[derive(Clone, Debug)]
/// Operation-specific parameter slots shared by every edit opcode.
///
/// `a`–`d` usually carry raw node identities; `command` below is the canonical
/// slot-to-field mapping. Input strings are UTF-8 pointer/length pairs, not
/// NUL-terminated strings. All input and output buffers are borrowed only for
/// the duration of the FFI call. Timestamp slots use sequence frame units.
pub struct QuercusEditParams {
	// Generic identities or integer parameters.
	pub a: u64,
	pub b: u64,
	pub c: u64,
	pub d: u64,
	// Timeline positions in the current sequence's frame timebase.
	pub in_ts: i64,
	pub out_ts: i64,
	pub media_in_ts: i64,
	pub new_frame: i64,
	// Shared discriminants, flags and scalar values.
	pub kind: i32,
	pub track_index: usize,
	pub enabled: bool,
	pub start_edge: bool,
	pub linked: bool,
	pub ripple: bool,
	pub height: f64,
	pub speed: f64,
	pub x: f64,
	pub y: f64,
	// Rational times and ranges used by markers, transitions and work areas.
	pub rate: super::WireRational,
	pub range: super::WireTimeRange,
	pub old_range: super::WireTimeRange,
	// Effect parameter element index and POD value used by SetNodeStandardValue.
	pub element: i32,
	pub node_value: value::QuercusNodeValue,
	// Bezier handle offsets used by UpsertNodeKeyframe.
	pub bezier_in_x: f64,
	pub bezier_in_y: f64,
	pub bezier_out_x: f64,
	pub bezier_out_y: f64,
	// Custom proxy generation parameters used by SetFootageProxyParams.
	pub proxy_params: proxymanager::ProxyParams,
	// Borrowed UTF-8 strings and arrays, each with an explicit element/byte count.
	pub name: *const u8,
	pub name_len: usize,
	pub path: *const u8,
	pub path_len: usize,
	pub input_id: *const u8,
	pub input_id_len: usize,
	pub ids: *const u64,
	pub ids_len: usize,
	pub placements: *const QuercusTrackPlacement,
	pub placements_len: usize,
	/// Borrowed f64 array used by multicam angle offsets.
	pub values: *const f64,
	pub values_len: usize,
	// Caller-owned result storage. Capacities are element counts, not bytes.
	pub result_ids: *mut u64,
	pub result_ids_capacity: usize,
	pub result_clipboard: *mut WireClipboardClip,
	pub result_clipboard_capacity: usize,
}

impl Default for QuercusEditParams {
	fn default() -> Self {
		Self {
			a: 0,
			b: 0,
			c: 0,
			d: 0,
			in_ts: 0,
			out_ts: 0,
			media_in_ts: 0,
			new_frame: 0,
			kind: 0,
			track_index: 0,
			enabled: false,
			start_edge: false,
			linked: false,
			ripple: false,
			height: 0.0,
			speed: 0.0,
			x: 0.0,
			y: 0.0,
			rate: Default::default(),
			range: Default::default(),
			old_range: Default::default(),
			element: 0,
			node_value: value::QuercusNodeValue::none(),
			bezier_in_x: 0.0,
			bezier_in_y: 0.0,
			bezier_out_x: 0.0,
			bezier_out_y: 0.0,
			proxy_params: proxymanager::ProxyParams::default(),
			name: ptr::null(),
			name_len: 0,
			path: ptr::null(),
			path_len: 0,
			input_id: ptr::null(),
			input_id_len: 0,
			ids: ptr::null(),
			ids_len: 0,
			placements: ptr::null(),
			placements_len: 0,
			values: ptr::null(),
			values_len: 0,
			result_ids: ptr::null_mut(),
			result_ids_capacity: 0,
			result_clipboard: ptr::null_mut(),
			result_clipboard_capacity: 0,
		}
	}
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
/// Fixed-size portion of a command result; variable arrays go into `QuercusEditParams`.
pub struct QuercusEditResult {
	pub primary: u64,
	pub value: i64,
	pub rational: super::WireRational,
	pub revision: i64,
	pub ids_len: usize,
	pub clipboard_len: usize,
}

/// Copies a successful result without ever rerunning the mutation.
/// Returns `-2` when the result pointer or caller capacity is insufficient.
fn write_result(result: EditResult, p: &QuercusEditParams, out: *mut QuercusEditResult) -> i32 {
	if out.is_null() {
		return -2;
	}
	if result.ids.len() > p.result_ids_capacity
		|| result.clipboard.len() > p.result_clipboard_capacity
	{
		return -2;
	}
	// Execution has already happened at this point. In particular, callers must
	// not respond to `-2` by retrying blindly, or they could apply the edit twice.
	if !result.ids.is_empty() {
		unsafe { ptr::copy_nonoverlapping(result.ids.as_ptr(), p.result_ids, result.ids.len()) };
	}
	if !result.clipboard.is_empty() {
		unsafe {
			ptr::copy_nonoverlapping(
				result.clipboard.as_ptr(),
				p.result_clipboard,
				result.clipboard.len(),
			)
		};
	}
	unsafe {
		*out = QuercusEditResult {
			primary: result.primary.unwrap_or(QUERCUS_NODE_ID_INVALID),
			value: result.value,
			rational: result.rational.unwrap_or_default(),
			revision: global::index().unwrap_or(0),
			ids_len: result.ids.len(),
			clipboard_len: result.clipboard.len(),
		}
	};
	0
}

/// Decodes, executes, writes the result and notifies subscribers for one edit.
/// Shared by [`quercus_editor_edit`] and convenience C ABI entry points so
/// validation, error reporting, undo revision and observer notifications stay
/// identical.
pub(crate) fn run_edit(
	session: &EditorSessionHandle,
	op: QuercusEditOp,
	params: &QuercusEditParams,
	result: *mut QuercusEditResult,
	error: *mut u8,
	error_len: usize,
) -> i32 {
	let command = match command(op, params) {
		Ok(command) => command,
		Err(error_text) => {
			copy_str_out(&error_text, error, error_len);
			return -1;
		}
	};
	let mut session_guard = session.inner.lock().unwrap_or_else(|e| e.into_inner());
	let outcome = execute(&mut session_guard, command);
	drop(session_guard);
	let executed = outcome.result.is_ok();
	let mut code = match outcome.result {
		Ok(edit_result) => write_result(edit_result, params, result),
		Err(error_text) => {
			copy_str_out(&error_text, error, error_len);
			-1
		}
	};
	for action in outcome.actions {
		if let Err(error_text) = action.run() {
			copy_str_out(&error_text, error, error_len);
			code = -1;
		}
	}
	if executed || outcome.committed {
		crate::editor::notify::notify(session, op as u32);
	}
	code
}

/// Executes one semantic edit. All data crosses as native values/buffers.
///
/// Returns `0` on success, `-1` for an invalid request or domain error, and `-2`
/// for result-output failure. Error text is written as a bounded NUL-terminated
/// UTF-8 string when an error buffer is supplied.
///
/// # Safety
/// `session` and `params` must be valid for the call. Every non-null pointer in
/// `params` must reference its declared length/capacity, output buffers must be
/// writable and non-overlapping, and `result`/`error` must obey the same rules.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_edit(
	session: *mut EditorSessionHandle,
	op: u32,
	params: *const QuercusEditParams,
	result: *mut QuercusEditResult,
	error: *mut u8,
	error_len: usize,
) -> i32 {
	if session.is_null() || params.is_null() {
		return -1;
	}
	let Some(op) = QuercusEditOp::from_u32(op) else {
		copy_str_out("unknown edit operation", error, error_len);
		return -1;
	};
	let session = unsafe { &*session };
	let params = unsafe { &*params };
	run_edit(session, op, params, result, error, error_len)
}

#[cfg(test)]
mod tests {
	use super::*;
	use quercus_node::input::Input;
	use quercus_node::node::NodeCore;
	use quercus_node::nodes::plugin::{PluginInstanceHandle, PluginNode};
	use quercus_node::value::{NodeValue, ValueType};
	use quercus_ofx_plugin::descriptor::EffectDescriptor;
	use quercus_ofx_plugin::handle::RefBox;
	use quercus_ofx_plugin::host::Plugin;
	use quercus_ofx_plugin::instance::Instance;
	use quercus_ofx_plugin::node_factory;
	use quercus_ofx_plugin::param::{ParamDef, ParamInstance, ParamSetInstance};
	use quercus_ofx_plugin::property::PropertySet;
	use std::ffi::{CStr, c_char, c_void};
	use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
	use std::sync::{Arc, Mutex};

	static OBSERVER_CALLS: AtomicUsize = AtomicUsize::new(0);
	static PLUGIN_SESSION: AtomicPtr<EditorSessionHandle> = AtomicPtr::new(ptr::null_mut());
	static PLUGIN_CALLBACK_LOCKED: AtomicBool = AtomicBool::new(false);

	unsafe extern "C" fn observer(_: *mut c_void, _: u32, _: i64) {
		OBSERVER_CALLS.fetch_add(1, Ordering::SeqCst);
	}

	unsafe extern "C" fn failing_changed(
		action: *const c_char,
		_: *const c_void,
		_: *mut c_void,
		_: *mut c_void,
	) -> i32 {
		if !action.is_null()
			&& unsafe { CStr::from_ptr(action) }.to_bytes() == b"OfxActionInstanceChanged"
		{
			let session = PLUGIN_SESSION.load(Ordering::SeqCst);
			if !session.is_null() && unsafe { &*session }.inner.try_lock().is_err() {
				PLUGIN_CALLBACK_LOCKED.store(true, Ordering::SeqCst);
			}
			return quercus_ofx_plugin::suites::status::ERR_FATAL;
		}
		quercus_ofx_plugin::suites::status::OK
	}

	fn failing_instance() -> Arc<RefBox<Instance>> {
		Arc::new(RefBox {
			refs: AtomicU32::new(1),
			value: Instance {
				props: PropertySet::new(),
				plugin: Arc::new(Plugin {
					identifier: "test.post-commit-failure".into(),
					version: (1, 0),
					bundle_path: Default::default(),
					contexts: Vec::new(),
					descriptor: EffectDescriptor::new(),
					lib: ptr::null_mut(),
					entry: failing_changed,
					ofx_plugin: ptr::null_mut(),
					unloaded: AtomicBool::new(false),
				}),
				context: "OfxImageEffectContextFilter".into(),
				params: ParamSetInstance {
					params: vec![Box::new(ParamInstance::from_def(ParamDef {
						props: PropertySet::new(),
						name: "gain".into(),
						ofx_type: quercus_ofx_plugin::param::TYPE_DOUBLE.into(),
						default: quercus_ofx_plugin::param::ParamValue::Container,
					}))],
				},
				clips: Vec::new(),
				node_identity: AtomicUsize::new(0),
				destroyed: AtomicBool::new(false),
				sequence_range: Mutex::new(None),
				creation_project: Default::default(),
				lifecycle: Default::default(),
				cuda_sequence: Mutex::new(None),
				progress_cb: Mutex::new(None),
				cancel: AtomicBool::new(false),
				edit: Mutex::new(quercus_ofx_plugin::instance::EditTransaction::new()),
				render_lock: Mutex::new(()),
				interact: Mutex::new(None),
			},
		})
	}

	fn folder(session: *mut EditorSessionHandle) -> i32 {
		let params = QuercusEditParams {
			name: b"folder".as_ptr(),
			name_len: 6,
			..Default::default()
		};
		unsafe {
			quercus_editor_edit(
				session,
				QuercusEditOp::CreateFolder as u32,
				&params,
				&mut QuercusEditResult::default(),
				ptr::null_mut(),
				0,
			)
		}
	}

	fn failing_edit(session: *mut EditorSessionHandle, node: u64, value: f64) -> i32 {
		let params = QuercusEditParams {
			a: node,
			element: -1,
			node_value: value::QuercusNodeValue {
				kind: 2,
				num: 0,
				den: 0,
				f: [value, 0.0, 0.0, 0.0],
			},
			input_id: b"gain".as_ptr(),
			input_id_len: 4,
			..Default::default()
		};
		unsafe {
			quercus_editor_edit(
				session,
				QuercusEditOp::SetNodeStandardValue as u32,
				&params,
				&mut QuercusEditResult::default(),
				ptr::null_mut(),
				0,
			)
		}
	}

	#[test]
	fn post_commit_action_failure_notifies_at_cap_and_in_group() {
		global::clear().unwrap();
		OBSERVER_CALLS.store(0, Ordering::SeqCst);
		PLUGIN_CALLBACK_LOCKED.store(false, Ordering::SeqCst);
		let session = crate::editor::quercus_editor_new();
		assert!(!session.is_null());
		PLUGIN_SESSION.store(session, Ordering::SeqCst);
		assert_ne!(
			unsafe {
				crate::editor::notify::quercus_editor_edit_subscribe(
					session,
					Some(observer),
					ptr::null_mut(),
					None,
				)
			},
			0
		);
		let instance = failing_instance();
		let instance_id = node_factory::register_instance(instance);
		let (project, node) = {
			let state = unsafe { &*session }.inner.lock().unwrap();
			let mut project = state.project.lock().unwrap();
			let mut core = NodeCore::empty();
			core.add_input(Input::new("gain", ValueType::Float, NodeValue::Float(0.0)));
			let id = project.graph.add_node(
				core,
				Box::new(PluginNode::new(
					PluginInstanceHandle(instance_id),
					"test".into(),
					"test.post-commit-failure".into(),
					"test".into(),
					"test".into(),
				)),
			);
			(state.project.clone(), id)
		};
		assert!(quercus_ofx_plugin::node::bind_ofx_node(project, node));
		let node = node.identity();

		for _ in 0..(quercus_undo::undostack::K_MAX_UNDO_COMMANDS - 1) {
			assert_eq!(folder(session), 0);
		}
		assert_eq!(global::index().unwrap(), 200);
		PLUGIN_CALLBACK_LOCKED.store(false, Ordering::SeqCst);
		assert_eq!(failing_edit(session, node, 1.0), -1);
		assert_eq!(OBSERVER_CALLS.load(Ordering::SeqCst), 200);
		assert!(!PLUGIN_CALLBACK_LOCKED.load(Ordering::SeqCst), "cap edit");

		global::group_begin("open group").unwrap();
		assert_eq!(failing_edit(session, node, 2.0), -1);
		assert_eq!(OBSERVER_CALLS.load(Ordering::SeqCst), 201);
		global::group_end().unwrap();
		assert!(!PLUGIN_CALLBACK_LOCKED.load(Ordering::SeqCst));

		PLUGIN_SESSION.store(ptr::null_mut(), Ordering::SeqCst);
		unsafe { crate::editor::quercus_editor_release(session) };
		node_factory::unregister_instance(instance_id);
		global::clear().unwrap();
	}
}
