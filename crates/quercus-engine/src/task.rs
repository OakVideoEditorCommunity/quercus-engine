//! C ABI for quercus-task (prefix `quercus_task_`): background tasks with
//! progress/cancel, covering interchange, render export, proxy generation and
//! audio waveform analysis.
//!
//! Tasks run on engine-spawned threads and live in a process-global
//! registry keyed by a u64 id (0 = invalid). Lifecycle:
//! create (`quercus_task_export` / `quercus_task_project_save_otio` /
//! `quercus_task_project_load_otio`) → poll
//! [`quercus_task_progress`]/[`quercus_task_state`] or block in
//! [`quercus_task_wait`] → load/analysis tasks transfer their owned result through
//! the corresponding take function → [`quercus_task_release`].
//!
//! The app-side TaskManager (the task panel's job list) is host
//! infrastructure and intentionally not exported.

use crate::audio_analysis;
use crate::preview_audio;
use crate::preview_video;
use crate::render;
use crate::thumbnail;
use quercus_codec::proxymanager;
use quercus_core::cancelatom;
use quercus_task::error;
use quercus_task::proxy;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;

use quercus_node::id::NodeId;
use quercus_task::export::{EncodingParams, ExportTask};
use quercus_task::project::load::ProjectLoadBaseTask;
use quercus_task::project::loadotio::LoadOTIOTask;
use quercus_task::project::saveotio::SaveOTIOTask;
use quercus_task::task::{Task, TaskBehavior, TaskEvent};

use crate::codec::{copy_str_out, str_arg};
use crate::coretypes::QuercusRational;
use crate::handle::NativeMirror;
use crate::node::ProjectHandle;

// ---------------------------------------------------------------------------
// Encoding parameters
// ---------------------------------------------------------------------------

/// `repr(C)` mirror of `quercus_task::export::EncodingParams` (the
/// filename travels as a separate `(ptr, len)` argument).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct QuercusTaskEncodingParams {
	pub format: i32,
	pub video_enabled: bool,
	pub video_codec: i32,
	pub video_width: i32,
	pub video_height: i32,
	pub video_time_base_num: i32,
	pub video_time_base_den: i32,
	pub video_pixel_format: i32,
	pub audio_enabled: bool,
	pub audio_codec: i32,
	pub audio_sample_rate: i32,
	pub audio_channel_layout: u64,
	pub subtitles_enabled: bool,
	pub export_length_num: i32,
	pub export_length_den: i32,
	pub has_custom_range: bool,
	pub custom_range_in_num: i32,
	pub custom_range_in_den: i32,
	pub custom_range_out_num: i32,
	pub custom_range_out_den: i32,
	pub video_bit_rate: i64,
	pub audio_bit_rate: i64,
	pub color_override_enabled: bool,
	pub color_primaries: i32,
	pub color_trc: i32,
	pub color_space: i32,
	pub video_rate_control: i32,
	pub video_quality: i32,
}

impl QuercusTaskEncodingParams {
	/// Adds the out-of-band filename required by the native export request.
	/// `NativeMirror` is not used because the ABI value intentionally does not
	/// contain that required native field.
	fn to_native(&self, filename: String) -> EncodingParams {
		EncodingParams {
			filename,
			format: self.format,
			video_enabled: self.video_enabled,
			video_codec: self.video_codec,
			video_width: self.video_width,
			video_height: self.video_height,
			video_time_base_num: self.video_time_base_num,
			video_time_base_den: self.video_time_base_den,
			video_pixel_format: self.video_pixel_format,
			audio_enabled: self.audio_enabled,
			audio_codec: self.audio_codec,
			audio_sample_rate: self.audio_sample_rate,
			audio_channel_layout: self.audio_channel_layout,
			subtitles_enabled: self.subtitles_enabled,
			export_length_num: self.export_length_num,
			export_length_den: self.export_length_den,
			has_custom_range: self.has_custom_range,
			custom_range_in_num: self.custom_range_in_num,
			custom_range_in_den: self.custom_range_in_den,
			custom_range_out_num: self.custom_range_out_num,
			custom_range_out_den: self.custom_range_out_den,
			video_bit_rate: self.video_bit_rate,
			audio_bit_rate: self.audio_bit_rate,
			color_override_enabled: self.color_override_enabled,
			color_primaries: self.color_primaries,
			color_trc: self.color_trc,
			color_space: self.color_space,
			video_rate_control: self.video_rate_control,
			video_quality: self.video_quality,
		}
	}
}

// ---------------------------------------------------------------------------
// Task registry
// ---------------------------------------------------------------------------

/// `quercus_task_state` result: the task is running.
pub const QUERCUS_TASK_RUNNING: i32 = 0;
/// `quercus_task_state` result: finished successfully.
pub const QUERCUS_TASK_SUCCEEDED: i32 = 1;
/// `quercus_task_state` result: failed.
pub const QUERCUS_TASK_FAILED: i32 = 2;
/// `quercus_task_state` result: cancelled.
pub const QUERCUS_TASK_CANCELLED: i32 = 3;

struct TaskEntry {
	title: String,
	/// Progress in 0.0..=1.0 (f64 bits).
	progress: AtomicU64,
	state: AtomicI32,
	error: Mutex<Option<String>>,
	cancel: Arc<cancelatom::CancelAtom>,
	/// Signals `wait`/`release` when the worker has published the final state.
	done: Condvar,
	done_mutex: Mutex<()>,
	/// A load task's produced-project slot (shared with the behavior).
	project_slot: Option<Arc<Mutex<Option<Arc<Mutex<quercus_node::project::Project>>>>>>,
	/// Successful waveform extraction result, transferred once to the caller.
	waveform_slot: Option<Arc<Mutex<Option<audio_analysis::WaveformData>>>>,
	/// Successful thumbnail render result, transferred once to the caller.
	thumbnail_slot: Option<Arc<Mutex<Option<thumbnail::ThumbnailData>>>>,
	/// Successful audio mix result, transferred once to the caller.
	audio_slot: Option<Arc<Mutex<Option<preview_audio::AudioBufferData>>>>,
	/// Successful video render result, transferred once to the caller.
	video_slot: Option<Arc<Mutex<Option<preview_video::VideoBufferData>>>>,
}

static TASKS: OnceLock<Mutex<HashMap<u64, Arc<TaskEntry>>>> = OnceLock::new();
static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);

fn tasks() -> &'static Mutex<HashMap<u64, Arc<TaskEntry>>> {
	TASKS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn task(id: u64) -> Option<Arc<TaskEntry>> {
	tasks()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&id)
		.cloned()
}

/// Creates a task registry entry, enqueues `behavior` on the engine task pool, and
/// returns its id (never 0; ids are allocated monotonically).
///
/// `title` is the display name stored in the registry. Each `*_slot` argument is an
/// optional shared hand-off cell for one result kind; exactly one is normally set,
/// and the matching `quercus_task_take_*` function transfers the value out later.
/// An audio or video slot marks the job foreground (preview priority); every other
/// job goes to the background queue. A job cancelled while still queued skips
/// `behavior` entirely and publishes `QUERCUS_TASK_CANCELLED`, so a preview can
/// withdraw frames before the pool reaches them.
fn spawn_task(
	title: String,
	behavior: Box<dyn TaskBehavior + Send>,
	project_slot: Option<Arc<Mutex<Option<Arc<Mutex<quercus_node::project::Project>>>>>>,
	waveform_slot: Option<Arc<Mutex<Option<audio_analysis::WaveformData>>>>,
	thumbnail_slot: Option<Arc<Mutex<Option<thumbnail::ThumbnailData>>>>,
	audio_slot: Option<Arc<Mutex<Option<preview_audio::AudioBufferData>>>>,
	video_slot: Option<Arc<Mutex<Option<preview_video::VideoBufferData>>>>,
) -> u64 {
	let foreground = video_slot.is_some() || audio_slot.is_some();
	let mut task = Task::new(&title, None);
	let entry = Arc::new(TaskEntry {
		title,
		progress: AtomicU64::new(0.0f64.to_bits()),
		state: AtomicI32::new(QUERCUS_TASK_RUNNING),
		error: Mutex::new(None),
		cancel: task.cancel_atom.clone(),
		done: Condvar::new(),
		done_mutex: Mutex::new(()),
		project_slot,
		waveform_slot,
		thumbnail_slot,
		audio_slot,
		video_slot,
	});

	let listener_entry = entry.clone();
	task.set_event_listener(Box::new(move |ev| {
		if let TaskEvent::Progress(p) = ev {
			listener_entry.progress.store(p.to_bits(), Ordering::SeqCst);
		}
	}));
	task.set_behavior(behavior);

	let id = NEXT_TASK_ID.fetch_add(1, Ordering::Relaxed);
	let worker_entry = entry.clone();
	let job = Box::new(move || {
		// A task cancelled while it was queued must not do any work. This
		// also lets the preview window withdraw frames before the pool
		// reaches them.
		if worker_entry.cancel.is_cancelled() {
			drop(task);
			let _done = worker_entry
				.done_mutex
				.lock()
				.unwrap_or_else(|e| e.into_inner());
			worker_entry
				.state
				.store(QUERCUS_TASK_CANCELLED, Ordering::SeqCst);
			worker_entry.done.notify_all();
			return;
		}
		let result = task.start();
		drop(task);
		let state = match &result {
			Ok(()) => QUERCUS_TASK_SUCCEEDED,
			Err(error::Error::Cancelled) => QUERCUS_TASK_CANCELLED,
			Err(_) => QUERCUS_TASK_FAILED,
		};
		if let Err(e) = &result {
			*worker_entry.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string());
		}
		// Publish the terminal state under the same mutex `wait_for_task`
		// holds while checking it; otherwise a notify between the state load
		// and the condvar wait would be lost and the waiter would hang.
		let _done = worker_entry
			.done_mutex
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		worker_entry.state.store(state, Ordering::SeqCst);
		worker_entry.done.notify_all();
	});
	task_pool().push(job, foreground);
	tasks()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.insert(id, entry);
	id
}

/// A small, process-global executor for engine tasks.
///
/// The old implementation spawned one OS thread per task. Playback preview
/// submits a forward window of frame tasks, and each task blocks while its
/// render ticket completes; under a slow decode this produced hundreds of
/// live threads (each waiting on a bounded render queue), which starved the
/// decode/present threads and looked like a deadlock. A fixed pool keeps the
/// task count bounded regardless of how far the UI runs ahead.
type Job = Box<dyn FnOnce() + Send>;

/// Work queue shared by the fixed task pool. A condvar queue (rather than
/// `mpsc::Receiver` behind a mutex) avoids holding the receive lock while a
/// worker blocks, which made every other worker wait on that one lock.
struct TaskPool {
	foreground: Arc<(Mutex<VecDeque<Job>>, Condvar)>,
	background: Arc<(Mutex<VecDeque<Job>>, Condvar)>,
}

impl TaskPool {
	/// Enqueues `job` for execution: on the foreground queue (2 workers) when
	/// `foreground` is true, otherwise on the background queue
	/// (`QUERCUS_TASK_THREADS` workers), then wakes one waiter.
	///
	/// Each queue runs jobs in FIFO order. The call never waits for the job itself, so
	/// it only pays for the queue lock; poisoned locks are recovered rather than
	/// panicking across the C ABI.
	fn push(&self, job: Job, foreground: bool) {
		let queue = if foreground {
			&self.foreground
		} else {
			&self.background
		};
		let (lock, cv) = &**queue;
		lock.lock()
			.unwrap_or_else(|e| e.into_inner())
			.push_back(job);
		cv.notify_one();
	}
}

static TASK_POOL: OnceLock<TaskPool> = OnceLock::new();

/// Returns the process-global [`TaskPool`], creating it on first use.
///
/// Creation spawns `QUERCUS_TASK_THREADS` background workers (default 8 when the
/// variable is unset, zero, or non-numeric) plus 2 foreground workers; threads are
/// named `quercus-task-<n>` and `quercus-foreground-<n>`. Individual spawn failures
/// are ignored, so an OS thread limit silently reduces parallelism. The pool is
/// initialized once, so later environment changes have no effect.
fn task_pool() -> &'static TaskPool {
	TASK_POOL.get_or_init(|| {
		let workers = env::var("QUERCUS_TASK_THREADS")
			.ok()
			.and_then(|v| v.parse::<usize>().ok())
			.filter(|n| *n > 0)
			.unwrap_or(8);
		let queue = Arc::new((Mutex::new(VecDeque::<Job>::new()), Condvar::new()));
		let foreground = Arc::new((Mutex::new(VecDeque::<Job>::new()), Condvar::new()));
		for index in 0..workers {
			let queue = queue.clone();
			let _ = thread::Builder::new()
				.name(format!("quercus-task-{index}"))
				.spawn(move || {
					loop {
						let job = {
							let (lock, cv) = &*queue;
							let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
							while guard.is_empty() {
								guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
							}
							guard.pop_front()
						};
						if let Some(job) = job {
							job();
						}
					}
				});
		}
		for index in 0..2 {
			let queue = foreground.clone();
			let _ = thread::Builder::new()
				.name(format!("quercus-foreground-{index}"))
				.spawn(move || {
					loop {
						let job = {
							let (lock, cv) = &*queue;
							let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
							while guard.is_empty() {
								guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
							}
							guard.pop_front()
						};
						if let Some(job) = job {
							job();
						}
					}
				});
		}
		TaskPool {
			foreground,
			background: queue,
		}
	})
}

fn wait_for_task(entry: &TaskEntry) {
	let mut guard = entry.done_mutex.lock().unwrap_or_else(|e| e.into_inner());
	while entry.state.load(Ordering::SeqCst) == QUERCUS_TASK_RUNNING {
		guard = entry.done.wait(guard).unwrap_or_else(|e| e.into_inner());
	}
}

/// Starts one proxy transcode on the common engine task registry.
///
/// The caller owns the returned task ID and must eventually release it through
/// `quercus_task_release`. Proxy metadata is deliberately updated by the editor
/// session, not by this worker: the worker only performs file I/O and reports
/// progress, while the session serializes graph mutations and task completion.
pub(crate) fn spawn_proxy(
	source_filename: &str,
	output_filename: &str,
	stream_index: i32,
	params: &proxymanager::ProxyParams,
) -> u64 {
	fn text(field: &[u8]) -> String {
		let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
		String::from_utf8_lossy(&field[..end]).into_owned()
	}
	let (proxy_width, proxy_height) = if params.divider <= 1 {
		(params.width, params.height)
	} else {
		(0, 0)
	};
	let request = quercus_codec::task::TaskRequest {
		kind: quercus_codec::task::TaskKind::Proxy,
		input_filename: source_filename,
		output_filename,
		stream_index,
		sample_rate: 0,
		channel_layout: 0,
		sample_format: 0,
		proxy_width,
		proxy_height,
	};
	let task_params = proxy::ProxyParams {
		width: params.width,
		height: params.height,
		divider: params.divider,
		version: params.version,
		crf: params.crf,
		include_audio: params.include_audio != 0,
		extension: text(&params.extension),
		preset: text(&params.preset),
	};
	spawn_task(
		format!("Generating Proxy {source_filename}"),
		Box::new(proxy::ProxyTask::new(&request, task_params)),
		None,
		None,
		None,
		None,
		None,
	)
}

struct VideoRenderBehavior {
	project: Arc<Mutex<quercus_node::project::Project>>,
	viewer: NodeId,
	track: Option<NodeId>,
	playback: Option<(i64, i64, u64)>,
	time: quercus_core::Rational,
	width: i32,
	height: i32,
	pixel_format: preview_video::VideoPixelFormat,
	force_pq: bool,
	share: bool,
	slot: Arc<Mutex<Option<preview_video::VideoBufferData>>>,
}

impl TaskBehavior for VideoRenderBehavior {
	fn run(&mut self, task: &mut Task) -> error::Result<()> {
		if task.is_cancelled() {
			return Err(error::Error::Cancelled);
		}
		let frame = preview_video::render_video(
			task.cancel_atom.clone(),
			self.project.clone(),
			self.viewer,
			self.track,
			self.playback,
			self.time,
			self.width,
			self.height,
			self.pixel_format,
			self.force_pq,
			self.share,
		)
		.map_err(error::Error::Failed)?;
		if task.is_cancelled() {
			return Err(error::Error::Cancelled);
		}
		*self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame);
		Ok(())
	}
}

struct AudioRenderBehavior {
	project: Arc<Mutex<quercus_node::project::Project>>,
	viewer: NodeId,
	range: quercus_core::TimeRange,
	sample_rate: i32,
	channel_layout: u64,
	slot: Arc<Mutex<Option<preview_audio::AudioBufferData>>>,
}

impl TaskBehavior for AudioRenderBehavior {
	fn run(&mut self, task: &mut Task) -> error::Result<()> {
		if task.is_cancelled() {
			return Err(error::Error::Cancelled);
		}
		let audio = preview_audio::render_audio(
			self.project.clone(),
			self.viewer,
			self.range,
			self.sample_rate,
			self.channel_layout,
		)
		.map_err(error::Error::Failed)?;
		if task.is_cancelled() {
			return Err(error::Error::Cancelled);
		}
		*self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(audio);
		Ok(())
	}
}

struct ThumbnailRenderBehavior {
	project: Arc<Mutex<quercus_node::project::Project>>,
	viewer: NodeId,
	time: quercus_core::Rational,
	width: i32,
	height: i32,
	slot: Arc<Mutex<Option<thumbnail::ThumbnailData>>>,
}

impl TaskBehavior for ThumbnailRenderBehavior {
	fn run(&mut self, task: &mut Task) -> error::Result<()> {
		if task.is_cancelled() {
			return Err(error::Error::Cancelled);
		}
		let pixels = render::render_frame_f32_data(
			self.project.clone(),
			self.viewer,
			self.time,
			self.width,
			self.height,
		)
		.map_err(error::Error::Failed)?;
		if task.is_cancelled() {
			return Err(error::Error::Cancelled);
		}
		*self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(thumbnail::ThumbnailData {
			width: self.width,
			height: self.height,
			pixels,
		});
		Ok(())
	}
}

struct WaveformExtractBehavior {
	max_seconds: Option<u32>,
	filename: String,
	stream_index: i32,
	samples_per_point: i32,
	slot: Arc<Mutex<Option<audio_analysis::WaveformData>>>,
}

impl TaskBehavior for WaveformExtractBehavior {
	fn run(&mut self, task: &mut Task) -> error::Result<()> {
		if task.is_cancelled() {
			return Err(error::Error::Cancelled);
		}
		let waveform = audio_analysis::extract_prefix(
			&self.filename,
			self.stream_index,
			self.samples_per_point,
			self.max_seconds,
			|| task.is_cancelled(),
		);
		if task.is_cancelled() {
			return Err(error::Error::Cancelled);
		}
		let waveform = waveform.map_err(error::Error::Failed)?;
		*self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(waveform);
		Ok(())
	}
}

/// Starts full audio-stream peak extraction on an engine worker.
/// Returns 0 for arguments that are known to be invalid before submission.
pub(crate) fn spawn_waveform_extract(
	max_seconds: Option<u32>,
	filename: &str,
	stream_index: i32,
	samples_per_point: i32,
) -> u64 {
	if filename.is_empty() || stream_index < 0 || samples_per_point <= 0 {
		return 0;
	}
	let slot = Arc::new(Mutex::new(None));
	let behavior = WaveformExtractBehavior {
		max_seconds,
		filename: filename.to_string(),
		stream_index,
		samples_per_point,
		slot: slot.clone(),
	};
	spawn_task(
		format!("Analyzing Audio {filename}"),
		Box::new(behavior),
		None,
		Some(slot),
		None,
		None,
		None,
	)
}

/// Starts an owned F32 thumbnail render on an engine worker.
pub(crate) fn spawn_thumbnail_render(
	project: Arc<Mutex<quercus_node::project::Project>>,
	viewer: NodeId,
	time: quercus_core::Rational,
	width: i32,
	height: i32,
) -> u64 {
	if width <= 0 || height <= 0 {
		return 0;
	}
	let slot = Arc::new(Mutex::new(None));
	let behavior = ThumbnailRenderBehavior {
		project,
		viewer,
		time,
		width,
		height,
		slot: slot.clone(),
	};
	spawn_task(
		format!("Rendering Thumbnail {width}x{height}"),
		Box::new(behavior),
		None,
		None,
		Some(slot),
		None,
		None,
	)
}

/// Starts an owned audio mix on an engine worker.
pub(crate) fn spawn_audio_render(
	project: Arc<Mutex<quercus_node::project::Project>>,
	viewer: NodeId,
	range: quercus_core::TimeRange,
	sample_rate: i32,
	channel_layout: u64,
) -> u64 {
	if range.out() <= range.in_() || sample_rate <= 0 || channel_layout == 0 {
		return 0;
	}
	let slot = Arc::new(Mutex::new(None));
	let behavior = AudioRenderBehavior {
		project,
		viewer,
		range,
		sample_rate,
		channel_layout,
		slot: slot.clone(),
	};
	spawn_task(
		format!("Rendering Audio {viewer:?}"),
		Box::new(behavior),
		None,
		None,
		None,
		Some(slot),
		None,
	)
}

/// Starts an owned video-frame render on an engine worker.
///
/// `track` restricts rendering to one multicam angle (`None` renders the viewer's
/// normal output); `playback` tags the job as a playback-priority preview
/// `(frame, distance, generation)` (`None` for a plain render). `time` is the frame
/// position, `width`/`height` the target dimensions, and `pixel_format` the output
/// layout. Returns the task id, or 0 when `width`/`height` is non-positive. The
/// task publishes its frame into a fresh slot taken by
/// [`quercus_task_take_video`].
pub(crate) fn spawn_video_render(
	project: Arc<Mutex<quercus_node::project::Project>>,
	viewer: NodeId,
	track: Option<NodeId>,
	playback: Option<(i64, i64, u64)>,
	time: quercus_core::Rational,
	width: i32,
	height: i32,
	pixel_format: preview_video::VideoPixelFormat,
	force_pq: bool,
	share: bool,
) -> u64 {
	if width <= 0 || height <= 0 {
		return 0;
	}
	let slot = Arc::new(Mutex::new(None));
	let behavior = VideoRenderBehavior {
		project,
		viewer,
		track,
		playback,
		time,
		width,
		height,
		pixel_format,
		force_pq,
		share,
		slot: slot.clone(),
	};
	spawn_task(
		format!("Rendering Video {viewer:?}"),
		Box::new(behavior),
		None,
		None,
		None,
		None,
		Some(slot),
	)
}

/// Returns the configured upper bound for simultaneous proxy workers.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_task_proxy_max_concurrent() -> i32 {
	proxy::ProxyTask::proxy_max_concurrent()
}

// ---------------------------------------------------------------------------
// Task constructors
// ---------------------------------------------------------------------------

/// Starts an export of the viewer node (a sequence or footage) to
/// `filename` with `params`. Returns the task id, 0 on invalid input.
#[unsafe(no_mangle)]
/// Starts an export of the viewer node (a sequence or footage) to `filename` with
/// `params`, returning the task id (0 on invalid input).
///
/// `viewer` is the node identity to export and `params` is a complete
/// [`QuercusTaskEncodingParams`] (the out-of-band filename is added by this
/// wrapper). Wait with [`quercus_task_wait`] and read failures with
/// [`quercus_task_error`]; the task clones the project `Arc`.
///
/// # Safety
///
/// `project`/`params` must be null or point to live `ProjectHandle` /
/// `QuercusTaskEncodingParams` values; `filename` must be null or point to
/// `filename_len` readable bytes. All pointers need to stay valid only for the
/// duration of the call.
pub unsafe extern "C" fn quercus_task_export(
	project: *const ProjectHandle,
	viewer: u64,
	filename: *const u8,
	filename_len: usize,
	params: *const QuercusTaskEncodingParams,
) -> u64 {
	if project.is_null() || params.is_null() {
		return 0;
	}
	let Some(filename) = (unsafe { str_arg(filename, filename_len) }) else {
		return 0;
	};
	let Some(viewer) = NodeId::from_identity(viewer) else {
		return 0;
	};
	let project_ref = unsafe { &*project }.project().clone();
	let params = unsafe { &*params }.to_native(filename.to_string());
	let export = ExportTask::new((project_ref, viewer), params);
	spawn_task(
		format!("Exporting {filename}"),
		Box::new(export),
		None,
		None,
		None,
		None,
		None,
	)
}

/// Start export with a frozen native caption document. Visible rows burn in.
/// # Safety
/// Same requirements as quercus_task_export plus a readable UTF-8 caption JSON buffer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_task_export_captions_v1(
	project: *const ProjectHandle,
	viewer: u64,
	filename: *const u8,
	filename_len: usize,
	params: *const QuercusTaskEncodingParams,
	captions: *const u8,
	captions_len: usize,
) -> u64 {
	if project.is_null() || params.is_null() {
		return 0;
	}
	let Some(filename) = (unsafe { str_arg(filename, filename_len) }) else {
		return 0;
	};
	let Some(viewer) = NodeId::from_identity(viewer) else {
		return 0;
	};
	let project_ref = unsafe { &*project }.project().clone();
	let params = unsafe { &*params }.to_native(filename.to_string());
	let mut export = ExportTask::new((project_ref, viewer), params);
	let Some(doc) = unsafe { str_arg(captions, captions_len) }
		.and_then(|s| quercus_captions::Captions::decode(s.as_bytes()).ok())
	else {
		return 0;
	};
	use quercus_node::track::{TrackBehavior, TrackType};
	export.render.captions = Some(std::sync::Arc::new(
		doc.tracks
			.into_iter()
			.filter(|t| t.visible)
			.map(|t| {
				let mut track = TrackBehavior::new(TrackType::Subtitle);
				track.captions = Some(t);
				track
			})
			.collect(),
	));
	spawn_task(
		format!("Exporting {filename}"),
		Box::new(export),
		None,
		None,
		None,
		None,
		None,
	)
}

/// Starts a project save to an interchange format (`.otio` /
/// `.fcpxml`, chosen by the filename extension). Returns the task id,
/// 0 on invalid input.
#[unsafe(no_mangle)]
/// Starts saving the project to an interchange format (`.otio` / `.fcpxml`,
/// chosen by the destination filename's extension) and returns the task id; 0 on
/// invalid input.
///
/// `filename` is a UTF-8 `(ptr, len)` byte slice with the destination path. The
/// task clones the project `Arc`, so the caller keeps ownership of its
/// `ProjectHandle` and controls the save settings through the project itself.
///
/// # Safety
///
/// `project` must be null or point to a live `ProjectHandle`; `filename` must be
/// null or point to `filename_len` readable bytes valid for the call.
pub unsafe extern "C" fn quercus_task_project_save_otio(
	project: *const ProjectHandle,
	filename: *const u8,
	filename_len: usize,
) -> u64 {
	if project.is_null() {
		return 0;
	}
	let Some(filename) = (unsafe { str_arg(filename, filename_len) }) else {
		return 0;
	};
	let save = SaveOTIOTask {
		base: Task::new("Save Project", None),
		project: unsafe { &*project }.project().clone(),
		filename: filename.to_string(),
	};
	spawn_task(
		format!("Saving {filename}"),
		Box::new(save),
		None,
		None,
		None,
		None,
		None,
	)
}

/// A load behavior that parks the produced project in a shared slot
/// for [`quercus_task_take_project`].
struct LoadBehavior {
	inner: LoadOTIOTask,
	slot: Arc<Mutex<Option<Arc<Mutex<quercus_node::project::Project>>>>>,
}

impl TaskBehavior for LoadBehavior {
	fn run(&mut self, task: &mut Task) -> error::Result<()> {
		let result = self.inner.run(task);
		if result.is_ok() {
			*self.slot.lock().unwrap_or_else(|e| e.into_inner()) =
				self.inner.base.take_project().ok();
		}
		result
	}
}

/// Starts loading an interchange document (`.otio` / `.fcpxml`) as a
/// new project. Returns the task id, 0 on invalid input. The produced
/// project is taken with [`quercus_task_take_project`] once the task
/// succeeds.
#[unsafe(no_mangle)]
/// Starts loading an interchange document (`.otio` / `.fcpxml`) as a new project
/// and returns the task id; 0 when `filename` is null or not valid UTF-8.
///
/// `filename` is a UTF-8 `(ptr, len)` byte slice holding the document path. The
/// produced project is transferred with [`quercus_task_take_project`] once the task
/// succeeds; an unknown id, a failed or unfinished task, or a second take yields
/// null.
///
/// # Safety
///
/// `filename` must be null or point to `filename_len` readable bytes valid for the
/// call; the task copies the path into its own `String`.
pub unsafe extern "C" fn quercus_task_project_load_otio(
	filename: *const u8,
	filename_len: usize,
) -> u64 {
	let Some(filename) = (unsafe { str_arg(filename, filename_len) }) else {
		return 0;
	};
	let slot: Arc<Mutex<Option<Arc<Mutex<quercus_node::project::Project>>>>> =
		Arc::new(Mutex::new(None));
	let behavior = LoadBehavior {
		inner: LoadOTIOTask::new(ProjectLoadBaseTask::new(
			Task::new("Load Project", None),
			filename.to_string(),
		)),
		slot: slot.clone(),
	};
	spawn_task(
		format!("Loading {filename}"),
		Box::new(behavior),
		Some(slot),
		None,
		None,
		None,
		None,
	)
}

// ---------------------------------------------------------------------------
// Task handle operations
// ---------------------------------------------------------------------------

/// Starts asynchronous waveform extraction for one zero-based audio-stream
/// ordinal. The result is transferred with [`quercus_task_take_waveform`].
#[unsafe(no_mangle)]
/// Starts asynchronous waveform peak extraction for one zero-based audio stream and
/// returns the task id; 0 on invalid input.
///
/// `filename` is a UTF-8 `(ptr, len)` byte slice (not NUL-terminated), normally the
/// media path; `stream_index` must be >= 0 and identifies the audio stream within
/// that file, and `samples_per_point` (> 0) is how many source samples each
/// returned peak point summarizes. The result is transferred with
/// [`quercus_task_take_waveform`] after success.
///
/// # Safety
///
/// `filename` must be null or point to `filename_len` readable bytes valid for the
/// call; the task copies the path into its own `String`.
pub unsafe extern "C" fn quercus_task_waveform_extract(
	filename: *const u8,
	filename_len: usize,
	stream_index: i32,
	samples_per_point: i32,
) -> u64 {
	let Some(filename) = (unsafe { str_arg(filename, filename_len) }) else {
		return 0;
	};
	spawn_waveform_extract(None, filename, stream_index, samples_per_point)
}

/// Like quercus_task_waveform_extract, limited to the first max_seconds seconds.
/// Returns zero for a nonpositive duration.
///
/// # Safety
/// filename must point to filename_len readable UTF-8 bytes during this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_task_waveform_prefix(
	filename: *const u8,
	filename_len: usize,
	stream_index: i32,
	samples_per_point: i32,
	max_seconds: i32,
) -> u64 {
	let Some(filename) = (unsafe { str_arg(filename, filename_len) }) else {
		return 0;
	};
	if max_seconds <= 0 {
		return 0;
	}
	spawn_waveform_extract(
		Some(max_seconds as u32),
		filename,
		stream_index,
		samples_per_point,
	)
}

/// Starts an asynchronous thumbnail render. The task owns a strong reference
/// to the project, so a host may close its own handle while the worker runs.
#[unsafe(no_mangle)]
/// Starts an asynchronous thumbnail render and returns the task id; 0 on invalid
/// input (null project or unknown viewer identity, or non-positive `width`/
/// `height`).
///
/// `time` is the thumbnail's frame position; the result is a `width`x`height` tight
/// F32 RGBA buffer, transferred with [`quercus_task_take_thumbnail`] after success.
/// The task owns a strong reference to the project, so a host may close its own
/// handle while the worker runs.
///
/// # Safety
///
/// `project` must be null or point to a live `ProjectHandle`; the task clones the
/// project `Arc`, so the caller may release its handle after this call.
pub unsafe extern "C" fn quercus_task_thumbnail_render(
	project: *const ProjectHandle,
	viewer: u64,
	time: QuercusRational,
	width: i32,
	height: i32,
) -> u64 {
	let (Some(project), Some(viewer)) =
		(unsafe { project.as_ref() }, NodeId::from_identity(viewer))
	else {
		return 0;
	};
	spawn_thumbnail_render(
		project.project().clone(),
		viewer,
		time.to_native(),
		width,
		height,
	)
}

/// Starts an asynchronous sequence/footage audio mix into an owned buffer.
#[unsafe(no_mangle)]
/// Starts an asynchronous sequence/footage audio mix into an owned buffer and
/// returns the task id; 0 on invalid input.
///
/// `range` is the half-open `[in, out)` time range to mix, `sample_rate` the output
/// rate in Hz (must be positive), and `channel_layout` the packed channel mask
/// (must be non-zero). An empty or inverted range is rejected. The mixed buffer is
/// transferred with [`quercus_task_take_audio`] after success.
///
/// # Safety
///
/// `project` must be null or point to a live `ProjectHandle`; the task clones the
/// project `Arc`, so the caller may release its handle after this call.
pub unsafe extern "C" fn quercus_task_audio_render(
	project: *const ProjectHandle,
	viewer: u64,
	range: crate::coretypes::QuercusTimeRange,
	sample_rate: i32,
	channel_layout: u64,
) -> u64 {
	let (Some(project), Some(viewer)) =
		(unsafe { project.as_ref() }, NodeId::from_identity(viewer))
	else {
		return 0;
	};
	spawn_audio_render(
		project.project().clone(),
		viewer,
		range.to_native(),
		sample_rate,
		channel_layout,
	)
}

/// Starts an asynchronous sequence/footage video render into an owned buffer.
/// `pixel_format`: 0 = F32 RGBA, 1 = packed BGRA8.
#[unsafe(no_mangle)]
/// Starts an asynchronous sequence/footage video render into an owned buffer and
/// returns the task id; 0 on invalid input.
///
/// `time` is the frame position, `width`x`height` the buffer size (must be
/// positive), and `pixel_format` is 0 for F32 RGBA or 1 for packed BGRA8 (any other
/// value falls back to F32 RGBA). The rendered frame is transferred with
/// [`quercus_task_take_video`] once the task succeeds.
///
/// # Safety
///
/// `project` must be null or point to a live `ProjectHandle`; the task clones the
/// project `Arc`, so the caller may release its handle after this call.
pub unsafe extern "C" fn quercus_task_video_render(
	project: *const ProjectHandle,
	viewer: u64,
	time: QuercusRational,
	width: i32,
	height: i32,
	pixel_format: i32,
	force_pq: bool,
	share: bool,
) -> u64 {
	let (Some(project), Some(viewer)) =
		(unsafe { project.as_ref() }, NodeId::from_identity(viewer))
	else {
		return 0;
	};
	let pixel_format = match pixel_format {
		1 => preview_video::VideoPixelFormat::Bgra8,
		_ => preview_video::VideoPixelFormat::F32Rgba,
	};
	spawn_video_render(
		project.project().clone(),
		viewer,
		None,
		None,
		time.to_native(),
		width,
		height,
		pixel_format,
		force_pq,
		share,
	)
}

/// Starts an asynchronous Playback-priority preview frame render.
#[unsafe(no_mangle)]
/// Starts an asynchronous, Playback-priority preview frame render and returns the
/// task id; 0 on invalid input.
///
/// The job runs on the foreground pool and carries `(frame, distance, generation)`
/// so the preview scheduler can identify and drop stale frames. `time` is the frame
/// position, `width`x`height` the buffer size (must be positive), and
/// `pixel_format` is 0 for F32 RGBA or 1 for packed BGRA8. Take the frame with
/// [`quercus_task_take_video`] after success.
///
/// # Safety
///
/// `project` must be null or point to a live `ProjectHandle`; the task clones the
/// project `Arc`, so the caller may release its handle after this call.
pub unsafe extern "C" fn quercus_task_video_render_playback(
	project: *const ProjectHandle,
	viewer: u64,
	time: QuercusRational,
	width: i32,
	height: i32,
	pixel_format: i32,
	frame: i64,
	distance: i64,
	generation: u64,
	force_pq: bool,
	share: bool,
) -> u64 {
	let (Some(project), Some(viewer)) =
		(unsafe { project.as_ref() }, NodeId::from_identity(viewer))
	else {
		return 0;
	};
	let pixel_format = match pixel_format {
		1 => preview_video::VideoPixelFormat::Bgra8,
		_ => preview_video::VideoPixelFormat::F32Rgba,
	};
	spawn_video_render(
		project.project().clone(),
		viewer,
		None,
		Some((frame, distance, generation)),
		time.to_native(),
		width,
		height,
		pixel_format,
		force_pq,
		share,
	)
}

/// Starts an asynchronous single-track multicam-angle render.
#[unsafe(no_mangle)]
/// Starts an asynchronous render of a single multicam track (one angle) and returns
/// the task id; 0 on invalid input.
///
/// `viewer` and `track` are node identities; `time` is the frame position,
/// `width`x`height` the requested buffer size (must be positive), and
/// `pixel_format` is 0 for F32 RGBA or 1 for packed BGRA8. The rendered frame is
/// transferred with [`quercus_task_take_video`] once the task succeeds.
///
/// # Safety
///
/// `project` must be null or point to a live `ProjectHandle`; the task clones the
/// project's `Arc`, so the caller may release its handle after this function
/// returns.
pub unsafe extern "C" fn quercus_task_video_render_track(
	project: *const ProjectHandle,
	viewer: u64,
	track: u64,
	time: QuercusRational,
	width: i32,
	height: i32,
	pixel_format: i32,
	force_pq: bool,
	share: bool,
) -> u64 {
	let (Some(project), Some(viewer), Some(track)) = (
		unsafe { project.as_ref() },
		NodeId::from_identity(viewer),
		NodeId::from_identity(track),
	) else {
		return 0;
	};
	let pixel_format = match pixel_format {
		1 => preview_video::VideoPixelFormat::Bgra8,
		_ => preview_video::VideoPixelFormat::F32Rgba,
	};
	spawn_video_render(
		project.project().clone(),
		viewer,
		Some(track),
		None,
		time.to_native(),
		width,
		height,
		pixel_format,
		force_pq,
		share,
	)
}

/// The task title, snprintf-style; -1 on an unknown id.
#[unsafe(no_mangle)]
/// Copies the task's display title (as shown in the task panel) into `buf`.
/// Returns the title length in bytes; -1 on an unknown id.
///
/// Uses the same `snprintf`-style contract as [`quercus_task_error`]:
/// NUL-terminated, truncated to `buf_len - 1` bytes, with the full required length
/// returned even when truncated; null `buf` or `buf_len == 0` queries the length.
///
/// # Safety
///
/// `buf` must be null or point to at least `buf_len` writable bytes that stay
/// valid for the duration of the call.
pub unsafe extern "C" fn quercus_task_title(id: u64, buf: *mut u8, buf_len: usize) -> i32 {
	let Some(entry) = task(id) else {
		return -1;
	};
	copy_str_out(&entry.title, buf, buf_len)
}

/// The task's progress in 0.0..=1.0; -1 on an unknown id.
#[unsafe(no_mangle)]
/// Returns the task's most recent progress in `0.0..=1.0`, as reported by the
/// worker's event listener. Unknown ids yield `-1.0`, which is outside the valid
/// progress range and therefore unambiguous.
///
/// The value can lag the state query while a worker is finishing; poll it only
/// while the task is running, or read it after [`quercus_task_wait`].
pub extern "C" fn quercus_task_progress(id: u64) -> f64 {
	let Some(entry) = task(id) else {
		return -1.0;
	};
	f64::from_bits(entry.progress.load(Ordering::SeqCst))
}

/// The task's state: `QUERCUS_TASK_RUNNING`/`SUCCEEDED`/`FAILED`/
/// `CANCELLED`; -1 on an unknown id.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_task_state(id: u64) -> i32 {
	task(id)
		.map(|e| e.state.load(Ordering::SeqCst))
		.unwrap_or(-1)
}

/// The task's error message ("" when none), snprintf-style; -1 on an
/// unknown id.
#[unsafe(no_mangle)]
/// Copies the task's error message into `buf` (an empty string when the task has no
/// error, e.g. still running or succeeded). Returns the message length in bytes;
/// -1 on an unknown id.
///
/// The buffer is filled `snprintf`-style: at most `buf_len - 1` bytes plus a NUL
/// terminator are written, and truncation still returns the full required length.
/// A null `buf` or `buf_len == 0` queries the length without writing anything.
///
/// # Safety
///
/// `buf` must be null or point to at least `buf_len` writable bytes that stay
/// valid for the duration of the call.
pub unsafe extern "C" fn quercus_task_error(id: u64, buf: *mut u8, buf_len: usize) -> i32 {
	let Some(entry) = task(id) else {
		return -1;
	};
	let error = entry
		.error
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clone();
	copy_str_out(error.as_deref().unwrap_or(""), buf, buf_len)
}

/// Requests cancellation (the task aborts at its next cancellation
/// point). Unknown ids are a no-op.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_task_cancel(id: u64) {
	if let Some(entry) = task(id) {
		entry.cancel.cancel();
	}
}

/// Blocks until the task finishes. True on success, false on failure,
/// cancellation, or an unknown id.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_task_wait(id: u64) -> bool {
	let Some(entry) = task(id) else {
		return false;
	};
	wait_for_task(&entry);
	entry.state.load(Ordering::SeqCst) == QUERCUS_TASK_SUCCEEDED
}

/// Removes the task from the registry (a running task is cancelled
/// and joined first). Unknown ids are a no-op.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_task_release(id: u64) {
	let entry = tasks()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&id);
	if let Some(entry) = entry {
		entry.cancel.cancel();
		wait_for_task(&entry);
	}
}

/// Takes the produced project of a succeeded load task (a
/// [`ProjectHandle`] with ref count 1, usable with `quercus_project_*`).
/// Null when the task has no project (unknown id, not a load task,
/// not finished, or already taken).
#[unsafe(no_mangle)]
pub extern "C" fn quercus_task_take_project(id: u64) -> *mut ProjectHandle {
	let Some(entry) = task(id) else {
		return ptr::null_mut();
	};
	if entry.state.load(Ordering::SeqCst) != QUERCUS_TASK_SUCCEEDED {
		return ptr::null_mut();
	}
	let Some(slot) = &entry.project_slot else {
		return ptr::null_mut();
	};
	match slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
		Some(inner) => ProjectHandle::from_arc(inner),
		None => ptr::null_mut(),
	}
}

/// Transfers a successful waveform result out of the task registry.
///
/// The returned handle has one owned reference and must be released with
/// `quercus_waveform_release`. Null means unknown/wrong task type, unfinished or
/// failed task, or that the result was already taken.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_task_take_waveform(id: u64) -> *const audio_analysis::WaveformHandle {
	let Some(entry) = task(id) else {
		return ptr::null();
	};
	if entry.state.load(Ordering::SeqCst) != QUERCUS_TASK_SUCCEEDED {
		return ptr::null();
	}
	let data = entry
		.waveform_slot
		.as_ref()
		.and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).take());
	data.map(audio_analysis::WaveformHandle::from_data)
		.unwrap_or(ptr::null())
}

/// Transfers a successful thumbnail result out of the task registry.
/// The caller owns one reference and releases it with `quercus_thumbnail_release`.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_task_take_thumbnail(id: u64) -> *const thumbnail::ThumbnailHandle {
	let Some(entry) = task(id) else {
		return ptr::null();
	};
	if entry.state.load(Ordering::SeqCst) != QUERCUS_TASK_SUCCEEDED {
		return ptr::null();
	}
	let data = entry
		.thumbnail_slot
		.as_ref()
		.and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).take());
	data.map(thumbnail::ThumbnailHandle::from_data)
		.unwrap_or(ptr::null())
}

/// Transfers a successful audio mix out of the task registry. The caller owns
/// one reference and releases it with `quercus_audio_buffer_release`.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_task_take_audio(id: u64) -> *const preview_audio::AudioBufferHandle {
	let Some(entry) = task(id) else {
		return ptr::null();
	};
	if entry.state.load(Ordering::SeqCst) != QUERCUS_TASK_SUCCEEDED {
		return ptr::null();
	}
	let data = entry
		.audio_slot
		.as_ref()
		.and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).take());
	data.map(preview_audio::AudioBufferHandle::from_data)
		.unwrap_or(ptr::null())
}

/// Transfers a successful video frame out of the task registry. The caller owns
/// one reference and releases it with `quercus_video_buffer_release`.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_task_take_video(id: u64) -> *const preview_video::VideoBufferHandle {
	let Some(entry) = task(id) else {
		return ptr::null();
	};
	if entry.state.load(Ordering::SeqCst) != QUERCUS_TASK_SUCCEEDED {
		return ptr::null();
	}
	let data = entry
		.video_slot
		.as_ref()
		.and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).take());
	data.map(preview_video::VideoBufferHandle::from_data)
		.unwrap_or(ptr::null())
}

#[cfg(test)]
mod tests {
	use super::*;
	#[cfg(target_os = "linux")]
	use crate::preview_video::quercus_video_buffer_take_fd;
	use crate::preview_video::{
		QuercusVideoBufferInfo, quercus_video_buffer_copy_bytes, quercus_video_buffer_info,
		quercus_video_buffer_is_pq, quercus_video_buffer_release,
	};

	#[test]
	fn wait_releases_task_behavior_before_completion() {
		struct Gated {
			gate: std::sync::mpsc::Receiver<()>,
			_held: Arc<()>,
		}
		impl TaskBehavior for Gated {
			fn run(&mut self, _task: &mut Task) -> error::Result<()> {
				self.gate.recv().unwrap();
				Ok(())
			}
		}

		let (start, gate) = std::sync::mpsc::channel();
		let held = Arc::new(());
		let id = spawn_task(
			"Release completed behavior".into(),
			Box::new(Gated {
				gate,
				_held: held.clone(),
			}),
			None,
			None,
			None,
			None,
			None,
		);
		let entry = task(id).unwrap();
		let completion = entry.done_mutex.lock().unwrap_or_else(|e| e.into_inner());
		start.send(()).unwrap();
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
		while Arc::strong_count(&held) != 1 && std::time::Instant::now() < deadline {
			std::thread::sleep(std::time::Duration::from_millis(5));
		}
		assert_eq!(Arc::strong_count(&held), 1);
		drop(completion);
		assert!(quercus_task_wait(id));
		quercus_task_release(id);
	}

	#[test]
	fn cancelled_waveform_never_transfers_a_result() {
		// Gate entry so even a fast worker cannot finish before cancellation.
		struct Gated(std::sync::mpsc::Receiver<()>, WaveformExtractBehavior);
		impl TaskBehavior for Gated {
			fn run(&mut self, task: &mut Task) -> error::Result<()> {
				self.0.recv().unwrap();
				self.1.run(task)
			}
		}
		let (start, gate) = std::sync::mpsc::channel();
		let slot = Arc::new(Mutex::new(None));
		let worker = WaveformExtractBehavior {
			max_seconds: None,
			filename: "unused.wav".into(),
			stream_index: 0,
			samples_per_point: 256,
			slot: slot.clone(),
		};
		let id = spawn_task(
			"Cancel waveform".into(),
			Box::new(Gated(gate, worker)),
			None,
			Some(slot),
			None,
			None,
			None,
		);
		quercus_task_cancel(id);
		let _ = start.send(());
		assert!(!quercus_task_wait(id));
		assert_eq!(quercus_task_state(id), QUERCUS_TASK_CANCELLED);
		assert!(quercus_task_take_waveform(id).is_null());
		quercus_task_release(id);
	}

	#[test]
	fn playback_preview_uses_pipeline_and_returns_display_frame() {
		let _guard = crate::editor_commands::test_lock();
		quercus_render::manager::RenderManager::shutdown();
		quercus_render::manager::RenderManager::init_with_backend(
			quercus_render::manager::RenderBackendChoice::Pipeline,
		)
		.unwrap();
		let manager = quercus_render::manager::RenderManager::global().unwrap();
		let pipeline = manager.pipeline_backend().unwrap();
		let before = pipeline.stats();
		let decode_before = pipeline.decode_service().stats();
		let (project, sequence, footage, media) = {
			let project = crate::editor_commands::create_project();
			let sequence =
				crate::editor_commands::create_sequence(&project, "Playback manager preview");
			let media = std::env::temp_dir().join("quercus_playback_manager_preview.mp4");
			quercus_codec::testmedia::write_test_clip(&media, 64, 64, 10, 10).unwrap();
			let footage = crate::editor_commands::import_footage(&project, &media).unwrap();
			(project, sequence, footage, media)
		};
		crate::editor_commands::place_footage_clip(
			&project,
			sequence,
			footage,
			quercus_node::track::TrackType::Video,
			0,
			0,
			10,
			0,
		)
		.unwrap();
		let handle = crate::node::ProjectHandle::from_arc(project.clone());
		unsafe {
			let task = quercus_task_video_render_playback(
				handle,
				sequence.identity(),
				crate::coretypes::QuercusRational { num: 0, den: 10 },
				64,
				64,
				0,
				0,
				0,
				1,
				false,
				false,
			);
			assert_ne!(task, 0);
			assert!(quercus_task_wait(task));
			let frame = quercus_task_take_video(task);
			assert!(!frame.is_null());
			assert!(!quercus_video_buffer_is_pq(frame));
			#[cfg(target_os = "linux")]
			{
				let mut external = [u64::MAX; 7];
				assert!(!quercus_video_buffer_take_fd(frame, external.as_mut_ptr()));
				assert_eq!(external, [0; 7]);
			}
			let mut info = QuercusVideoBufferInfo::default();
			assert!(quercus_video_buffer_info(frame, &mut info));
			assert_eq!((info.width, info.height), (64, 64));
			assert_eq!(info.byte_count, 64 * 64 * 16);
			let mut pixels = vec![0u8; info.byte_count];
			assert_eq!(
				quercus_video_buffer_copy_bytes(frame, pixels.as_mut_ptr(), pixels.len()),
				pixels.len()
			);
			assert!(pixels.iter().any(|&value| value != 0));
			let after = pipeline.stats();
			let decode_after = pipeline.decode_service().stats();
			assert!(after.posted > before.posted);
			assert!(after.executed > before.executed);
			// Display previews decode inline to preserve source HDR metadata.
			assert_eq!(decode_after.prefetches, decode_before.prefetches);
			let mut unaligned = vec![0u8; info.byte_count + 1];
			assert_eq!(
				quercus_video_buffer_copy_bytes(frame, unaligned[1..].as_mut_ptr(), info.byte_count),
				info.byte_count
			);
			assert_eq!(&unaligned[1..], pixels.as_slice());
			quercus_video_buffer_release(frame);
			quercus_task_release(task);
			let pq_task = quercus_task_video_render_playback(
				handle,
				sequence.identity(),
				crate::coretypes::QuercusRational { num: 0, den: 10 },
				64,
				64,
				0,
				0,
				0,
				1,
				true,
				false,
			);
			assert!(quercus_task_wait(pq_task));
			let pq_frame = quercus_task_take_video(pq_task);
			assert!(!pq_frame.is_null());
			assert!(quercus_video_buffer_is_pq(pq_frame));
			quercus_video_buffer_release(pq_frame);
			quercus_task_release(pq_task);
			crate::node::quercus_project_release(handle);
		}
		quercus_render::manager::RenderManager::shutdown();
		let _ = std::fs::remove_file(media);
	}

	/// Save → load round-trip through the OTIO task path: the produced
	/// project comes back as an engine handle.
	#[test]
	fn save_then_load_otio_roundtrip() {
		// The save/load path pushes undo entries (clip placement);
		// serialize against the other undo-stack tests.
		let _guard = crate::node::UNDO_SERIAL
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		unsafe {
			let path = std::env::temp_dir()
				.join(format!("quercusengine_task_{}.otio", std::process::id()))
				.to_string_lossy()
				.into_owned();

			let project = crate::node::quercus_project_new();
			let (n, nl) = ("Seq 1".as_ptr(), 5);
			let seq = crate::node::quercus_sequence_create(project, n, nl);
			assert!(crate::node::quercus_node_id_is_valid(seq));
			// An empty sequence is not exported ("no edited sequences");
			// put one clip on the video track.
			let list = crate::node::quercus_sequence_track_list_at(project, seq, 0);
			let track = crate::node::quercus_tracklist_track_at(project, list, 0);
			let clip = crate::node::quercus_block_create_clip(project);
			assert!(crate::node::quercus_block_set_length(
				project,
				clip,
				crate::coretypes::QuercusRational { num: 2, den: 1 }
			));
			assert!(crate::node::quercus_track_append_block(
				project, track, clip
			));

			let (f, fl) = (path.as_ptr(), path.len());
			let save = quercus_task_project_save_otio(project, f, fl);
			assert_ne!(save, 0);
			if !quercus_task_wait(save) {
				let mut buf = [0u8; 256];
				let n = quercus_task_error(save, buf.as_mut_ptr(), 256);
				panic!(
					"save task failed: {}",
					std::str::from_utf8(&buf[..n.max(0) as usize]).unwrap_or("?")
				);
			}
			assert_eq!(quercus_task_state(save), QUERCUS_TASK_SUCCEEDED);
			quercus_task_release(save);

			let load = quercus_task_project_load_otio(f, fl);
			assert_ne!(load, 0);
			assert!(quercus_task_wait(load));
			let loaded = quercus_task_take_project(load);
			assert!(!loaded.is_null());
			assert!(crate::node::quercus_node_id_is_valid(
				crate::node::quercus_project_root(loaded)
			));
			// A second take yields nothing.
			assert!(quercus_task_take_project(load).is_null());
			quercus_task_release(load);

			crate::node::quercus_project_release(loaded);
			crate::node::quercus_project_release(project);
			let _ = std::fs::remove_file(&path);
		}
	}

	/// A real export: an (empty) sequence to a tiny mp4 through the
	/// task path (render + encode + progress events).
	#[test]
	fn export_empty_sequence_to_mp4() {
		unsafe {
			let path = std::env::temp_dir()
				.join(format!("quercusengine_export_{}.mp4", std::process::id()))
				.to_string_lossy()
				.into_owned();
			// The default render backend is the worker process pool (no
			// quercus-worker binary in tests); the test-only inline backend
			// runs jobs synchronously in-process.
			if quercus_render::manager::RenderManager::global().is_none() {
				let _ = quercus_render::manager::RenderManager::init_with_backend(
					quercus_render::manager::RenderBackendChoice::Threads,
				);
			}
			let project = crate::node::quercus_project_new();
			let (n, nl) = ("Seq".as_ptr(), 3);
			let seq = crate::node::quercus_sequence_create(project, n, nl);
			assert!(crate::node::quercus_node_id_is_valid(seq));

			let params = QuercusTaskEncodingParams {
				format: 2, // MPEG-4
				video_enabled: true,
				video_codec: 1, // H.264
				video_width: 64,
				video_height: 64,
				video_time_base_num: 1,
				video_time_base_den: 10,
				video_pixel_format: 4, // F32
				has_custom_range: true,
				custom_range_out_num: 1,
				custom_range_out_den: 2, // 0.5 s → 5 frames
				..Default::default()
			};
			let (f, fl) = (path.as_ptr(), path.len());
			let id = quercus_task_export(project, seq, f, fl, &params);
			assert_ne!(id, 0);
			if !quercus_task_wait(id) {
				let mut buf = [0u8; 256];
				let n = quercus_task_error(id, buf.as_mut_ptr(), 256);
				panic!(
					"export failed: {}",
					std::str::from_utf8(&buf[..n.max(0) as usize]).unwrap_or("?")
				);
			}
			assert_eq!(quercus_task_state(id), QUERCUS_TASK_SUCCEEDED);
			assert!(
				std::path::Path::new(&path)
					.metadata()
					.map(|m| m.len() > 0)
					.unwrap_or(false)
			);
			quercus_task_release(id);

			// Invalid input fails closed.
			assert_eq!(
				quercus_task_export(std::ptr::null(), seq, f, fl, &params),
				0
			);
			assert_eq!(quercus_task_export(project, u64::MAX, f, fl, &params), 0);
			assert_eq!(
				quercus_task_export(project, seq, f, fl, std::ptr::null()),
				0
			);

			crate::node::quercus_project_release(project);
			let _ = std::fs::remove_file(&path);
		}
	}

	#[test]
	fn unknown_ids_fail_closed() {
		unsafe {
			assert_eq!(quercus_task_state(u64::MAX), -1);
			assert_eq!(quercus_task_progress(u64::MAX), -1.0);
			assert!(!quercus_task_wait(u64::MAX));
			assert_eq!(quercus_task_title(u64::MAX, std::ptr::null_mut(), 0), -1);
			assert!(quercus_task_take_project(u64::MAX).is_null());
			quercus_task_cancel(u64::MAX);
			quercus_task_release(u64::MAX);
			let mut buf = [0u8; 16];
			assert_eq!(quercus_task_error(u64::MAX, buf.as_mut_ptr(), 16), -1);
		}
	}
}
