//! Safe wrapper over the engine's render C ABI (`quercus_render_*`):
//! render a project's viewer frame (CPU, F32 RGBA) and manage the disk
//! cache.
//!
//! [`render_frame_f32`] is the headless frame-grab a functional plugin
//! builds on. OFX effect nodes on the graph need the plugin executor
//! installed first ([`crate::ofx::scan`] +
//! [`crate::ofx::install_render_executor`]).

use std::ffi::c_void;
use std::path;

use crate::codec::string_out;
use crate::node::{NodeId, Project};
use crate::types::Rational;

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
	fn quercus_render_preview_f32_or_fd(
		project: *const c_void,
		viewer: u64,
		track: u64,
		time: Rational,
		width: i32,
		height: i32,
		force_pq: bool,
		dst: *mut f32,
		dst_capacity: usize,
		info: *mut u64,
	) -> i32;
	fn quercus_render_preview_f32(
		project: *const c_void,
		viewer: u64,
		track: u64,
		time: Rational,
		width: i32,
		height: i32,
		force_pq: bool,
		dst: *mut f32,
		dst_capacity: usize,
	) -> i32;
	fn quercus_render_frame_f32(
		project: *const c_void,
		viewer: u64,
		time: Rational,
		width: i32,
		height: i32,
		dst: *mut f32,
		dst_capacity: usize,
	) -> i32;
	fn quercus_render_frame_rgba8_display(
		project: *const c_void,
		viewer: u64,
		time: Rational,
		width: i32,
		height: i32,
		gamut: *const u8,
		gamut_len: usize,
		transfer: *const u8,
		transfer_len: usize,
		dst: *mut u8,
		dst_capacity: usize,
	) -> i32;
	fn quercus_render_disk_cache_path(buf: *mut u8, buf_len: usize) -> i32;
	fn quercus_render_disk_cache_size() -> i64;
	fn quercus_render_disk_cache_clear() -> bool;
	fn quercus_render_disk_cache_max_bytes() -> i64;
	fn quercus_render_disk_cache_set_max_bytes(max_bytes: i64) -> bool;
	fn quercus_render_disk_cache_set_path(path: *const u8, path_len: usize) -> bool;
	fn quercus_render_disk_cache_prune() -> i64;
	fn quercus_render_manager_init(backend: i32) -> bool;
	fn quercus_render_manager_is_initialized() -> bool;
	fn quercus_render_manager_shutdown();
	fn quercus_render_manager_poll();
	fn quercus_render_manager_set_workspace_size(width: i32, height: i32, fps: u32);
	fn quercus_render_manager_set_inline_project(project: *const c_void) -> bool;
	fn quercus_render_manager_set_graph_snapshot(project: *const c_void, revision: u64) -> bool;
	fn quercus_render_manager_resync_graph_snapshot(project: *const c_void, revision: u64) -> bool;
	fn quercus_render_release_cached_decoders();
	fn quercus_render_manager_clear_graph_snapshot();
	fn quercus_render_gpu_shutdown() -> bool;
	fn quercus_render_gpu_init(backend_kind: i32) -> bool;
	fn quercus_render_gpu_install(
		wgpu_device: *const c_void,
		wgpu_queue: *const c_void,
		backend_kind: i32,
	) -> bool;
	fn quercus_render_gpu_kind() -> i32;
	fn quercus_render_gpu_is_adopted() -> bool;
	fn quercus_render_gpu_host_installed() -> bool;
	fn quercus_render_gpu_mark_host() -> bool;
	fn quercus_render_gpu_set_display_transform_required(required: bool);
	fn quercus_render_gpu_set_display_lut(
		edge: u32,
		lo: *const f32,
		hi: *const f32,
		data: *const f32,
		len: usize,
	) -> bool;
	fn quercus_render_textengine_install();
	fn quercus_render_textengine_add_font_data(bytes: *const u8, len: usize) -> bool;
	fn quercus_render_textengine_add_font_dir(path: *const u8, path_len: usize) -> bool;
	fn quercus_render_textengine_font_family_count() -> i32;
	fn quercus_render_textengine_font_family_at(index: i32, buf: *mut u8, buf_len: usize) -> i32;
	fn quercus_render_textengine_font_option_count() -> i32;
	fn quercus_render_textengine_font_option_display_at(
		index: i32,
		buf: *mut u8,
		buf_len: usize,
	) -> i32;
	fn quercus_render_textengine_font_option_family_at(
		index: i32,
		buf: *mut u8,
		buf_len: usize,
	) -> i32;
	fn quercus_render_swizzle_bgra8_to_rgba8(
		src: *const u8,
		dst: *mut u8,
		pixel_count: usize,
	) -> bool;
}

/// Render a display-ready preview, returning tight RGBA pixels and a PQ flag.
///
/// SDR is sRGB. HDR uses BT.2020 PQ with 203 nit reference white. Pass
/// `None` for the entire viewer or a video track for an isolated angle.
/// `force_pq` unifies mixed angles in a linear working space.
pub fn render_preview_f32(
	project: &Project,
	viewer: NodeId,
	track: Option<NodeId>,
	time: Rational,
	size: (u32, u32),
	force_pq: bool,
) -> Option<(Vec<f32>, bool)> {
	let count = size.0.checked_mul(size.1)?.checked_mul(4)?;
	if count == 0 || count > i32::MAX as u32 / 4 {
		return None;
	}
	let mut dst = vec![0.0; count as usize];
	let signal = unsafe {
		quercus_render_preview_f32(
			project.as_raw(),
			viewer.raw(),
			track.unwrap_or(NodeId::INVALID).raw(),
			time,
			size.0 as i32,
			size.1 as i32,
			force_pq,
			dst.as_mut_ptr(),
			dst.len(),
		)
	};
	(signal >= 0).then_some((dst, signal == 1))
}

/// A completed preview. CPU pixels are written into the caller's scratch
/// buffer only when no Vulkan allocation was exported.
#[cfg(target_os = "linux")]
pub struct DisplayAllocation {
	/// File descriptor owned until successful import or drop.
	pub fd: std::os::fd::OwnedFd,
	/// Vulkan physical device UUID of the producer.
	pub device_uuid: [u8; 16],
	/// Vulkan driver UUID of the producer.
	pub driver_uuid: [u8; 16],
	/// Dedicated allocation size in bytes.
	pub size: u64,
	/// Device-local memory type index used by the producer.
	pub memory_type: u32,
}

/// Render display-referred RGBA32F, optionally exporting Linux Vulkan OPAQUE_FD.
/// The C caller supplies a valid fallback buffer and either NULL or seven u64s
/// for info. On success `info[6]` is zero for CPU output, otherwise fd + 1
/// (caller owns the fd and the pixels buffer is untouched). The first 32 bytes
/// hold device and driver UUIDs, `info[4]` holds allocation bytes and `info[5]` the
/// memory type index. Import only on a matching device and driver, acquire from
/// EXTERNAL in GENERAL layout. Signal 0 is sRGB, 1 is BT.2020 PQ, -1 is failure.
#[cfg(target_os = "linux")]
pub fn render_preview_f32_or_fd(
	project: &Project,
	viewer: NodeId,
	track: Option<NodeId>,
	time: Rational,
	size: (u32, u32),
	force_pq: bool,
	pixels: &mut [f32],
) -> Option<(Option<DisplayAllocation>, bool)> {
	use std::os::fd::{FromRawFd, OwnedFd};
	let mut info = [0_u64; 7];
	let signal = unsafe {
		quercus_render_preview_f32_or_fd(
			project.as_raw(),
			viewer.raw(),
			track.unwrap_or(NodeId::INVALID).raw(),
			time,
			size.0.try_into().ok()?,
			size.1.try_into().ok()?,
			force_pq,
			pixels.as_mut_ptr(),
			pixels.len(),
			info.as_mut_ptr(),
		)
	};
	if signal < 0 {
		return None;
	}
	let allocation = if info[6] == 0 {
		None
	} else {
		// SAFETY: the ABI transfers a fresh, completed allocation to the caller.
		let fd = unsafe { OwnedFd::from_raw_fd((info[6] - 1).try_into().ok()?) };
		let uuid = |i: usize| {
			let mut bytes = [0; 16];
			bytes[..8].copy_from_slice(&info[i].to_ne_bytes());
			bytes[8..].copy_from_slice(&info[i + 1].to_ne_bytes());
			bytes
		};
		Some(DisplayAllocation {
			fd,
			device_uuid: uuid(0),
			driver_uuid: uuid(2),
			size: info[4],
			memory_type: info[5].try_into().ok()?,
		})
	};
	Some((allocation, signal == 1))
}

/// Renders a sequence or video-footage viewer at `time`, returning tight
/// F32 RGBA pixels (`width*height*4` floats). None on failure (unknown
/// viewer, invalid size, render error).
///
/// **Color space**: the returned samples are in the project's *working*
/// color space (ACEScg linear by default), not display/sRGB. Writing them
/// straight to PNG makes the image look dark (a working-space 0.18 can map
/// to a very different display code). Apply
/// [`crate::utils::working_to_display_target`] with the project's working
/// and delivery color spaces before display, or use the same transform the
/// export pipeline uses.
pub fn render_frame_f32(
	project: &Project,
	viewer: NodeId,
	time: Rational,
	size: (u32, u32),
) -> Option<Vec<f32>> {
	let (w, h) = size;
	if w == 0 || h == 0 {
		return None;
	}
	let mut dst = vec![0.0f32; (w * h * 4) as usize];
	let written = unsafe {
		quercus_render_frame_f32(
			project.as_raw(),
			viewer.raw(),
			time,
			w as i32,
			h as i32,
			dst.as_mut_ptr(),
			dst.len(),
		)
	};
	if written < 0 {
		return None;
	}
	dst.truncate(written as usize);
	Some(dst)
}

/// Renders a viewer frame with the project's working → display transform
/// applied on the GPU, returning tight 8-bit RGBA (`width*height*4` bytes).
///
/// `gamut` and `transfer` are the project's display settings (`"srgb"`,
/// `"displayp3"`, `"bt2020"` / `"srgb"`, `"gamma22"`, `"pq"`, `"hlg"`). This
/// replaces [`crate::utils::working_to_display_target`] for display output:
/// the ACEScg → display matrix and transfer run inside the render's GPU pack
/// pass, so no per-pixel CPU transform is needed. `None` on failure (unknown
/// viewer, invalid size, or a render error).
pub fn render_frame_rgba8_display(
	project: &Project,
	viewer: NodeId,
	time: Rational,
	size: (u32, u32),
	gamut: &str,
	transfer: &str,
) -> Option<Vec<u8>> {
	let (w, h) = size;
	if w == 0 || h == 0 {
		return None;
	}
	let mut dst = vec![0u8; (w * h * 4) as usize];
	let written = unsafe {
		quercus_render_frame_rgba8_display(
			project.as_raw(),
			viewer.raw(),
			time,
			w as i32,
			h as i32,
			gamut.as_ptr(),
			gamut.len(),
			transfer.as_ptr(),
			transfer.len(),
			dst.as_mut_ptr(),
			dst.len(),
		)
	};
	if written <= 0 || written as usize > dst.len() {
		return None;
	}
	dst.truncate(written as usize);
	Some(dst)
}

/// Returns the disk cache directory currently in use.
///
/// That is the override installed by `disk_cache_set_path`, or the platform
/// default location when none was set. The path is copied out as an owned string
/// and is empty when the engine cannot produce it.
pub fn disk_cache_path() -> String {
	string_out(|buf, len| unsafe { quercus_render_disk_cache_path(buf, len) }).unwrap_or_default()
}

/// The disk cache size in bytes.
pub fn disk_cache_size() -> Option<i64> {
	let size = unsafe { quercus_render_disk_cache_size() };
	(size >= 0).then_some(size)
}

/// Clears the disk cache, deleting every cached file rather than only entries
/// over the configured budget.
///
/// Returns `false` when the cache directory cannot be removed or recreated (an
/// I/O failure) and `true` on success; the directory is recreated empty, so a
/// missing directory simply becomes an empty one.
pub fn disk_cache_clear() -> bool {
	unsafe { quercus_render_disk_cache_clear() }
}

/// The configured disk-cache byte budget (`0` = unlimited).
pub fn disk_cache_max_bytes() -> i64 {
	unsafe { quercus_render_disk_cache_max_bytes() }
}

/// Sets the disk-cache byte budget (`0` = unlimited) and prunes immediately.
pub fn disk_cache_set_max_bytes(max_bytes: i64) -> bool {
	unsafe { quercus_render_disk_cache_set_max_bytes(max_bytes) }
}

/// Points the disk cache at `path` (absolute; created when missing). Only
/// caches created afterwards use it.
pub fn disk_cache_set_path(path: &str) -> bool {
	unsafe { quercus_render_disk_cache_set_path(path.as_ptr(), path.len()) }
}

/// Prunes the disk cache to the configured budget; returns bytes freed.
pub fn disk_cache_prune() -> Option<i64> {
	let freed = unsafe { quercus_render_disk_cache_prune() };
	(freed >= 0).then_some(freed)
}

/// The render backend for [`manager_init`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderBackend {
	/// The `QUERCUS_PIPELINE` environment default (the process pool unless
	/// overridden).
	Default,
	/// The inline backend: jobs run synchronously on the calling
	/// thread — the only backend that works without the quercus-worker
	/// binary (e.g. a plugin process).
	Threads,
	/// The M1 thread pipeline (one render thread + one decode thread,
	/// in-process).
	Pipeline,
	/// The process-isolated quercus-worker pool (needs the quercus-worker
	/// binary).
	Processes,
}

/// Initializes the process-wide render manager. The render/export
/// tasks ([`crate::task::export`]) need a manager — or a worker pool —
/// to render. False when already initialized.
pub fn manager_init(backend: RenderBackend) -> bool {
	let backend = match backend {
		RenderBackend::Default => 0,
		RenderBackend::Threads => 1,
		RenderBackend::Pipeline => 2,
		RenderBackend::Processes => 3,
	};
	unsafe { quercus_render_manager_init(backend) }
}

/// Whether the render manager is initialized.
pub fn manager_is_initialized() -> bool {
	unsafe { quercus_render_manager_is_initialized() }
}

/// Shuts the render manager down (drains pending work).
pub fn manager_shutdown() {
	unsafe { quercus_render_manager_shutdown() }
}

/// Pumps the manager's completion dispatcher; call once per UI tick.
pub fn manager_poll() {
	unsafe { quercus_render_manager_poll() }
}

/// Sizes the worker pool's per-frame workspace for the current sequence.
///
/// `width`/`height` are the output dimensions in pixels (both must be positive)
/// and `fps` the sequence frame rate (must be non-zero); the per-worker slot size
/// and worker target grow with the pixel count. A no-op for non-positive sizes,
/// zero `fps`, or when no render manager has been initialized.
pub fn manager_set_workspace_size(width: i32, height: i32, fps: u32) {
	unsafe { quercus_render_manager_set_workspace_size(width, height, fps) }
}

/// Points the inline backend at the live project (same shared project).
pub fn manager_set_inline_project(project: &Project) -> bool {
	unsafe { quercus_render_manager_set_inline_project(project.as_raw()) }
}

/// Uploads the project snapshot at `revision` to the worker pool.
pub fn manager_set_graph_snapshot(project: &Project, revision: u64) -> bool {
	unsafe { quercus_render_manager_set_graph_snapshot(project.as_raw(), revision) }
}

/// Re-uploads the snapshot although the undo revision did not change.
pub fn manager_resync_graph_snapshot(project: &Project, revision: u64) -> bool {
	unsafe { quercus_render_manager_resync_graph_snapshot(project.as_raw(), revision) }
}

/// Releases cached inline decoders and decoded frames across the process. Active renders retain
/// their own references. Stop scheduling and drain outstanding work first
/// when replacing source files on platforms with mandatory file locks.
pub fn release_cached_decoders() {
	unsafe { quercus_render_release_cached_decoders() }
}

/// Drops the manager's current snapshot (project close).
pub fn manager_clear_graph_snapshot() {
	unsafe { quercus_render_manager_clear_graph_snapshot() }
}

// ---------------------------------------------------------------------------
// GPU device sharing (zero-copy present)
// ---------------------------------------------------------------------------

/// The engine's wgpu backend selection (the C ABI `BackendKind` values).
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuBackend {
	/// Resolve automatically (Metal → Vulkan → GL → CPU).
	Auto = 0,
	/// Metal (macOS primary).
	Metal = 1,
	/// Vulkan.
	Vulkan = 2,
	/// OpenGL (legacy fallback).
	Gl = 3,
	/// CPU fallback (no adapter).
	Cpu = 4,
}

impl GpuBackend {
	/// A `GpuBackend` from its C ABI discriminant; `None` outside 0..=4.
	pub const fn from_i32(value: i32) -> Option<Self> {
		match value {
			0 => Some(Self::Auto),
			1 => Some(Self::Metal),
			2 => Some(Self::Vulkan),
			3 => Some(Self::Gl),
			4 => Some(Self::Cpu),
			_ => None,
		}
	}
}

/// Initializes the engine-owned shared GPU context with the requested
/// backend, before the first render. Unlike [`gpu_install`] this needs no
/// host wgpu device/queue pointers, so pure C hosts can use it too: the
/// engine creates and owns the device exactly like the lazy first-render
/// path, just eagerly and with an explicit backend choice.
///
/// Only the first initialization chooses the backend — once the shared
/// context exists (an earlier init, render, or adopt), later calls are
/// no-ops. Returns whether a GPU context is available afterwards; `false`
/// means rendering stays on the CPU path (requesting [`GpuBackend::Cpu`]
/// therefore always returns `false`). Does not set the host-installed
/// flag: call [`gpu_mark_host`] for the hardware-surface import gate.
/// A driver panic during device creation is contained and reported as
/// `false`.
pub fn gpu_init(backend: GpuBackend) -> bool {
	unsafe { quercus_render_gpu_init(backend as i32) }
}

/// Hands the host's wgpu device/queue to the engine so the render thread
/// creates its textures on the presenter's device (zero-copy present).
///
/// `device` and `queue` must point to live `wgpu::Device` / `wgpu::Queue`
/// values from the **same wgpu major version (29)** the engine was built
/// with; mixing major versions is undefined behavior. Cast the
/// references, for example:
///
/// ```ignore
/// let device_ptr = (&device as *const wgpu::Device) as *const std::ffi::c_void;
/// let queue_ptr = (&queue as *const wgpu::Queue) as *const std::ffi::c_void;
/// let installed = unsafe { gpu_install(device_ptr, queue_ptr, GpuBackend::Vulkan) };
/// ```
///
/// The engine clones the handles and takes no ownership: the host keeps
/// the device/queue (the engine's clones keep them alive afterwards), and
/// only has to keep the values alive for the duration of this call.
///
/// **Timing**: call before the first render/thumbnail. The engine refuses
/// an install once its shared context has created GPU resources (returns
/// `false`; presentation then falls back to a staging readback), and
/// returns `false` for null pointers. This SDK deliberately does not
/// depend on wgpu, so the pointers cross as `c_void`.
///
/// # Safety
///
/// Both pointers must be non-null and point to live, aligned
/// `wgpu::Device` / `wgpu::Queue` values of the wgpu generation the
/// engine was built with.
pub unsafe fn gpu_install(
	device: *const c_void,
	queue: *const c_void,
	backend: GpuBackend,
) -> bool {
	// SAFETY: the caller upholds the pointer/lifetime contract above.
	unsafe { quercus_render_gpu_install(device, queue, backend as i32) }
}

/// The engine's active GPU backend, or `None` when no context exists.
pub fn gpu_kind() -> Option<GpuBackend> {
	GpuBackend::from_i32(unsafe { quercus_render_gpu_kind() })
}

/// True when the engine renders on a host-adopted device (zero-copy
/// present); false when no context exists or the engine created its own.
pub fn gpu_is_adopted() -> bool {
	unsafe { quercus_render_gpu_is_adopted() }
}

/// True when the host installed or marked the shared render device.
pub fn gpu_host_installed() -> bool {
	unsafe { quercus_render_gpu_host_installed() }
}

/// Declares whether the host applies a display/output transform on the CPU.
/// The engine then stages GPU frames to CPU bytes so the host's LUT remains
/// authoritative; false keeps the final texture zero-copy.
pub fn gpu_set_display_transform_required(required: bool) {
	unsafe { quercus_render_gpu_set_display_transform_required(required) };
}

/// Installs the CPU-baked working-space to display 3D LUT on the adopted GPU.
///
/// `edge` is the cube edge (samples per axis), `lo`/`hi` are the working-space RGB
/// values at the cube's first/last corner and `data` is the flattened `edge^3 * 3`
/// f32 table in the engine's red-major order. Returns `false` when the table
/// length does not match `edge` (or `edge^3 * 3` overflows), when no host-adopted
/// GPU context exists (nothing is installed and the CPU path stays authoritative),
/// or when the GPU upload fails.
pub fn gpu_set_display_lut(edge: u32, lo: &[f32; 3], hi: &[f32; 3], data: &[f32]) -> bool {
	unsafe {
		quercus_render_gpu_set_display_lut(
			edge,
			lo.as_ptr(),
			hi.as_ptr(),
			data.as_ptr(),
			data.len(),
		)
	}
}

/// Declares the engine-created shared context as the host's render device
/// (macOS/Windows, where the windowing layer does not hand out its wgpu
/// device); creates the context on first use. False without an adapter.
pub fn gpu_mark_host() -> bool {
	unsafe { quercus_render_gpu_mark_host() }
}

/// Installs the text measure/render backends (idempotent; text nodes
/// render empty without them).
pub fn textengine_install() {
	unsafe { quercus_render_textengine_install() }
}

/// Adds a font file's bytes to the shared text backend; the next
/// [`font_families`] call includes its families. Empty data is rejected.
pub fn textengine_add_font_data(bytes: &[u8]) -> bool {
	if bytes.is_empty() {
		return false;
	}
	unsafe { quercus_render_textengine_add_font_data(bytes.as_ptr(), bytes.len()) }
}

/// Adds every font file under `path` (recursively) to the shared text
/// backend. False for a missing/non-directory path.
pub fn textengine_add_font_dir(path: &path::Path) -> bool {
	let Some(path) = path.to_str() else {
		return false;
	};
	unsafe { quercus_render_textengine_add_font_dir(path.as_ptr(), path.len()) }
}

/// System font families from the same backend used by render workers.
pub fn font_families() -> Vec<String> {
	let count = unsafe { quercus_render_textengine_font_family_count() }.max(0);
	(0..count)
		.filter_map(|index| {
			string_out(|buf, len| unsafe {
				quercus_render_textengine_font_family_at(index, buf, len)
			})
		})
		.collect()
}

/// Font choices as `(full display name, shaping family)` pairs.
pub fn font_options() -> Vec<(String, String)> {
	let count = unsafe { quercus_render_textengine_font_option_count() }.max(0);
	(0..count)
		.filter_map(|index| {
			let display = string_out(|buf, len| unsafe {
				quercus_render_textengine_font_option_display_at(index, buf, len)
			})?;
			let family = string_out(|buf, len| unsafe {
				quercus_render_textengine_font_option_family_at(index, buf, len)
			})?;
			Some((display, family))
		})
		.collect()
}

/// Swizzles BGRA8 pixels to RGBA8 (B/G/R/A -> R/G/B/A; alpha passes through).
///
/// `src` and `dst` must have equal lengths, a multiple of 4, and must not
/// overlap; `dst` is written in full. Returns `false` without writing when the
/// lengths differ, when the length is not a multiple of 4, or when the engine
/// reports a null buffer; an empty pair of buffers is a successful no-op.
pub fn swizzle_bgra8_to_rgba8(src: &[u8], dst: &mut [u8]) -> bool {
	if src.len() != dst.len() || !src.len().is_multiple_of(4) {
		return false;
	}
	unsafe { quercus_render_swizzle_bgra8_to_rgba8(src.as_ptr(), dst.as_mut_ptr(), src.len() / 4) }
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn render_empty_sequence_frame() {
		let project = Project::new();
		let sequence = project.create_sequence("Seq").expect("sequence");
		let frame = render_frame_f32(&project, sequence, Rational::new(0, 1), (16, 8))
			.expect("an empty sequence renders");
		assert_eq!(frame.len(), 16 * 8 * 4);
		assert!(frame.iter().all(|&v| v == 0.0), "transparent black");
		// An unknown viewer fails closed.
		assert!(
			render_frame_f32(&project, NodeId::INVALID, Rational::new(0, 1), (16, 8)).is_none()
		);
	}

	#[test]
	fn disk_cache_entry_points_are_safe() {
		assert!(!disk_cache_path().is_empty());
		let _ = disk_cache_size();
	}

	#[test]
	fn manager_and_swizzle() {
		let was = manager_is_initialized();
		if !was {
			assert!(manager_init(RenderBackend::Threads));
		}
		assert!(manager_is_initialized());
		assert!(
			!manager_init(RenderBackend::Threads),
			"double init rejected"
		);

		let src = [10u8, 20, 30, 255];
		let mut dst = [0u8; 4];
		assert!(swizzle_bgra8_to_rgba8(&src, &mut dst));
		assert_eq!(dst, [30, 20, 10, 255]);
		assert!(!swizzle_bgra8_to_rgba8(&src, &mut dst[..3]));
	}

	#[test]
	fn gpu_init_is_idempotent_and_matches_kind() {
		let available = gpu_init(GpuBackend::Auto);
		assert_eq!(available, gpu_kind().is_some());
		assert_eq!(available, gpu_init(GpuBackend::Auto), "init is idempotent");
	}

	#[test]
	fn text_backend_install_and_font_families() {
		textengine_install();
		let families = font_families();
		assert!(!families.is_empty(), "the host exposes font families");
		assert!(families.iter().all(|name| !name.is_empty()));
		assert_eq!(
			families,
			font_families(),
			"the engine caches the enumeration"
		);
		let options = font_options();
		assert!(!options.is_empty());
		assert!(
			options
				.iter()
				.all(|(display, family)| { !display.is_empty() && !family.is_empty() })
		);
	}
}

/// Permanently release the process GPU slot after stopping all render clients.
/// Call only at process exit. Repeated calls are safe.
pub fn gpu_shutdown() -> bool {
	unsafe { quercus_render_gpu_shutdown() }
}

unsafe extern "C" {
	fn quercus_render_manager_init_ofx_worker(worker: *const u8, worker_len: usize) -> bool;
}

/// Start the thread pipeline with OFX rendering in a trusted quercus-worker (absolute UTF-8 path). Discovery and UI remain local. Success confirms spawn and handshake write, not plugin readiness. Drain external renders before manager shutdown.
pub fn manager_init_ofx_worker(worker: &path::Path) -> bool {
	let Some(path) = worker.to_str() else {
		return false;
	};
	unsafe { quercus_render_manager_init_ofx_worker(path.as_ptr(), path.len()) }
}
