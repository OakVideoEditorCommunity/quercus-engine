//! Safe wrapper over the engine's task C ABI (`quercus_task_*`):
//! background tasks with progress/cancel — render export, project interchange,
//! proxy generation and audio waveform analysis.
//!
//! Tasks run on engine threads; a [`Task`] handle polls or blocks
//! ([`Task::wait`]), and drops release it. Load tasks hand their
//! project over through [`Task::take_project`]; analysis tasks transfer
//! immutable owned DTOs through their corresponding take methods.

use crate::audio_analysis;
use crate::preview_audio;
use crate::preview_video;
use crate::thumbnail;
use crate::types;
use std::ffi::c_void;

use crate::codec::string_out;
use crate::node::{NodeId, Project};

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
	fn quercus_task_export_captions_v1(
		project: *const c_void,
		viewer: u64,
		filename: *const u8,
		filename_len: usize,
		params: *const EncodingParams,
		captions: *const u8,
		captions_len: usize,
	) -> u64;
	fn quercus_task_export(
		project: *const c_void,
		viewer: u64,
		filename: *const u8,
		filename_len: usize,
		params: *const EncodingParams,
	) -> u64;
	fn quercus_task_project_save_otio(
		project: *const c_void,
		filename: *const u8,
		filename_len: usize,
	) -> u64;
	fn quercus_task_project_load_otio(filename: *const u8, filename_len: usize) -> u64;
	fn quercus_task_title(id: u64, buf: *mut u8, buf_len: usize) -> i32;
	fn quercus_task_progress(id: u64) -> f64;
	fn quercus_task_state(id: u64) -> i32;
	fn quercus_task_error(id: u64, buf: *mut u8, buf_len: usize) -> i32;
	fn quercus_task_cancel(id: u64);
	fn quercus_task_wait(id: u64) -> bool;
	fn quercus_task_release(id: u64);
	fn quercus_task_proxy_max_concurrent() -> i32;
	fn quercus_task_take_project(id: u64) -> *mut c_void;
	fn quercus_task_waveform_extract(
		filename: *const u8,
		filename_len: usize,
		stream_index: i32,
		samples_per_point: i32,
	) -> u64;
	fn quercus_task_waveform_prefix(
		filename: *const u8,
		filename_len: usize,
		stream_index: i32,
		samples_per_point: i32,
		max_seconds: i32,
	) -> u64;
	fn quercus_task_take_waveform(id: u64) -> *const c_void;
	fn quercus_task_thumbnail_render(
		project: *const c_void,
		viewer: u64,
		time: types::Rational,
		width: i32,
		height: i32,
	) -> u64;
	fn quercus_task_take_thumbnail(id: u64) -> *const c_void;
	fn quercus_task_audio_render(
		project: *const c_void,
		viewer: u64,
		range: types::TimeRange,
		sample_rate: i32,
		channel_layout: u64,
	) -> u64;
	fn quercus_task_take_audio(id: u64) -> *const c_void;
	fn quercus_task_video_render(
		project: *const c_void,
		viewer: u64,
		time: types::Rational,
		width: i32,
		height: i32,
		pixel_format: i32,
		force_pq: bool,
		share: bool,
	) -> u64;
	fn quercus_task_video_render_playback(
		project: *const c_void,
		viewer: u64,
		time: types::Rational,
		width: i32,
		height: i32,
		pixel_format: i32,
		frame: i64,
		distance: i64,
		generation: u64,
		force_pq: bool,
		share: bool,
	) -> u64;
	fn quercus_task_video_render_track(
		project: *const c_void,
		viewer: u64,
		track: u64,
		time: types::Rational,
		width: i32,
		height: i32,
		pixel_format: i32,
		force_pq: bool,
		share: bool,
	) -> u64;
	fn quercus_task_take_video(id: u64) -> *const c_void;
}

/// Video rate-control mode for [`EncodingParams::video_rate_control`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(i32)]
pub enum VideoRateControl {
	/// Target average bitrate (`video_bit_rate`, 0 = codec default).
	#[default]
	Bitrate = 0,
	/// Constant Rate Factor (perceptual quality; lower = higher quality).
	Crf = 1,
	/// Constant Quantization Parameter (fixed quantizer; lower = higher quality).
	Cqp = 2,
}

impl From<i32> for VideoRateControl {
	/// Decodes a raw `i32` discriminant, falling back to [`Self::Bitrate`]
	/// for unknown values.
	fn from(value: i32) -> Self {
		match value {
			1 => Self::Crf,
			2 => Self::Cqp,
			_ => Self::Bitrate,
		}
	}
}

impl From<VideoRateControl> for i32 {
	/// Returns the C-ABI `i32` discriminant.
	fn from(value: VideoRateControl) -> Self {
		value as i32
	}
}

/// `repr(C)` mirror of the engine's encoding parameters for
/// [`export`]. Zeroed fields are disabled/defaults.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct EncodingParams {
	/// Export format id.
	pub format: i32,
	/// The `video_enabled` field.
	pub video_enabled: bool,
	/// The `video_codec` field.
	pub video_codec: i32,
	/// The `video_width` field.
	pub video_width: i32,
	/// The `video_height` field.
	pub video_height: i32,
	/// Frame duration rational (numerator/denominator).
	pub video_time_base_num: i32,
	/// The `video_time_base_den` field.
	pub video_time_base_den: i32,
	/// Delivery pixel format.
	pub video_pixel_format: i32,
	/// The `audio_enabled` field.
	pub audio_enabled: bool,
	/// The `audio_codec` field.
	pub audio_codec: i32,
	/// The `audio_sample_rate` field.
	pub audio_sample_rate: i32,
	/// The `audio_channel_layout` field.
	pub audio_channel_layout: u64,
	/// The `subtitles_enabled` field.
	pub subtitles_enabled: bool,
	/// Export length, rational seconds.
	pub export_length_num: i32,
	/// The `export_length_den` field.
	pub export_length_den: i32,
	/// Whether `[custom_range_in, custom_range_out)` replaces the whole
	/// viewer length.
	pub has_custom_range: bool,
	/// The `custom_range_in_num` field.
	pub custom_range_in_num: i32,
	/// The `custom_range_in_den` field.
	pub custom_range_in_den: i32,
	/// The `custom_range_out_num` field.
	pub custom_range_out_num: i32,
	/// The `custom_range_out_den` field.
	pub custom_range_out_den: i32,
	/// 0 = codec default.
	pub video_bit_rate: i64,
	/// The `audio_bit_rate` field.
	pub audio_bit_rate: i64,
	/// 0 = the project's output spec; 1 = apply the color_* fields.
	pub color_override_enabled: bool,
	/// AVColorPrimaries (SDR 709 = 1, HDR BT.2020 = 9).
	pub color_primaries: i32,
	/// AVColorTransferCharacteristic (SDR 709 = 1, HDR PQ = 16).
	pub color_trc: i32,
	/// AVColorSpace (SDR 709 = 1, HDR BT.2020 = 9).
	pub color_space: i32,
	/// Video rate-control mode ([`VideoRateControl`]: `0` = Bitrate,
	/// `1` = CRF, `2` = CQP).
	pub video_rate_control: i32,
	/// Quality value for CRF/CQP modes (lower = higher quality).
	pub video_quality: i32,
}

/// A task's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
	/// The task is still running.
	Running,
	/// The task completed successfully.
	Succeeded,
	/// The task failed.
	Failed,
	/// The task was cancelled.
	Cancelled,
}

/// A running (or finished) task. Drop releases it (a running task is
/// cancelled and joined first).
pub struct Task {
	id: u64,
}

/// A lightweight cancellation handle for a task owned by another thread.
///
/// It never releases the task registry entry, so it is safe to clone and call
/// after the owning [`Task`] has finished: cancellation then becomes a no-op.
#[derive(Clone)]
pub struct TaskCancellation {
	id: u64,
}

impl TaskCancellation {
	/// Requests cooperative cancellation without joining the worker.
	pub fn cancel(&self) {
		unsafe { quercus_task_cancel(self.id) };
	}
}

impl Task {
	/// Wraps a non-zero engine task id handed back by a spawn function.
	///
	/// Returns `None` for `0`, the ABI's invalid-handle sentinel, so a
	/// "could not start" result maps to `None` in one step.
	pub(crate) fn new(id: u64) -> Option<Task> {
		(id != 0).then_some(Task { id })
	}

	/// Returns the registry identity for session/task correlation APIs.
	pub(crate) fn id(&self) -> u64 {
		self.id
	}

	/// Returns an independent cancellation handle for a UI/session owner.
	pub fn cancellation(&self) -> TaskCancellation {
		TaskCancellation { id: self.id }
	}

	/// Returns the task's display title assigned when it was spawned (for
	/// example `Rendering Video ...`), suitable for a task/progress list.
	///
	/// Returns `""` when the id is unknown or the title is not valid UTF-8.
	pub fn title(&self) -> String {
		string_out(|buf, len| unsafe { quercus_task_title(self.id, buf, len) }).unwrap_or_default()
	}

	/// Returns the worker's most recent progress in `0.0..=1.0`
	/// (`0.0` = nothing done yet, `1.0` = complete).
	///
	/// Progress is advisory and may stall while one long step runs. A stale
	/// task id yields `0.0`, because the ABI's `-1` sentinel is clamped away.
	pub fn progress(&self) -> f64 {
		unsafe { quercus_task_progress(self.id) }.max(0.0)
	}

	/// Returns the task's current [`TaskState`] as published by the worker.
	///
	/// This does not join the worker: a running task reports
	/// [`TaskState::Running`] until the worker finishes. An unknown/stale id
	/// also reports `Running`, because the ABI's `-1` sentinel maps to the
	/// default arm; use [`Task::wait`] when success/failure must be
	/// deterministic.
	pub fn state(&self) -> TaskState {
		match unsafe { quercus_task_state(self.id) } {
			1 => TaskState::Succeeded,
			2 => TaskState::Failed,
			3 => TaskState::Cancelled,
			_ => TaskState::Running,
		}
	}

	/// The error message ("" when none).
	pub fn error(&self) -> String {
		string_out(|buf, len| unsafe { quercus_task_error(self.id, buf, len) }).unwrap_or_default()
	}

	/// Requests cancellation (the task aborts at its next cancellation
	/// point).
	pub fn cancel(&self) {
		unsafe { quercus_task_cancel(self.id) };
	}

	/// Blocks until the task finishes. True on success.
	pub fn wait(&self) -> bool {
		unsafe { quercus_task_wait(self.id) }
	}

	/// Takes the produced project of a succeeded load task (None when
	/// none / already taken).
	pub fn take_project(&self) -> Option<Project> {
		let ptr = unsafe { quercus_task_take_project(self.id) };
		(!ptr.is_null()).then_some(Project::from_raw(ptr))
	}

	/// Takes the owned result of a successful waveform task. Subsequent calls
	/// return `None`, and non-waveform tasks never produce a result here.
	pub fn take_waveform(&self) -> Option<audio_analysis::Waveform> {
		audio_analysis::Waveform::from_raw(unsafe { quercus_task_take_waveform(self.id) })
	}

	/// Takes the owned result of a successful thumbnail render exactly once.
	pub fn take_thumbnail(&self) -> Option<thumbnail::Thumbnail> {
		thumbnail::Thumbnail::from_raw(unsafe { quercus_task_take_thumbnail(self.id) })
	}

	/// Takes the owned result of a successful audio mix exactly once.
	pub fn take_audio(&self) -> Option<preview_audio::AudioBlock> {
		preview_audio::AudioBlock::from_raw(unsafe { quercus_task_take_audio(self.id) })
	}

	/// Takes the owned result of a successful video render exactly once.
	pub fn take_video(&self) -> Option<preview_video::VideoFrame> {
		preview_video::VideoFrame::from_raw(unsafe { quercus_task_take_video(self.id) })
	}
}

impl Drop for Task {
	fn drop(&mut self) {
		unsafe { quercus_task_release(self.id) };
	}
}

/// Maximum number of proxy transcodes that should run concurrently.
///
/// Queueing remains a host policy; this engine value keeps the UI and other SDK
/// consumers aligned with the worker's CPU/thread budget.
pub fn proxy_max_concurrent() -> usize {
	(unsafe { quercus_task_proxy_max_concurrent() }).max(1) as usize
}

/// Starts asynchronous min/max peak extraction from one audio stream of
/// `filename`.
///
/// `filename` is the media path to decode; `stream_index` is the
/// zero-based audio-stream ordinal inside that file (it indexes audio
/// streams only, not all streams). `samples_per_point` must be positive
/// and is how many source samples each returned peak point summarizes;
/// larger values produce a coarser waveform.
///
/// # Returns
///
/// `None` when the filename is empty, `stream_index` is negative, or
/// `samples_per_point` is not positive. Decode failures happen on the
/// worker: wait with [`Task::wait`] or poll [`Task::state`] /
/// [`Task::error`], then call [`Task::take_waveform`] exactly once after
/// success.
pub fn extract_waveform(filename: &str, stream_index: i32, samples_per_point: i32) -> Option<Task> {
	Task::new(unsafe {
		quercus_task_waveform_extract(
			filename.as_ptr(),
			filename.len(),
			stream_index,
			samples_per_point,
		)
	})
}

/// Starts an asynchronous waveform analysis limited to the first positive
/// `max_seconds` seconds. Use [`Task::take_waveform`] after successful completion.
pub fn extract_waveform_prefix(
	filename: &str,
	stream_index: i32,
	samples_per_point: i32,
	max_seconds: i32,
) -> Option<Task> {
	Task::new(unsafe {
		quercus_task_waveform_prefix(
			filename.as_ptr(),
			filename.len(),
			stream_index,
			samples_per_point,
			max_seconds,
		)
	})
}

/// Starts an asynchronous F32 RGBA thumbnail render of a sequence or video
/// footage node.
///
/// The worker retains the project internally. On success, [`Task::take_thumbnail`]
/// transfers an immutable CPU DTO whose lifetime is independent of the task.
pub fn render_thumbnail(
	project: &Project,
	viewer: NodeId,
	time: types::Rational,
	size: (u32, u32),
) -> Option<Task> {
	if size.0 == 0 || size.1 == 0 {
		return None;
	}
	Task::new(unsafe {
		quercus_task_thumbnail_render(
			project.as_raw(),
			viewer.raw(),
			time,
			size.0 as i32,
			size.1 as i32,
		)
	})
}

/// Starts asynchronous audio mixing for a sequence or footage range.
///
/// `viewer` is the sequence or footage node to mix, and `range` the
/// half-open `[in, out)` time range in rational seconds (`out` must be
/// greater than `in`). `sample_rate` is the output rate in Hz (must be
/// positive) and `channel_layout` a non-zero packed channel mask (for
/// example `0x3` for stereo).
///
/// # Returns
///
/// The task handle, or `None` for an empty/inverted range, a
/// non-positive sample rate, a zero channel layout, or an invalid
/// project/viewer token. Take the buffer with [`Task::take_audio`] after
/// success.
pub fn render_audio(
	project: &Project,
	viewer: NodeId,
	range: types::TimeRange,
	sample_rate: i32,
	channel_layout: u64,
) -> Option<Task> {
	if range.out <= range.in_ || sample_rate <= 0 || channel_layout == 0 {
		return None;
	}
	Task::new(unsafe {
		quercus_task_audio_render(
			project.as_raw(),
			viewer.raw(),
			range,
			sample_rate,
			channel_layout,
		)
	})
}

/// Starts an asynchronous sequence or footage video render into an owned
/// frame.
///
/// `viewer` is the sequence or footage node to render, `time` the frame
/// position as a rational, `size` the requested pixel buffer size (both
/// dimensions must be non-zero), and `pixel_format` the output layout
/// (`F32Rgba` or `Bgra8`).
///
/// # Returns
///
/// The task handle, or `None` for a zero-sized request or an invalid
/// project/viewer token. Take the frame with [`Task::take_video`] after
/// success; a render failure is reported by [`Task::state`] and
/// [`Task::error`].
pub fn render_video(
	project: &Project,
	viewer: NodeId,
	time: types::Rational,
	size: (u32, u32),
	pixel_format: preview_video::VideoPixelFormat,
) -> Option<Task> {
	if size.0 == 0 || size.1 == 0 {
		return None;
	}
	Task::new(unsafe {
		quercus_task_video_render(
			project.as_raw(),
			viewer.raw(),
			time,
			size.0 as i32,
			size.1 as i32,
			pixel_format as i32,
			false,
			false,
		)
	})
}

/// Starts an asynchronous Playback-priority preview frame render.
///
/// The job is submitted to the foreground playback scheduler instead of
/// the seek queue, so the UI keeps the current playhead responsive.
/// `time` is the frame position and `size` the pixel buffer size (both
/// dimensions must be non-zero).
///
/// `frame` is the target frame number, `distance` the signed distance
/// from the current playhead (orders queued playback work, nearest
/// first), and `generation` a version token: bumping it invalidates
/// stale requests for the same sequence/frame, whose results the
/// scheduler drops.
///
/// # Returns
///
/// The task handle, or `None` for a zero-sized request or an invalid
/// project/viewer token. Take the frame with [`Task::take_video`] after
/// success.
pub fn render_playback_video(
	project: &Project,
	viewer: NodeId,
	time: types::Rational,
	size: (u32, u32),
	pixel_format: preview_video::VideoPixelFormat,
	frame: i64,
	distance: i64,
	generation: u64,
) -> Option<Task> {
	if size.0 == 0 || size.1 == 0 {
		return None;
	}
	Task::new(unsafe {
		quercus_task_video_render_playback(
			project.as_raw(),
			viewer.raw(),
			time,
			size.0 as i32,
			size.1 as i32,
			pixel_format as i32,
			frame,
			distance,
			generation,
			false,
			false,
		)
	})
}

/// Starts an asynchronous render of one multicam-angle video track.
///
/// `viewer` is the sequence/owner node; `track` is the video track whose
/// output is rendered (one multicam angle). `time` is the frame position
/// as a rational, `size` is the requested pixel buffer size (both
/// dimensions must be non-zero), and `pixel_format` selects the output
/// layout.
///
/// # Returns
///
/// The task handle, or `None` for a zero-sized request or an invalid
/// project/viewer/track token. Take the frame with [`Task::take_video`]
/// once the task succeeds.
pub fn render_track_video(
	project: &Project,
	viewer: NodeId,
	track: NodeId,
	time: types::Rational,
	size: (u32, u32),
	pixel_format: preview_video::VideoPixelFormat,
) -> Option<Task> {
	if size.0 == 0 || size.1 == 0 {
		return None;
	}
	Task::new(unsafe {
		quercus_task_video_render_track(
			project.as_raw(),
			viewer.raw(),
			track.raw(),
			time,
			size.0 as i32,
			size.1 as i32,
			pixel_format as i32,
			false,
			false,
		)
	})
}

/// Starts an export of the viewer node (a sequence or footage) to
/// `filename` with `params`. None on invalid input.
pub fn export(
	project: &Project,
	viewer: NodeId,
	filename: &str,
	params: &EncodingParams,
) -> Option<Task> {
	Task::new(unsafe {
		quercus_task_export(
			project.as_raw(),
			viewer.raw(),
			filename.as_ptr(),
			filename.len(),
			params,
		)
	})
}

/// Freeze an explicit caption plane for this job. Pass an empty document for clean picture.
pub fn export_captions(
	project: &Project,
	viewer: NodeId,
	filename: &str,
	params: &EncodingParams,
	doc: &quercus_captions::Captions,
) -> Option<Task> {
	doc.validate().ok()?;
	let json = doc.encode();
	Task::new(unsafe {
		quercus_task_export_captions_v1(
			project.as_raw(),
			viewer.raw(),
			filename.as_ptr(),
			filename.len(),
			params,
			json.as_ptr(),
			json.len(),
		)
	})
}

/// Starts a project save to an interchange format (`.otio` /
/// `.fcpxml`, chosen by the filename extension). None on invalid
/// input.
pub fn save_otio(project: &Project, filename: &str) -> Option<Task> {
	Task::new(unsafe {
		quercus_task_project_save_otio(project.as_raw(), filename.as_ptr(), filename.len())
	})
}

/// Starts loading an interchange document (`.otio` / `.fcpxml`) as a
/// new project. None on invalid input. Take the project with
/// [`Task::take_project`] once the task succeeds.
pub fn load_otio(filename: &str) -> Option<Task> {
	Task::new(unsafe { quercus_task_project_load_otio(filename.as_ptr(), filename.len()) })
}

#[cfg(test)]
mod tests {
	use super::*;

	fn export_params(length_seconds: i32) -> EncodingParams {
		EncodingParams {
			format: crate::codec::Format::MPEG4Video as i32,
			video_enabled: true,
			video_codec: crate::codec::Codec::H264 as i32,
			video_width: 64,
			video_height: 64,
			video_time_base_num: 1,
			video_time_base_den: 25,
			export_length_num: length_seconds,
			export_length_den: 1,
			..EncodingParams::default()
		}
	}

	/// Save → load round-trip through the task path.
	#[test]
	fn save_then_load_otio_roundtrip() {
		// The setup pushes undo entries (clip placement); serialize
		// against the other undo-stack tests.
		let _guard = crate::node::UNDO_SERIAL
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		let path = std::env::temp_dir()
			.join(format!("quercussdk_task_{}.otio", std::process::id()))
			.to_string_lossy()
			.into_owned();
		let project = Project::new();
		let sequence = project.create_sequence("Seq 1").expect("sequence");
		let list = project.sequence_track_list_at(sequence, 0);
		let track = project.tracklist_track_at(list, 0);
		let clip = project.create_clip().expect("clip");
		assert!(project.block_set_length(clip, crate::types::Rational::new(2, 1)));
		assert!(project.track_append_block(track, clip));

		let save = save_otio(&project, &path).expect("save task");
		assert!(save.wait(), "save failed: {}", save.error());
		assert_eq!(save.state(), TaskState::Succeeded);
		drop(save);

		let load = load_otio(&path).expect("load task");
		assert!(load.wait(), "load failed: {}", load.error());
		let loaded = load.take_project().expect("loaded project");
		assert!(loaded.root().is_valid());
		assert!(load.take_project().is_none(), "a project is taken once");
		drop(load);

		let _ = std::fs::remove_file(&path);
	}

	/// Real export tasks preserve success, cooperative cancellation and errors.
	#[test]
	fn export_success_cancel_and_failure() {
		let _guard = crate::node::UNDO_SERIAL
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		if !crate::render::manager_init(crate::render::RenderBackend::Threads) {
			assert!(crate::render::manager_is_initialized());
		}
		let session = crate::editor::EditorSession::new().expect("session");
		let sequence = session.create_sequence("Export").expect("sequence");
		let media = crate::test_support::make_test_clip("sdk_export");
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
		let path = std::env::temp_dir()
			.join(format!("quercus_sdk_export_{}.mp4", std::process::id()))
			.to_string_lossy()
			.into_owned();
		let task = export(&session.project(), sequence, &path, &export_params(1)).expect("export");
		assert!(task.wait(), "export failed: {}", task.error());
		assert_eq!(task.state(), TaskState::Succeeded);
		assert!(std::path::Path::new(&path).is_file());

		let cancelled_path = std::env::temp_dir()
			.join(format!(
				"quercus_sdk_export_cancel_{}.mp4",
				std::process::id()
			))
			.to_string_lossy()
			.into_owned();
		let cancelled = export(
			&session.project(),
			sequence,
			&cancelled_path,
			&export_params(10_000),
		)
		.expect("cancellable export");
		cancelled.cancellation().cancel();
		assert!(!cancelled.wait());
		assert_eq!(cancelled.state(), TaskState::Cancelled);

		let failed = export(
			&session.project(),
			sequence,
			"/nonexistent/quercus-sdk-export/output.mp4",
			&export_params(1),
		)
		.expect("invalid output fails asynchronously");
		assert!(!failed.wait());
		assert_eq!(failed.state(), TaskState::Failed);
		assert!(!failed.error().is_empty());

		let _ = std::fs::remove_file(path);
		let _ = std::fs::remove_file(cancelled_path);
		let _ = std::fs::remove_file(media);
	}
}

#[cfg(test)]
mod export_regression_tests {
	use super::*;
	use crate::edit::EditCommand;
	use crate::editor::{EditorSession, TrackKind};

	fn init_render() {
		if !crate::render::manager_init(crate::render::RenderBackend::Threads) {
			assert!(crate::render::manager_is_initialized());
		}
	}

	#[test]
	fn pure_audio_wav_export_succeeds() {
		let _guard = crate::node::UNDO_SERIAL
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		init_render();
		let session = EditorSession::new().expect("session");
		let sequence = session.create_sequence("Audio Only").expect("sequence");
		let media = crate::test_support::make_test_clip_with_audio("audio_only_export");
		let footage = session.project().import_footage(&media).expect("footage");
		session
			.execute(EditCommand::PlaceFootageClip {
				footage,
				kind: TrackKind::Audio,
				track_index: 0,
				in_ts: 0,
				out_ts: 25,
				media_in_ts: 0,
			})
			.expect("place audio");

		let path = std::env::temp_dir()
			.join(format!("quercus_sdk_audio_only_{}.wav", std::process::id()))
			.to_string_lossy()
			.into_owned();
		// Exercise the same-process audio-then-export path that used to
		// deadlock: render the audio mix first, then export the sequence.
		let audio = render_audio(
			&session.project(),
			sequence,
			crate::types::TimeRange::new(
				crate::types::Rational::new(0, 1),
				crate::types::Rational::new(1, 1),
			),
			48_000,
			0x3,
		)
		.expect("audio render");
		assert!(audio.wait(), "audio render failed: {}", audio.error());
		assert!(audio.take_audio().is_some());

		let params = EncodingParams {
			format: crate::codec::Format::WAV as i32,
			video_enabled: false,
			audio_enabled: true,
			audio_codec: crate::codec::Codec::PCM as i32,
			audio_sample_rate: 48_000,
			audio_channel_layout: 0x3,
			export_length_num: 1,
			export_length_den: 1,
			..EncodingParams::default()
		};
		let task = export(&session.project(), sequence, &path, &params).expect("export task");
		assert!(task.wait(), "audio export failed: {}", task.error());
		assert_eq!(task.state(), TaskState::Succeeded);
		assert!(
			std::fs::metadata(&path)
				.map(|m| m.len() > 0)
				.unwrap_or(false)
		);
		let _ = std::fs::remove_file(&path);
		let _ = std::fs::remove_file(&media);
	}

	#[test]
	fn video_shorter_than_export_range_pads_black() {
		let _guard = crate::node::UNDO_SERIAL
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		init_render();
		let session = EditorSession::new().expect("session");
		let sequence = session.create_sequence("Short Video").expect("sequence");
		let media = crate::test_support::make_test_clip("short_video_export");
		let footage = session.project().import_footage(&media).expect("footage");
		session
			.execute(EditCommand::PlaceFootageClip {
				footage,
				kind: TrackKind::Video,
				track_index: 0,
				in_ts: 0,
				out_ts: 25,
				media_in_ts: 0,
			})
			.expect("place video");

		let path = std::env::temp_dir()
			.join(format!(
				"quercus_sdk_short_video_{}.mp4",
				std::process::id()
			))
			.to_string_lossy()
			.into_owned();
		let params = EncodingParams {
			format: crate::codec::Format::MPEG4Video as i32,
			video_enabled: true,
			video_codec: crate::codec::Codec::H264 as i32,
			video_width: 64,
			video_height: 64,
			video_time_base_num: 1,
			video_time_base_den: 25,
			audio_enabled: false,
			export_length_num: 3,
			export_length_den: 1,
			..EncodingParams::default()
		};
		let task = export(&session.project(), sequence, &path, &params).expect("export task");
		assert!(task.wait(), "padded export failed: {}", task.error());
		assert_eq!(task.state(), TaskState::Succeeded);
		assert!(
			std::fs::metadata(&path)
				.map(|m| m.len() > 0)
				.unwrap_or(false)
		);
		let _ = std::fs::remove_file(&path);
		let _ = std::fs::remove_file(&media);
	}
}
