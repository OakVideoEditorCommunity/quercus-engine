//! Owned video frames with explicit source and pixel-format metadata.

use crate::render;
use quercus_core::backend;
use quercus_core::texture;
use quercus_core::wgpu;
use quercus_render::eval;
use quercus_render::procpool;
use std::ffi;
use std::ptr;
pub(crate) mod montage;

use quercus_core::{PixelFormat, Rational};
use quercus_node::footage::FootageBehavior;
use quercus_node::id::NodeId;
use quercus_node::project::Project;
use quercus_node::sequence::SequenceBehavior;
use quercus_render::manager::RenderManager;
use quercus_render::ticket::{TicketPayload, VideoTicketParams};

use std::sync::atomic::{AtomicBool, Ordering};

/// True when the host applies a display/output transform on the CPU. The
/// engine then must not hand back a working-space texture as the final
/// presentation surface; it stages the pixels so the host's LUT runs.
static HOST_DISPLAY_TRANSFORM_REQUIRED: AtomicBool = AtomicBool::new(true);

/// Tell the engine whether the host will apply a display/output transform.
/// When true (the safe default), GPU textures are staged to CPU bytes so the
/// host's color-managed path remains authoritative. When false, the engine
/// keeps the final texture zero-copy.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_render_gpu_set_display_transform_required(required: bool) {
	HOST_DISPLAY_TRANSFORM_REQUIRED.store(required, Ordering::Release);
}

use crate::handle::NativeMirror;
use montage::{
	clamp_render_size, preview_media, requires_graph_mode, single_track_video_montage,
	video_montage_with_adjustments,
};

#[cfg(target_os = "linux")]
struct ExternalAllocation {
	fd: std::os::fd::OwnedFd,
	metadata: [u64; 6],
}

/// Original producer of an owned frame's bytes.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameOrigin {
	Cpu = 0,
	Gpu = 1,
	SharedMemory = 2,
}

/// Wire format of an owned frame's byte buffer.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoPixelFormat {
	F32Rgba = 0,
	Bgra8 = 1,
}

/// Owned bytes and geometry for one video frame.
#[derive(Clone)]
pub struct VideoBufferData {
	pub width: i32,
	pub height: i32,
	pub linesize: i32,
	pub origin: FrameOrigin,
	pub pixel_format: VideoPixelFormat,
	pub bytes: Vec<u8>,
	// Keep the display texture leased until the playback client supplies its
	// output buffer. Avoid staging two additional full-frame CPU allocations.
	playback_display: Option<texture::Texture>,
	/// Optional zero-copy presentation texture. When present the bytes are
	/// empty and the host should sample this texture directly instead of
	/// copying pixels.
	pub gpu_texture: Option<std::sync::Arc<wgpu::Texture>>,
	gpu_context: Option<std::sync::Arc<backend::GpuContext>>,
	cpu_bytes: std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>>,
	is_pq: bool,
	#[cfg(target_os = "linux")]
	external: std::sync::Arc<std::sync::Mutex<Option<ExternalAllocation>>>,
}

impl std::fmt::Debug for VideoBufferData {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("VideoBufferData")
			.field("width", &self.width)
			.field("height", &self.height)
			.field("linesize", &self.linesize)
			.field("origin", &self.origin)
			.field("pixel_format", &self.pixel_format)
			.field("byte_count", &self.cpu_byte_count())
			.field("has_gpu_texture", &self.gpu_texture.is_some())
			.finish()
	}
}

/// Video metadata without the variable-length byte buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoBufferMetadata {
	/// Frame width in pixels.
	pub width: i32,
	/// Frame height in pixels.
	pub height: i32,
	/// Bytes per scanline in the owned buffer.
	pub linesize: i32,
	/// Producer that supplied the original pixels.
	pub origin: FrameOrigin,
	/// Byte layout of the owned pixels.
	pub pixel_format: VideoPixelFormat,
	/// Number of bytes in the owned buffer.
	pub byte_count: usize,
}

impl VideoBufferData {
	fn metadata(&self) -> VideoBufferMetadata {
		VideoBufferMetadata {
			width: self.width,
			height: self.height,
			linesize: self.linesize,
			origin: self.origin,
			pixel_format: self.pixel_format,
			byte_count: self.cpu_byte_count(),
		}
	}

	fn cpu_byte_count(&self) -> usize {
		if self.bytes.is_empty() && (self.gpu_texture.is_some() || self.playback_display.is_some()) {
			return self.width.max(0) as usize * self.height.max(0) as usize * 16;
		}
		self.bytes.len()
	}

	/// Run `f` on the frame's CPU bytes, materialising them if needed.
	///
	/// Returns `Some` with `f`'s result when CPU bytes are available: either the
	/// owned `bytes`, or — for a GPU-only frame — a download of `gpu_texture`
	/// through
	/// [`quercus_core::backend::GpuContext::download_shared_texture`], cached in
	/// `cpu_bytes` so later calls do not read the GPU again. Returns `None` when
	/// the frame has neither bytes nor both a GPU texture and its context, or when
	/// the download fails.
	fn with_cpu_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
		if !self.bytes.is_empty() {
			return Some(f(&self.bytes));
		}
		let gpu = self.gpu_context.as_ref()?;
		let texture = self.gpu_texture.as_ref()?;
		let mut cache = self.cpu_bytes.lock().unwrap_or_else(|e| e.into_inner());
		if cache.is_none() {
			let frame = gpu
				.download_shared_texture(
					texture,
					texture.format(),
					self.width as u32,
					self.height as u32,
				)
				.ok()?;
			*cache = Some(frame.data);
		}
		cache.as_deref().map(f)
	}
}

/// Opaque reference-counted video result.
pub struct VideoBufferHandle {
	pub(crate) data: VideoBufferData,
}

crate::export_handle!(
	VideoBufferHandle,
	quercus_video_buffer_add_ref,
	quercus_video_buffer_release
);

impl VideoBufferHandle {
	/// Wrap an owned [`VideoBufferData`] in a handle and return it as a raw
	/// pointer for the C ABI.
	///
	/// The reference count starts at one; the caller releases it with
	/// `quercus_video_buffer_release` (generated by `export_handle!`) and may add
	/// references with `quercus_video_buffer_add_ref`.
	pub(crate) fn from_data(data: VideoBufferData) -> *const Self {
		crate::handle::into_ffi(Self { data })
	}
}

/// Geometry, source, pixel format and byte count of a video frame.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct QuercusVideoBufferInfo {
	/// Frame width in pixels.
	pub width: i32,
	/// Frame height in pixels.
	pub height: i32,
	/// Bytes per scanline in the owned buffer.
	pub linesize: i32,
	/// `FrameOrigin` discriminant.
	pub origin: i32,
	/// `VideoPixelFormat` discriminant.
	pub pixel_format: i32,
	/// Number of bytes in the owned buffer.
	pub byte_count: usize,
}

impl NativeMirror for QuercusVideoBufferInfo {
	type Native = VideoBufferMetadata;

	fn from_native(native: &Self::Native) -> Self {
		Self {
			width: native.width,
			height: native.height,
			linesize: native.linesize,
			origin: native.origin as i32,
			pixel_format: native.pixel_format as i32,
			byte_count: native.byte_count,
		}
	}

	fn to_native(&self) -> Self::Native {
		Self::Native {
			width: self.width,
			height: self.height,
			linesize: self.linesize,
			origin: match self.origin {
				1 => FrameOrigin::Gpu,
				2 => FrameOrigin::SharedMemory,
				_ => FrameOrigin::Cpu,
			},
			pixel_format: match self.pixel_format {
				1 => VideoPixelFormat::Bgra8,
				_ => VideoPixelFormat::F32Rgba,
			},
			byte_count: self.byte_count,
		}
	}
}

/// Fill `out` with the frame's metadata; `false` when either pointer is null.
///
/// `out` receives width/height, line size, origin and pixel-format
/// discriminants plus the byte count (see [`QuercusVideoBufferInfo`]); the
/// pixel buffer itself is not touched.
///
/// # Safety
///
/// `frame` must be a live handle or null, and `out` must be null or writable
/// for one [`QuercusVideoBufferInfo`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_video_buffer_info(
	frame: *const VideoBufferHandle,
	out: *mut QuercusVideoBufferInfo,
) -> bool {
	let (Some(frame), Some(out)) = (unsafe { frame.as_ref() }, unsafe { out.as_mut() }) else {
		return false;
	};
	*out = QuercusVideoBufferInfo::from_native(&frame.data.metadata());
	true
}

/// Return whether the frame uses BT.2020 PQ rather than sRGB.
///
/// # Safety
/// `frame` must be null or a live video-buffer handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_video_buffer_is_pq(frame: *const VideoBufferHandle) -> bool {
	unsafe { frame.as_ref() }.is_some_and(|frame| frame.data.is_pq)
}

/// Transfer a one-use Linux Vulkan OPAQUE_FD image to the caller.
///
/// Returns false for a CPU-backed frame or when the allocation was already
/// taken. On success `info[6]` is fd + 1 and the first six values contain the
/// device metadata. The caller owns the descriptor.
///
/// # Safety
/// `frame` must be null or a live handle. `info` must be null or writable for
/// seven `u64` values.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_video_buffer_take_fd(
	frame: *const VideoBufferHandle,
	info: *mut u64,
) -> bool {
	if info.is_null() {
		return false;
	}
	unsafe { std::ptr::write_bytes(info, 0, 7) };
	let Some(frame) = (unsafe { frame.as_ref() }) else {
		return false;
	};
	let Some(external) = frame
		.data
		.external
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.take()
	else {
		return false;
	};
	use std::os::fd::IntoRawFd;
	unsafe {
		std::ptr::copy_nonoverlapping(external.metadata.as_ptr(), info, 6);
		info.add(6).write(external.fd.into_raw_fd() as u64 + 1);
	}
	true
}

/// Copy the frame's packed pixels into caller-provided storage.
///
/// Returns the number of bytes copied, or `0` (leaving `dst` untouched) when
/// `frame` is null, `dst` is null, or `dst_capacity` is smaller than the
/// frame's byte count. A GPU-backed frame is downloaded and cached on first
/// call.
///
/// # Safety
///
/// `frame` must be a live handle from this ABI; `dst` must be null or point
/// to at least `dst_capacity` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_video_buffer_copy_bytes(
	frame: *const VideoBufferHandle,
	dst: *mut u8,
	dst_capacity: usize,
) -> usize {
	let Some(frame) = (unsafe { frame.as_ref() }) else {
		return 0;
	};
	let required = frame.data.cpu_byte_count();
	if dst.is_null() || dst_capacity < required {
		return 0;
	}
	if let Some(texture::Texture::Gpu { ctx, token, .. }) = &frame.data.playback_display {
		let Some(gpu) = ctx.as_any().and_then(|any| any.downcast_ref::<backend::GpuContext>()) else {
			return 0;
		};
		let size = (frame.data.width, frame.data.height);
		let count = required / 4;
		if dst.cast::<f32>().is_aligned() {
			// SAFETY: the caller provides required writable bytes. No initialized
			// float values are assumed, and the alignment was checked above.
			let out = unsafe {
				std::slice::from_raw_parts_mut(dst.cast::<std::mem::MaybeUninit<f32>>(), count)
			};
			return if gpu.read_display_f32(*token, size, out).is_ok() { required } else { 0 };
		}
		// The byte-oriented ABI also accepts unaligned destinations.
		let mut tmp = vec![std::mem::MaybeUninit::<f32>::uninit(); count];
		if gpu.read_display_f32(*token, size, &mut tmp).is_err() {
			return 0;
		}
		// SAFETY: the successful read initialized all required bytes.
		unsafe { ptr::copy_nonoverlapping(tmp.as_ptr().cast::<u8>(), dst, required) };
		return required;
	}
	frame
		.data
		.with_cpu_bytes(|bytes| unsafe {
			ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
			bytes.len()
		})
		.unwrap_or(0)
}

/// Copy an SDR GPU playback frame as opaque BGRA8. Returns zero if the
/// caller should use the normal float path (including HDR and CPU frames).
///
/// # Safety
/// The frame must be live, and dst writable for capacity bytes or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_video_buffer_copy_sdr_bgra(
	frame: *const VideoBufferHandle,
	dst: *mut u8,
	capacity: usize,
) -> usize {
	let Some(frame) = (unsafe { frame.as_ref() }) else { return 0 };
	let data = &frame.data;
	let Some(texture::Texture::Gpu { ctx, token, .. }) = &data.playback_display else {
		return 0;
	};
	let Some(gpu) = ctx.as_any().and_then(|any| any.downcast_ref::<backend::GpuContext>()) else {
		return 0;
	};
	let required = data.cpu_byte_count() / 4;
	if data.is_pq || dst.is_null() || capacity < required {
		return 0;
	}
	// SAFETY: validated capacity; the output need not be initialized.
	let out = unsafe { std::slice::from_raw_parts_mut(dst.cast(), required) };
	if gpu.read_display_bgra8(*token, (data.width, data.height), out).is_ok() {
		required
	} else {
		0
	}
}

/// Clone the frame's optional zero-copy presentation texture and return it as
/// an `Arc<wgpu::Texture>` raw pointer.
///
/// The host takes ownership and must rebuild the `Arc` with `Arc::from_raw`;
/// dropping the pointer without doing so leaks the texture. When `width`/
/// `height` are non-null they receive the frame dimensions. Returns null when
/// `frame` is null or the frame has no GPU texture (CPU or shared-memory
/// frame). The host must have adopted the engine device
/// (`quercus_render_gpu_install`), otherwise the texture cannot be sampled.
///
/// # Safety
///
/// `frame` must be a live handle from this ABI, `width`/`height` must be null
/// or writable for one `i32`, and the caller must consume the returned pointer
/// exactly once with `Arc::from_raw`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_video_buffer_take_texture(
	frame: *mut VideoBufferHandle,
	width: *mut i32,
	height: *mut i32,
) -> *const ffi::c_void {
	let Some(frame) = (unsafe { frame.as_mut() }) else {
		return ptr::null();
	};
	let Some(texture) = frame.data.gpu_texture.clone() else {
		return ptr::null();
	};
	if !width.is_null() {
		unsafe { *width = frame.data.width };
	}
	if !height.is_null() {
		unsafe { *height = frame.data.height };
	}
	std::sync::Arc::into_raw(texture) as *const ffi::c_void
}

/// Convert packed F32 RGBA samples to 8-bit BGRA bytes.
///
/// Every four floats become four bytes in `B`, `G`, `R`, `A` order; each
/// channel is clamped to `0.0..=1.0`, scaled by 255 and rounded. A trailing
/// partial pixel is ignored.
fn f32_to_bgra8(samples: &[f32]) -> Vec<u8> {
	samples
		.chunks_exact(4)
		.flat_map(|pixel| {
			let convert = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
			[
				convert(pixel[2]),
				convert(pixel[1]),
				convert(pixel[0]),
				convert(pixel[3]),
			]
		})
		.collect()
}

fn video_from_f32_samples(
	width: i32,
	height: i32,
	samples: &[f32],
	origin: FrameOrigin,
	pixel_format: VideoPixelFormat,
	is_pq: bool,
) -> Result<VideoBufferData, String> {
	if width <= 0 || height <= 0 || samples.len() != width as usize * height as usize * 4 {
		return Err("invalid RGBA F32 sample geometry".into());
	}
	let bytes = match pixel_format {
		VideoPixelFormat::F32Rgba => samples
			.iter()
			.flat_map(|sample| sample.to_ne_bytes())
			.collect(),
		VideoPixelFormat::Bgra8 => f32_to_bgra8(samples),
	};
	Ok(VideoBufferData {
		width,
		height,
		linesize: width
			* match pixel_format {
				VideoPixelFormat::F32Rgba => 16,
				VideoPixelFormat::Bgra8 => 4,
			},
		origin,
		pixel_format,
		bytes,
		playback_display: None,
		gpu_texture: None,
		gpu_context: None,
		cpu_bytes: std::sync::Arc::new(std::sync::Mutex::new(None)),
		is_pq,
		#[cfg(target_os = "linux")]
		external: std::sync::Arc::new(std::sync::Mutex::new(None)),
	})
}

/// Repack F32 RGBA samples from a strided CPU buffer into an owned video
/// buffer of the requested layout.
///
/// `bytes` holds `height` rows of `linesize` bytes each, and a row never needs
/// more than `width * 16` bytes: the source stride is `max(linesize, width*16)`
/// and only the first `width * 16` bytes of each row are read. Samples are
/// decoded as native-endian f32; `pixel_format` then decides the output —
/// `F32Rgba` keeps them packed (`linesize = width * 16`), `Bgra8` converts
/// through [`f32_to_bgra8`] (`linesize = width * 4`).
///
/// # Errors
///
/// Returns a message when `width`/`height` is not positive or `bytes` does not
/// cover the last row.
fn pack_f32_bytes(
	width: i32,
	height: i32,
	linesize: i32,
	bytes: &[u8],
	origin: FrameOrigin,
	pixel_format: VideoPixelFormat,
) -> Result<VideoBufferData, String> {
	let row_bytes = width.max(0) as usize * 16;
	let source_stride = (linesize.max(0) as usize).max(row_bytes);
	if width <= 0 || height <= 0 || bytes.len() < source_stride * (height as usize - 1) + row_bytes
	{
		return Err("video frame has invalid geometry or truncated pixels".into());
	}
	let mut samples = Vec::with_capacity(width as usize * height as usize * 4);
	for y in 0..height as usize {
		let row = &bytes[y * source_stride..y * source_stride + row_bytes];
		for value in row.chunks_exact(4) {
			samples.push(f32::from_ne_bytes(
				value.try_into().expect("four-byte sample"),
			));
		}
	}
	video_from_f32_samples(width, height, &samples, origin, pixel_format, false)
}

fn display_frame(
	texture: texture::Texture,
	origin: FrameOrigin,
	pixel_format: VideoPixelFormat,
	is_pq: bool,
	share: bool,
	playback: bool,
) -> Result<VideoBufferData, String> {
	let working = quercus_core::color::pipeline_working_space();
	if !share && !HOST_DISPLAY_TRANSFORM_REQUIRED.load(std::sync::atomic::Ordering::Acquire) {
		if let texture::Texture::Gpu {
			token,
			width,
			height,
			ctx,
			..
		} = &texture
		{
			if let Some((gpu, handle)) = adopted_texture(ctx, *token) {
				if let Ok(mut frame) = frame_from_gpu_texture(*width, *height, handle, gpu) {
					frame.is_pq = is_pq;
					return Ok(frame);
				}
			}
		}
	}
	if let Some(display) = render::preview_gpu::display_texture(&texture, working, is_pq)
		&& let texture::Texture::Gpu { ctx, token, .. } = &display
		&& let Some(gpu) = ctx
			.as_any()
			.and_then(|any| any.downcast_ref::<backend::GpuContext>())
	{
		#[cfg(target_os = "linux")]
		if share
			&& pixel_format == VideoPixelFormat::F32Rgba
			&& gpu.export_gl_memory(*token).is_ok()
		{
			if let Ok((fd, metadata)) = unsafe { gpu.release_display_fd(*token) } {
				let (width, height) = display.size();
				return Ok(VideoBufferData {
					width,
					height,
					linesize: width * 16,
					origin: FrameOrigin::Gpu,
					pixel_format,
					bytes: Vec::new(),
					playback_display: None,
					gpu_texture: None,
					gpu_context: None,
					cpu_bytes: std::sync::Arc::new(std::sync::Mutex::new(None)),
					is_pq,
					external: std::sync::Arc::new(std::sync::Mutex::new(Some(
						ExternalAllocation { fd, metadata },
					))),
				});
			}
		}
		let (width, height) = display.size();
		if playback && pixel_format == VideoPixelFormat::F32Rgba {
			return Ok(VideoBufferData {
				width,
				height,
				linesize: width * 16,
				origin,
				pixel_format,
				bytes: Vec::new(),
				playback_display: Some(display),
				gpu_texture: None,
				gpu_context: None,
				cpu_bytes: Default::default(),
				is_pq,
				#[cfg(target_os = "linux")]
				external: Default::default(),
			});
		}
		let mut samples =
			vec![std::mem::MaybeUninit::<f32>::new(0.0); width as usize * height as usize * 4];
		if gpu
			.read_display_f32(*token, (width, height), &mut samples)
			.is_ok()
		{
			// SAFETY: successful readback initializes every output sample.
			let samples = unsafe {
				std::slice::from_raw_parts(samples.as_ptr().cast::<f32>(), samples.len())
			};
			return video_from_f32_samples(width, height, samples, origin, pixel_format, is_pq);
		}
	}
	let mut frame = match texture {
		texture::Texture::Cpu(frame) => std::sync::Arc::unwrap_or_clone(frame),
		other => other.to_frame().map_err(|e| e.to_string())?,
	};
	let (width, height) = (frame.width, frame.height);
	let mut packed;
	let samples = if let Some(samples) = render::preview_samples(&mut frame, width, height) {
		samples
	} else {
		packed = render::frame_to_f32_samples(&frame, width, height)?;
		packed.as_mut_slice()
	};
	render::transform_display_samples(samples, working, is_pq);
	video_from_f32_samples(width, height, samples, origin, pixel_format, is_pq)
}

/// Present `token` and hand out its texture when this device is the host's.
///
/// A texture from the engine's own device cannot be sampled by the Oak viewer
/// — handing it over produces invalid surface bind groups instead of a frame
/// — so this returns `None` unless `ctx` is a concrete
/// [`quercus_core::backend::GpuContext`] that reports `is_adopted()` and is
/// also the process-wide shared context. On success the display LUT is
/// applied ([`quercus_core::backend::GpuContext::present_texture`]) and the
/// resulting texture is removed from the registry
/// ([`quercus_core::backend::GpuContext::take_texture_handle`]), so the caller
/// owns the only reference along with the shared context.
fn adopted_texture(
	ctx: &std::sync::Arc<dyn backend::GpuContextLike>,
	token: u64,
) -> Option<(
	std::sync::Arc<backend::GpuContext>,
	std::sync::Arc<wgpu::Texture>,
)> {
	let gpu = ctx
		.as_any()
		.and_then(|a| a.downcast_ref::<backend::GpuContext>())?;
	if !gpu.is_adopted() {
		return None;
	}
	let converted = gpu.present_texture(token).ok()?;
	let texture = gpu.take_texture_handle(converted)?;
	let shared = backend::GpuContext::shared()?;
	(std::sync::Arc::as_ptr(&shared) == gpu).then_some((shared, texture))
}

/// Wrap an already-presented GPU texture as a zero-copy video frame.
///
/// `texture` must be the `Rgba32Float`/`Rgba16Float` texture that
/// `gpu_context` owns; `width`/`height` are the frame size in pixels and the
/// reported `linesize` is `width * 16`. No pixels are copied: `bytes` stays
/// empty and `cpu_byte_count` reports the equivalent F32 size.
///
/// # Errors
///
/// Returns a message when `width` or `height` is not positive.
fn frame_from_gpu_texture(
	width: i32,
	height: i32,
	texture: std::sync::Arc<wgpu::Texture>,
	gpu_context: std::sync::Arc<backend::GpuContext>,
) -> Result<VideoBufferData, String> {
	if width <= 0 || height <= 0 {
		return Err("GPU frame has invalid geometry".into());
	}
	Ok(VideoBufferData {
		width,
		height,
		linesize: width * 16,
		origin: FrameOrigin::Gpu,
		pixel_format: VideoPixelFormat::F32Rgba,
		bytes: Vec::new(),
		playback_display: None,
		gpu_texture: Some(texture),
		gpu_context: Some(gpu_context),
		cpu_bytes: std::sync::Arc::new(std::sync::Mutex::new(None)),
		is_pq: false,
		#[cfg(target_os = "linux")]
		external: std::sync::Arc::new(std::sync::Mutex::new(None)),
	})
}

/// Convert a shared-memory pool frame into an owned [`VideoBufferData`].
///
/// Copies the frame's slot out of the shared region and truncates it to the
/// producer's `data_size`, so the pool slot is released before returning and
/// the result no longer aliases shared memory. Three source layouts are
/// handled: F32 pixels are repacked through [`pack_f32_bytes`], BGRA8 pixels
/// are kept as bytes when `pixel_format` is `Bgra8`, and BGRA8 pixels are
/// expanded to F32 (channels reordered to RGBA, alpha preserved) for an F32
/// request.
///
/// `pixel_format` is the requested output layout, not the producer's; the
/// returned `origin` is [`FrameOrigin::SharedMemory`].
///
/// # Errors
///
/// Returns a message when the slot is shorter than `data_size` or the pixels
/// are truncated relative to `width`/`height`/`linesize`.
fn frame_from_shared(
	frame: &procpool::ShmFrameRef,
	pixel_format: VideoPixelFormat,
) -> Result<VideoBufferData, String> {
	let meta = &frame.meta;
	let bytes = frame.shm.slot_to_vec(frame.slot);
	let bytes = bytes
		.get(..meta.data_size.max(0) as usize)
		.ok_or("shared-memory frame is truncated")?;
	if meta.format == PixelFormat::F32 as i32 {
		pack_f32_bytes(
			meta.width,
			meta.height,
			meta.linesize,
			bytes,
			FrameOrigin::SharedMemory,
			pixel_format,
		)
	} else if pixel_format == VideoPixelFormat::Bgra8 {
		let row_bytes = meta.width.max(0) as usize * 4;
		let source_stride = (meta.linesize.max(0) as usize).max(row_bytes);
		if meta.width <= 0
			|| meta.height <= 0
			|| bytes.len() < source_stride * (meta.height as usize - 1) + row_bytes
		{
			return Err("shared-memory BGRA frame is truncated".into());
		}
		let mut packed = Vec::with_capacity(row_bytes * meta.height as usize);
		for y in 0..meta.height as usize {
			packed.extend_from_slice(&bytes[y * source_stride..y * source_stride + row_bytes]);
		}
		Ok(VideoBufferData {
			width: meta.width,
			height: meta.height,
			linesize: meta.width * 4,
			origin: FrameOrigin::SharedMemory,
			pixel_format,
			bytes: packed,
			playback_display: None,
			gpu_texture: None,
			gpu_context: None,
			cpu_bytes: std::sync::Arc::new(std::sync::Mutex::new(None)),
			is_pq: false,
			#[cfg(target_os = "linux")]
			external: std::sync::Arc::new(std::sync::Mutex::new(None)),
		})
	} else {
		let mut converted = Vec::with_capacity(meta.width as usize * meta.height as usize * 16);
		for pixel in bytes.chunks_exact(4) {
			for index in [2, 1, 0, 3] {
				converted.extend_from_slice(&(f32::from(pixel[index]) / 255.0).to_ne_bytes());
			}
		}
		pack_f32_bytes(
			meta.width,
			meta.height,
			meta.width * 16,
			&converted,
			FrameOrigin::SharedMemory,
			pixel_format,
		)
	}
}

/// Renders through an existing manager or the inline evaluator and returns an
/// owned frame. Shared-memory slots are copied and released before returning.
pub(crate) fn render_video(
	cancel: std::sync::Arc<quercus_core::cancelatom::CancelAtom>,
	project: std::sync::Arc<std::sync::Mutex<Project>>,
	viewer: NodeId,
	track: Option<NodeId>,
	playback: Option<(i64, i64, u64)>,
	time: Rational,
	width: i32,
	height: i32,
	pixel_format: VideoPixelFormat,
	force_pq: bool,
	share: bool,
) -> Result<VideoBufferData, String> {
	if width <= 0 || height <= 0 {
		return Err("invalid video dimensions".into());
	}
	if quercus_render::manager::RenderManager::global().is_none() {
		quercus_render::manager::RenderManager::init_with_backend(
			quercus_render::manager::RenderBackendChoice::Threads,
		)
		.map_err(|e| e.to_string())?;
	}
	let (width, height) = {
		let guard = project.lock().unwrap_or_else(|e| e.into_inner());
		if guard
			.graph
			.get(viewer)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<SequenceBehavior>())
			.is_some()
		{
			clamp_render_size(&guard, viewer, time, width, height)
		} else {
			(width, height)
		}
	};
	// Independent worker tickets cannot retain ordered OFX state. Replay a
	// bounded span on this task thread using the live graph and one bracket.
	let plan = quercus_ofx_plugin::ordered::Plan::scan(
		&project.lock().unwrap_or_else(|e| e.into_inner()),
		viewer,
		track,
	);
	if plan.contains(time) {
		let (texture, hdr) = eval::preview_light(|| -> Result<texture::Texture, String> {
			let step = plan.step();
			let start = plan.start(time);
			let distance = (time - start).to_f64() / step.to_f64();
			if !distance.is_finite() || distance >= 240. {
				return Err("Sequential OFX preview requires more than 240 frames. Export a range from its start.".into());
			}
			let run = quercus_ofx_plugin::ordered::Run::new(plan, time + step, cancel);
			let mut last = None;
			for i in (0..=(distance + 1e-8).floor() as i64).rev() {
				let t = time - step * Rational::new(i, 1);
				last = Some(
					run.frame(t, || {
						eval::with_render_intent(true, playback.is_some(), || match track {
							Some(id) => eval::render_graph_track_frame(
								&project,
								viewer,
								id,
								t,
								(width, height),
							),
							None => eval::render_graph_frame_with_interactive(
								&project,
								viewer,
								t,
								(width, height),
								PixelFormat::F32,
								true,
							),
						})
					})
					.map_err(|e| e.to_string())?,
				);
			}
			run.finish().map_err(|e| e.to_string())?;
			last.ok_or_else(|| "No ordered preview frames".to_string())
		});
		let texture = texture?;
		let is_pq = quercus_core::color::pipeline_working_space()
			== quercus_core::colormath::WorkingColorSpace::AcesCg
			&& (hdr || force_pq);
		return display_frame(texture, FrameOrigin::Cpu, pixel_format, is_pq, share, playback.is_some());
	}
	if let Some(id) = track {
		let needs_graph = montage::track_requires_graph(
			&project.lock().unwrap_or_else(|e| e.into_inner()),
			id,
			time,
		);
		if needs_graph {
			let (texture, hdr) = eval::preview_light(|| {
				eval::with_render_intent(true, playback.is_some(), || {
					eval::render_graph_track_frame(&project, viewer, id, time, (width, height))
				})
			});
			let texture = texture.map_err(|e| e.to_string())?;
			let is_pq = quercus_core::color::pipeline_working_space()
				== quercus_core::colormath::WorkingColorSpace::AcesCg
				&& (hdr || force_pq);
			return display_frame(texture, FrameOrigin::Cpu, pixel_format, is_pq, share, playback.is_some());
		}
	}
	if let Some(manager) = RenderManager::global() {
		let (montage, adjustments, footage, graph_project) = {
			let guard = project.lock().unwrap_or_else(|e| e.into_inner());
			if let Some(track) = track {
				(
					single_track_video_montage(&guard, viewer, track, time),
					Vec::new(),
					None,
					None,
				)
			} else {
				let is_sequence = guard
					.graph
					.get(viewer)
					.and_then(|entry| entry.behavior.as_any())
					.and_then(|behavior| behavior.downcast_ref::<SequenceBehavior>())
					.is_some();
				if is_sequence {
					let (montage, adjustments) =
						video_montage_with_adjustments(&guard, viewer, time);
					let graph_project =
						requires_graph_mode(&guard, viewer, time).then(|| guard.uuid.clone());
					(montage, adjustments, None, graph_project)
				} else {
					let footage = guard
						.graph
						.get(viewer)
						.and_then(|entry| entry.behavior.as_any())
						.and_then(|behavior| behavior.downcast_ref::<FootageBehavior>())
						.and_then(preview_media);
					(Vec::new(), Vec::new(), footage, None)
				}
			}
		};
		if graph_project.is_some() {
			manager.set_inline_project(project.clone());
		}
		let params = VideoTicketParams {
			viewer: if track.is_some() {
				0
			} else {
				viewer.identity()
			},
			// Generated clips and temporal adjustments need the full
			// sequence, including media outside the current montage.
			project: graph_project.unwrap_or_default(),
			time,
			force_size: Some((width, height)),
			force_format: (pixel_format == VideoPixelFormat::F32Rgba).then_some(PixelFormat::F32),
			cache: None,
			cache_dir: None,
			cache_id: None,
			cache_timebase: None,
			footage,
			montage,
			adjustments,
			display_preview: pixel_format == VideoPixelFormat::F32Rgba,
			force_pq,
		};
		let id = manager.tickets.next_id();
		if let Some((frame, distance, generation)) = playback {
			manager.tickets.submit_playback_with_id(
				id,
				params,
				frame,
				distance,
				generation,
				Box::new(|_| {}),
			);
		} else {
			manager
				.tickets
				.submit_video_with_id(id, params, Box::new(|_| {}));
		}
		manager.tickets.wait(id).map_err(|e| e.to_string())?;
		let result = manager
			.tickets
			.result(id)
			.ok_or("video ticket produced no result")?;
		return match result {
			Ok(TicketPayload::VideoPreview { texture, is_pq }) => {
				display_frame(texture, FrameOrigin::Gpu, pixel_format, is_pq, share, playback.is_some())
			}
			Ok(TicketPayload::Video(texture)) => {
				display_frame(texture, FrameOrigin::Gpu, pixel_format, force_pq, share, playback.is_some())
			}
			Ok(TicketPayload::ShmFrame(frame)) => {
				let converted = frame_from_shared(&frame, pixel_format).map(|mut data| {
					data.is_pq = frame.meta.colorspace == "pq";
					data
				});
				manager.release_frame(&frame);
				converted
			}
			Err(error) => Err(error.to_string()),
			_ => Err("video render produced no frame".into()),
		};
	}
	Err("render manager unavailable".into())
}
