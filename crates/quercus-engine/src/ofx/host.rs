//! Host lifecycle, plugin discovery/enumeration, the instance
//! registry, and the app-service plumbing (progress handler, viewer
//! time, project extent) — the `quercusui/ofx.rs` wiring exposed over
//! the C ABI.

use crate::ofx;
use quercus_node::nodes::plugin::PluginNode;
use quercus_node::project::Project;
use quercus_ofx_plugin::property;
use quercus_render::procpool;
use std::collections::HashSet;
use std::ffi::{CString, c_char, c_void};
use std::path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::codec::{copy_str_out, str_arg};
use quercus_ofx_plugin::host::Host;
use quercus_ofx_plugin::node_factory;
use quercus_ofx_plugin::progress::UiProgressReporter;
use quercus_ofx_plugin::suites::message::{
	clear_all_persistent_messages, persistent_slot, set_clear_persistent_message_handler,
	set_handler, set_persistent_message_handler,
};
use quercus_ofx_plugin::suites::timeline::{self, ViewerTimeInfo};

/// `kOfxPropLabel` (the label property on plugin descriptors and
/// parameter definitions; `quercus_ofx_plugin::host::PROP_LABEL` is
/// crate-private).
const PROP_LABEL: &str = "OfxPropLabel";

/// Synchronizes private OFX state for exactly the instances in `project`.
/// Plug-in callbacks run outside the project lock because SyncPrivateData
/// commonly writes parameters, which can re-enter node/undo bridges. Repeated
/// handles are synchronized only once per operation.
pub(crate) fn sync_project_ofx_private_data(project: &Arc<Mutex<Project>>) -> Result<(), String> {
	sync_private_data(project, None)
}

pub(crate) fn sync_private_data(
	project: &Arc<Mutex<Project>>,
	clips: Option<&[quercus_node::id::NodeId]>,
) -> Result<(), String> {
	let mut seen = HashSet::new();
	let handles = {
		let guard = project.lock().unwrap_or_else(|e| e.into_inner());
		let ids = match clips {
			None => guard.graph.node_ids(),
			Some(clips) => clips
				.iter()
				.flat_map(|&clip| crate::effect::chain(&guard.graph, clip))
				.collect(),
		};
		ids.into_iter()
			.filter_map(|id| {
				let behavior = guard.graph.get(id)?.behavior.as_any()?;
				let plugin = behavior.downcast_ref::<PluginNode>()?;
				// Placeholder nodes have no live plug-in or private state.
				let handle = plugin.instance_handle();
				(!handle.is_null() && seen.insert(handle.0)).then_some(handle.0)
			})
			.collect::<Vec<_>>()
	};
	for handle in handles {
		let instance = node_factory::instance_from_id(handle)
			.ok_or_else(|| format!("OFX instance {handle} is no longer registered"))?;
		instance.value.sync_private_data().map_err(|error| {
			format!(
				"SyncPrivateData for {} failed: {error}",
				instance.value.plugin.identifier
			)
		})?;
	}
	Ok(())
}

/// Synchronizes private OFX state and then serializes the graph.
pub(crate) fn serialize_project_with_ofx_sync(
	project: &Arc<Mutex<Project>>,
) -> Result<String, String> {
	sync_project_ofx_private_data(project)?;
	let guard = project.lock().unwrap_or_else(|e| e.into_inner());
	quercus_node::serializer::save(&guard).map_err(|error| format!("failed to serialize: {error}"))
}

// ---------------------------------------------------------------------------
// Discovery / enumeration
// ---------------------------------------------------------------------------

/// Scans the standard OFX plugin paths. Returns the number of
/// discovered plugins, -1 when the scan failed. Plugin support is an
/// optional capability: a failure never aborts the caller.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_scan() -> i32 {
	let host = Host::global();
	if host.cache.scan().is_err() {
		return -1;
	}
	host.cache.count() as i32
}

/// Scans one extra plugin directory and loads every OFX bundle found in it,
/// adding them to the host's plugin cache.
///
/// The path is canonicalized and remembered, so scanning the same directory
/// again is a no-op; a path that is not a directory is also a successful no-op.
/// Bundles are searched up to 3 directory levels deep. Complements
/// `quercus_ofx_scan`, which covers the standard locations.
///
/// # Arguments
///
/// * `path` - Directory path bytes; null or invalid UTF-8 fails.
/// * `path_len` - Length of `path` in bytes.
///
/// # Returns
///
/// `false` only when `path` is null or not valid UTF-8; an empty or missing
/// path is a successful no-op, and individual bundle load failures are ignored,
/// so `true` does not guarantee that plugins were added.
///
/// # Safety
///
/// `path` must be valid for `path_len` bytes when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_scan_path(path: *const u8, path_len: usize) -> bool {
	let Some(path) = (unsafe { str_arg(path, path_len) }) else {
		return false;
	};
	Host::global()
		.cache
		.scan_path(path::Path::new(path))
		.is_ok()
}

/// Number of discovered plugins.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_plugin_count() -> i32 {
	Host::global().cache.count() as i32
}

/// Copies a plugin string field, snprintf-style; -1 when the index is
/// out of range.
fn plugin_string_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
	f: impl Fn(&quercus_ofx_plugin::host::Plugin) -> String,
) -> i32 {
	let host = Host::global();
	if index < 0 {
		return -1;
	}
	let Some(plugin) = host.cache.at(index as usize) else {
		return -1;
	};
	copy_str_out(&f(&plugin), buf, buf_len)
}

/// Copies the unique plugin identifier at `index` into `buf`, snprintf-style.
///
/// The identifier is the value passed back to `quercus_ofx_instance_create`
/// (e.g. `"org.olivevideoeditor.Olive.blur"`).
///
/// # Arguments
///
/// * `index` - Plugin index in probe order, bounded by
///   `quercus_ofx_plugin_count`.
/// * `buf` - Caller-owned output buffer; null (or `buf_len == 0`) only queries
///   the required length.
/// * `buf_len` - Capacity of `buf` in bytes, including room for the NUL.
///
/// # Returns
///
/// The full byte length of the identifier excluding the NUL, or -1 when `index`
/// is negative or out of range. A return value `>= buf_len` means the output
/// was truncated to `buf_len - 1` bytes plus a NUL.
///
/// # Safety
///
/// `buf` must be valid for `buf_len` writes when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_plugin_identifier_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	plugin_string_at(index, buf, buf_len, |p| p.identifier.clone())
}

/// Copies the plugin's display label at `index` into `buf`, snprintf-style.
///
/// The label is the `OfxPropLabel` string property of the plugin's root
/// descriptor; an absent or non-string value produces an empty string.
///
/// # Arguments
///
/// * `index` - Plugin index in probe order, bounded by
///   `quercus_ofx_plugin_count`.
/// * `buf` - Caller-owned output buffer; null (or `buf_len == 0`) only queries
///   the required length.
/// * `buf_len` - Capacity of `buf` in bytes, including room for the NUL.
///
/// # Returns
///
/// The full byte length of the label excluding the NUL (0 when the descriptor
/// has no label), or -1 when `index` is negative or out of range. A return
/// value `>= buf_len` means the output was truncated to `buf_len - 1` bytes
/// plus a NUL.
///
/// # Safety
///
/// `buf` must be valid for `buf_len` writes when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_plugin_label_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	plugin_string_at(index, buf, buf_len, |p| {
		match p.descriptor.props.get(PROP_LABEL, 0) {
			Some(property::Value::String(s)) => s.to_string_lossy().into_owned(),
			_ => String::new(),
		}
	})
}

/// Copies the plugin's bundle path (e.g. `".../Foo.ofx.bundle"`) at `index`
/// into `buf`, snprintf-style.
///
/// # Arguments
///
/// * `index` - Plugin index in probe order, bounded by
///   `quercus_ofx_plugin_count`.
/// * `buf` - Caller-owned output buffer; null (or `buf_len == 0`) only queries
///   the required length.
/// * `buf_len` - Capacity of `buf` in bytes, including room for the NUL.
///
/// # Returns
///
/// The full byte length of the path excluding the NUL, or -1 when `index` is
/// negative or out of range. A return value `>= buf_len` means the output was
/// truncated to `buf_len - 1` bytes plus a NUL; non-UTF-8 path bytes are
/// replaced with U+FFFD.
///
/// # Safety
///
/// `buf` must be valid for `buf_len` writes when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_plugin_path_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	plugin_string_at(index, buf, buf_len, |p| {
		p.bundle_path.to_string_lossy().into_owned()
	})
}

/// Reads the plugin version advertised by the plugin at `index` in its
/// `OfxPlugin` struct.
///
/// # Arguments
///
/// * `index` - Plugin index in probe order, bounded by
///   `quercus_ofx_plugin_count`.
/// * `major` - Output for the major version; may be null to skip it.
/// * `minor` - Output for the minor version; may be null to skip it.
///
/// # Returns
///
/// `true` when the index is valid (and the non-null outputs were written);
/// `false` when `index` is negative or out of range, in which case nothing is
/// written.
///
/// # Safety
///
/// `major`/`minor` must be valid for one `u32` write when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_plugin_version_at(
	index: i32,
	major: *mut u32,
	minor: *mut u32,
) -> bool {
	let host = Host::global();
	if index < 0 {
		return false;
	}
	let Some(plugin) = host.cache.at(index as usize) else {
		return false;
	};
	if !major.is_null() {
		unsafe { *major = plugin.version.0 };
	}
	if !minor.is_null() {
		unsafe { *minor = plugin.version.1 };
	}
	true
}

/// Number of contexts (`OfxImageEffectContext*`) the plugin at
/// `index` supports; -1 when out of range.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_plugin_context_count_at(index: i32) -> i32 {
	let host = Host::global();
	if index < 0 {
		return -1;
	}
	host.cache
		.at(index as usize)
		.map(|p| p.contexts.len() as i32)
		.unwrap_or(-1)
}

/// Copies one of the plugin's supported image-effect context strings
/// (`"OfxImageEffectContextFilter"`, `"OfxImageEffectContextGenerator"`,
/// `"OfxImageEffectContextTransition"`, ...) into `buf`, snprintf-style.
///
/// # Arguments
///
/// * `index` - Plugin index in probe order, bounded by
///   `quercus_ofx_plugin_count`.
/// * `context_index` - Zero-based context index for that plugin, bounded by
///   `quercus_ofx_plugin_context_count_at`.
/// * `buf` - Caller-owned output buffer; null (or `buf_len == 0`) only queries
///   the required length.
/// * `buf_len` - Capacity of `buf` in bytes, including room for the NUL.
///
/// # Returns
///
/// The full byte length of the context excluding the NUL, or -1 when either
/// index is negative or out of range. A return value `>= buf_len` means the
/// output was truncated to `buf_len - 1` bytes plus a NUL.
///
/// # Safety
///
/// `buf` must be valid for `buf_len` writes when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_plugin_context_at(
	index: i32,
	context_index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let host = Host::global();
	if index < 0 || context_index < 0 {
		return -1;
	}
	let Some(plugin) = host.cache.at(index as usize) else {
		return -1;
	};
	let Some(context) = plugin.contexts.get(context_index as usize) else {
		return -1;
	};
	copy_str_out(context, buf, buf_len)
}

/// Shuts the host down: sends destroyInstance to every live instance and unloads
/// the plugins, clears persistent messages and notifies the clear handler, then
/// unregisters all message handlers. Registered instance ids stay allocated but
/// inert (their render entry short-circuits).
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_shutdown() {
	quercus_ofx_plugin::suites::dialog::shutdown();
	quercus_ofx_clear_viewer();
	ofx::interact::shutdown();
	unsafe { quercus_ofx_set_progress_handler(None, None, ptr::null_mut()) };
	Host::global().shutdown();
	clear_all_persistent_messages();
	set_handler(None, ptr::null_mut());
	set_persistent_message_handler(None, ptr::null_mut());
	set_clear_persistent_message_handler(None, ptr::null_mut());
}

/// Live instance count (leak diagnostic).
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_alive_count() -> i32 {
	Host::global().alive_count() as i32
}

// ---------------------------------------------------------------------------
// Instances (node_factory registry ids; 0 = invalid)
// ---------------------------------------------------------------------------

/// Creates a plugin instance and registers it, returning its nonzero registry
/// id.
///
/// # Arguments
///
/// * `plugin_id` - Plugin identifier bytes (e.g.
///   `"org.olivevideoeditor.Olive.blur"`); null or invalid UTF-8 fails.
/// * `plugin_id_len` - Length of `plugin_id` in bytes.
/// * `context` - Desired OFX context string; null or empty falls back to the
///   host's preferred-context chain (filter → general → tracker → paint → rest).
/// * `context_len` - Length of `context` in bytes.
///
/// # Returns
///
/// The registry id used by the other instance entry points, or 0 when the
/// plugin id is unknown, no supported context was found, or the plugin's
/// describe/createInstance failed.
///
/// # Safety
///
/// Both string pointers must be valid for their stated lengths when non-null;
/// the returned id must be released with `quercus_ofx_instance_release`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_instance_create(
	plugin_id: *const u8,
	plugin_id_len: usize,
	context: *const u8,
	context_len: usize,
) -> u64 {
	let Some(id) = (unsafe { str_arg(plugin_id, plugin_id_len) }) else {
		return 0;
	};
	let host = Host::global();
	let inst = match unsafe { str_arg(context, context_len) } {
		Some(ctx) if !ctx.is_empty() => host.create_instance(id, Some(ctx)),
		_ => host.create_instance_preferred(id).map(|(_, inst)| inst),
	};
	match inst {
		Ok(inst) => node_factory::register_instance(inst),
		Err(_) => 0,
	}
}

/// Removes the instance from the registry; it is destroyed once no
/// references remain. Unknown ids are a no-op.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_instance_release(id: u64) {
	node_factory::unregister_instance(id);
}

/// Number of registered instances.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_instance_count() -> i32 {
	node_factory::registered_instance_count() as i32
}

/// Copies the image-effect context the instance was created in (e.g.
/// `"OfxImageEffectContextFilter"`) into `buf`, snprintf-style.
///
/// # Arguments
///
/// * `id` - Registry id from `quercus_ofx_instance_create`.
/// * `buf` - Caller-owned output buffer; null (or `buf_len == 0`) only queries
///   the required length.
/// * `buf_len` - Capacity of `buf` in bytes, including room for the NUL.
///
/// # Returns
///
/// The full byte length of the context excluding the NUL, or -1 when `id` is
/// unknown. A return value `>= buf_len` means the output was truncated to
/// `buf_len - 1` bytes plus a NUL.
///
/// # Safety
///
/// `buf` must be valid for `buf_len` writes when non-null; the instance must not
/// be released concurrently.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_instance_context(
	id: u64,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let Some(inst) = node_factory::instance_from_id(id) else {
		return -1;
	};
	copy_str_out(&inst.value.context, buf, buf_len)
}

/// Clicks a push-button parameter on an instance, as the inspector's button
/// does (invokes the plugin's button callback).
///
/// # Arguments
///
/// * `id` - Registry id from `quercus_ofx_instance_create`.
/// * `param` - Push-button parameter name bytes as the plugin defines it; null
///   or invalid UTF-8 fails.
/// * `param_len` - Length of `param` in bytes.
///
/// # Returns
///
/// `false` on invalid input, an unknown instance id, or when the instance has
/// no push-button parameter of that name (in which case nothing is invoked).
///
/// # Safety
///
/// `param` must be valid for `param_len` bytes when non-null; the instance must
/// not be released concurrently by another thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_instance_push_button(
	id: u64,
	param: *const u8,
	param_len: usize,
) -> bool {
	let Some(param) = (unsafe { str_arg(param, param_len) }) else {
		return false;
	};
	node_factory::push_button_clicked(id, param).is_ok()
}

/// Sets or clears the instance's cooperative cancel flag.
///
/// A render already running for this instance aborts at its next progress batch
/// boundary; the flag is a relaxed atomic, so no synchronization with the
/// render thread is required. Unknown ids are a no-op.
///
/// # Arguments
///
/// * `id` - Registry id from `quercus_ofx_instance_create`.
/// * `cancelled` - `true` to request cancellation, `false` to clear it (a new
///   render may then proceed).
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_instance_set_cancelled(id: u64, cancelled: bool) {
	let Some(inst) = node_factory::instance_from_id(id) else {
		return;
	};
	inst.value
		.cancel
		.store(cancelled, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the instance's cancel flag is set (false on unknown id).
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_instance_is_cancelled(id: u64) -> bool {
	let Some(inst) = node_factory::instance_from_id(id) else {
		return false;
	};
	inst.value.cancel.load(std::sync::atomic::Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Node-factory registration
// ---------------------------------------------------------------------------

/// Registers every discovered plugin into the node factory as a
/// dynamic node type (idempotent; also installs the render executor
/// and the plugin-node duplicator). Returns the number of newly
/// registered node types.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_register_plugin_nodes() -> i32 {
	node_factory::register_plugin_nodes().len() as i32
}

/// Installs the render executor / plugin-node duplicator into
/// quercus-render / quercus-node (idempotent). Needed by consumers that render
/// plugin nodes through the graph without registering node types.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_install_render_executor() {
	node_factory::install_render_executor();
}

/// Pushes the project extent (width/height) the OFX
/// normalised-coordinate default conversion uses.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_set_project_extent(width: f64, height: f64) {
	let width = width.max(1.0);
	let height = height.max(1.0);
	node_factory::set_project_extent(width, height);
}

/// Sets the project/composition metadata used when creating OFX instances
/// outside a render job. Render jobs carry an independent per-project snapshot.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn quercus_ofx_set_project_metadata(
	width: f64,
	height: f64,
	offset_x: f64,
	offset_y: f64,
	extent_width: f64,
	extent_height: f64,
	pixel_aspect_ratio: f64,
	frame_rate: f64,
	effect_duration: f64,
	interactive: bool,
) {
	quercus_ofx_plugin::host::set_project_metadata(quercus_render::eval::ProjectMetadata {
		render_size: None,
		draft: false,
		width,
		height,
		offset_x,
		offset_y,
		extent_width,
		extent_height,
		pixel_aspect_ratio,
		frame_rate,
		effect_duration,
		interactive,
	});
}

// ---------------------------------------------------------------------------
// Viewer time (timeline suite fallback provider)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ViewerState {
	info: Option<ViewerTimeInfo>,
	pending: Option<f64>,
	poller: Option<std::thread::ThreadId>,
}
static VIEWER_TIME: OnceLock<Mutex<ViewerState>> = OnceLock::new();
static VIEWER_PROVIDER: OnceLock<()> = OnceLock::new();
fn viewer_slot() -> &'static Mutex<ViewerState> {
	VIEWER_TIME.get_or_init(Default::default)
}

/// Attach or refresh the active viewer snapshot in seconds. Poll
/// quercus_ofx_take_viewer_seek on the UI thread to apply plug-in seeks.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_set_viewer_time(time: f64, range_min: f64, range_max: f64) {
	VIEWER_PROVIDER.get_or_init(|| {
		timeline::set_active_viewer_provider(Some(Arc::new(|| {
			viewer_slot().lock().unwrap_or_else(|e| e.into_inner()).info
		})));
		timeline::set_viewer_seek(Some(Arc::new(|time| {
			let mut state = viewer_slot().lock().unwrap_or_else(|e| e.into_inner());
			if state.poller != Some(std::thread::current().id()) {
				return false;
			}
			let Some(info) = state.info.as_mut() else {
				return false;
			};
			info.time = time;
			state.pending = Some(time);
			true
		})));
	});
	viewer_slot().lock().unwrap_or_else(|e| e.into_inner()).info = Some(ViewerTimeInfo {
		time,
		range_min,
		range_max,
	});
}

/// Return the latest pending viewer seek once, in seconds. False means no request.
///
/// # Safety
/// A non-null output must point to one writable double.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_take_viewer_seek(out: *mut f64) -> bool {
	if out.is_null() {
		return false;
	}
	let mut state = viewer_slot().lock().unwrap_or_else(|e| e.into_inner());
	state.poller = state.info.map(|_| std::thread::current().id());
	let Some(time) = state.pending.take() else {
		return false;
	};
	unsafe { out.write(time) };
	true
}

/// Detach the current viewer and discard pending seeks.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_clear_viewer() {
	*viewer_slot().lock().unwrap_or_else(|e| e.into_inner()) = ViewerState::default();
}

// ---------------------------------------------------------------------------
// Progress handler (reporter factory bridge)
// ---------------------------------------------------------------------------

/// Progress callback: `label`/`message` come from the plugin's
/// progressStart, `fraction` in 0.0..=1.0 from progressUpdate. Return
/// false to request cancellation (the render aborts with a failure
/// status). The string pointers are valid for the call duration only.
pub type QuercusOfxProgressFn = unsafe extern "C" fn(
	label: *const c_char,
	message: *const c_char,
	fraction: f64,
	userdata: *mut c_void,
) -> bool;

/// progressEnd notification (the progress UI can close).
pub type QuercusOfxProgressEndFn = unsafe extern "C" fn(userdata: *mut c_void);

struct CProgressReporter {
	cb: QuercusOfxProgressFn,
	end_cb: Option<QuercusOfxProgressEndFn>,
	userdata: *mut c_void,
	label: CString,
	message: CString,
}

// The userdata pointer is opaque consumer state; the callback contract
// keeps it valid while any reporter can fire.
unsafe impl Send for CProgressReporter {}

impl UiProgressReporter for CProgressReporter {
	fn update(&mut self, progress: f64) -> bool {
		let accepted = unsafe {
			(self.cb)(
				self.label.as_ptr(),
				self.message.as_ptr(),
				progress,
				self.userdata,
			)
		};
		accepted && !RENDER_CANCEL.load(Ordering::Relaxed)
	}
	fn end(&mut self) {
		if let Some(end) = self.end_cb {
			unsafe { end(self.userdata) };
		}
	}
}

/// Inert fallback: the handler was cleared between registration and
/// the plugin's progressStart.
struct SilentReporter;

impl UiProgressReporter for SilentReporter {
	fn update(&mut self, _progress: f64) -> bool {
		true
	}
}

static PROGRESS_HANDLER: Mutex<(
	Option<QuercusOfxProgressFn>,
	Option<QuercusOfxProgressEndFn>,
	usize,
)> = Mutex::new((None, None, 0));
static RENDER_CANCEL: AtomicBool = AtomicBool::new(false);

/// Bridges the render procpool's plugin-progress hook to the C progress
/// callback registered in `PROGRESS_HANDLER`, so plugin work that runs in
/// process workers reports progress through the same
/// `QuercusOfxProgressFn`.
///
/// Called by `quercus_ofx_set_progress_handler`; each call replaces the hook.
/// The hook re-reads the handler slot on every update (a later clear turns it
/// into a no-op) and ignores the callback's return value — worker cancellation
/// is driven by `quercus_ofx_cancel_render` instead.
fn install_worker_progress_handler() {
	procpool::set_plugin_progress_cb(Some(Arc::new(|label, message, fraction| {
		let (cb, _, userdata) = *PROGRESS_HANDLER.lock().unwrap_or_else(|e| e.into_inner());
		let Some(cb) = cb else {
			return;
		};
		let label = CString::new(label).unwrap_or_default();
		let message = CString::new(message).unwrap_or_default();
		unsafe {
			cb(
				label.as_ptr(),
				message.as_ptr(),
				fraction,
				userdata as *mut c_void,
			);
		}
	})));
}

/// Registers (or clears) the process-wide progress callback used by OFX
/// renders.
///
/// With a non-null `cb`, every plugin `progressStart` builds a reporter that
/// calls `cb` for each update and `end_cb` (when given) at the end; process
/// worker renders are additionally bridged through the render procpool.
/// Passing `cb = null` clears the handler, the end callback and the userdata,
/// and detaches both bridges; `quercus_ofx_shutdown` does the same.
///
/// # Arguments
///
/// * `cb` - Progress callback receiving the plugin's label and message, a
///   fraction in `0.0..=1.0`, and `userdata`. Returning `false` requests
///   cancellation (the render aborts). It runs on render threads, so it must be
///   thread-safe and must not block.
/// * `end_cb` - Optional end-of-progress callback (the progress UI can close).
/// * `userdata` - Opaque pointer forwarded to both callbacks; it must stay valid
///   while the handler is registered.
///
/// # Safety
///
/// `userdata` must remain valid until the handler is replaced or cleared, and
/// both callback pointers must be valid for the lifetime of the registration.
/// Callbacks may be invoked from arbitrary render threads.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_set_progress_handler(
	cb: Option<QuercusOfxProgressFn>,
	end_cb: Option<QuercusOfxProgressEndFn>,
	userdata: *mut c_void,
) {
	let mut slot = PROGRESS_HANDLER.lock().unwrap_or_else(|e| e.into_inner());
	match cb {
		None => {
			*slot = (None, None, 0);
			drop(slot);
			procpool::set_plugin_progress_cb(None);
			quercus_ofx_plugin::progress::set_reporter_factory(None);
		}
		Some(_) => {
			*slot = (cb, end_cb, userdata as usize);
			drop(slot);
			install_worker_progress_handler();
			quercus_ofx_plugin::progress::set_reporter_factory(Some(Arc::new(|label, message| {
				RENDER_CANCEL.store(false, Ordering::Relaxed);
				let (cb, end_cb, userdata) =
					*PROGRESS_HANDLER.lock().unwrap_or_else(|e| e.into_inner());
				let Some(cb) = cb else {
					return Box::new(SilentReporter) as Box<dyn UiProgressReporter>;
				};
				Box::new(CProgressReporter {
					cb,
					end_cb,
					userdata: userdata as *mut c_void,
					label: CString::new(label).unwrap_or_default(),
					message: CString::new(message).unwrap_or_default(),
				}) as Box<dyn UiProgressReporter>
			})));
		}
	}
}

/// Cancels inline and process-worker plugin renders at their next progress
/// boundary. A fresh progressStart clears the inline cancellation flag.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_cancel_render() {
	RENDER_CANCEL.store(true, Ordering::Relaxed);
	procpool::request_plugin_cancel_all();
}

/// Whether a progress handler is registered.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_has_progress_handler() -> bool {
	quercus_ofx_plugin::progress::has_reporter_factory()
}

// ---------------------------------------------------------------------------
// Persistent messages (the inspector's plugin badge)
// ---------------------------------------------------------------------------

/// The instance's persistent message count (the message suite keys
/// them by the instance handle — the props address); -1 when the id
/// is unknown.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_instance_persistent_message_count(id: u64) -> i32 {
	let Some(inst) = node_factory::instance_from_id(id) else {
		return -1;
	};
	let handle = &inst.value.props as *const _ as usize;
	persistent_slot().count(handle) as i32
}

/// Clears the instance's persistent messages. Unknown ids are a
/// no-op.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_instance_clear_persistent_messages(id: u64) {
	let Some(inst) = node_factory::instance_from_id(id) else {
		return;
	};
	let handle = &inst.value.props as *const _ as usize;
	persistent_slot().clear(handle);
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn private_data_sync_skips_placeholders_but_rejects_stale_instances() {
		use quercus_node::nodes::plugin::{self, PluginInstanceHandle};

		let project = Project::new();
		let (core, placeholder) = plugin::create();
		project.lock().unwrap().graph.add_node(core, placeholder);
		sync_project_ofx_private_data(&project).unwrap();

		let stale = PluginNode::new(
			PluginInstanceHandle(u64::MAX),
			"Stale".into(),
			"test.stale".into(),
			String::new(),
			"Filter".into(),
		);
		project
			.lock()
			.unwrap()
			.graph
			.add_node(quercus_node::node::NodeCore::empty(), Box::new(stale));
		assert_eq!(
			sync_project_ofx_private_data(&project).unwrap_err(),
			format!("OFX instance {} is no longer registered", u64::MAX)
		);
	}

	#[test]
	fn plugin_enumeration_rejects_bad_index() {
		let mut buf = [0u8; 64];
		assert_eq!(
			unsafe { quercus_ofx_plugin_identifier_at(-1, buf.as_mut_ptr(), 64) },
			-1
		);
		assert!(!unsafe {
			quercus_ofx_plugin_version_at(-1, std::ptr::null_mut(), std::ptr::null_mut())
		});
		assert_eq!(quercus_ofx_plugin_context_count_at(-1), -1);
	}

	#[test]
	fn instance_registry_null_safety() {
		// Unknown ids: getters fail, mutators are no-ops (no panic).
		assert_eq!(
			unsafe { quercus_ofx_instance_context(0, std::ptr::null_mut(), 0) },
			-1
		);
		quercus_ofx_instance_release(u64::MAX);
		assert!(!unsafe { quercus_ofx_instance_push_button(u64::MAX, "x".as_ptr(), 1) });
		quercus_ofx_instance_set_cancelled(u64::MAX, true);
		assert!(!quercus_ofx_instance_is_cancelled(u64::MAX));
		assert_eq!(quercus_ofx_instance_persistent_message_count(u64::MAX), -1);
		quercus_ofx_instance_clear_persistent_messages(u64::MAX);
	}

	#[test]
	fn progress_handler_registration_roundtrip() {
		assert!(!quercus_ofx_has_progress_handler());
		unsafe extern "C" fn cb(
			_label: *const c_char,
			_message: *const c_char,
			_fraction: f64,
			_userdata: *mut c_void,
		) -> bool {
			true
		}
		unsafe {
			quercus_ofx_set_progress_handler(Some(cb), None, std::ptr::null_mut());
		}
		assert!(quercus_ofx_has_progress_handler());
		unsafe {
			quercus_ofx_set_progress_handler(None, None, std::ptr::null_mut());
		}
		assert!(!quercus_ofx_has_progress_handler());
	}

	#[test]
	fn viewer_time_installs_provider() {
		quercus_ofx_set_viewer_time(3.5, 1.0, 99.0);
		assert!(
			VIEWER_PROVIDER.get().is_some(),
			"set_viewer_time installs the provider"
		);
		let info = viewer_slot()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.info
			.unwrap();
		assert_eq!(info.time, 3.5);
		assert_eq!((info.range_min, info.range_max), (1.0, 99.0));
		let suite = timeline::suite_v1();
		let mut value = 0.;
		let h = std::ptr::dangling_mut();
		unsafe {
			assert_eq!((suite.goto_time)(h, 7.5), 5);
			assert!(!quercus_ofx_take_viewer_seek(&mut value));
			assert_eq!(
				std::thread::spawn(|| (timeline::suite_v1().goto_time)(
					std::ptr::dangling_mut(),
					12.
				))
				.join()
				.unwrap(),
				5
			);
			assert!(!quercus_ofx_take_viewer_seek(&mut value));
			assert_eq!((suite.goto_time)(h, 7.5), 0);
			assert_eq!((suite.get_time)(h, &mut value), 0);
			assert_eq!(value, 7.5);
			assert!(quercus_ofx_take_viewer_seek(&mut value));
			assert_eq!(value, 7.5);
			assert!(!quercus_ofx_take_viewer_seek(&mut value));
			quercus_ofx_clear_viewer();
			assert_eq!((suite.goto_time)(h, 3.), 5);
		}
	}
}

/// Copies startup policy for id zero or the last local dispatch for an instance.
/// Worker actions are reported in their own process. Returns the required
/// byte count excluding NUL or -1 for an unknown instance.
///
/// # Safety
/// A non-null buffer must be writable for buf_len bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_backend_report(id: u64, buf: *mut u8, buf_len: usize) -> i32 {
	let report = if id == 0 {
		quercus_ofx_plugin::diagnostics::policy()
	} else {
		let Some(inst) = node_factory::instance_from_id(id) else {
			return -1;
		};
		inst.value.backend_report()
	};
	copy_str_out(&report, buf, buf_len)
}
