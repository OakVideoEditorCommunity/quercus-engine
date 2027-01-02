//! C ABI for quercus-render (prefix `quercus_render_`): render a project's
//! viewer frame (CPU, F32 RGBA) and manage the disk cache.
//!
//! [`quercus_render_frame_f32`] is the headless frame-grab a functional
//! plugin builds on ("render.get_frame"): render the graph of any
//! sequence/viewer node at a given time into a caller buffer. OFX
//! effect nodes on the graph need the plugin executor installed first
//! (`quercus_ofx_scan` + `quercus_ofx_install_render_executor`).
//!
//! The process pool / scheduler / pipeline are host-side
//! infrastructure and intentionally not exported; cancellation uses
//! the existing `quercus_core_cancelatom_*` surface.

mod preview_gpu;

use quercus_core::PixelFormat;
use std::sync::{Arc, Mutex};

use quercus_node::id::NodeId;

use crate::codec::{copy_str_out, str_arg};
use crate::coretypes::QuercusRational;
use crate::handle::NativeMirror;
use crate::node::ProjectHandle;

// ---------------------------------------------------------------------------
// Render manager lifecycle
// ---------------------------------------------------------------------------

/// `quercus_render_manager_init` backend: the `QUERCUS_PIPELINE` environment
/// default (the process pool unless overridden).
pub const QUERCUS_RENDER_BACKEND_DEFAULT: i32 = 0;
/// `quercus_render_manager_init` backend: the test-only inline backend
/// (jobs run synchronously on the calling thread; the only backend
/// that works without the quercus-worker binary — e.g. a plugin process).
pub const QUERCUS_RENDER_BACKEND_THREADS: i32 = 1;
/// `quercus_render_manager_init` backend: the M1 thread pipeline
/// (one render thread + one decode thread, in-process).
pub const QUERCUS_RENDER_BACKEND_PIPELINE: i32 = 2;
/// `quercus_render_manager_init` backend: the process-isolated quercus-worker
/// pool (needs the quercus-worker binary).
pub const QUERCUS_RENDER_BACKEND_PROCESSES: i32 = 3;

/// Initializes the process-wide render manager with the chosen backend
/// (one of `QUERCUS_RENDER_BACKEND_*`). The render/export tasks
/// (`quercus_task_export`) need a manager — or a worker pool — to render.
/// False when already initialized or on an invalid backend.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_manager_init(backend: i32) -> bool {
	use quercus_render::manager::{RenderBackendChoice, RenderManager};
	let choice = match backend {
		QUERCUS_RENDER_BACKEND_DEFAULT => return RenderManager::init().is_ok(),
		QUERCUS_RENDER_BACKEND_THREADS => RenderBackendChoice::Threads,
		QUERCUS_RENDER_BACKEND_PIPELINE => RenderBackendChoice::Pipeline,
		QUERCUS_RENDER_BACKEND_PROCESSES => RenderBackendChoice::Processes(Default::default()),
		_ => return false,
	};
	RenderManager::init_with_backend(choice).is_ok()
}

/// Whether the render manager is initialized.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_manager_is_initialized() -> bool {
	quercus_render::manager::RenderManager::global().is_some()
}

/// Shuts the render manager down (drains pending work). No-op when not
/// initialized.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_manager_shutdown() {
	quercus_render::manager::RenderManager::shutdown();
}

/// Pumps the render manager's completion dispatcher. The host calls this
/// once per UI tick; ticket completions (pre-render windows, full-res
/// fills) are delivered from this poll loop.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_manager_poll() {
	if let Some(manager) = quercus_render::manager::RenderManager::global() {
		manager.poll();
	}
}

/// Sizes the worker pool's per-frame workspace for the current sequence
/// (the per-worker VRAM budget grows with the pixel count). No-op for
/// non-positive sizes or without a manager.
#[unsafe(no_mangle)]
/// Sizes the worker pool's per-frame workspace for the current sequence.
///
/// `width`/`height` are the output dimensions in pixels (both must be positive) and
/// `fps` is the sequence frame rate (must be non-zero); the per-worker VRAM budget
/// grows with the pixel count. No-op for non-positive sizes, zero `fps`, or when no
/// render manager is initialized.
pub extern "C" fn quercus_render_manager_set_workspace_size(width: i32, height: i32, fps: u32) {
	if width <= 0 || height <= 0 || fps == 0 {
		return;
	}
	if let Some(manager) = quercus_render::manager::RenderManager::global() {
		manager.set_workspace_size(width, height, fps);
	}
}

/// Points the inline (test) render backend at the live project so it
/// evaluates through the traverser, like the worker pool's snapshot.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_manager_set_inline_project(project: *const ProjectHandle) -> bool {
	let Some(project) = crate::node::project_arc(project) else {
		return false;
	};
	let Some(manager) = quercus_render::manager::RenderManager::global() else {
		return false;
	};
	manager.set_inline_project(project);
	true
}

/// Uploads a full project snapshot at `revision` for the worker pool.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_manager_set_graph_snapshot(
	project: *const ProjectHandle,
	revision: u64,
) -> bool {
	let Some(project) = crate::node::project_arc(project) else {
		return false;
	};
	let Some(manager) = quercus_render::manager::RenderManager::global() else {
		return false;
	};
	manager.set_graph_snapshot(&project, revision).is_ok()
}

/// Re-uploads the snapshot even though the undo revision did not change
/// (project settings that workers derive from the serialized graph).
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_manager_resync_graph_snapshot(
	project: *const ProjectHandle,
	revision: u64,
) -> bool {
	let Some(project) = crate::node::project_arc(project) else {
		return false;
	};
	let Some(manager) = quercus_render::manager::RenderManager::global() else {
		return false;
	};
	manager.resync_graph_snapshot(&project, revision).is_ok()
}

/// Release the process-wide inline decoder cache without cancelling active renders.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_release_cached_decoders() {
	quercus_render::eval::release_cached_decoders();
}

/// Drops the manager's current snapshot (project close).
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_manager_clear_graph_snapshot() {
	if let Some(manager) = quercus_render::manager::RenderManager::global() {
		manager.clear_graph_snapshot();
	}
}

/// Installs the text measure/render backends (idempotent; text nodes
/// render empty without them).
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_textengine_install() {
	quercus_render::textengine::install();
}

/// Adds a font file's bytes to the shared text backend.
///
/// Callable before or after [`quercus_render_textengine_install`]; the next
/// [`quercus_render_textengine_font_family_count`] sees the new families.
/// Empty data and non-UTF-8 paths are rejected.
#[unsafe(no_mangle)]
/// Adds a font file's raw bytes (TTF/OTF blob) to the shared text backend, which
/// copies them.
///
/// Callable before or after [`quercus_render_textengine_install`]; the next
/// [`quercus_render_textengine_font_family_count`] sees the new families. Returns
/// false for a null pointer or empty data.
///
/// # Safety
///
/// `bytes` must be null or point to `len` readable bytes valid for the call.
pub unsafe extern "C" fn quercus_render_textengine_add_font_data(
	bytes: *const u8,
	len: usize,
) -> bool {
	if bytes.is_null() || len == 0 {
		return false;
	}
	let data = unsafe { std::slice::from_raw_parts(bytes, len) }.to_vec();
	quercus_render::textengine::add_font_data(data)
}

/// Adds every font file under `path` (recursively) to the shared text
/// backend. False for a null/non-UTF-8/missing/non-directory path.
#[unsafe(no_mangle)]
/// Adds every font file under the directory `path` (recursively) to the shared text
/// backend so text nodes can use those families.
///
/// `path` is a UTF-8, length-delimited byte slice (not NUL-terminated). Returns
/// false for a null, non-UTF-8, missing, or non-directory path. Registration is
/// additive and visible to the next
/// [`quercus_render_textengine_font_family_count`].
///
/// # Safety
///
/// `path` must be null or point to `path_len` readable bytes valid for the call.
pub unsafe extern "C" fn quercus_render_textengine_add_font_dir(
	path: *const u8,
	path_len: usize,
) -> bool {
	let Some(path) = (unsafe { str_arg(path, path_len) }) else {
		return false;
	};
	quercus_render::textengine::add_font_dir(std::path::Path::new(path))
}

/// Number of font families exposed by the shared text backend.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_textengine_font_family_count() -> i32 {
	font_families().len() as i32
}

fn font_families() -> Vec<String> {
	// No extra cache here: the backend's own cache is invalidated by
	// add_font_data/add_font_dir, so a caller that registers fonts after
	// the first query still sees them.
	quercus_render::textengine::font_families()
}

/// A font family name, snprintf-style; -1 when out of range.
#[unsafe(no_mangle)]
/// Copies the name of font family `index` (0-based, in the order the shared text
/// backend exposes them) into `buf`, `snprintf`-style. Returns the name length in
/// bytes; -1 when `index` is negative or out of range.
///
/// # Safety
///
/// `buf` must be null or point to at least `buf_len` writable bytes valid for the
/// call.
pub unsafe extern "C" fn quercus_render_textengine_font_family_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	if index < 0 {
		return -1;
	}
	match font_families().get(index as usize) {
		Some(name) => crate::codec::copy_str_out(name, buf, buf_len),
		None => -1,
	}
}

fn font_options() -> std::sync::Arc<[(String, String)]> {
	quercus_render::textengine::font_options_snapshot()
}

/// Number of `(display name, family)` options exposed by the text backend.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_textengine_font_option_count() -> i32 {
	font_options().len() as i32
}

fn font_option_string_at(index: i32, display: bool, buf: *mut u8, buf_len: usize) -> i32 {
	if index < 0 {
		return -1;
	}
	match font_options().get(index as usize) {
		Some((label, family)) => {
			crate::codec::copy_str_out(if display { label } else { family }, buf, buf_len)
		}
		None => -1,
	}
}

/// A font option's full display name, snprintf-style; -1 when out of range.
///
/// # Safety
///
/// `buf` must be null or point to at least `buf_len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_render_textengine_font_option_display_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	font_option_string_at(index, true, buf, buf_len)
}

/// A font option's shaping family value, snprintf-style; -1 when out of range.
///
/// # Safety
///
/// `buf` must be null or point to at least `buf_len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_render_textengine_font_option_family_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	font_option_string_at(index, false, buf, buf_len)
}

/// Swizzles BGRA8 pixels to RGBA8 (`src` and `dst` may not overlap);
/// both buffers are `pixel_count*4` bytes. False on invalid input.
#[unsafe(no_mangle)]
/// Swizzles `pixel_count` BGRA8 pixels into RGBA8 (channel order B/G/R/A ->
/// R/G/B/A; alpha is copied through).
///
/// `src` and `dst` must not overlap and each cover `pixel_count*4` bytes. Returns
/// false when either pointer is null; `pixel_count == 0` is a successful no-op.
///
/// # Safety
///
/// `src` must point to `pixel_count*4` readable bytes and `dst` to
/// `pixel_count*4` writable bytes, non-overlapping, both valid for the call.
pub unsafe extern "C" fn quercus_render_swizzle_bgra8_to_rgba8(
	src: *const u8,
	dst: *mut u8,
	pixel_count: usize,
) -> bool {
	if src.is_null() || dst.is_null() {
		return false;
	}
	let src = unsafe { std::slice::from_raw_parts(src, pixel_count * 4) };
	let dst = unsafe { std::slice::from_raw_parts_mut(dst, pixel_count * 4) };
	for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
		d[0] = s[2]; // R
		d[1] = s[1]; // G
		d[2] = s[0]; // B
		d[3] = s[3]; // A
	}
	true
}

/// Renders a sequence or video-footage viewer at `time` into `dst` as
/// tight F32 RGBA (`width*height*4` floats). Returns the float count
/// written, -1 on a null handle, an unknown viewer, invalid sizes, an
/// undersized buffer, or a render failure.
#[unsafe(no_mangle)]
/// Renders a sequence or video-footage viewer at `time` into `dst` as tight F32
/// RGBA and returns the number of floats written (`width*height*4`).
///
/// `viewer` is a node identity; `time` is canonicalized through
/// [`QuercusRational`]. `dst` must be a non-null, non-overlapping buffer of at
/// least `width*height*4` floats (`dst_capacity` in floats). Returns -1 on a null
/// project/buffer, unknown viewer, non-positive size, undersized buffer, or a
/// render failure; `dst` is left untouched in that case.
///
/// # Safety
///
/// `project` must be null or point to a live `ProjectHandle`; `dst` must be null or
/// point to `dst_capacity` writable `f32` values valid for the call.
pub unsafe extern "C" fn quercus_render_frame_f32(
	project: *const ProjectHandle,
	viewer: u64,
	time: QuercusRational,
	width: i32,
	height: i32,
	dst: *mut f32,
	dst_capacity: usize,
) -> i32 {
	if project.is_null() || dst.is_null() || width <= 0 || height <= 0 {
		return -1;
	}
	let needed = width as usize * height as usize * 4;
	if dst_capacity < needed {
		return -1;
	}
	let Some(viewer) = NodeId::from_identity(viewer) else {
		return -1;
	};
	let project = unsafe { &*project }.project();
	let Ok(pixels) =
		render_frame_f32_data(project.clone(), viewer, time.to_native(), width, height)
	else {
		return -1;
	};
	unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), dst, needed) };
	needed as i32
}

/// Render a display-ready preview. Returns 0 for sRGB, 1 for BT.2020 PQ
/// and -1 on error. Use the invalid node id for the complete viewer.
/// force_pq requests a shared HDR target for a mixed camera wall.
///
/// # Safety
///
/// project must be null or a live handle. dst must be null or writable
/// for dst_capacity f32 values for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_render_preview_f32(
	project: *const ProjectHandle,
	viewer: u64,
	track: u64,
	time: QuercusRational,
	width: i32,
	height: i32,
	force_pq: bool,
	dst: *mut f32,
	dst_capacity: usize,
) -> i32 {
	unsafe {
		quercus_render_preview_f32_or_fd(
			project,
			viewer,
			track,
			time,
			width,
			height,
			force_pq,
			dst,
			dst_capacity,
			std::ptr::null_mut(),
		)
	}
}

/// Like quercus_render_preview_f32, optionally transferring a one-use Linux
/// Vulkan RGBA32F OPAQUE_FD image in GENERAL layout from EXTERNAL. On success
/// info[6] is fd + 1 (caller owns fd, dst untouched), or zero (dst filled).
/// First 32 bytes are device and driver UUIDs, info[4] is dedicated allocation
/// size and info[5] is the memory type. Same device and driver only.
///
/// # Safety
/// Same requirements as quercus_render_preview_f32. info must be null or
/// writable for seven u64 values without aliasing dst.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_render_preview_f32_or_fd(
	project: *const ProjectHandle,
	viewer: u64,
	track: u64,
	time: QuercusRational,
	width: i32,
	height: i32,
	force_pq: bool,
	dst: *mut f32,
	dst_capacity: usize,
	info: *mut u64,
) -> i32 {
	if !info.is_null() {
		unsafe { info.write_bytes(0, 7) };
	}
	std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		use quercus_core::colormath::{
			OutputColorSpec, WorkingColorSpace, working_to_display_target,
		};
		use quercus_render::eval;
		let (Some(handle), Some(viewer)) =
			(unsafe { project.as_ref() }, NodeId::from_identity(viewer))
		else {
			return -1;
		};
		if dst.is_null() || width <= 0 || height <= 0 || time.den <= 0 || time.num < 0 {
			return -1;
		}
		let Some(count) = (width as usize)
			.checked_mul(height as usize)
			.and_then(|v| v.checked_mul(4))
		else {
			return -1;
		};
		if count > dst_capacity || count > (i32::MAX as usize) / 4 {
			return -1;
		}
		let project = handle.project();
		let time = time.to_native();
		let working = quercus_core::color::pipeline_working_space();
		let render = || {
			if track == crate::node::quercus_node_id_invalid() {
				render_viewer_texture(project, viewer, time, width, height)
			} else {
				let track = NodeId::from_identity(track).ok_or("invalid track")?;
				eval::render_graph_track_frame(project, viewer, track, time, (width, height))
					.map_err(|e| e.to_string())
			}
		};
		let (texture, hdr) = eval::preview_light(render);
		let Ok(texture) = texture else {
			return -1;
		};
		let pq = working == WorkingColorSpace::AcesCg && (hdr || force_pq);
		// The compatibility ABI needs one host copy even for a GPU viewer.
		// Transform before that copy, retaining the source until readback succeeds.
		if let Some(display) = preview_gpu::display_texture(&texture, working, pq)
			&& let quercus_core::texture::Texture::Gpu { ctx, token, .. } = &display
			&& let Some(gpu) = ctx
				.as_any()
				.and_then(|any| any.downcast_ref::<quercus_core::backend::GpuContext>())
		{
			#[cfg(target_os = "linux")]
			if !info.is_null()
				&& display.size() == (width, height)
				&& gpu.export_gl_memory(*token).is_ok()
			{
				use std::os::fd::IntoRawFd;
				// SAFETY: display is a fresh, unshared transform destination. It
				// must never be used again after initiating ownership transfer.
				if let Ok((fd, metadata)) = unsafe { gpu.release_display_fd(*token) } {
					unsafe {
						info.copy_from_nonoverlapping(metadata.as_ptr(), 6);
						info.add(6).write(fd.into_raw_fd() as u64 + 1);
					}
					return i32::from(pq);
				}
				// A failed handoff may have released display. Convert the retained
				// working texture instead, without re-running any plugin.
			} else {
				let out = unsafe { std::slice::from_raw_parts_mut(dst.cast(), count) };
				if gpu.read_display_f32(*token, (width, height), out).is_ok() {
					return i32::from(pq);
				}
			}
			#[cfg(not(target_os = "linux"))]
			{
				let out = unsafe { std::slice::from_raw_parts_mut(dst.cast(), count) };
				if gpu.read_display_f32(*token, (width, height), out).is_ok() {
					return i32::from(pq);
				}
			}
		}
		// Consume the CPU texture instead of cloning a complete frame. The
		// GPU path still needs one download. Neither buffer escapes this call.
		let mut frame = match texture {
			quercus_core::texture::Texture::Cpu(frame) => std::sync::Arc::unwrap_or_clone(frame),
			other => match other.to_frame() {
				Ok(frame) => frame,
				Err(_) => return -1,
			},
		};
		let mut scratch;
		let pixels = if let Some(samples) = preview_samples(&mut frame, width, height) {
			samples
		} else {
			let Ok(packed) = frame_to_f32_samples(&frame, width, height) else {
				return -1;
			};
			scratch = packed;
			scratch.as_mut_slice()
		};
		let target = if pq {
			for pixel in pixels.chunks_exact_mut(4) {
				for c in &mut pixel[..3] {
					*c *= eval::PREVIEW_WHITE;
				}
			}
			OutputColorSpec::from_settings("bt2020", "pq")
		} else {
			OutputColorSpec::from_settings("srgb", "srgb")
		};
		working_to_display_target(pixels, working, target);
		if pixels.len() != count {
			return -1;
		}
		unsafe { std::ptr::copy_nonoverlapping(pixels.as_ptr(), dst, count) };
		i32::from(pq)
	}))
	.unwrap_or(-1)
}

/// Render a sequence or video-footage viewer to an F32 RGBA texture.
///
/// Shared by the F32 frame grab and the GPU display-transform frame grab.
fn render_viewer_texture(
	project: &Arc<Mutex<quercus_node::project::Project>>,
	viewer: NodeId,
	time: quercus_core::Rational,
	width: i32,
	height: i32,
) -> Result<quercus_core::texture::Texture, String> {
	enum Viewer {
		Sequence,
		Footage(String, i32),
	}
	let viewer_kind =
		{
			let guard = project.lock().unwrap_or_else(|e| e.into_inner());
			let entry = guard
				.graph
				.get(viewer)
				.ok_or("viewer node does not exist")?;
			if entry
				.behavior
				.as_any()
				.and_then(|behavior| {
					behavior.downcast_ref::<quercus_node::sequence::SequenceBehavior>()
				})
				.is_some()
			{
				Viewer::Sequence
			} else if let Some(footage) = entry.behavior.as_any().and_then(|behavior| {
				behavior.downcast_ref::<quercus_node::footage::FootageBehavior>()
			}) {
				let (path, stream) = footage
					.video_media(true)
					.ok_or("footage has no video stream")?;
				Viewer::Footage(path, stream)
			} else {
				return Err("viewer is neither a sequence nor video footage".into());
			}
		};
	match viewer_kind {
		Viewer::Sequence => quercus_render::eval::render_graph_frame_with_interactive(
			project,
			viewer,
			time,
			(width, height),
			PixelFormat::F32,
			true,
		),
		Viewer::Footage(filename, stream) => quercus_render::eval::render_footage_frame(
			&filename,
			stream,
			time,
			(width, height),
			PixelFormat::F32,
		),
	}
	.map_err(|e| e.to_string())
}

/// Renders and tightly packs an owned F32 RGBA frame for synchronous callers
/// and asynchronous thumbnail tasks. Keeping stride handling here prevents the
/// C ABI and task DTO from disagreeing about padded GPU readbacks.
pub(crate) fn render_frame_f32_data(
	project: Arc<Mutex<quercus_node::project::Project>>,
	viewer: NodeId,
	time: quercus_core::Rational,
	width: i32,
	height: i32,
) -> Result<Vec<f32>, String> {
	if width <= 0 || height <= 0 {
		return Err("invalid frame dimensions".into());
	}
	let texture = render_viewer_texture(&project, viewer, time, width, height)?;
	let Ok(frame) = texture.to_frame() else {
		return Err("failed to read back the rendered frame".into());
	};
	frame_to_f32_samples(&frame, width, height)
}

/// Borrow a tightly packed, aligned RGBA frame for the display transform.
/// Other layouts keep the existing row-copy path.
fn preview_samples(
	frame: &mut quercus_core::texture::Frame,
	width: i32,
	height: i32,
) -> Option<&mut [f32]> {
	if frame.width != width
		|| frame.height != height
		|| frame.format != PixelFormat::F32
		|| frame.channels != 4
		|| frame.data.len() != frame.allocated_size()
	{
		return None;
	}
	// SAFETY: all bit patterns are valid f32, and the exclusive frame borrow
	// covers the entire slice. Reject a non-aligned allocation or trailing bytes.
	let ([], values, []) = (unsafe { frame.data.align_to_mut::<f32>() }) else {
		return None;
	};
	Some(values)
}

/// Copy a core CPU frame into tight F32 RGBA samples.
fn frame_to_f32_samples(
	frame: &quercus_core::texture::Frame,
	width: i32,
	height: i32,
) -> Result<Vec<f32>, String> {
	let params = frame.video_params();
	if params.width != width
		|| params.height != height
		|| params.format != PixelFormat::F32 as i32
		|| frame.channels != 4
	{
		return Err("render returned an unexpected pixel format".into());
	}
	let tight = width as usize * 4 * 4;
	let row = frame.linesize_bytes().max(tight);
	if frame.data.len() < row * (height as usize - 1) + tight {
		return Err("render returned a truncated pixel buffer".into());
	}
	let mut pixels = vec![0.0f32; width as usize * height as usize * 4];
	let out = unsafe {
		std::slice::from_raw_parts_mut(pixels.as_mut_ptr() as *mut u8, tight * height as usize)
	};
	for y in 0..height as usize {
		out[y * tight..(y + 1) * tight].copy_from_slice(&frame.data[y * row..y * row + tight]);
	}
	Ok(pixels)
}

/// Renders a sequence or video-footage viewer at `time`, applies the
/// project's working → display transform, and writes tight 8-bit RGBA to
/// `dst` (`width*height*4` bytes). Returns the byte count, -1 on failure.
///
/// The transform (ACEScg working space → the requested display gamut and
/// transfer) runs on the GPU through the same pack pass the export uses; the
/// CPU path is the fallback when the render produced no GPU texture. `gamut`
/// and `transfer` are the project's display settings (`"srgb"`, `"displayp3"`,
/// `"bt2020"` / `"srgb"`, `"gamma22"`, `"pq"`, `"hlg"`).
///
/// # Safety
///
/// `project` must be null or point to a live `ProjectHandle`; `gamut`/`transfer`
/// must be null or point to `*_len` readable bytes; `dst` must be null or point
/// to `dst_capacity` writable bytes valid for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_render_frame_rgba8_display(
	project: *const ProjectHandle,
	viewer: u64,
	time: QuercusRational,
	width: i32,
	height: i32,
	gamut: *const u8,
	gamut_len: usize,
	transfer: *const u8,
	transfer_len: usize,
	dst: *mut u8,
	dst_capacity: usize,
) -> i32 {
	if project.is_null() || dst.is_null() || width <= 0 || height <= 0 {
		return -1;
	}
	let needed = width as usize * height as usize * 4;
	if dst_capacity < needed {
		return -1;
	}
	let (Some(gamut), Some(transfer)) = (unsafe { str_arg(gamut, gamut_len) }, unsafe {
		str_arg(transfer, transfer_len)
	}) else {
		return -1;
	};
	let Some(viewer) = NodeId::from_identity(viewer) else {
		return -1;
	};
	let project = unsafe { &*project }.project();
	let working = {
		let guard = project.lock().unwrap_or_else(|e| e.into_inner());
		guard.working_color_space()
	};
	let spec = quercus_core::colormath::OutputColorSpec::from_settings(gamut, transfer);
	let Ok(texture) = render_viewer_texture(&project, viewer, time.to_native(), width, height)
	else {
		return -1;
	};

	// Preferred path: the render produced an F32 GPU texture. Apply the
	// working→display matrix + transfer on the GPU and read back 8-bit RGBA.
	if working != quercus_core::colormath::WorkingColorSpace::SrgbLegacy {
		if let quercus_core::texture::Texture::Gpu {
			token,
			ctx,
			width: tw,
			height: th,
			..
		} = &texture
		{
			if *tw == width && *th == height {
				if let Some(gpu) = ctx
					.as_any()
					.and_then(|any| any.downcast_ref::<quercus_core::backend::GpuContext>())
				{
					let params = quercus_render::eval::display::pack_params(spec);
					if let Ok(frame) = gpu.pack_output_cpu(*token, width, height, 8, &params) {
						let tight = width as usize * 4;
						let row = frame.linesize_bytes().max(tight);
						if frame.data.len() >= row * (height as usize - 1) + tight {
							let out = unsafe { std::slice::from_raw_parts_mut(dst, needed) };
							for y in 0..height as usize {
								out[y * tight..(y + 1) * tight]
									.copy_from_slice(&frame.data[y * row..y * row + tight]);
							}
							return needed as i32;
						}
					}
				}
			}
		}
	}

	// Fallback: CPU readback + the reference row-wise display transform.
	let Ok(mut frame) = texture.to_frame() else {
		return -1;
	};
	if frame.width != width || frame.height != height {
		return -1;
	}
	let out = unsafe { std::slice::from_raw_parts_mut(dst, needed) };
	if quercus_render::eval::display::write_rgba8(&mut frame, working, spec, out).is_err() {
		return -1;
	}
	needed as i32
}

/// The disk cache directory, snprintf-style.
#[unsafe(no_mangle)]
/// Copies the disk cache directory (the configured override, or the default
/// location) into `buf`, `snprintf`-style. Returns the path length in bytes; the
/// output is NUL-terminated and truncated to `buf_len - 1` bytes, with the full
/// length still returned on truncation. A null `buf` or `buf_len == 0` queries the
/// length.
///
/// # Safety
///
/// `buf` must be null or point to at least `buf_len` writable bytes valid for the
/// call.
pub unsafe extern "C" fn quercus_render_disk_cache_path(buf: *mut u8, buf_len: usize) -> i32 {
	copy_str_out(&quercus_render::manager::disk_cache_path(), buf, buf_len)
}

/// The disk cache size in bytes; -1 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_disk_cache_size() -> i64 {
	quercus_render::manager::disk_cache_size().unwrap_or(-1)
}

fn purge_ofx_caches() {
	if let Err(error) = quercus_ofx_plugin::host::Host::global().purge_caches() {
		eprintln!("PurgeCaches during disk-cache eviction failed: {error}");
	}
	quercus_render::ofxhost::request_purge_caches_all();
}

/// Clears the disk cache. False on failure.
#[unsafe(no_mangle)]
/// Clears the disk cache, deleting every cached file rather than only entries over
/// budget. Returns false when the backend reports a failure, including an
/// uninitialized cache manager.
pub extern "C" fn quercus_render_disk_cache_clear() -> bool {
	purge_ofx_caches();
	quercus_render::manager::disk_cache_clear().is_ok()
}

/// The configured disk-cache byte budget (`0` = unlimited).
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_disk_cache_max_bytes() -> i64 {
	quercus_render::manager::disk_cache_max_bytes()
}

/// Sets the disk-cache byte budget (`0` = unlimited, negative clamps to 0)
/// and prunes immediately. False on failure.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_disk_cache_set_max_bytes(max_bytes: i64) -> bool {
	if max_bytes > 0 {
		purge_ofx_caches();
	}
	quercus_render::manager::set_disk_cache_max_bytes(max_bytes).is_ok()
}

/// Points the disk cache at `path` (must be absolute; created when missing).
/// New caches use it; already-constructed caches keep their old directory.
/// False on a null/non-UTF-8/invalid path.
#[unsafe(no_mangle)]
/// Points the disk cache at `path` (a UTF-8, length-delimited byte slice, not
/// NUL-terminated). The path must be absolute; a missing directory is created.
///
/// New caches use the path; already-constructed caches keep their old directory.
/// Returns false on a null/non-UTF-8/invalid path or when the move fails.
///
/// # Safety
///
/// `path` must be null or point to `path_len` readable bytes valid for the call.
pub unsafe extern "C" fn quercus_render_disk_cache_set_path(
	path: *const u8,
	path_len: usize,
) -> bool {
	let Some(path) = (unsafe { str_arg(path, path_len) }) else {
		return false;
	};
	quercus_render::manager::set_disk_cache_path(path).is_ok()
}

/// Prunes the disk cache down to the configured budget; returns the bytes
/// freed, or -1 on failure. A no-op when the budget is unlimited.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_disk_cache_prune() -> i64 {
	if quercus_render::manager::disk_cache_max_bytes() > 0 {
		purge_ofx_caches();
	}
	quercus_render::manager::prune_disk_cache_to(quercus_render::manager::disk_cache_max_bytes())
		.unwrap_or(-1)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn preview_transform_borrows_only_matching_tight_rgba() {
		let mut frame = quercus_core::texture::Frame::dummy();
		frame.width = 3;
		frame.height = 2;
		frame.channels = 4;
		assert!(frame.allocate());
		let addr = frame.data.as_ptr();
		let values = preview_samples(&mut frame, 3, 2).unwrap();
		assert_eq!(values.as_ptr().cast::<u8>(), addr);
		assert_eq!(values.len(), 24);
		values[23] = 0.75;
		assert_eq!(frame_to_f32_samples(&frame, 3, 2).unwrap()[23], 0.75);
		assert!(preview_samples(&mut frame, 2, 3).is_none());
		frame.data.pop();
		assert!(preview_samples(&mut frame, 3, 2).is_none());
		for channels in [3, 5] {
			frame.channels = channels;
			assert!(frame.allocate());
			assert!(preview_samples(&mut frame, 3, 2).is_none());
			assert!(frame_to_f32_samples(&frame, 3, 2).is_err());
		}
	}

	#[test]
	fn disk_cache_clear_purges_live_ofx_instances() {
		let _guard = quercus_core::commonutil::ENV_TEST_LOCK
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		let Some(lib) = quercus_ofx_plugin::bundled_test_plugin() else {
			eprintln!("SKIP: test plugin not built");
			return;
		};
		let root =
			std::env::temp_dir().join(format!("quercus-engine-cache-purge-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&root);
		let platform = if cfg!(target_os = "macos") {
			"MacOS"
		} else if cfg!(target_os = "windows") {
			"Win64"
		} else if cfg!(target_arch = "aarch64") {
			"Linux-aarch64"
		} else {
			"Linux-x86-64"
		};
		let dest = root
			.join("QuercusTest.ofx.bundle")
			.join("Contents")
			.join(platform);
		std::fs::create_dir_all(&dest).unwrap();
		let name = lib.file_name().unwrap();
		std::fs::copy(&lib, dest.join(name)).unwrap();
		let config = root.join("config");
		unsafe { std::env::set_var("QUERCUS_CONFIG_DIR", &config) };
		let marker = root.join("lifecycle.log");
		unsafe { std::env::set_var("QUERCUS_TEST_PLUGIN_LIFECYCLE_MARKER", &marker) };

		let host = quercus_ofx_plugin::host::Host::global();
		host.cache.scan_path(&root).expect("scan test plugin");
		let instance = host
			.create_instance("org.quercus.test-plugin", None)
			.expect("test plugin instance");
		assert!(quercus_render_disk_cache_clear());
		let log = std::fs::read_to_string(&marker).expect("lifecycle marker");
		assert!(
			log.lines().any(|event| event == "purge"),
			"disk-cache clear did not dispatch PurgeCaches: {log}"
		);

		drop(instance);
		host.shutdown();
		unsafe {
			std::env::remove_var("QUERCUS_TEST_PLUGIN_LIFECYCLE_MARKER");
			std::env::remove_var("QUERCUS_CONFIG_DIR");
		}
		let _ = std::fs::remove_dir_all(root);
	}

	/// A fresh sequence renders to transparent black through the C ABI.
	#[test]
	fn render_empty_sequence_frame() {
		unsafe {
			let project = crate::node::quercus_project_new();
			assert!(!project.is_null());
			let (n, nl) = ("Seq".as_ptr(), 3);
			let seq = crate::node::quercus_sequence_create(project, n, nl);
			assert!(crate::node::quercus_node_id_is_valid(seq));

			let (w, h) = (16, 8);
			let mut dst = vec![1.0f32; w * h * 4];
			let written = quercus_render_frame_f32(
				project,
				seq,
				QuercusRational { num: 0, den: 1 },
				w as i32,
				h as i32,
				dst.as_mut_ptr(),
				dst.len(),
			);
			assert_eq!(written, (w * h * 4) as i32);
			assert!(
				dst.iter().all(|&v| v == 0.0),
				"an empty sequence is transparent black"
			);

			// Fail closed: unknown viewer, bad sizes, undersized buffer.
			assert_eq!(
				quercus_render_frame_f32(
					project,
					u64::MAX,
					QuercusRational { num: 0, den: 1 },
					w as i32,
					h as i32,
					dst.as_mut_ptr(),
					dst.len()
				),
				-1
			);
			assert_eq!(
				quercus_render_frame_f32(
					project,
					seq,
					QuercusRational { num: 0, den: 1 },
					0,
					h as i32,
					dst.as_mut_ptr(),
					dst.len()
				),
				-1
			);
			assert_eq!(
				quercus_render_frame_f32(
					project,
					seq,
					QuercusRational { num: 0, den: 1 },
					w as i32,
					h as i32,
					dst.as_mut_ptr(),
					4
				),
				-1
			);
			crate::node::quercus_project_release(project);
		}
	}

	/// Manager lifecycle + swizzle + textengine install.
	#[test]
	fn manager_lifecycle_and_swizzle() {
		// The manager may already be initialized (the export test);
		// either way a second init is rejected and invalid backends fail.
		let was = quercus_render_manager_is_initialized();
		if !was {
			assert!(quercus_render_manager_init(QUERCUS_RENDER_BACKEND_THREADS));
		}
		assert!(quercus_render_manager_is_initialized());
		assert!(
			!quercus_render_manager_init(QUERCUS_RENDER_BACKEND_THREADS),
			"double init rejected"
		);
		assert!(!quercus_render_manager_init(99), "invalid backend rejected");
		quercus_render_textengine_install();
		quercus_render_textengine_install();
		// No shutdown: other tests may be using the manager.

		let src = [10u8, 20, 30, 255, 1, 2, 3, 4];
		let mut dst = [0u8; 8];
		assert!(unsafe {
			quercus_render_swizzle_bgra8_to_rgba8(src.as_ptr(), dst.as_mut_ptr(), 2)
		});
		assert_eq!(dst, [30, 20, 10, 255, 3, 2, 1, 4]);
		assert!(!unsafe {
			quercus_render_swizzle_bgra8_to_rgba8(std::ptr::null(), dst.as_mut_ptr(), 2)
		});
	}

	#[test]
	fn disk_cache_entry_points_are_safe() {
		let mut buf = [0u8; 1024];
		let n = unsafe { quercus_render_disk_cache_path(buf.as_mut_ptr(), buf.len()) };
		assert!(n > 0);
		// Size/clear are environment-dependent; they must not panic and
		// report a coherent shape.
		let size = quercus_render_disk_cache_size();
		assert!(size >= -1);
	}
}

/// Start the render/decode thread pipeline with a dedicated OFX rendering
/// process. Discovery and UI calls remain local. Shutdown the manager after
/// all external renders finish, before unloading plugins.
/// # Safety
/// Supply a readable UTF-8 absolute path to a trusted quercus-worker.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_render_manager_init_ofx_worker(
	worker: *const u8,
	worker_len: usize,
) -> bool {
	let Some(path) = (unsafe { crate::codec::str_arg(worker, worker_len) }) else {
		return false;
	};
	quercus_render::manager::RenderManager::init_with_ofx_worker(std::path::Path::new(path)).is_ok()
}
