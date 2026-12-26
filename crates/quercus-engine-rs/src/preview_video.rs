//! Owned video frames with source and pixel-format metadata.

use std::ffi::c_void;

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
	fn quercus_video_buffer_add_ref(frame: *const c_void);
	fn quercus_video_buffer_release(frame: *const c_void);
	fn quercus_video_buffer_info(frame: *const c_void, out: *mut VideoFrameInfo) -> bool;
	fn quercus_video_buffer_is_pq(frame: *const c_void) -> bool;
	#[cfg(target_os = "linux")]
	fn quercus_video_buffer_take_fd(frame: *const c_void, info: *mut u64) -> bool;
	#[allow(dead_code)]
	fn quercus_video_buffer_copy_sdr_bgra(
		frame: *const c_void,
		dst: *mut u8,
		capacity: usize,
	) -> usize;
	fn quercus_video_buffer_copy_bytes(
		frame: *const c_void,
		dst: *mut u8,
		capacity: usize,
	) -> usize;
	fn quercus_video_buffer_take_texture(
		frame: *mut c_void,
		width: *mut i32,
		height: *mut i32,
	) -> *const c_void;
}

/// Original producer of an owned frame's bytes.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameOrigin {
	/// The frame was produced on the CPU.
	Cpu = 0,
	/// The frame lives in a GPU texture.
	Gpu = 1,
	/// The frame came from a worker shared-memory slot.
	SharedMemory = 2,
}

impl Default for FrameOrigin {
	fn default() -> Self {
		Self::Cpu
	}
}

/// Pixel layout of an owned frame's byte buffer.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoPixelFormat {
	/// Tight F32 RGBA samples.
	F32Rgba = 0,
	/// Packed BGRA8 bytes.
	Bgra8 = 1,
}

impl Default for VideoPixelFormat {
	fn default() -> Self {
		Self::F32Rgba
	}
}

/// Geometry, origin, pixel format and byte count of an owned frame.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoFrameInfo {
	/// The `width` field.
	pub width: i32,
	/// The `height` field.
	pub height: i32,
	/// The `linesize` field.
	pub linesize: i32,
	/// The `origin` field.
	pub origin: FrameOrigin,
	/// The `pixel_format` field.
	pub pixel_format: VideoPixelFormat,
	/// The `byte_count` field.
	pub byte_count: usize,
}

/// Reference-counted immutable video frame.
pub struct VideoFrame {
	ptr: *const c_void,
}

// SAFETY: the engine allocation is reference counted and immutable.
unsafe impl Send for VideoFrame {}
// SAFETY: shared accessors only copy metadata or bytes.
unsafe impl Sync for VideoFrame {}

impl VideoFrame {
	/// Wrap a raw `quercus_video_buffer` pointer as an owned [`VideoFrame`].
	///
	/// `ptr` must be a live engine frame pointer whose reference the caller
	/// already owns (for example the result of `quercus_task_take_video`); the
	/// returned frame adopts that reference and releases it on drop, and `Clone`
	/// adds a reference first. Returns `None` for a null pointer, in which case
	/// nothing is adopted and there is no reference to release. It is
	/// `pub(crate)` because the pointer is the C ABI's type, not part of the safe
	/// public surface.
	pub(crate) fn from_raw(ptr: *const c_void) -> Option<Self> {
		(!ptr.is_null()).then_some(Self { ptr })
	}

	/// Returns geometry, origin and pixel layout.
	pub fn info(&self) -> VideoFrameInfo {
		let mut info = VideoFrameInfo::default();
		unsafe { quercus_video_buffer_info(self.ptr, &mut info) }
			.then_some(info)
			.unwrap_or_default()
	}

	/// Returns whether the frame uses BT.2020 PQ rather than sRGB.
	pub fn is_pq(&self) -> bool {
		unsafe { quercus_video_buffer_is_pq(self.ptr) }
	}

	/// Takes the one-use Linux Vulkan OPAQUE_FD allocation, if present.
	///
	/// The caller owns the returned descriptor and its six metadata words.
	/// Returns `None` for a CPU-backed frame or after a successful take.
	#[cfg(target_os = "linux")]
	pub fn take_fd(&self) -> Option<(std::os::fd::OwnedFd, [u64; 6])> {
		use std::os::fd::{FromRawFd, OwnedFd};
		let mut info = [0u64; 7];
		if !unsafe { quercus_video_buffer_take_fd(self.ptr, info.as_mut_ptr()) } || info[6] == 0 {
			return None;
		}
		let fd = unsafe { OwnedFd::from_raw_fd((info[6] - 1) as i32) };
		let mut metadata = [0u64; 6];
		metadata.copy_from_slice(&info[..6]);
		Some((fd, metadata))
	}

	/// Copies the source bytes. F32 frames are native-endian RGBA; BGRA8 frames
	/// are packed blue/green/red/alpha bytes with `linesize` bytes per row.
	pub fn bytes(&self) -> Vec<u8> {
		let info = self.info();
		let mut bytes = vec![0; info.byte_count];
		let written =
			unsafe { quercus_video_buffer_copy_bytes(self.ptr, bytes.as_mut_ptr(), bytes.len()) };
		if written == bytes.len() {
			bytes
		} else {
			Vec::new()
		}
	}

	/// Clones the optional zero-copy presentation texture. The returned
	/// pointer is an `Arc<wgpu::Texture>` raw pointer; the caller owns it and
	/// must wrap it with `Arc::from_raw` (using the same wgpu 29 generation).
	/// Returns `None` when the engine produced CPU pixels.
	pub fn take_gpu_texture(&self) -> Option<(*const c_void, i32, i32)> {
		let mut width = 0i32;
		let mut height = 0i32;
		let ptr = unsafe {
			quercus_video_buffer_take_texture(self.ptr as *mut c_void, &mut width, &mut height)
		};
		(!ptr.is_null()).then_some((ptr, width, height))
	}

	/// Converts either representation into tightly packed F32 RGBA samples.
	pub fn f32_samples(&self) -> Vec<f32> {
		let info = self.info();
		let bytes = self.bytes();
		match info.pixel_format {
			VideoPixelFormat::F32Rgba => bytes
				.chunks_exact(4)
				.map(|value| f32::from_ne_bytes(value.try_into().expect("four-byte sample")))
				.collect(),
			VideoPixelFormat::Bgra8 => bytes
				.chunks_exact(4)
				.flat_map(|pixel| {
					[
						f32::from(pixel[2]) / 255.0,
						f32::from(pixel[1]) / 255.0,
						f32::from(pixel[0]) / 255.0,
						f32::from(pixel[3]) / 255.0,
					]
				})
				.collect(),
		}
	}
}

impl Clone for VideoFrame {
	fn clone(&self) -> Self {
		unsafe { quercus_video_buffer_add_ref(self.ptr) };
		Self { ptr: self.ptr }
	}
}

impl Drop for VideoFrame {
	fn drop(&mut self) {
		unsafe { quercus_video_buffer_release(self.ptr) };
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	struct WorkerEnv(Option<std::ffi::OsString>);

	impl WorkerEnv {
		fn activate() -> Self {
			let previous = std::env::var_os("QUERCUS_WORKER_BIN");
			let binary = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
				.join("../../target/debug/quercus-worker");
			unsafe { std::env::set_var("QUERCUS_WORKER_BIN", binary) };
			Self(previous)
		}
	}

	impl Drop for WorkerEnv {
		fn drop(&mut self) {
			match &self.0 {
				Some(value) => unsafe { std::env::set_var("QUERCUS_WORKER_BIN", value) },
				None => unsafe { std::env::remove_var("QUERCUS_WORKER_BIN") },
			}
		}
	}

	fn media_with_sequence(
		name: &str,
	) -> (crate::editor::EditorSession, crate::node::NodeId, String) {
		let session = crate::editor::EditorSession::new().expect("session");
		let sequence = session.create_sequence("Video").expect("sequence");
		let media = crate::test_support::make_test_clip(name);
		let footage = session.project().import_footage(&media).expect("footage");
		session
			.execute(crate::edit::EditCommand::PlaceFootageClip {
				footage,
				kind: crate::editor::TrackKind::Video,
				track_index: 0,
				in_ts: 0,
				out_ts: 25,
				media_in_ts: 0,
			})
			.expect("place clip");
		(session, sequence, media)
	}

	#[test]
	fn manager_video_frames_preserve_format_and_non_black_pixels() {
		let _guard = crate::node::UNDO_SERIAL
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		let was_initialized = crate::render::manager_is_initialized();
		if was_initialized {
			crate::render::manager_shutdown();
		}
		let (session, sequence, media) = media_with_sequence("inline_video");
		let footage = session.snapshot().footages[0].id;
		for (viewer, pixel_format) in [
			(footage, VideoPixelFormat::F32Rgba),
			(sequence, VideoPixelFormat::Bgra8),
		] {
			let task = crate::task::render_video(
				&session.project(),
				viewer,
				crate::types::Rational::new(0, 1),
				(16, 12),
				pixel_format,
			)
			.expect("video task");
			assert!(task.wait(), "video render failed: {}", task.error());
			let frame = task.take_video().expect("video frame");
			assert_eq!(frame.info().origin, FrameOrigin::Gpu);
			assert_eq!(frame.info().pixel_format, pixel_format);
			let expected_bytes = 16
				* 12
				* 4
				* if pixel_format == VideoPixelFormat::F32Rgba {
					4
				} else {
					1
				};
			assert_eq!(frame.bytes().len(), expected_bytes);
			assert!(frame.f32_samples().iter().any(|sample| *sample > 0.01));
		}
		if was_initialized {
			assert!(crate::render::manager_is_initialized());
		} else {
			crate::render::manager_shutdown();
		}
		let _ = std::fs::remove_file(media);
	}

	#[test]
	fn worker_shared_memory_frames_release_and_recover_after_failure() {
		let _guard = crate::node::UNDO_SERIAL
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		let _worker = WorkerEnv::activate();
		crate::render::manager_shutdown();
		if !crate::render::manager_init(crate::render::RenderBackend::Processes) {
			println!("SKIP: quercus-worker is unavailable in this environment");
			let _ = crate::render::manager_init(crate::render::RenderBackend::Threads);
			return;
		}
		let (session, sequence, media) = media_with_sequence("worker_video");
		let bad_media = crate::test_support::make_test_clip("worker_bad_video");
		let bad = session
			.project()
			.import_footage(&bad_media)
			.expect("bad footage");
		std::fs::remove_file(&bad_media).expect("remove bad input");
		let failed = crate::task::render_video(
			&session.project(),
			bad,
			crate::types::Rational::new(0, 1),
			(16, 12),
			VideoPixelFormat::Bgra8,
		)
		.expect("failing video task");
		assert!(!failed.wait());

		let task = crate::task::render_video(
			&session.project(),
			sequence,
			crate::types::Rational::new(0, 1),
			(16, 12),
			VideoPixelFormat::Bgra8,
		)
		.expect("worker video task");
		assert!(task.wait(), "worker render failed: {}", task.error());
		let frame = task.take_video().expect("worker frame");
		assert_eq!(frame.info().origin, FrameOrigin::SharedMemory);
		assert_eq!(frame.info().pixel_format, VideoPixelFormat::Bgra8);
		assert_eq!(frame.bytes().len(), 16 * 12 * 4);
		assert!(frame.f32_samples().iter().any(|sample| *sample > 0.01));
		let cloned = frame.clone();
		drop(cloned);
		assert_eq!(frame.bytes().len(), 16 * 12 * 4);
		let _ = std::fs::remove_file(media);
		crate::render::manager_shutdown();
		let _ = crate::render::manager_init(crate::render::RenderBackend::Threads);
	}

	#[test]
	fn manager_video_tickets_apply_adjustments_and_proxy_limits() {
		let _guard = crate::node::UNDO_SERIAL
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		if !crate::render::manager_init(crate::render::RenderBackend::Threads) {
			assert!(crate::render::manager_is_initialized());
		}
		let (session, sequence, media) = media_with_sequence("manager_montage");
		let footage = session.snapshot().footages[0].id;
		assert!(
			session
				.snapshot()
				.sequences
				.iter()
				.find(|item| item.id == sequence)
				.expect("sequence snapshot")
				.tracks
				.iter()
				.any(|track| !track.clips.is_empty())
		);
		let track = session
			.snapshot()
			.sequences
			.iter()
			.find(|item| item.id == sequence)
			.and_then(|item| {
				item.tracks
					.iter()
					.filter(|track| track.kind == Some(crate::editor::TrackKind::Video))
					.nth(1)
			})
			.expect("video track")
			.id;
		let adjustment = session
			.execute(crate::edit::EditCommand::CreateAdjustmentLayer {
				track,
				in_ts: 0,
				out_ts: 25,
			})
			.expect("adjustment")
			.primary
			.expect("adjustment id");
		let effect = session
			.execute(crate::edit::EditCommand::EffectInsert {
				host: adjustment,
				index: usize::MAX,
				type_id: "org.olivevideoeditor.Olive.opacity".into(),
			})
			.expect("opacity")
			.primary
			.expect("effect id");
		session
			.execute(crate::edit::EditCommand::SetNodeStandardValue {
				node: effect,
				input_id: "opacity_in".into(),
				element: -1,
				value: crate::node::NodeValue {
					kind: 2,
					..Default::default()
				},
			})
			.expect("zero opacity");

		let mut params = crate::codec::ProxyParams::default();
		params.width = 32;
		params.height = 32;
		params.divider = 1;
		session
			.execute(crate::edit::EditCommand::SetFootageProxyParams { footage, params })
			.expect("proxy params");
		let cache = std::env::temp_dir()
			.join(format!("quercus_manager_proxy_{}", std::process::id()))
			.to_string_lossy()
			.into_owned();
		let proxy = session.generate_proxy(footage, &cache).expect("proxy task");
		assert!(proxy.wait(), "proxy generation failed: {}", proxy.error());
		assert!(session.complete_proxy(footage, &proxy, true));
		session
			.set_proxy_enabled(footage, true)
			.expect("enable proxy");

		let task = crate::task::render_video(
			&session.project(),
			sequence,
			crate::types::Rational::new(0, 1),
			(128, 128),
			VideoPixelFormat::F32Rgba,
		)
		.expect("manager video task");
		assert!(task.wait(), "manager render failed: {}", task.error());
		let frame = task.take_video().expect("manager frame");
		assert_eq!((frame.info().width, frame.info().height), (32, 32));
		assert!(frame.f32_samples().iter().all(|sample| sample.abs() < 0.01));
		let _ = std::fs::remove_dir_all(cache);
		let _ = std::fs::remove_file(media);
	}

	#[test]
	fn playback_video_task_returns_an_owned_frame() {
		let _guard = crate::node::UNDO_SERIAL
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		if !crate::render::manager_init(crate::render::RenderBackend::Threads) {
			assert!(crate::render::manager_is_initialized());
		}
		let (session, sequence, media) = media_with_sequence("playback_video");
		let task = crate::task::render_playback_video(
			&session.project(),
			sequence,
			crate::types::Rational::new(0, 1),
			(16, 12),
			VideoPixelFormat::F32Rgba,
			0,
			0,
			9,
		)
		.expect("playback video task");
		assert!(task.wait(), "playback render failed: {}", task.error());
		let frame = task.take_video().expect("playback frame");
		assert_eq!(frame.f32_samples().len(), 16 * 12 * 4);
		let _ = std::fs::remove_file(media);
	}
}
