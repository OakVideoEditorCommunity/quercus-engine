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

//! Plugin instance: the action-invocation surface.
//!
//! Corresponds to C++ `OlivePluginInstance`. Semantics follow:
//! HS: ofxhImageEffect.cpp `Instance` (action call sequencing and argument-set assembly).

use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::sync::{Arc, Mutex, OnceLock};

use crate::clip::ClipInstance;
use crate::handle::RefBox;
use crate::host::{Plugin, PROP_CUDA_RENDER_ENABLED, PROP_CUDA_STREAM, PROP_GL_ENABLED};
use crate::param::ParamSetInstance;
use crate::property::{PropertySet, Value};
use crate::suites::{
	gl_render, image_effect, interact, message, param, progress, set_current_output, set_gl_ctx,
	set_render_ctx, status, tag, GlCtx, RenderCtx,
};

/// Edit-transaction state for paramEditBegin/End (undo grouping). Corresponds
/// to `edit_depth_`/`edit_command_` in C++
/// oliveplugininstance.cpp: multiple parameter write-backs inside the
/// transaction merge into one multi command, which is redone as a whole and
/// released on editEnd.
#[repr(C)]
pub struct EditTransaction {
	/// Nesting depth (editBegin/End must be paired).
	depth: i32,
	/// The multi command accumulated by the transaction (None = no sub-command yet).
	multi: Option<quercus_undo::undocommand::UndoCommand>,
	/// Number of write-backs inside the transaction (label count).
	param_count: i32,
	/// Label of the first write-back.
	first_label: String,
}

impl EditTransaction {
	/// An empty transaction (no nesting, no accumulated command).
	pub fn new() -> Self {
		Self {
			depth: 0,
			multi: None,
			param_count: 0,
			first_label: String::new(),
		}
	}
}

thread_local! {
	// Only synchronous writes from this instance's save callback are private
	// state. Edits on another thread or another effect still enter undo history.
	static SYNC_STACK: std::cell::RefCell<Vec<*const Instance>> = const { std::cell::RefCell::new(Vec::new()) };
}

struct PrivateDataSync;

impl Drop for PrivateDataSync {
	fn drop(&mut self) {
		SYNC_STACK.with_borrow_mut(|stack| {
			stack.pop();
		});
	}
}

/// Nested lifecycle scopes currently open on an instance.
///
/// Only the outermost scope dispatches the corresponding Begin/End actions.
/// The depths live on the instance rather than in global state so two effects
/// cannot accidentally close each other's action brackets.
#[derive(Default)]
pub struct LifecycleState {
	pub(crate) last_dispatch: Option<String>,
	pub(crate) fallback: Option<String>,
	pub(crate) half_step: bool,
	pub(crate) draft: bool,
	pub(crate) single: Option<crate::host::SingleLease>,
	instance_changed_depth: u32,
	instance_changed_reason: Option<crate::param::ChangeReason>,
	instance_edit_depth: u32,
}

impl LifecycleState {
	/// Creates an empty lifecycle state with no open scopes.
	pub fn new() -> Self {
		Self::default()
	}
}

#[derive(Clone, Copy)]
enum LifecycleScope {
	InstanceChanged,
	InstanceEdit,
}

/// An open lifecycle action bracket.
///
/// Dropping the guard closes the bracket. [`Self::finish`] can be used when the
/// caller needs the End action's error; Drop only logs that error because it
/// cannot return it.
pub struct InstanceActionGuard<'a> {
	instance: &'a Instance,
	scope: LifecycleScope,
	active: bool,
}

impl InstanceActionGuard<'_> {
	/// Closes the scope now and returns any error from the End action.
	pub fn finish(mut self) -> crate::error::Result<()> {
		self.active = false;
		self.instance.end_lifecycle_scope(self.scope)
	}
}

impl Drop for InstanceActionGuard<'_> {
	fn drop(&mut self) {
		if !self.active {
			return;
		}
		if let Err(error) = self.instance.end_lifecycle_scope(self.scope) {
			eprintln!("failed to close OFX lifecycle scope: {error}");
		}
	}
}

#[derive(Clone)]
struct PendingChange {
	param_name: String,
	reason: crate::param::ChangeReason,
	time: f64,
	scale: RenderScale,
}

struct ChangeState {
	dispatching: bool,
	dispatched: usize,
	pending: VecDeque<PendingChange>,
	last_times: HashMap<String, u64>,
}

struct ChangeDrainGuard {
	key: usize,
	active: bool,
}

impl Drop for ChangeDrainGuard {
	fn drop(&mut self) {
		if !self.active {
			return;
		}
		let mut guard = changes().lock().unwrap_or_else(|e| e.into_inner());
		let state = guard.entry(self.key).or_insert_with(ChangeState::new);
		state.dispatching = false;
		state.dispatched = 0;
		state.pending.clear();
	}
}

impl ChangeState {
	fn new() -> Self {
		Self {
			dispatching: false,
			dispatched: 0,
			pending: VecDeque::new(),
			last_times: HashMap::new(),
		}
	}
}

static CHANGES: OnceLock<Mutex<HashMap<usize, ChangeState>>> = OnceLock::new();

fn changes() -> &'static Mutex<HashMap<usize, ChangeState>> {
	CHANGES.get_or_init(|| Mutex::new(HashMap::new()))
}

const MAX_CHANGE_DISPATCHES: usize = 64;

/// A time range (OFX canonical double seconds).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct OfxRangeD {
	/// Start (inclusive).
	pub min: f64,
	/// End (inclusive).
	pub max: f64,
}

/// A rectangle (canonical coordinates, double).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct OfxRectD {
	/// Left.
	pub x1: f64,
	/// Top.
	pub y1: f64,
	/// Right.
	pub x2: f64,
	/// Bottom.
	pub y2: f64,
}

/// Rendering parameters such as pixel aspect and field order (the in_args
/// subset of the render action).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RenderScale {
	/// Render scale on the x axis.
	pub x: f64,
	/// Render scale on the y axis.
	pub y: f64,
}

/// Pixel representation selected for the current render action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RenderMode {
	/// `OfxImagePropData` points to host CPU memory.
	Cpu,
	/// Images are accessed through the OpenGL render suite.
	OpenGl,
	/// OpenCL buffer handles.
	OpenCl,
	/// `OfxImagePropData` points to CUDA device memory.
	Cuda,
}

/// CUDA state owned by one BeginSequenceRender/EndSequenceRender pair.
///
/// Keeping the stream here guarantees that all three render actions use the
/// same stream and that cancellation or instance destruction cannot leave an
/// unbalanced stream behind.
pub struct CudaSequence {
	// OFX frame coordinates. None denotes an unordered sequence.
	order: Option<FrameOrder>,
	mode: RenderMode,
	stream: Option<Arc<crate::host::CudaStream>>,
}

struct FrameOrder {
	next: f64,
	last: f64,
	rate: f64,
	failed: bool,
}

/// A plugin instance. `Arc<RefBox<Instance>>` owns the lifetime (`RefBox` is
/// the facade boundary type, see [`crate::handle`]); the param bridge looks
/// instances up by props address ([`param`]), and node binding
/// goes through the [`crate::node`] identity registry.
///
/// `#[repr(C)]` with props at offset 0 (handle convention, see
/// [`tag`]; during the instance lifetime the effect/param-set
/// handle is `&props`).
#[repr(C)]
pub struct Instance {
	/// Instance-level property set (offset 0, handle convention).
	pub props: PropertySet,
	/// The owning plugin.
	pub plugin: Arc<Plugin>,
	/// Context (kOfxImageEffectContext*).
	pub context: String,
	/// Parameter instance set (instantiated from the describe output after createInstance).
	pub params: ParamSetInstance,
	/// Clip instance set (including "Output"; `Box` keeps the handle addresses stable).
	pub clips: Vec<Box<ClipInstance>>,
	/// Bound quercusnode node identity (written by the param bridge; 0 = unbound).
	pub node_identity: std::sync::atomic::AtomicUsize,
	/// Whether the destroyInstance action has been announced (destruction
	/// idempotence gate; driven by `Drop`; public because host shutdown and
	/// tests both need to set it).
	pub destroyed: std::sync::atomic::AtomicBool,
	/// Time domain of beginSequenceRender (used by the timeline
	/// getTimeBounds; cleared by endSequenceRender).
	pub sequence_range: std::sync::Mutex<Option<OfxRangeD>>,
	/// Inspector and direct-render defaults captured before createInstance.
	pub creation_project: quercus_render::eval::ProjectMetadata,
	/// CUDA stream and ownership state for the current render sequence.
	pub cuda_sequence: std::sync::Mutex<Option<CudaSequence>>,
	/// Progress callback registered by the facade
	/// (`quercusplugin_instance_set_progress_cb`).
	pub progress_cb: std::sync::Mutex<Option<(crate::progress::ProgressFn, usize)>>,
	/// Facade cancellation flag (`quercusplugin_instance_cancel`).
	pub cancel: std::sync::atomic::AtomicBool,
	/// Edit transaction for paramEditBegin/End (undo grouping).
	pub edit: std::sync::Mutex<EditTransaction>,
	/// Nested InstanceChanged/InstanceEdit action scopes.
	pub lifecycle: std::sync::Mutex<LifecycleState>,
	/// Instance-level render serialization (corresponds to C++
	/// `OlivePluginInstance::mutex`; the instance_lock at
	/// pluginrenderer.cpp:1436-1444 — the render path is not thread-safe, so
	/// concurrent renders must exclude each other).
	pub render_lock: std::sync::Mutex<()>,
	/// The associated interact (created by `new_interact`; lives as long as
	/// the instance and is destroyed along with it in `notify_destroy`).
	pub interact: std::sync::Mutex<Option<std::sync::Arc<interact::Interact>>>,
}

/// Instance destruction path: release CUDA sequence state and announce the
/// destroyInstance action, then remove param write-back registrations.
impl Drop for Instance {
	fn drop(&mut self) {
		if !self.destroyed.load(std::sync::atomic::Ordering::Acquire) {
			self.notify_destroy();
		}
		param::unregister_params_of(&self.props as *const _ as usize);
		message::persistent_slot().clear(&self.props as *const _ as usize);
		changes()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.remove(&(&self.props as *const _ as usize));
	}
}

impl RefBox<Instance> {
	/// Reserve the instance's single overlay until it is destroyed. A second
	/// request must never orphan the first interact in the C handle registry.
	pub fn new_interact(self: &Arc<Self>) -> Option<Arc<interact::Interact>> {
		let instance = &self.value;
		let entry = crate::host::overlay_interact_entry(&instance.plugin.descriptor.props)?;
		let _render = instance
			.render_lock
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		let mut slot = instance.interact.lock().unwrap_or_else(|e| e.into_inner());
		if slot.is_some()
			|| instance
				.destroyed
				.load(std::sync::atomic::Ordering::Acquire)
		{
			return None;
		}
		let handle = tag::make(&instance.props as *const PropertySet, tag::INSTANCE);
		let overlay = interact::Interact::new(
			instance.plugin.clone(),
			entry,
			handle,
			Some(Arc::downgrade(self)),
		);
		*slot = Some(overlay.clone());
		Some(overlay)
	}
}

impl Instance {
	/// Whether this plugin declares a viewer overlay.
	pub fn has_overlay(&self) -> bool {
		crate::host::overlay_interact_entry(&self.plugin.descriptor.props).is_some()
	}
	/// Applies one project/composition metadata snapshot to the instance
	/// properties. Called before createInstance when possible and before every
	/// render-time negotiation so shared workers cannot leak another project's
	/// values into the current job.
	pub fn set_project_metadata(&self, metadata: quercus_render::eval::ProjectMetadata) {
		let metadata = metadata.sanitized();
		self.props.define(
			crate::host::PROP_PROJECT_SIZE,
			vec![
				Value::Double(metadata.width),
				Value::Double(metadata.height),
			],
		);
		self.props.define(
			crate::host::PROP_PROJECT_OFFSET,
			vec![
				Value::Double(metadata.offset_x),
				Value::Double(metadata.offset_y),
			],
		);
		self.props.define(
			crate::host::PROP_PROJECT_EXTENT,
			vec![
				Value::Double(metadata.extent_width),
				Value::Double(metadata.extent_height),
			],
		);
		self.props.set_one(
			crate::host::PROP_PROJECT_PAR,
			Value::Double(metadata.pixel_aspect_ratio),
		);
		self.props.set_one(
			crate::host::PROP_EFFECT_DURATION,
			Value::Double(metadata.effect_duration * metadata.frame_rate),
		);
		self.props.set_one(
			crate::host::PROP_FRAME_RATE,
			Value::Double(metadata.frame_rate),
		);
		self.props.define(
			crate::host::PROP_FRAME_RANGE,
			vec![
				Value::Double(0.),
				Value::Double(metadata.effect_duration * metadata.frame_rate),
			],
		);
		self.set_interactive(metadata.interactive);
	}

	/// Updates both the instance property and the render-action interactive
	/// status from the current render kind.
	pub fn set_interactive(&self, interactive: bool) {
		self.props
			.set_one("OfxPropIsInteractive", Value::Int(i32::from(interactive)));
	}

	/// Asks the effect for its time domain before clip negotiation/rendering.
	///
	/// `kOfxStatReplyDefault` or an invalid/missing range falls back to
	/// `[0, EffectDuration]`. A valid returned range replaces the instance's
	/// frame-range property and effect duration.
	pub fn get_time_domain(&self) -> crate::error::Result<OfxRangeD> {
		let default_duration = match self.props.get(crate::host::PROP_EFFECT_DURATION, 0) {
			Some(Value::Double(value)) if value.is_finite() && value > 0.0 => value,
			_ => 1.0,
		};
		// OFX 1.5 limits this action to the General context.
		if self.context != "OfxImageEffectContextGeneral" {
			return Ok(OfxRangeD {
				min: 0.,
				max: default_duration,
			});
		}
		let out = PropertySet::new();
		out.define(
			crate::host::PROP_FRAME_RANGE,
			vec![Value::Double(0.0), Value::Double(default_duration)],
		);
		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let stat = unsafe {
			self.plugin.call_action(
				crate::host::ACTION_GET_TIME_DOMAIN,
				inst_handle,
				None,
				Some(&out),
			)
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			return Err(crate::error::Error::OfxAction {
				action: crate::host::ACTION_GET_TIME_DOMAIN,
				status: stat,
			});
		}
		let range = if stat == status::REPLY_DEFAULT {
			OfxRangeD {
				min: 0.0,
				max: default_duration,
			}
		} else {
			match (
				out.get(crate::host::PROP_FRAME_RANGE, 0),
				out.get(crate::host::PROP_FRAME_RANGE, 1),
			) {
				(Some(Value::Double(min)), Some(Value::Double(max)))
					if min.is_finite()
						&& max.is_finite()
						&& min <= max
						&& (max - min).is_finite() =>
				{
					// Explicit General domains are already in OFX frames.
					// ReplyDefault leaves the job's Output interval intact.
					if let Some(output) = self.clips.iter().find(|clip| clip.name == "Output") {
						output.props.define(
							crate::host::PROP_FRAME_RANGE,
							vec![Value::Double(min), Value::Double(max)],
						);
					}
					OfxRangeD { min, max }
				}
				_ => OfxRangeD {
					min: 0.0,
					max: default_duration,
				},
			}
		};
		self.props.define(
			crate::host::PROP_FRAME_RANGE,
			vec![Value::Double(range.min), Value::Double(range.max)],
		);
		self.props.set_one(
			crate::host::PROP_EFFECT_DURATION,
			Value::Double(range.max - range.min),
		);
		Ok(range)
	}

	fn render_domain(&self) -> OfxRangeD {
		if let (Some(Value::Double(min)), Some(Value::Double(max))) = (
			self.props.get(crate::host::PROP_FRAME_RANGE, 0),
			self.props.get(crate::host::PROP_FRAME_RANGE, 1),
		) {
			return OfxRangeD {
				min: crate::suites::seconds(min),
				max: crate::suites::seconds(max),
			};
		}
		self.sequence_range
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.unwrap_or(OfxRangeD { min: 0., max: 0. })
	}

	// Re-read after CreateInstance and InstanceChanged. Value 2 is a preference.
	pub(crate) fn requires_order(&self) -> bool {
		matches!(
			self.props.get(crate::host::PROP_SEQUENTIAL, 0),
			Some(Value::Int(1))
		)
	}

	pub(crate) fn ordered_sequence(&self) -> bool {
		self.cuda_sequence
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.as_ref()
			.is_some_and(|seq| seq.order.is_some())
	}

	pub(crate) fn check_frame_order(&self, time: f64) -> crate::error::Result<()> {
		let active = self.cuda_sequence.lock().unwrap_or_else(|e| e.into_inner());
		let Some(order) = active.as_ref().and_then(|seq| seq.order.as_ref()) else {
			return if self.requires_order() {
				Err(crate::error::Error::Failed(
					"effect requires an explicit sequential render bracket".into(),
				))
			} else {
				Ok(())
			};
		};
		let frame = crate::suites::frame_time(time);
		if order.failed
			|| !frame.is_finite()
			|| order.rate != crate::suites::frame_time(1.)
			|| (frame - order.next).abs() > 1e-7
			|| frame > order.last + 1e-7
		{
			return Err(crate::error::Error::Failed(format!("expected sequential frame {}, received {frame}. End and restart the sequence to seek or retry a failed action", order.next)));
		}
		Ok(())
	}

	// Called once after dispatch under the instance render lock. A failed action
	// may already have mutated plugin state, so retry requires a fresh bracket.
	pub(crate) fn finish_ordered_frame(&self, success: bool) {
		let mut active = self.cuda_sequence.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(order) = active.as_mut().and_then(|seq| seq.order.as_mut()) {
			order.failed = !success;
			if success {
				order.next += 1.;
			}
		}
	}

	fn ordered_interrupted(&self) -> bool {
		self.cuda_sequence
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.as_ref()
			.and_then(|seq| seq.order.as_ref())
			.is_some_and(|order| {
				order.failed
					|| self.cancel.load(std::sync::atomic::Ordering::Relaxed)
					|| progress::is_cancelled()
			})
	}

	pub(crate) fn sequence_mode(&self) -> Option<RenderMode> {
		self.cuda_sequence
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.as_ref()
			.map(|sequence| sequence.mode)
	}

	pub(crate) fn cuda_sequence_stream(&self) -> Option<Arc<crate::host::CudaStream>> {
		self.cuda_sequence
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.as_ref()
			.and_then(|sequence| sequence.stream.clone())
	}

	pub(crate) fn cuda_sequence_active(&self) -> bool {
		self.cuda_sequence
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.is_some()
	}

	#[cfg(test)]
	fn cuda_stream_for_action(
		&self,
		fallback: Option<*mut std::ffi::c_void>,
	) -> Option<*mut std::ffi::c_void> {
		let sequence = self.cuda_sequence.lock().unwrap_or_else(|e| e.into_inner());
		match sequence.as_ref() {
			Some(sequence) => sequence.stream.as_ref().map(|stream| stream.raw()),
			None => fallback,
		}
	}

	/// Binds a quercusnode node (the Rust side of C++ `set_node_handle`;
	/// called by the facade/tests during assembly). `identity` is the
	/// quercusnode node identity returned by [`crate::node::register_node`]
	/// (the packed value of [`quercus_node::id::NodeId::identity`], resolved
	/// back through [`crate::node::node_from_identity`]); 0 unbinds.
	pub fn bind_node(&self, identity: usize) {
		self.node_identity
			.store(identity, std::sync::atomic::Ordering::Relaxed);
	}

	/// paramEditBegin: enters the edit transaction (nestable; the first entry
	/// resets the transaction state).
	pub fn edit_begin(&self) {
		self.edit_begin_with_label(None);
	}

	/// paramEditBegin with an optional undo-group label from the plugin.
	pub fn edit_begin_with_label(&self, label: Option<&str>) {
		let mut e = self.edit.lock().unwrap_or_else(|e| e.into_inner());
		e.depth += 1;
		if e.depth == 1 {
			e.multi = None;
			e.param_count = 0;
			e.first_label = label
				.filter(|s| !s.is_empty())
				.map(str::to_string)
				.unwrap_or_default();
		}
	}

	/// paramEditEnd: leaves the edit transaction; when the outermost level
	/// ends, the accumulated multi command is pushed to the process-wide undo
	/// stack as a single already-executed history entry.
	pub fn edit_end(&self) {
		let pending = {
			let mut e = self.edit.lock().unwrap_or_else(|e| e.into_inner());
			if e.depth > 0 {
				e.depth -= 1;
			}
			if e.depth == 0 {
				let multi = e.multi.take();
				let label = if e.first_label.is_empty() {
					"Edit Parameters".to_string()
				} else {
					e.first_label.clone()
				};
				e.param_count = 0;
				e.first_label.clear();
				multi.map(|m| (m, label))
			} else {
				None
			}
		};
		if let Some((multi, label)) = pending {
			let _ = quercus_undo::global::push_pre_executed(multi, &label);
		}
	}

	/// Whether an edit transaction is active (the param bridge consults this to
	/// decide whether to pack a write-back into the multi command).
	pub fn in_edit(&self) -> bool {
		self.edit.lock().unwrap_or_else(|e| e.into_inner()).depth > 0
	}

	/// Transaction-aware undo submission (used by the param bridge for
	/// write-backs; corresponds to C++
	/// oliveplugininstance.cpp:390-414 `submit_undo_command`): inside an edit
	/// transaction the command joins the multi (the sub-command is redone
	/// immediately, so the value is visible at once); otherwise the single
	/// command is pushed onto the global undo stack (which executes redo once).
	pub(crate) fn submit_undo_command(
		&self,
		mut cmd: quercus_undo::undocommand::UndoCommand,
		label: &str,
	) {
		if self.syncing_private_data() {
			// Persist the new value without recording a user edit or clearing redo.
			cmd.redo_now();
			return;
		}
		let mut e = self.edit.lock().unwrap_or_else(|e| e.into_inner());
		if e.depth > 0 {
			if e.multi.is_none() {
				e.multi = Some(quercus_undo::undocommand::UndoCommand::multi());
			}
			e.param_count += 1;
			if e.first_label.is_empty() {
				e.first_label = label.to_string();
			}
			cmd.redo_now();
			e.multi
				.as_mut()
				.expect("multi initialized above")
				.multi_add_child(cmd);
		} else {
			drop(e);
			let _ = quercus_undo::global::push(cmd, label);
		}
	}

	/// Whether the effect descriptor opts into non-current input frames.
	pub fn uses_temporal_access(&self) -> bool {
		use crate::descriptor::CLIP_TEMPORAL_ACCESS;
		let flag = self
			.props
			.get(CLIP_TEMPORAL_ACCESS, 0)
			.or_else(|| self.plugin.descriptor.props.get(CLIP_TEMPORAL_ACCESS, 0));
		matches!(flag, Some(Value::Int(1)))
	}

	/// Asks which input frame ranges the effect needs for `time` (in seconds).
	/// Returned ranges use OFX frame units, converted with `frame_rate`.
	pub fn get_frames_needed(
		&self,
		time: f64,
		frame_rate: f64,
	) -> crate::error::Result<Vec<(String, Vec<OfxRangeD>)>> {
		if !time.is_finite() || !frame_rate.is_finite() || frame_rate <= 0.0 {
			return Err(crate::error::Error::Invalid);
		}
		if !self.uses_temporal_access() {
			return Ok(Vec::new());
		}
		let _clock = crate::suites::FrameClock::enter(frame_rate)?;
		let current_frame = time * frame_rate;
		if !current_frame.is_finite() {
			return Err(crate::error::Error::Invalid);
		}
		let in_args = PropertySet::new();
		in_args.set_one(crate::host::PROP_TIME, Value::Double(current_frame));
		let out = PropertySet::new();
		for clip in &self.clips {
			if clip.name == "Output" {
				continue;
			}
			out.define(
				&format!("OfxImageClipPropFrameRange_{}", clip.name),
				vec![Value::Double(current_frame), Value::Double(current_frame)],
			);
		}
		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let stat = unsafe {
			self.plugin.call_action(
				crate::host::ACTION_GET_FRAMES_NEEDED,
				inst_handle,
				Some(&in_args),
				Some(&out),
			)
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			return Err(crate::error::Error::OfxAction {
				action: crate::host::ACTION_GET_FRAMES_NEEDED,
				status: stat,
			});
		}
		if stat == status::REPLY_DEFAULT && self.context == crate::host::RETIMER {
			let sample = crate::suites::param::retimer_sample(
				self.params
					.find("SourceTime")
					.ok_or(crate::error::Error::Invalid)?,
				current_frame,
			)?;
			out.define(
				"OfxImageClipPropFrameRange_Source",
				vec![Value::Double(sample.floor()), Value::Double(sample.ceil())],
			);
		}
		let mut result = Vec::new();
		for clip in &self.clips {
			if clip.name == "Output" {
				continue;
			}
			let name = format!("OfxImageClipPropFrameRange_{}", clip.name);
			let count = out.dimension(&name);
			if count % 2 != 0 {
				return Err(crate::error::Error::Failed(format!(
					"GetFramesNeeded returned an invalid range count for {}",
					clip.name
				)));
			}
			let mut ranges = Vec::with_capacity(count / 2);
			for index in (0..count).step_by(2) {
				let min = match out.get(&name, index) {
					Some(Value::Double(value)) if value.is_finite() => value,
					_ => return Err(crate::error::Error::Invalid),
				};
				let max = match out.get(&name, index + 1) {
					Some(Value::Double(value)) if value.is_finite() && value >= min => value,
					_ => return Err(crate::error::Error::Invalid),
				};
				ranges.push(OfxRangeD { min, max });
			}
			result.push((clip.name.clone(), ranges));
		}
		Ok(result)
	}

	/// getClipPreferences action, returning the negotiation result (the
	/// output clip's components/bit depth/pixel aspect/field and the frame
	/// rate). The negotiation order follows HS: ofxhImageEffect.cpp
	/// `Instance::getClipPreferences` line by line — the historical debugging
	/// hot spot, so the implementation must carry line-number comments.
	///
	/// Negotiation flow (HS: ofxhImageEffect.cpp:1686-1740):
	/// 1. Pre-set clipPrefsStuffs in the out args (frameRate=1, premult,
	///    fieldOrder, continuousSamples, frameVarying, HS:1697-1710);
	/// 2. Pre-set the per-clip "OfxImageClipPropComponents_<name>" etc.
	///    (defaults RGBA/Float/PAR=1, HS:1717-1727);
	/// 3. Call the action (the out args are the negotiation product,
	///    HS:1708-1718);
	/// 4. Feed back: the per-clip components/bit depth/pixel aspect are
	///    written back to the clip instance properties, and the output frame
	///    rate/fielding/premult are recorded on the instance (HS:1721-1740).
	pub fn get_clip_preferences(&self) -> crate::error::Result<ClipPreferences> {
		use crate::host::{
			ACTION_GET_CLIP_PREFERENCES, CLIP_PREF_COMPONENTS, CLIP_PREF_DEPTH, CLIP_PREF_PAR,
			PROP_CONTINUOUS_SAMPLES, PROP_FIELD_ORDER, PROP_FRAME_RATE, PROP_FRAME_VARYING,
			PROP_PREMULT, VALUE_PREMULTIPLIED,
		};
		use crate::property::Value;

		// 1. clipPrefsStuffs (the defaults from HS:1697-1706).
		let out = PropertySet::new();
		// SetableFrameRate is false. Keep the job grid even if the plugin
		// attempts to override the rate in the preferences action.
		let frame_rate = match self.props.get(PROP_FRAME_RATE, 0) {
			Some(Value::Double(d)) => d,
			_ => 24.,
		};
		let par = match self.props.get(crate::host::PROP_PROJECT_PAR, 0) {
			Some(Value::Double(d)) => d,
			_ => 1.,
		};
		out.set_one(PROP_FRAME_RATE, Value::Double(frame_rate));
		out.set_one(
			PROP_PREMULT,
			Value::String(CString::new(VALUE_PREMULTIPLIED).unwrap()),
		);
		out.set_one(PROP_FIELD_ORDER, Value::String(CString::new("").unwrap()));
		let continuous = self
			.clips
			.iter()
			.find(|clip| clip.name == "Output")
			.map(|clip| Value::Int(clip.continuous_default))
			.unwrap_or(Value::Int(0));
		out.set_one(PROP_CONTINUOUS_SAMPLES, continuous);
		out.set_one(PROP_FRAME_VARYING, Value::Int(0));

		let default_depth = depth::preferred(&self.props).ok_or(crate::error::Error::Invalid)?;
		// Keep in-band RGBA when available. Alpha-only inputs need a packed plane.
		for clip in &self.clips {
			let property = crate::descriptor::CLIP_SUPPORTED_COMPONENTS;
			let components = if clip.name != "Output"
				&& clip.props.dimension(property) == 1
				&& matches!(clip.props.get(property,0),Some(Value::String(v)) if v.as_bytes()==b"OfxImageComponentAlpha")
			{
				"OfxImageComponentAlpha"
			} else {
				"OfxImageComponentRGBA"
			};
			out.set_one(
				&crate::host::clip_pref_prop(CLIP_PREF_COMPONENTS, &clip.name),
				Value::String(CString::new(components).unwrap()),
			);
			out.set_one(
				&crate::host::clip_pref_prop(CLIP_PREF_DEPTH, &clip.name),
				Value::String(CString::new(default_depth.to_ofx()).unwrap()),
			);
			out.set_one(
				&crate::host::clip_pref_prop(CLIP_PREF_PAR, &clip.name),
				Value::Double(if clip.name == "Output" {
					par
				} else {
					clip.pixel_aspect()
				}),
			);
		}

		// 3. action.
		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		if std::env::var_os("QUERCUS_OFX_TRACE").is_some() {
			eprintln!(
				"[probe-args] getClipPreferences in_args NULL out {:p}",
				&out
			);
		}
		let stat = unsafe {
			self.plugin
				.call_action(ACTION_GET_CLIP_PREFERENCES, inst_handle, None, Some(&out))
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			return Err(crate::error::Error::Failed(format!(
				"getClipPreferences failed: {stat}"
			)));
		}

		// 4. Feed back (HS:1721-1740: each clip's negotiation result is written
		// back to the instance properties).
		let mut output_components = "OfxImageComponentRGBA".to_string();
		let multiple = [depth::MULTIPLE, depth::LEGACY]
			.iter()
			.any(|name| matches!(self.props.get(name, 0), Some(Value::Int(1))));
		let output_name = crate::host::clip_pref_prop(CLIP_PREF_DEPTH, "Output");
		// Mixed-depth descriptors list the union of clip capabilities. Only
		// a per-clip request tells us which subset the output can accept.
		let output_depth = if multiple {
			depth::clip_request(&self.props, &out, &output_name)?.unwrap_or(default_depth)
		} else {
			depth::requested(&self.props, &out, &output_name, default_depth)?
		};
		let mut output_par = 1.0;
		let premult = out
			.get(PROP_PREMULT, 0)
			.map(|v| match v {
				Value::String(s) => s.to_string_lossy().into_owned(),
				_ => VALUE_PREMULTIPLIED.to_string(),
			})
			.unwrap_or_else(|| VALUE_PREMULTIPLIED.to_string());
		self.props.set_one(
			PROP_PREMULT,
			Value::String(CString::new(premult.clone()).unwrap()),
		);
		for clip in &self.clips {
			let comp_name = crate::host::clip_pref_prop(CLIP_PREF_COMPONENTS, &clip.name);
			let depth_name = crate::host::clip_pref_prop(CLIP_PREF_DEPTH, &clip.name);
			let par_name = crate::host::clip_pref_prop(CLIP_PREF_PAR, &clip.name);
			let comps = out
				.get(&comp_name, 0)
				.map(|v| match v {
					Value::String(s) => s.to_string_lossy().into_owned(),
					_ => "OfxImageComponentRGBA".to_string(),
				})
				.unwrap_or_else(|| "OfxImageComponentRGBA".to_string());
			let depth = if multiple && clip.name != "Output" {
				depth::clip_request(&self.props, &out, &depth_name)?.unwrap_or(default_depth)
			} else {
				output_depth
			};
			let par = out
				.get(&par_name, 0)
				.and_then(|v| match v {
					Value::Double(d) if d.is_finite() && d > 0. => Some(d),
					_ => None,
				})
				.unwrap_or(par);
			clip.props.set_one(
				crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS,
				Value::String(CString::new(comps.clone()).unwrap()),
			);
			clip.props.set_one(
				crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH,
				Value::String(CString::new(depth.to_ofx()).unwrap()),
			);
			clip.props
				.set_one("OfxImagePropPixelAspectRatio", Value::Double(par));
			clip.props.set_one(
				PROP_PREMULT,
				Value::String(CString::new(premult.clone()).unwrap()),
			);
			if clip.name == "Output" {
				output_components = comps;

				output_par = par;
			}
		}

		let continuous = i32::from(matches!(
			out.get(PROP_CONTINUOUS_SAMPLES, 0),
			Some(Value::Int(1))
		));
		if let Some(output) = self.clips.iter().find(|clip| clip.name == "Output") {
			output.set_output_preferences(frame_rate, continuous);
		}
		let field = out
			.get(PROP_FIELD_ORDER, 0)
			.map(|v| match v {
				Value::String(s) => s.to_string_lossy().into_owned(),
				_ => String::new(),
			})
			.unwrap_or_default();

		Ok(ClipPreferences {
			output_components,
			output_bit_depth: output_depth.to_ofx().into(),
			pixel_aspect_ratio: output_par,
			frame_rate,
			field,
		})
	}

	/// getRegionOfDefinition action (HS: ofxhImageEffect.cpp:1087-1130:
	/// in args = time + renderScale; out args = RegionOfDefinition).
	pub fn get_region_of_definition(
		&self,
		time: f64,
		scale: RenderScale,
	) -> crate::error::Result<OfxRectD> {
		use crate::host::{ACTION_GET_ROD, PROP_RENDER_SCALE, PROP_ROD, PROP_TIME};
		use crate::property::Value;

		let _clock = crate::suites::FrameClock::inherit_or_enter(self.creation_project.frame_rate)?;
		let in_args = PropertySet::new();
		in_args.set_one(PROP_TIME, Value::Double(crate::suites::frame_time(time)));
		in_args.define(
			PROP_RENDER_SCALE,
			vec![Value::Double(scale.x), Value::Double(scale.y)],
		);
		Self::add_action_arg_compat_props(&in_args);
		if std::env::var_os("QUERCUS_OFX_TRACE").is_some() {
			eprintln!("[probe-args] getRod in_args {:p}", &in_args);
		}
		// Out args predefinition (HS behaviour: the host builds the property
		// table first; the plugin only writes — its propSet on a missing
		// property fails and is ignored).
		let out = PropertySet::new();
		out.define(
			PROP_ROD,
			vec![
				Value::Double(0.0),
				Value::Double(0.0),
				Value::Double(0.0),
				Value::Double(0.0),
			],
		);

		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let stat = unsafe {
			self.plugin
				.call_action(ACTION_GET_ROD, inst_handle, Some(&in_args), Some(&out))
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			return Err(crate::error::Error::Failed(format!(
				"getRoD failed: {stat}"
			)));
		}
		read_rect(&out, PROP_ROD).ok_or(crate::error::Error::Failed(
			"getRoD produced no output".into(),
		))
	}

	/// `getRegionsOfInterest` action: asks the plugin for the region of
	/// interest each input clip needs.
	///
	/// `time` is the effect time (seconds), `scale` is the render scale (1/1
	/// for the main timeline), and `region` is the output region the host is
	/// currently requesting (pixel coordinates). The host pre-defines
	/// `kOfxImageEffectPropRegionOfInterest_<clip name>` in the out args,
	/// calls the plugin, then reads each clip's RoI in `self.clips` order
	/// (matching the `clips` order); when the plugin does not write a clip's
	/// property, OFX semantics fall back to the whole `region`.
	///
	/// # Errors
	///
	/// Returns [`crate::error::Error::Failed`] when the action returns
	/// anything other than OK/ReplyDefault (for example when the plugin does
	/// not know the action), with the status code in the message.
	pub fn get_regions_of_interest(
		&self,
		time: f64,
		scale: RenderScale,
		region: OfxRectD,
	) -> crate::error::Result<Vec<OfxRectD>> {
		use crate::host::{ACTION_GET_ROI, PROP_RENDER_SCALE, PROP_ROI, PROP_TIME};
		use crate::property::Value;

		let in_args = PropertySet::new();
		in_args.set_one(PROP_TIME, Value::Double(crate::suites::frame_time(time)));
		in_args.define(
			PROP_RENDER_SCALE,
			vec![Value::Double(scale.x), Value::Double(scale.y)],
		);
		Self::add_action_arg_compat_props(&in_args);
		if std::env::var_os("QUERCUS_OFX_TRACE").is_some() {
			eprintln!("[probe-args] getRoi in_args {:p}", &in_args);
		}
		in_args.define(
			PROP_ROI,
			vec![
				Value::Double(region.x1),
				Value::Double(region.y1),
				Value::Double(region.x2),
				Value::Double(region.y2),
			],
		);
		// Out args predefine the per-clip ROI properties (HS's conventional name prefix).
		let out = PropertySet::new();
		for clip in &self.clips {
			let name = format!("OfxImageEffectPropRegionOfInterest_{}", clip.name);
			out.define(
				&name,
				vec![
					Value::Double(region.x1),
					Value::Double(region.y1),
					Value::Double(region.x2),
					Value::Double(region.y2),
				],
			);
		}

		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let stat = unsafe {
			self.plugin
				.call_action(ACTION_GET_ROI, inst_handle, Some(&in_args), Some(&out))
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			return Err(crate::error::Error::Failed(format!(
				"getRoI failed: {stat}"
			)));
		}
		let mut rois = Vec::with_capacity(self.clips.len());
		for clip in &self.clips {
			let name = format!("OfxImageEffectPropRegionOfInterest_{}", clip.name);
			let rect = read_rect(&out, &name)
				// Not set → default to the whole region (OFX semantics: the
				// plugin may skip writing).
				.unwrap_or(region);
			rois.push(rect);
		}
		Ok(rois)
	}

	/// isIdentity action: returns Some((time, input_clip_name)) meaning this
	/// frame. Properties that the OFX 1.4+/Natron frameworks strongly read on
	/// action in-args: when missing they are thrown as PropertyUnknownToHost
	/// → MissingHostFeature (the root cause of purple frames). Every action
	/// in-args carries it.
	fn add_action_arg_compat_props(in_args: &PropertySet) {
		use crate::property::Value;
		// NatronOfxPropNativeOverlays: strongly read by the Natron support
		// library (0 = the host does not support native overlays; the plugin
		// takes its own fallback). OfxImageEffectPropRenderPlanes is not put
		// in in-args: the Natron framework reads it as a **string**, so an
		// existing Int-typed value actually throws PropertyUnknownToHost (only
		// its absence is tolerated) — it belongs to image/clip properties only
		// (the OFX 1.4 semantics live on the clipGetImagePlane side).
		in_args.set_one("NatronOfxPropNativeOverlays", Value::Int(0));
	}

	/// Passes the input clip through directly; None means a real render is
	/// needed.
	///
	/// Follows HS: ofxhImageEffect.cpp:1378-1450: in args = time + scale +
	/// renderWindow + fieldToRender; out args = kOfxPropName (the input clip
	/// name) + kOfxPropTime (the pass-through time, which may be changed).
	pub fn is_identity(&self, time: f64) -> crate::error::Result<Option<(f64, String)>> {
		let project = self.creation_project;
		self.identity_in_window(
			time,
			RenderScale { x: 1., y: 1. },
			OfxRectD {
				x1: 0.,
				y1: 0.,
				x2: project.width / project.pixel_aspect_ratio,
				y2: project.height,
			},
		)
	}

	pub(crate) fn identity_in_window(
		&self,
		time: f64,
		scale: RenderScale,
		window: OfxRectD,
	) -> crate::error::Result<Option<(f64, String)>> {
		use crate::host::{
			ACTION_IS_IDENTITY, PROP_FIELD_TO_RENDER, PROP_RENDER_SCALE, PROP_RENDER_WINDOW,
			PROP_TIME,
		};
		use crate::param::PROP_NAME;
		use crate::property::Value;

		let in_args = PropertySet::new();
		in_args.set_one(PROP_TIME, Value::Double(crate::suites::frame_time(time)));
		in_args.define(
			PROP_RENDER_SCALE,
			vec![Value::Double(scale.x), Value::Double(scale.y)],
		);
		// RenderWindow must be Int x4 (the type the support library's
		// ofxsPropertyValidation enforces on render in-args; pixel coordinates
		// are integral anyway — a Double fails validation as kOfxStatFailed).
		in_args.define(
			PROP_RENDER_WINDOW,
			vec![
				Value::Int(window.x1.round() as i32),
				Value::Int(window.y1.round() as i32),
				Value::Int(window.x2.round() as i32),
				Value::Int(window.y2.round() as i32),
			],
		);
		in_args.set_one(
			PROP_FIELD_TO_RENDER,
			Value::String(CString::new("OfxFieldNone").unwrap()),
		);
		in_args.set_one("NatronOfxPropNativeOverlays", Value::Int(0));
		// Out args predefined: Name (String) + Time (Double).
		let out = PropertySet::new();
		out.set_one(PROP_NAME, Value::String(CString::new("").unwrap()));
		out.set_one(PROP_TIME, Value::Double(crate::suites::frame_time(time)));

		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		if std::env::var_os("QUERCUS_OFX_TRACE").is_some() {
			eprintln!(
				"[ofx] isIdentity in_args {:p} out_args {:p}",
				&in_args, &out
			);
		}
		let stat = unsafe {
			self.plugin
				.call_action(ACTION_IS_IDENTITY, inst_handle, Some(&in_args), Some(&out))
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			// A failed isIdentity is NOT fatal: the C++ plugin renderer
			// never calls this action at all (plugins that error on it —
			// the CImg suite answers MissingHostFeature — simply render
			// normally). Treat any non-OK as "not identity" and let the
			// real render decide.
			if std::env::var_os("QUERCUS_OFX_TRACE").is_some() {
				eprintln!("[ofx] isIdentity stat {stat}: proceeding to render");
			}
			return Ok(None);
		}
		let identity = out.get(PROP_NAME, 0);
		match identity {
			Some(Value::String(s)) if !s.is_empty() => {
				let clip_name = s.to_string_lossy().into_owned();
				let t = out
					.get(PROP_TIME, 0)
					.and_then(|v| match v {
						Value::Double(d) => Some(crate::suites::seconds(d)),
						_ => None,
					})
					.unwrap_or(time);
				Ok(Some((t, clip_name)))
			}
			_ => Ok(None),
		}
	}

	/// Assembles the in args for the render action (shared by CPU/GL/CUDA).
	///
	/// `time` is the effect time (seconds), `scale` is the render scale
	/// (x/y), and `window` is the render window in pixel coordinates
	/// (rounded to `Int×4` — the support library type-checks the render
	/// in-args, and a Double would fail validation); when `gl_enabled` is
	/// `mode` determines `OpenGLEnabled` and `CudaEnabled`. `cuda_stream` is
	/// written only in CUDA mode when it is non-null; the caller has already
	/// negotiated stream support with the current instance.
	///
	/// Fixed flags such as sequentialRender/interactive/draft and the Natron
	/// compatibility property (`NatronOfxPropNativeOverlays=0`) are filled in
	/// too, so [`Instance::render`]/[`Instance::render_gl`] can hand the args
	/// straight to the plugin.
	fn render_in_args(
		&self,
		time: f64,
		scale: RenderScale,
		window: OfxRectD,
		mode: RenderMode,
		cuda_stream: Option<*mut std::ffi::c_void>,
	) -> PropertySet {
		use crate::host::{
			PROP_FIELD_TO_RENDER, PROP_INTERACTIVE_RENDER, PROP_NO_SPATIAL_AWARENESS,
			PROP_RENDER_QUALITY_DRAFT, PROP_RENDER_SCALE, PROP_RENDER_WINDOW,
			PROP_SEQUENTIAL_RENDER, PROP_TIME,
		};
		use crate::property::Value;

		let in_args = PropertySet::new();
		in_args.set_one(PROP_TIME, Value::Double(crate::suites::frame_time(time)));
		in_args.define(
			PROP_RENDER_SCALE,
			vec![Value::Double(scale.x), Value::Double(scale.y)],
		);
		// RenderWindow must be Int x4 (the type the support library's
		// ofxsPropertyValidation enforces on render in-args; pixel coordinates
		// are integral anyway — a Double fails validation as kOfxStatFailed).
		in_args.define(
			PROP_RENDER_WINDOW,
			vec![
				Value::Int(window.x1.round() as i32),
				Value::Int(window.y1.round() as i32),
				Value::Int(window.x2.round() as i32),
				Value::Int(window.y2.round() as i32),
			],
		);
		in_args.set_one(
			PROP_FIELD_TO_RENDER,
			Value::String(CString::new("OfxFieldNone").unwrap()),
		);
		in_args.set_one(
			PROP_SEQUENTIAL_RENDER,
			Value::Int(self.ordered_sequence().into()),
		);
		let interactive = match self.props.get("OfxPropIsInteractive", 0) {
			Some(Value::Int(value)) if value != 0 => 1,
			_ => 0,
		};
		in_args.set_one(PROP_INTERACTIVE_RENDER, Value::Int(interactive));
		let draft = self
			.lifecycle
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.draft;
		in_args.set_one(PROP_RENDER_QUALITY_DRAFT, Value::Int(i32::from(draft)));
		in_args.set_one(PROP_NO_SPATIAL_AWARENESS, Value::Int(0));
		// Natron support library strongly reads NatronOfxPropNativeOverlays
		// (0 = the host does not support native overlays — the plugin takes its
		// own fallback path accordingly).
		in_args.set_one("NatronOfxPropNativeOverlays", Value::Int(0));
		Self::set_render_mode_args(&in_args, mode, cuda_stream);
		in_args
	}

	fn set_render_mode_args(
		in_args: &PropertySet,
		mode: RenderMode,
		cuda_stream: Option<*mut std::ffi::c_void>,
	) {
		// Keep the two enable flags explicit and mutually exclusive for the
		// three image-delivery modes used by this driver. CudaStream has no
		// meaning outside a CUDA action and an absent stream is different
		// from a present null pointer in the OFX contract.
		let (gl_enabled, cuda_enabled) = match mode {
			RenderMode::Cpu | RenderMode::OpenCl => (0, 0),
			RenderMode::OpenGl => (1, 0),
			RenderMode::Cuda => (0, 1),
		};
		let cl = mode == RenderMode::OpenCl;
		in_args.set_one(crate::opencl::ENABLED, Value::Int(cl as i32));
		if cl {
			if let Some(rt) = crate::opencl::runtime() {
				in_args.set_one(crate::opencl::QUEUE, Value::Pointer(rt.queue()));
			}
		}
		in_args.set_one(PROP_GL_ENABLED, Value::Int(gl_enabled));
		in_args.set_one(PROP_CUDA_RENDER_ENABLED, Value::Int(cuda_enabled));
		if mode == RenderMode::Cuda {
			if let Some(stream) = cuda_stream {
				if !stream.is_null() {
					in_args.set_one(PROP_CUDA_STREAM, Value::Pointer(stream));
				}
			}
		}
	}

	/// render action (CPU path). `output` is the output image already
	/// allocated in the negotiated format (Arc: the plugin obtains it via
	/// clipGetImage(Output), and the render driver and the suite each hold a
	/// strong reference); the input clips' images are prepared by the caller
	/// through [`ClipInstance::fetch_image`]. For the GL path see
	/// [`Instance::render_gl`].
	///
	/// The signature was originally `&mut Image`: the output image has to be
	/// shared with the suite as a strong reference (TLS + the LIVE_IMAGES
	/// table), which `&mut` cannot express — hence `Arc<Image>`.
	pub fn render(
		&self,
		time: f64,
		scale: RenderScale,
		window: OfxRectD,
		output: std::sync::Arc<crate::image::Image>,
	) -> crate::error::Result<()> {
		self.render_with_backing(
			time,
			scale,
			window,
			crate::image::ImageBacking::Cpu(output),
			RenderMode::Cpu,
			None,
		)
	}

	pub(crate) fn render_locked(
		&self,
		time: f64,
		scale: RenderScale,
		window: OfxRectD,
		output: std::sync::Arc<crate::image::Image>,
	) -> crate::error::Result<()> {
		self.render_with_backing_locked(
			time,
			scale,
			window,
			crate::image::ImageBacking::Cpu(output),
			RenderMode::Cpu,
			None,
		)
	}

	/// Render with CUDA device pointers in every image returned by
	/// `clipGetImage`. No OpenGL attach/detach actions are sent. An active CUDA
	/// sequence supplies the stream; `cuda_stream` is only a fallback for an
	/// unbracketed render.
	pub fn render_cuda(
		&self,
		time: f64,
		scale: RenderScale,
		window: OfxRectD,
		output: std::sync::Arc<crate::image::CudaImage>,
		cuda_stream: Option<*mut std::ffi::c_void>,
	) -> crate::error::Result<()> {
		self.render_with_backing(
			time,
			scale,
			window,
			crate::image::ImageBacking::Cuda(output),
			RenderMode::Cuda,
			cuda_stream,
		)
	}

	pub(crate) fn render_cuda_locked(
		&self,
		time: f64,
		scale: RenderScale,
		window: OfxRectD,
		output: std::sync::Arc<crate::image::CudaImage>,
		cuda_stream: Option<*mut std::ffi::c_void>,
	) -> crate::error::Result<()> {
		self.render_with_backing_locked(
			time,
			scale,
			window,
			crate::image::ImageBacking::Cuda(output),
			RenderMode::Cuda,
			cuda_stream,
		)
	}

	fn render_with_backing(
		&self,
		time: f64,
		scale: RenderScale,
		window: OfxRectD,
		output: crate::image::ImageBacking,
		mode: RenderMode,
		cuda_stream: Option<*mut std::ffi::c_void>,
	) -> crate::error::Result<()> {
		let _lock = self.render_lock.lock().unwrap_or_else(|e| e.into_inner());
		self.render_with_backing_locked(time, scale, window, output, mode, cuda_stream)
	}

	pub(crate) fn render_with_backing_locked(
		&self,
		time: f64,
		scale: RenderScale,
		window: OfxRectD,
		output: crate::image::ImageBacking,
		mode: RenderMode,
		cuda_stream: Option<*mut std::ffi::c_void>,
	) -> crate::error::Result<()> {
		use crate::host::ACTION_RENDER;

		let mode_mismatch = self.sequence_mode().is_some_and(|active| active != mode);
		let (cuda_stream, _retained_cuda_stream) = if mode == RenderMode::Cuda {
			let sequence = self.cuda_sequence.lock().unwrap_or_else(|e| e.into_inner());
			match sequence.as_ref() {
				Some(sequence) => (
					sequence.stream.as_ref().map(|stream| stream.raw()),
					sequence.stream.clone(),
				),
				None => (cuda_stream, None),
			}
		} else {
			(cuda_stream, None)
		};
		let _cuda_action = if mode == RenderMode::Cuda {
			crate::host::CudaActionContext::optional()?
		} else {
			None
		};
		if mode_mismatch {
			if let Some(context) = &_cuda_action {
				context.synchronize(cuda_stream)?;
			}
			return Err(crate::error::Error::State);
		}
		let unsafe_render_lock = self.plugin.render_unsafe_lock();
		let _unsafe_render_guard = unsafe_render_lock
			.as_ref()
			.map(|lock| lock.lock().unwrap_or_else(|e| e.into_inner()));
		if let Err(error) = self.check_frame_order(time) {
			if let Some(context) = &_cuda_action {
				context.synchronize(cuda_stream)?;
			}
			return Err(error);
		}
		let in_args = self.render_in_args(time, scale, window, mode, cuda_stream);
		if let Some(field) = output.props().get(crate::render_driver::fields::IMAGE, 0) {
			in_args.set_one(crate::host::PROP_FIELD_TO_RENDER, field);
		}

		// facade cancel flag: the render entry short-circuits immediately
		// (inter-frame cancellation in the multi-frame loop).
		if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
			// Output allocation may already have queued a clear on this stream.
			// Finish that work before the caller drops the device backing.
			if let Some(context) = &_cuda_action {
				context.synchronize(cuda_stream)?;
			}
			return Err(crate::error::Error::Failed("cancelled".into()));
		}

		// Render context (TLS): read by timeline/progress/clipGetImage.
		let render_id = crate::suites::next_render_id();
		let range = self.render_domain();
		set_render_ctx(Some(RenderCtx {
			id: render_id,
			time,
			scale,
			range,
			cuda_enabled: mode == RenderMode::Cuda,
			cuda_stream: cuda_stream.map(|stream| stream as usize),
		}));
		set_current_output(Some(output));

		// Progress reporter (facade callback first; with no callback but a UI
		// factory registered by the app, install a silent reporter —
		// progressStart then builds a UI reporter via the factory on demand).
		if let Some((cb, userdata)) = *self.progress_cb.lock().unwrap_or_else(|e| e.into_inner()) {
			progress::set_current(Some(unsafe {
				crate::progress::ProgressReporter::new(cb, userdata as *mut std::ffi::c_void)
			}));
		} else if crate::progress::has_reporter_factory() {
			progress::set_current(Some(crate::progress::ProgressReporter::silent()));
		}

		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let out = PropertySet::new();
		let stat = unsafe {
			self.plugin
				.call_action(ACTION_RENDER, inst_handle, Some(&in_args), Some(&out))
		};

		let sync_result = if mode == RenderMode::OpenCl {
			crate::opencl::runtime()
				.ok_or(crate::error::Error::State)
				.and_then(|rt| rt.finish())
		} else if let Some(context) = &_cuda_action {
			context.synchronize(cuda_stream)
		} else {
			Ok(())
		};
		image_effect::purge_leftovers_for(render_id);
		// Clean up TLS (the render context must disappear once the action returns).
		set_current_output(None);
		set_render_ctx(None);
		let interrupted =
			self.ordered_interrupted() || (mode == RenderMode::OpenCl && progress::is_cancelled());
		progress::set_current(None);
		if interrupted {
			self.finish_ordered_frame(false);
			return Err(crate::error::Error::Failed("render interrupted".into()));
		}
		self.finish_ordered_frame(stat == status::OK && sync_result.is_ok());
		if stat != status::OK {
			return Err(crate::error::Error::OfxAction {
				action: ACTION_RENDER,
				status: stat,
			});
		}
		sync_result?;
		self.backend_completed(mode);
		Ok(())
	}

	/// GL render action (M11 §4; the GL mode of ofxGPURender.h's Render
	/// action). Coexists with [`Instance::render`] (CPU).
	///
	/// The public entry acquires the host GL context after `render_lock`,
	/// matching the render driver's lock order; callers must not hold a
	/// `GlGuard` while invoking it. The internal locked variant instead
	/// requires the caller to hold that context already. `output_texture` is
	/// attached as the renderer's output target (equivalent to C++
	/// `PluginRenderer::attach_output_texture`).
	/// `output_gl_texture` is the real GL texture name the host created for
	/// the output frame (in GL mode clipLoadTexture(Output)'s
	/// OpenGLTextureIndex uses it); None = CPU fallback semantics.
	///
	/// Action sequence: kOfxActionOpenGLContextAttached → render (with
	/// kOfxImageEffectPropOpenGLEnabled=1 in the in args) →
	/// kOfxActionOpenGLContextDetached (ofxGPURender.h:345-371; attach and
	/// detach must be paired). The render result stays on the GL output
	/// texture (the plugin draws straight into the attached target) and the
	/// host reads it back via glReadPixels (done by the render driver, see
	/// [`crate::gl_bridge`]); in GL mode clipGetImage(Output) is unavailable
	/// (per the spec the plugin goes through the OpenGL suite —
	/// ofxGPURender.h "the effect SHOULD access all its images through
	/// the OpenGL suite"). Before render returns, unreleased input GL
	/// textures are given a last-chance cleanup
	/// ([`gl_render::purge_leftovers`]).
	pub fn render_gl(
		&self,
		time: f64,
		scale: RenderScale,
		window: OfxRectD,
		renderer: crate::render::Renderer,
		output_texture: crate::render::Texture,
		output_gl_texture: Option<i32>,
	) -> crate::error::Result<()> {
		let _lock = self.render_lock.lock().unwrap_or_else(|e| e.into_inner());
		// Match the driver's lock order: instance first, then the process-wide
		// GL context. Callers must not hold a `GlGuard` across this public call.
		#[cfg(not(test))]
		let _gl_guard = crate::gl_bridge::acquire()?;
		self.render_gl_locked(
			time,
			scale,
			window,
			renderer,
			output_texture,
			output_gl_texture,
		)
	}

	pub(crate) fn render_gl_locked(
		&self,
		time: f64,
		scale: RenderScale,
		window: OfxRectD,
		renderer: crate::render::Renderer,
		output_texture: crate::render::Texture,
		output_gl_texture: Option<i32>,
	) -> crate::error::Result<()> {
		use crate::host::ACTION_RENDER;

		if self
			.sequence_mode()
			.is_some_and(|active| active != RenderMode::OpenGl)
		{
			return Err(crate::error::Error::State);
		}
		let unsafe_render_lock = self.plugin.render_unsafe_lock();
		let _unsafe_render_guard = unsafe_render_lock
			.as_ref()
			.map(|lock| lock.lock().unwrap_or_else(|e| e.into_inner()));
		self.check_frame_order(time)?;
		let in_args = self.render_in_args(time, scale, window, RenderMode::OpenGl, None);

		if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
			return Err(crate::error::Error::Failed("cancelled".into()));
		}

		let range = self.render_domain();
		set_render_ctx(Some(RenderCtx {
			id: crate::suites::next_render_id(),
			time,
			scale,
			range,
			cuda_enabled: false,
			cuda_stream: None,
		}));
		// GL texture bit-depth negotiation (plugin kOfxOpenGLPropPixelDepth →
		// pipeline F32; the caller already decided on GL via the negotiation
		// gate in the render driver).
		let gl_pixel_depth = gl_render::pick_gl_pixel_depth(&self.plugin.descriptor.props)
			.unwrap_or("OfxBitDepthFloat");
		set_gl_ctx(Some(GlCtx {
			renderer,
			output_texture,
			gl_pixel_depth,
			output_gl_texture,
		}));
		// GL mode has no CPU output image (current_output stays None).

		if let Some((cb, userdata)) = *self.progress_cb.lock().unwrap_or_else(|e| e.into_inner()) {
			progress::set_current(Some(unsafe {
				crate::progress::ProgressReporter::new(cb, userdata as *mut std::ffi::c_void)
			}));
		} else if crate::progress::has_reporter_factory() {
			progress::set_current(Some(crate::progress::ProgressReporter::silent()));
		}

		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let empty = PropertySet::new();
		// attach (continue even on failure — the plugin may ignore it; the spec
		// allows ReplyDefault).
		let stat = unsafe {
			self.plugin.call_action(
				crate::host::ACTION_GL_CONTEXT_ATTACHED,
				inst_handle,
				Some(&empty),
				Some(&empty),
			)
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			set_gl_ctx(None);
			set_render_ctx(None);
			progress::set_current(None);
			return Err(crate::error::Error::OfxAction {
				action: crate::host::ACTION_GL_CONTEXT_ATTACHED,
				status: stat,
			});
		}

		let out = PropertySet::new();
		let stat = unsafe {
			self.plugin
				.call_action(ACTION_RENDER, inst_handle, Some(&in_args), Some(&out))
		};

		// detach (must be paired with attach; ofxGPURender.h:345-346).
		unsafe {
			self.plugin.call_action(
				crate::host::ACTION_GL_CONTEXT_DETACHED,
				inst_handle,
				Some(&empty),
				Some(&empty),
			)
		};

		// Safety net: input textures the plugin forgot to clipFreeTexture are
		// released here.
		gl_render::purge_leftovers();
		set_gl_ctx(None);
		set_render_ctx(None);
		let interrupted = self.ordered_interrupted();
		progress::set_current(None);
		if interrupted {
			self.finish_ordered_frame(false);
			return Err(crate::error::Error::Failed(
				"ordered render interrupted".into(),
			));
		}
		self.finish_ordered_frame(stat == status::OK);
		if stat != status::OK {
			return Err(crate::error::Error::OfxAction {
				action: ACTION_RENDER,
				status: stat,
			});
		}
		self.backend_completed(RenderMode::OpenGl);
		Ok(())
	}

	/// GetOutputColourspace action (M11 §4; ofxColour.h:243-283): the host
	/// gives the plugin a list of preferred colour spaces and the plugin
	/// writes back the colour space of the output clip (which may be an
	/// "OfxColourspace_<clip>" cross-reference).
	///
	/// Returns the resolved output colour space: a cross-reference resolves
	/// to the referenced clip's actual colour space (the cross-clip reference
	/// convention of ofxColour.h:142-141); REPLY_DEFAULT → the first input
	/// clip's colour space (ofxColour.h:278-279). The caller (render driver)
	/// then writes the result back to the output clip
	/// ([`Instance::set_output_colourspace`]).
	pub fn get_output_colourspace(&self, preferred: &[String]) -> crate::error::Result<String> {
		use crate::host::{
			ACTION_GET_OUTPUT_COLOURSPACE, PROP_CLIP_COLOURSPACE, PROP_CLIP_PREFERRED_COLOURSPACES,
		};
		use crate::property::Value;

		let in_args = PropertySet::new();
		let values: Vec<Value> = preferred
			.iter()
			.map(|s| Value::String(CString::new(s.as_str()).unwrap()))
			.collect();
		in_args.define(PROP_CLIP_PREFERRED_COLOURSPACES, values);
		let out = PropertySet::new();
		out.set_one(
			PROP_CLIP_COLOURSPACE,
			Value::String(CString::new("").unwrap()),
		);

		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let stat = unsafe {
			self.plugin.call_action(
				ACTION_GET_OUTPUT_COLOURSPACE,
				inst_handle,
				Some(&in_args),
				Some(&out),
			)
		};
		if stat == status::OK {
			let value = out
				.get(PROP_CLIP_COLOURSPACE, 0)
				.map(|v| match v {
					Value::String(s) => s.to_string_lossy().into_owned(),
					_ => String::new(),
				})
				.unwrap_or_default();
			if value.is_empty() {
				return Err(crate::error::Error::Failed(
					"GetOutputColourspace did not write back a colour space".into(),
				));
			}
			Ok(self.resolve_colourspace(value))
		} else if stat == status::REPLY_DEFAULT {
			// The plugin does not implement it → use the first input clip's
			// colour space (spec default).
			let first_input = self
				.clips
				.iter()
				.find(|c| c.name != "Output")
				.map(|c| {
					c.props
						.get(PROP_CLIP_COLOURSPACE, 0)
						.map(|v| match v {
							Value::String(s) => s.to_string_lossy().into_owned(),
							_ => String::new(),
						})
						.unwrap_or_default()
				})
				.unwrap_or_default();
			Ok(first_input)
		} else {
			Err(crate::error::Error::Failed(format!(
				"GetOutputColourspace failed: {stat}"
			)))
		}
	}

	/// Writes the output clip's colour space back (the landing point after
	/// GetOutputColourspace; ofxColour.h:262-264 "the host must set
	/// kOfxImageClipPropColourspace on the instance's output clip to the
	/// value from outArgs").
	pub fn set_output_colourspace(&self, colourspace: &str) {
		use crate::property::Value;
		if let Some(output) = self.clips.iter().find(|c| c.name == "Output") {
			output.props.set_one(
				crate::host::PROP_CLIP_COLOURSPACE,
				Value::String(CString::new(colourspace).unwrap()),
			);
		}
	}

	/// Resolves an `OfxColourspace_<clip>` cross-reference to the referenced
	/// clip's actual colour space.
	///
	/// If `value` starts with that prefix, the clip is looked up by name in
	/// `self.clips` and its `OfxImageEffectPropColourspace` property is
	/// returned as a string; when the clip does not exist or the property is
	/// not a string, `value` is returned unchanged. A non-cross-reference is
	/// returned unchanged as well. The consumer is the clip preferences
	/// negotiation path that lands the plugin-declared colour space on a
	/// concrete clip.
	pub fn resolve_colourspace(&self, value: String) -> String {
		const PREFIX: &str = "OfxColourspace_";
		if let Some(clip_name) = value.strip_prefix(PREFIX) {
			self.clips
				.iter()
				.find(|c| c.name == clip_name)
				.map(|c| {
					c.props
						.get(crate::host::PROP_CLIP_COLOURSPACE, 0)
						.map(|v| match v {
							crate::property::Value::String(s) => s.to_string_lossy().into_owned(),
							_ => value.clone(),
						})
						.unwrap_or(value.clone())
				})
				.unwrap_or(value)
		} else {
			value
		}
	}

	/// begin/endSequenceRender pair (the opening/closing brackets of a frame
	/// sequence render; in args per HS: ofxhImageEffect.cpp:473-513:
	/// frameRange + frameStep + renderScale + sequentialRenderStatus). The
	/// GL-mode variant [`Instance::begin_sequence_render_gl`] additionally
	/// carries kOfxImageEffectPropOpenGLEnabled (ofxGPURender.h:117).
	pub fn begin_sequence_render(&self, range: OfxRangeD) -> crate::error::Result<()> {
		self.begin_sequence_inner(range, RenderMode::Cpu, None)
	}

	/// `beginSequenceRender` in GL mode.
	///
	/// Same as [`Instance::begin_sequence_render`], except that the in args
	/// additionally carry `kOfxImageEffectPropOpenGLEnabled=1`
	/// (ofxGPURender.h:117) for pairing around the GL render path. `range`
	/// is the `[min, max]` frame range of this sequence render.
	///
	/// # Errors
	///
	/// Returns [`crate::error::Error::OfxAction`] when the plugin returns a
	/// status other than OK.
	pub fn begin_sequence_render_gl(&self, range: OfxRangeD) -> crate::error::Result<()> {
		self.begin_sequence_inner(range, RenderMode::OpenGl, None)
	}

	/// `beginSequenceRender` in CUDA mode.
	///
	/// Same as [`Instance::begin_sequence_render`], except that the in args
	/// additionally carry `kOfxImageEffectPropCudaEnabled=1`
	/// for pairing around the CUDA render path. `range`
	/// is the `[min, max]` frame range of this sequence render.
	/// The sequence retains `cuda_stream` until the matching end action or
	/// instance destruction. A failed begin releases it and clears the range.
	///
	/// # Errors
	///
	/// Returns [`crate::error::Error::OfxAction`] when the plugin returns a
	/// status other than OK.
	#[cfg(test)]
	pub(crate) fn begin_sequence_render_cuda(
		&self,
		range: OfxRangeD,
		cuda_stream: Option<Arc<crate::host::CudaStream>>,
	) -> crate::error::Result<()> {
		self.begin_sequence_inner(range, RenderMode::Cuda, cuda_stream)
	}

	/// Common implementation of `beginSequenceRender` (shared by CPU/GL).
	///
	/// First assembles the in args from `range` and records the range in
	/// `sequence_range` (for pairing with
	/// [`Instance::end_sequence_render`]), then sends the begin action to the
	/// plugin.
	///
	/// # Errors
	///
	/// Returns [`crate::error::Error::OfxAction`] when the plugin returns a
	/// status other than OK; `sequence_range` has already been written at
	/// that point, so the caller should still invoke the matching end to
	/// clean up.
	fn begin_sequence_inner(
		&self,
		range: OfxRangeD,
		mode: RenderMode,
		cuda_stream: Option<Arc<crate::host::CudaStream>>,
	) -> crate::error::Result<()> {
		let _lock = self.render_lock.lock().unwrap_or_else(|e| e.into_inner());
		self.begin_sequence_inner_locked(range, mode, cuda_stream)
	}

	pub(crate) fn begin_sequence_inner_locked(
		&self,
		range: OfxRangeD,
		mode: RenderMode,
		cuda_stream: Option<Arc<crate::host::CudaStream>>,
	) -> crate::error::Result<()> {
		use crate::host::ACTION_BEGIN_SEQUENCE;

		if self.cuda_sequence_active() {
			return Err(crate::error::Error::State);
		}
		let _cuda_action = if mode == RenderMode::Cuda {
			crate::host::CudaActionContext::optional()?
		} else {
			None
		};
		let raw_stream = cuda_stream.as_ref().map(|stream| stream.raw());
		let order = self.requires_order().then(|| FrameOrder {
			next: crate::suites::frame_time(range.min),
			last: crate::suites::frame_time(range.max),
			rate: crate::suites::frame_time(1.),
			failed: false,
		});
		if order.as_ref().is_some_and(|o| {
			!o.next.is_finite() || !o.last.is_finite() || o.last < o.next || o.next + 1. == o.next
		}) {
			return Err(crate::error::Error::Invalid);
		}
		let in_args = Self::sequence_in_args(range, mode, raw_stream);
		self.sequence_request_flags(&in_args);
		in_args.set_one(
			crate::host::PROP_SEQUENTIAL_RENDER,
			Value::Int(order.is_some().into()),
		);
		self.sequence_range
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.replace(range);

		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let out = PropertySet::new();
		let stat = unsafe {
			self.plugin.call_action(
				ACTION_BEGIN_SEQUENCE,
				inst_handle,
				Some(&in_args),
				Some(&out),
			)
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			self.sequence_range
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.take();
			return Err(crate::error::Error::OfxAction {
				action: ACTION_BEGIN_SEQUENCE,
				status: stat,
			});
		}
		*self.cuda_sequence.lock().unwrap_or_else(|e| e.into_inner()) = Some(CudaSequence {
			order,
			mode,
			stream: cuda_stream,
		});
		Ok(())
	}

	fn sequence_request_flags(&self, args: &PropertySet) {
		let flag = self
			.props
			.get("OfxPropIsInteractive", 0)
			.unwrap_or(Value::Int(0));
		args.set_one("OfxPropIsInteractive", flag.clone());
		args.set_one(crate::host::PROP_INTERACTIVE_RENDER, flag);
		args.set_one(
			crate::host::PROP_RENDER_QUALITY_DRAFT,
			Value::Int(i32::from(
				self.lifecycle
					.lock()
					.unwrap_or_else(|e| e.into_inner())
					.draft,
			)),
		);
		if self
			.lifecycle
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.half_step
		{
			args.set_one(crate::host::PROP_FRAME_STEP, Value::Double(0.5));
		}
	}
	/// Assembles the in args shared by begin/endSequenceRender.
	///
	/// `range` is the `[min, max]` frame range of the sequence render
	/// (written to `kOfxImageEffectPropFrameRange`, Double×2); when
	/// `mode` determines the OpenGL/CUDA enable flags and optional stream.
	/// frameStep is fixed at 1.0, renderScale at 1/1 and the bracket supplies the order flag.
	fn sequence_in_args(
		range: OfxRangeD,
		mode: RenderMode,
		cuda_stream: Option<*mut std::ffi::c_void>,
	) -> PropertySet {
		use crate::host::{
			PROP_FRAME_RANGE, PROP_FRAME_STEP, PROP_RENDER_SCALE, PROP_SEQUENTIAL_RENDER,
		};
		use crate::property::Value;

		let in_args = PropertySet::new();
		in_args.define(
			PROP_FRAME_RANGE,
			vec![
				Value::Double(crate::suites::frame_time(range.min)),
				Value::Double(crate::suites::frame_time(range.max)),
			],
		);
		in_args.set_one(PROP_FRAME_STEP, Value::Double(1.0));
		let scale = crate::render_driver::graph_scale();
		in_args.define(
			PROP_RENDER_SCALE,
			vec![Value::Double(scale.x), Value::Double(scale.y)],
		);
		in_args.set_one(PROP_SEQUENTIAL_RENDER, Value::Int(0));
		Self::set_render_mode_args(&in_args, mode, cuda_stream);
		in_args
	}

	/// Ends the sequence-render bracket opened by
	/// [`Instance::begin_sequence_render`] (CPU path).
	///
	/// `range` should be the same as at begin time and is used to assemble
	/// the end in args; whatever the plugin returns, the recorded
	/// `sequence_range` is cleared.
	///
	/// # Errors
	///
	/// Returns [`crate::error::Error::OfxAction`] when the plugin returns a
	/// status other than OK.
	pub fn end_sequence_render(&self, range: OfxRangeD) -> crate::error::Result<()> {
		self.end_sequence_inner(range, RenderMode::Cpu)
	}

	/// `endSequenceRender` in GL mode.
	///
	/// Same as [`Instance::end_sequence_render`], except that the in args
	/// additionally carry `kOfxImageEffectPropOpenGLEnabled=1`
	/// (ofxGPURender.h:117); `range` should match the GL begin.
	///
	/// # Errors
	///
	/// Returns [`crate::error::Error::OfxAction`] when the plugin returns a
	/// status other than OK.
	pub fn end_sequence_render_gl(&self, range: OfxRangeD) -> crate::error::Result<()> {
		self.end_sequence_inner(range, RenderMode::OpenGl)
	}

	/// `endSequenceRender` in CUDA mode.
	///
	/// Same as [`Instance::end_sequence_render`], except that the in args
	/// additionally carry `kOfxImageEffectPropCudaEnabled=1`;
	/// `range` and the retained stream should match the CUDA begin.
	///
	/// # Errors
	///
	/// Returns [`crate::error::Error::OfxAction`] when the plugin returns a
	/// status other than OK.
	#[cfg(test)]
	pub(crate) fn end_sequence_render_cuda(&self, range: OfxRangeD) -> crate::error::Result<()> {
		self.end_sequence_inner(range, RenderMode::Cuda)
	}

	/// Common implementation of `endSequenceRender` (shared by CPU/GL).
	///
	/// Assembles the in args from `range` and sends the end action, then
	/// clears the recorded `sequence_range` unconditionally so the next begin
	/// cannot misjudge the pairing.
	///
	/// # Errors
	///
	/// Returns [`crate::error::Error::OfxAction`] when the plugin returns a
	/// status other than OK.
	fn end_sequence_inner(&self, range: OfxRangeD, mode: RenderMode) -> crate::error::Result<()> {
		let _lock = self.render_lock.lock().unwrap_or_else(|e| e.into_inner());
		self.end_sequence_inner_locked(range, mode)
	}

	pub(crate) fn end_sequence_inner_locked(
		&self,
		range: OfxRangeD,
		mode: RenderMode,
	) -> crate::error::Result<()> {
		use crate::host::ACTION_END_SEQUENCE;

		if self.sequence_mode() != Some(mode) {
			return Err(crate::error::Error::State);
		}
		let sequence = self.cuda_sequence.lock().unwrap_or_else(|e| e.into_inner());
		let sequence_ref = sequence.as_ref().expect("active sequence mode was checked");
		let retained_stream = sequence_ref.stream.clone();
		let cuda_stream = retained_stream.as_ref().map(|stream| stream.raw());
		drop(sequence);
		let _cuda_action = if mode == RenderMode::Cuda {
			crate::host::CudaActionContext::optional()?
		} else {
			None
		};
		let in_args = Self::sequence_in_args(range, mode, cuda_stream);
		self.sequence_request_flags(&in_args);
		in_args.set_one(
			crate::host::PROP_SEQUENTIAL_RENDER,
			Value::Int(self.ordered_sequence().into()),
		);

		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let out = PropertySet::new();
		let stat = unsafe {
			self.plugin
				.call_action(ACTION_END_SEQUENCE, inst_handle, Some(&in_args), Some(&out))
		};
		self.cuda_sequence
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.take();
		self.sequence_range
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.take();
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			return Err(crate::error::Error::OfxAction {
				action: ACTION_END_SEQUENCE,
				status: stat,
			});
		}
		Ok(())
	}

	/// Dispatches an instance-level action without holding any instance state
	/// lock. Destroyed instances and unloaded plug-ins fail closed before the
	/// plug-in entry point can be touched.
	pub(crate) fn dispatch_lifecycle_action(
		&self,
		action: &'static str,
		in_args: Option<&PropertySet>,
	) -> crate::error::Result<()> {
		if self.destroyed.load(std::sync::atomic::Ordering::Acquire)
			|| self
				.plugin
				.unloaded
				.load(std::sync::atomic::Ordering::Acquire)
		{
			return Err(crate::error::Error::State);
		}
		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let stat = unsafe { self.plugin.call_action(action, inst_handle, in_args, None) };
		if stat == status::OK || stat == status::REPLY_DEFAULT {
			Ok(())
		} else {
			Err(crate::error::Error::OfxAction {
				action,
				status: stat,
			})
		}
	}

	/// Asks the plug-in to release reconstructible per-instance caches.
	///
	/// Cache eviction policy is owned by the caller; this method only provides
	/// the guarded OFX action dispatch.
	pub fn purge_caches(&self) -> crate::error::Result<()> {
		self.dispatch_lifecycle_action(crate::host::ACTION_PURGE_CACHES, None)
	}

	/// Asks the plug-in to synchronize private state into its parameter set.
	///
	/// Project traversal and the actual serialization trigger are implemented by
	/// the save-path integration; this method is the single action entry point.
	pub fn sync_private_data(&self) -> crate::error::Result<()> {
		if self.syncing_private_data() {
			return Err(crate::error::Error::State);
		}
		SYNC_STACK.with_borrow_mut(|stack| stack.push(self));
		let _sync = PrivateDataSync;
		self.dispatch_lifecycle_action(crate::host::ACTION_SYNC_PRIVATE_DATA, None)
	}

	fn syncing_private_data(&self) -> bool {
		SYNC_STACK.with_borrow(|stack| stack.contains(&(self as *const Self)))
	}

	/// Opens a potentially nested InstanceChanged scope.
	///
	/// Only the outermost scope sends Begin/EndInstanceChanged. `reason` is
	/// carried by both outer actions as required by ofxCore.h. Dropping the
	/// returned guard closes the scope.
	pub fn instance_changed_scope(
		&self,
		reason: crate::param::ChangeReason,
	) -> crate::error::Result<InstanceActionGuard<'_>> {
		let dispatch = {
			let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
			if state.instance_changed_depth == u32::MAX {
				return Err(crate::error::Error::State);
			}
			state.instance_changed_depth += 1;
			if state.instance_changed_depth == 1 {
				state.instance_changed_reason = Some(reason);
				true
			} else {
				false
			}
		};
		if dispatch {
			let in_args = PropertySet::new();
			in_args.set_one(
				crate::host::PROP_CHANGE_REASON,
				Value::String(CString::new(change_reason_name(reason)).unwrap()),
			);
			if let Err(error) = self.dispatch_lifecycle_action(
				crate::host::ACTION_BEGIN_INSTANCE_CHANGED,
				Some(&in_args),
			) {
				let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
				state.instance_changed_depth = 0;
				state.instance_changed_reason = None;
				return Err(error);
			}
		}
		Ok(InstanceActionGuard {
			instance: self,
			scope: LifecycleScope::InstanceChanged,
			active: true,
		})
	}

	/// Opens a potentially nested interactive InstanceEdit scope.
	///
	/// The first editor sends BeginInstanceEdit and the last guard sends
	/// EndInstanceEdit, matching the multiple-editor semantics in ofxCore.h.
	pub fn instance_edit_scope(&self) -> crate::error::Result<InstanceActionGuard<'_>> {
		self.begin_instance_edit()?;
		Ok(InstanceActionGuard {
			instance: self,
			scope: LifecycleScope::InstanceEdit,
			active: true,
		})
	}

	/// Marks one interactive editor as open on this instance.
	///
	/// Every call must be paired with [`Self::end_instance_edit`]. Only the first
	/// editor sends the OFX BeginInstanceEdit action.
	pub fn begin_instance_edit(&self) -> crate::error::Result<()> {
		let dispatch = {
			let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
			if state.instance_edit_depth == u32::MAX {
				return Err(crate::error::Error::State);
			}
			state.instance_edit_depth += 1;
			state.instance_edit_depth == 1
		};
		if dispatch {
			if let Err(error) =
				self.dispatch_lifecycle_action(crate::host::ACTION_BEGIN_INSTANCE_EDIT, None)
			{
				self.lifecycle
					.lock()
					.unwrap_or_else(|e| e.into_inner())
					.instance_edit_depth = 0;
				return Err(error);
			}
		}
		Ok(())
	}

	/// Marks one interactive editor as closed on this instance.
	///
	/// Closing the last editor sends EndInstanceEdit. Calling this without a
	/// matching [`Self::begin_instance_edit`] returns [`crate::error::Error::State`].
	pub fn end_instance_edit(&self) -> crate::error::Result<()> {
		self.end_lifecycle_scope(LifecycleScope::InstanceEdit)
	}

	fn end_lifecycle_scope(&self, scope: LifecycleScope) -> crate::error::Result<()> {
		match scope {
			LifecycleScope::InstanceChanged => {
				let reason = {
					let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
					match state.instance_changed_depth {
						0 => return Err(crate::error::Error::State),
						1 => {
							state.instance_changed_depth = 0;
							state.instance_changed_reason.take()
						}
						_ => {
							state.instance_changed_depth -= 1;
							return Ok(());
						}
					}
				};
				let reason = reason.ok_or(crate::error::Error::State)?;
				let in_args = PropertySet::new();
				in_args.set_one(
					crate::host::PROP_CHANGE_REASON,
					Value::String(CString::new(change_reason_name(reason)).unwrap()),
				);
				self.dispatch_lifecycle_action(
					crate::host::ACTION_END_INSTANCE_CHANGED,
					Some(&in_args),
				)
			}
			LifecycleScope::InstanceEdit => {
				let dispatch = {
					let mut state = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
					match state.instance_edit_depth {
						0 => return Err(crate::error::Error::State),
						1 => {
							state.instance_edit_depth = 0;
							true
						}
						_ => {
							state.instance_edit_depth -= 1;
							false
						}
					}
				};
				if dispatch {
					self.dispatch_lifecycle_action(crate::host::ACTION_END_INSTANCE_EDIT, None)
				} else {
					Ok(())
				}
			}
		}
	}

	/// Queue an instanceChanged action and drain nested edits without recursion.
	pub fn instance_changed(
		&self,
		param_name: &str,
		reason: crate::param::ChangeReason,
		time: f64,
		scale: RenderScale,
	) -> crate::error::Result<()> {
		if self.syncing_private_data() {
			return Ok(());
		}
		let key = &self.props as *const _ as usize;
		let event = PendingChange {
			param_name: param_name.to_string(),
			reason,
			time,
			scale,
		};
		{
			let mut guard = changes().lock().unwrap_or_else(|e| e.into_inner());
			let state = guard.entry(key).or_insert_with(ChangeState::new);
			if state.dispatching {
				if state.dispatched >= MAX_CHANGE_DISPATCHES {
					return Err(crate::error::Error::Failed(
						"instanceChanged reentrancy limit reached".into(),
					));
				}
				if let Some(pending) = state.pending.iter_mut().find(|pending| {
					pending.param_name == event.param_name && pending.reason == event.reason
				}) {
					*pending = event;
				} else {
					state.pending.push_back(event);
				}
				return Ok(());
			}
			state.dispatching = true;
			state.dispatched = 0;
			state.pending.push_back(event);
		}

		self.drain_changes(key)
	}

	fn drain_changes(&self, key: usize) -> crate::error::Result<()> {
		let mut drain_guard = ChangeDrainGuard { key, active: true };
		loop {
			let event = {
				let mut guard = changes().lock().unwrap_or_else(|e| e.into_inner());
				let state = guard.entry(key).or_insert_with(ChangeState::new);
				match state.pending.pop_front() {
					Some(event) => event,
					None => {
						state.dispatching = false;
						state.dispatched = 0;
						drain_guard.active = false;
						return Ok(());
					}
				}
			};
			let scope = self.instance_changed_scope(event.reason)?;
			self.dispatch_instance_changed(
				&event.param_name,
				event.reason,
				event.time,
				event.scale,
			)?;
			scope.finish()?;
			let mut guard = changes().lock().unwrap_or_else(|e| e.into_inner());
			let state = guard.entry(key).or_insert_with(ChangeState::new);
			state.dispatched += 1;
			if state.dispatched >= MAX_CHANGE_DISPATCHES && !state.pending.is_empty() {
				return Err(crate::error::Error::Failed(
					"instanceChanged reentrancy limit reached".into(),
				));
			}
		}
	}

	/// Notify a time change once for each distinct parameter and node time.
	pub fn time_changed(
		&self,
		param_name: &str,
		time: f64,
		scale: RenderScale,
	) -> crate::error::Result<()> {
		let key = &self.props as *const _ as usize;
		let time_bits = time.to_bits();
		{
			let mut guard = changes().lock().unwrap_or_else(|e| e.into_inner());
			let state = guard.entry(key).or_insert_with(ChangeState::new);
			if state.last_times.get(param_name) == Some(&time_bits) {
				return Ok(());
			}
			state.last_times.insert(param_name.to_string(), time_bits);
		}
		if let Err(error) = self.instance_changed(
			param_name,
			crate::param::ChangeReason::TimeChanged,
			time,
			scale,
		) {
			let mut guard = changes().lock().unwrap_or_else(|e| e.into_inner());
			let state = guard.entry(key).or_insert_with(ChangeState::new);
			if state.last_times.get(param_name) == Some(&time_bits) {
				state.last_times.remove(param_name);
			}
			return Err(error);
		}
		Ok(())
	}

	fn dispatch_instance_changed(
		&self,
		param_name: &str,
		reason: crate::param::ChangeReason,
		time: f64,
		scale: RenderScale,
	) -> crate::error::Result<()> {
		use crate::host::{
			ACTION_INSTANCE_CHANGED, PROP_CHANGE_REASON, PROP_RENDER_SCALE, PROP_TIME,
		};
		use crate::property::Value;

		let _clock = crate::suites::FrameClock::inherit_or_enter(self.creation_project.frame_rate)?;
		let in_args = PropertySet::new();
		let param_name = CString::new(param_name).map_err(|_| crate::error::Error::Invalid)?;
		in_args.set_one(
			crate::param::PROP_TYPE,
			Value::String(CString::new(crate::param::TYPE_PARAMETER).unwrap()),
		);
		in_args.set_one(crate::param::PROP_NAME, Value::String(param_name));
		in_args.set_one(
			PROP_CHANGE_REASON,
			Value::String(CString::new(change_reason_name(reason)).unwrap()),
		);
		in_args.set_one(PROP_TIME, Value::Double(crate::suites::frame_time(time)));
		in_args.define(
			PROP_RENDER_SCALE,
			vec![Value::Double(scale.x), Value::Double(scale.y)],
		);

		self.dispatch_lifecycle_action(ACTION_INSTANCE_CHANGED, Some(&in_args))
	}

	/// Returns the already-created interact (the UI-event host in the main
	/// process).
	///
	/// Registered by [`RefBox::new_interact`] after a successful creation;
	/// returns `None` when it has not been created yet, creation failed, or
	/// it has already been taken by [`Instance::notify_destroy`]. The
	/// returned `Arc` clone can be held safely by the caller.
	pub fn interact(&self) -> Option<std::sync::Arc<interact::Interact>> {
		self.interact
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.clone()
	}

	/// describe_interact (task contract): sends `kOfxActionDescribe`
	/// (kOfxActionDescribeInteract) to the already-created interact. Not
	/// created → kOfxStatErrBadHandle.
	pub fn describe_interact(&self) -> i32 {
		match self.interact() {
			Some(i) => i.describe(),
			None => status::ERR_BAD_HANDLE,
		}
	}

	/// Destruction (the destroyInstance action). Teardown is driven by
	/// `Arc<RefBox<Instance>>` reaching zero; this only announces the
	/// action, idempotently (the `destroyed` gate in [`Instance::drop`]
	/// guarantees a single send). CUDA sequence state is released while
	/// holding the render lock, before any plugin destroy action is sent.
	pub(crate) fn notify_destroy(&self) {
		let _render = self.render_lock.lock().unwrap_or_else(|e| e.into_inner());
		self.notify_destroy_locked();
	}

	fn notify_destroy_locked(&self) {
		use crate::host::ACTION_DESTROY_INSTANCE;
		self.cuda_sequence
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.take();
		let inst_handle = tag::make(&self.props as *const PropertySet, tag::INSTANCE);
		let empty = PropertySet::new();
		// The interact shares the instance lifecycle: destroy the interact before
		// the instance (ofxInteract.h requires as \pre for
		// kOfxActionDestroyInstanceInteract that the instance members are not
		// yet destroyed).
		for p in &self.params.params {
			let control = p.control.lock().unwrap_or_else(|e| e.into_inner()).take();
			if let Some(control) = control {
				control.destroy_locked(Some(self));
			}
		}
		let interact = self
			.interact
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.take();
		if let Some(i) = interact {
			// Weak::upgrade fails during Drop. The instance is still live here.
			i.destroy_locked(Some(self));
		}
		// Interact::destroy closes its InstanceEdit scope while ordinary
		// lifecycle actions are still permitted. Block later re-entry before
		// announcing destruction of the effect instance itself.
		self.destroyed
			.store(true, std::sync::atomic::Ordering::Release);
		// A failed notification is only logged (the destroy path cannot roll back).
		let stat = unsafe {
			self.plugin.call_action(
				ACTION_DESTROY_INSTANCE,
				inst_handle,
				Some(&empty),
				Some(&empty),
			)
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			eprintln!("destroyInstance notification failed: {stat}");
		}
		self.lifecycle
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.single
			.take();
	}
}

fn change_reason_name(reason: crate::param::ChangeReason) -> &'static str {
	match reason {
		crate::param::ChangeReason::UserEdited => crate::host::CHANGE_USER_EDITED,
		crate::param::ChangeReason::PluginEdited => crate::host::CHANGE_PLUGIN_EDITED,
		crate::param::ChangeReason::TimeChanged => crate::host::CHANGE_TIME,
	}
}

/// Reads an `OfxRectD` rectangle from a property set (as the Double
/// components x1, y1, x2, y2).
///
/// The property `name` must exist and its first four components must all be
/// `Value::Double`, otherwise `None` is returned (a type mismatch is handled
/// the same as a missing property). Used to parse the out args of
/// `getRoD`/`getRegionsOfInterest`.
fn read_rect(props: &PropertySet, name: &str) -> Option<OfxRectD> {
	use crate::property::Value;
	let x1 = match props.get(name, 0)? {
		Value::Double(d) => d,
		_ => return None,
	};
	let y1 = match props.get(name, 1)? {
		Value::Double(d) => d,
		_ => return None,
	};
	let x2 = match props.get(name, 2)? {
		Value::Double(d) => d,
		_ => return None,
	};
	let y2 = match props.get(name, 3)? {
		Value::Double(d) => d,
		_ => return None,
	};
	Some(OfxRectD { x1, y1, x2, y2 })
}

/// The negotiation result of getClipPreferences.
#[derive(Clone, Debug)]
pub struct ClipPreferences {
	/// Output components (kOfxImageComponentRGBA etc.).
	pub output_components: String,
	/// Output bit depth (kOfxBitDepthFloat etc., converted to float after processing).
	pub output_bit_depth: String,
	/// Pixel aspect ratio.
	pub pixel_aspect_ratio: f64,
	/// Frame rate.
	pub frame_rate: f64,
	/// Field handling mode (kOfxImageField*).
	pub field: String,
}

#[cfg(test)]
mod tests;

pub(crate) mod depth;
