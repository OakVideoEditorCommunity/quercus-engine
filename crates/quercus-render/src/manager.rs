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

//! The render manager: process-wide singleton owning the process
//! dispatcher, the ticket arena, the auto-cacher, and backend selection
//! (C++ `RenderManager`).
//!
//! The singleton lives behind a `Mutex<Option<Arc<…>>>` so `init` /
//! `shutdown` round-trips (C++ `create_instance` / `destroy_instance`),
//! and consumers share the `Arc`. `global()` returns the `Arc` (the
//! skeleton's `&'static` reference was replaced because a resettable
//! singleton cannot hand out stable references safely).

use crate::manager;
use crate::ofxhost;
use crate::pipeline;
use quercus_core::configstore;
use quercus_core::filefunctions;
use quercus_node::id;
use quercus_node::project;
use std::env;
use std::fs;
use std::path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::autocacher::PreviewAutoCacher;
use crate::error::{Error, Result};
use crate::eval;
use crate::procpool::{DispatcherConfig, ProcessDispatcher, ShmAudioRef, ShmFrameRef};
use crate::ticket::{TicketArena, TicketId};
use crate::worker::{GraphSnapshotStore, InlineDispatcher, JobDispatch};
use quercus_core::backend::BackendKind;

static DRAINING: AtomicBool = AtomicBool::new(false);
static MANAGER: Mutex<Option<Arc<RenderManager>>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
	m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The render backend the manager initializes (M15 S2).
pub enum RenderBackendChoice {
	/// In-process thread-free dispatch (**test-only** after M15 S2: the
	/// internal render thread pool was deleted by mandate; this backend
	/// runs jobs synchronously on the calling thread). Kept so manager /
	/// integration tests do not spawn quercus-worker children.
	Threads,
	/// Process-isolated quercus-worker pool (crash isolation + shm frames).
	/// The M15 S2 default.
	Processes(DispatcherConfig),
	/// The M1 thread pipeline ([`crate::pipeline::PipelineBackend`]): one
	/// render thread running the same producer the other backends run,
	/// plus the decode thread footage rendering rendezvouses with.
	/// Selected by `QUERCUS_PIPELINE=threads`; the process pool stays the
	/// default until the M4 acceptance.
	Pipeline,
}

/// The backend `QUERCUS_PIPELINE` asks for: `threads` selects the M1 thread
/// pipeline, anything else (including unset) the default process pool.
fn backend_choice_from_env() -> RenderBackendChoice {
	if env::var("QUERCUS_PIPELINE").as_deref() == Ok("threads") {
		RenderBackendChoice::Pipeline
	} else {
		RenderBackendChoice::Processes(DispatcherConfig::default())
	}
}

/// The manager. Created by `quercusrender_manager_init` (C ABI), accessed
/// internally through [`RenderManager::global`].
pub struct RenderManager {
	/// Video job dispatch (the process dispatcher, M15).
	pub dispatch: Arc<dyn JobDispatch>,
	/// Audio job dispatch (M16 S2: deliberately the inline dispatcher —
	/// playback audio renders synchronously on the submitting thread so it
	/// never queues behind worker video batches; the worker-pool audio path
	/// was the M15 S3 default, design §3.7).
	pub audio_dispatch: Arc<dyn JobDispatch>,
	/// Ticket arena.
	pub tickets: Arc<TicketArena>,
	/// Active GPU backend.
	pub backend: BackendKind,
	/// The backend the user requested (C++ `requested_backend`).
	pub requested_backend: BackendKind,
	/// Auto-cacher (None until first access; created lazily by
	/// [`RenderManager::get_cacher`]).
	pub autocacher: Mutex<Option<PreviewAutoCacher>>,
	/// Aggressive decoder GC toggle.
	aggressive_gc: AtomicBool,
	/// Graph snapshot files shared with worker processes (M16 S1).
	snapshots: GraphSnapshotStore,
	/// The snapshot path currently shipped to the worker pool (None until
	/// the app pushes one).
	current_snapshot: Mutex<Option<String>>,
	/// The (project uuid, undo revision) the current snapshot was written
	/// for (M16 S1: dedup key — revisions alone collide across projects,
	/// since every fresh project shares small revision numbers).
	current_key: Mutex<Option<(String, u64)>>,
	/// The live project the current snapshot was written from — the
	/// INLINE (test) backend's graph-mode render source. The process
	/// backend loads the snapshot file in its workers instead; this slot
	/// only exists so `render_produced_frame` can run the same
	/// [`quercus_node::traverser`] graph evaluation without forking a child.
	inline_graph: Mutex<Option<(String, std::sync::Arc<std::sync::Mutex<project::Project>>)>>,
	/// Teardown in progress (M16 S1): set first thing in
	/// [`RenderManager::shutdown`]; `set_graph_snapshot` /
	/// `clear_graph_snapshot` become no-ops afterwards so a stale push
	/// from a dying test/app cannot re-arm the worker pool mid-shutdown.
	stopping: AtomicBool,
	/// The process pool, when running the Processes backend (the resize
	/// target of [`RenderManager::set_workspace_size`]). `None` on the
	/// inline (test) backend.
	process_pool: Option<Arc<ProcessDispatcher>>,
	/// The thread pipeline, when running the Pipeline backend (`None` on
	/// the inline and process backends). Holding the `Arc` keeps the
	/// render/decode threads alive for the manager's lifetime.
	pipeline: Option<Arc<pipeline::PipelineBackend>>,
	/// The single OpenFX host client (M3), when the Pipeline backend is
	/// live: the render thread's plugin jobs go through it instead of the
	/// in-process executor (design §3.2).
	ofx_host: Option<Arc<ofxhost::OfxHost>>,
}

impl RenderManager {
	/// Initialize the process-wide manager with the backend `QUERCUS_PIPELINE`
	/// asks for — the process-isolated quercus-worker pool (M15 S2 mandate)
	/// unless the variable says `threads` (idempotent; C++ instance()
	/// semantics — only the main GUI process does this).
	pub fn init() -> Result<()> {
		Self::init_with_backend(backend_choice_from_env())
	}

	/// Initialize the process-wide manager with an explicit backend.
	/// `Threads` is the test-only inline backend (no worker threads, no
	/// child processes); `Processes` spawns the quercus-worker pool;
	/// `Pipeline` starts the M1 render/decode threads.
	pub fn init_with_backend(choice: RenderBackendChoice) -> Result<()> {
		Self::init_configured(choice, None)
	}

	/// Thread pipeline with separate OFX render jobs. The caller selects a
	/// trusted worker executable. Discovery and UI actions remain local.
	pub fn init_with_ofx_worker(worker: &path::Path) -> Result<()> {
		if !worker.is_absolute() || !worker.is_file() {
			return Err(Error::Invalid);
		}
		Self::init_configured(RenderBackendChoice::Pipeline, Some(worker.to_owned()))
	}

	fn init_configured(choice: RenderBackendChoice, worker: Option<path::PathBuf>) -> Result<()> {
		let mut guard = lock(&MANAGER);
		if guard.is_some() || DRAINING.load(Ordering::Acquire) {
			return Err(Error::State);
		}
		let backend = BackendKind::from_user_config();
		let producer: crate::ticket::Producer = Arc::new(|time, params| {
			let produce = || {
				// M16 S1 graph mode on the INLINE (test) backend: when the
				// ticket names a viewer of the snapshotted project, evaluate
				// the node graph (the same path the quercus-worker pool runs in
				// the process backend) instead of the montage shortcut — the
				// preview must show the node graph, not the decoded-only
				// montage.
				if params.viewer != 0 && !params.project.is_empty() {
					if let Some(m) = manager::RenderManager::global() {
						if let Some((uuid, project)) = m.inline_graph() {
							if uuid == params.project {
								if let Some(viewer_id) = id::NodeId::from_identity(params.viewer) {
									if let Ok(texture) = eval::render_graph_ticket(
										&project,
										viewer_id,
										time,
										params.render_size(),
										eval::interactive_intent(),
									)? {
										return Ok(crate::ticket::TicketPayload::Video(texture));
									}
								}
							}
						}
					}
				}
				eval::render_produced_frame(time, params).map(crate::ticket::TicketPayload::Video)
			};
			if !params.display_preview {
				return produce();
			}
			let (result, hdr) = eval::preview_light(produce);
			let is_pq = quercus_core::color::pipeline_working_space()
				== quercus_core::colormath::WorkingColorSpace::AcesCg
				&& (hdr || params.force_pq);
			result.map(|payload| match payload {
				crate::ticket::TicketPayload::Video(texture) => {
					crate::ticket::TicketPayload::VideoPreview { texture, is_pq }
				}
				other => other,
			})
		});
		let (dispatch, audio_dispatch, audio_fallback, process_pool, pipeline, ofx_host): (
			Arc<dyn JobDispatch>,
			Arc<dyn JobDispatch>,
			Option<Arc<dyn JobDispatch>>,
			Option<Arc<ProcessDispatcher>>,
			Option<Arc<pipeline::PipelineBackend>>,
			Option<Arc<ofxhost::OfxHost>>,
		) = match choice {
			RenderBackendChoice::Threads => {
				// Test-only inline backend: synchronous execution on the
				// calling thread, shared by video and audio.
				let inline = InlineDispatcher::sync();
				(inline.clone(), inline, None, None, None, None)
			}
			RenderBackendChoice::Processes(config) => {
				let dispatcher = ProcessDispatcher::new(config)?;
				dispatcher.start()?;
				// M16 S2: audio rendering deliberately runs INLINE on the
				// submitting (UI) thread instead of the worker pool. Video
				// batches — especially OFX plugin frames at ~100-500 ms
				// each — can occupy the workers far longer than the cpal
				// output buffer (~4 chunks, ≈100 ms) holds; an audio batch
				// parked behind them underruns and the audio goes silent
				// while the video is merely slow. Playback audio is a short
				// synchronous range pull, so inline mixing keeps audio
				// flowing no matter how stuck the video workers are
				// (design §3.7 prefers inline before S3). Trade: an
				// audio-side plugin crash now takes down the main process,
				// and the mix cost lands on the UI tick.
				let inline = InlineDispatcher::sync();
				(
					dispatcher.clone(),
					inline,
					None,
					Some(dispatcher),
					None,
					None,
				)
			}
			RenderBackendChoice::Pipeline => {
				// M1 thread pipeline: the render thread executes the same
				// producer (so graph mode included), and the decode thread
				// the producer's footage decodes rendezvous with. Audio
				// stays inline, as on the process backend.
				//
				let pipeline = pipeline::PipelineBackend::new()?;
				let host = if let Some(bin) = worker {
					let client = ofxhost::OfxHost::new(ofxhost::OfxHostConfig {
						host_bin: Some(bin),
						..Default::default()
					})?;
					client.start()?;
					Some(client)
				} else {
					None
				};
				ofxhost::install_client(host.clone());
				let inline = InlineDispatcher::sync();
				(pipeline.clone(), inline, None, None, Some(pipeline), host)
			}
		};
		let tickets = Arc::new(TicketArena::new_with_audio_fallback(
			dispatch.clone(),
			audio_dispatch.clone(),
			audio_fallback,
			producer,
		));
		*guard = Some(Arc::new(RenderManager {
			dispatch,
			audio_dispatch,
			tickets,
			backend,
			requested_backend: backend,
			autocacher: Mutex::new(None),
			aggressive_gc: AtomicBool::new(false),
			snapshots: GraphSnapshotStore::new(),
			current_snapshot: Mutex::new(None),
			current_key: Mutex::new(None),
			inline_graph: Mutex::new(None),
			stopping: AtomicBool::new(false),
			process_pool,
			pipeline,
			ofx_host,
		}));
		Ok(())
	}

	/// The inline backend's graph-mode render source: the live project the
	/// current snapshot was written for, with its uuid. `None` when there
	/// is no snapshot (or the process pool answers frames instead).
	pub fn inline_graph(
		&self,
	) -> Option<(String, std::sync::Arc<std::sync::Mutex<project::Project>>)> {
		lock(&self.inline_graph).clone()
	}

	/// The thread pipeline, when the Pipeline backend is live (its queue
	/// stats and decode service). `None` on the inline and process backends.
	pub fn pipeline_backend(&self) -> Option<Arc<pipeline::PipelineBackend>> {
		self.pipeline.clone()
	}

	/// The single OpenFX host client, when the Pipeline backend is live
	/// (tests/observability). `None` on the inline and process backends.
	pub fn ofx_host(&self) -> Option<Arc<ofxhost::OfxHost>> {
		self.ofx_host.clone()
	}

	/// Global access; `None` before init.
	pub fn global() -> Option<Arc<RenderManager>> {
		lock(&MANAGER).clone()
	}

	/// The auto-cacher, creating it on first access (C++ `get_cacher`).
	pub fn get_cacher(&self) -> MutexGuard<'_, Option<PreviewAutoCacher>> {
		let mut guard = lock(&self.autocacher);
		if guard.is_none() {
			*guard = Some(PreviewAutoCacher::new(self.tickets.clone()));
		}
		guard
	}

	/// Shut down: cancel tickets, drain both dispatch backends.
	pub fn shutdown() {
		let manager = {
			let mut slot = lock(&MANAGER);
			let current = slot.take();
			if current.is_some() {
				DRAINING.store(true, Ordering::Release);
			}
			current
		};
		if let Some(manager) = manager {
			// Mark stopping FIRST: from here on `set_graph_snapshot`,
			// `clear_graph_snapshot` and `poll` become no-ops, so a
			// concurrent app thread racing the teardown cannot re-arm the
			// dispatcher after it is drained.
			manager.stopping.store(true, Ordering::Release);
			manager.tickets.cancel_all();
			// Leave a stopped client installed until the queue drains.
			// Queued renders must never fall through to local plugin code.
			if let Some(host) = &manager.ofx_host {
				host.shutdown();
			}
			// Drain after the cancels so queued completions fire. Both
			// dispatches are idempotent.
			manager.dispatch.shutdown();
			manager.audio_dispatch.shutdown();
			crate::eval::preroll::drain();
			crate::eval::static_layers::clear();
			if manager.ofx_host.is_some() {
				ofxhost::install_client(None);
			}
			// Release the graph snapshot (the file is retained: a worker
			// may still hold the path for a late load_graph).
			if let Some(path) = lock(&manager.current_snapshot).take() {
				manager.snapshots.release(&path);
			}
			// The store directory is cleared here and only here — no worker
			// can reference a snapshot file once the dispatchers are down.
			manager.snapshots.cleanup();
			drop(manager);
			DRAINING.store(false, Ordering::Release);
		}
	}

	/// M16 S1 graph mode: snapshot the project to the worker pool. The
	/// snapshot is serialized once per (project, revision) — the undo-stack
	/// position; the key includes the project's uuid because fresh projects
	/// reuse small identity numbers and two projects at the same revision
	/// would otherwise collide on one file (the cross-project snapshot race
	/// that shipped before M16 S1). A new key rewrites the file and
	/// re-sends `load_graph` to every live worker, releasing the previous
	/// snapshot (file retained at zero refs).
	pub fn set_graph_snapshot(
		&self,
		project: &std::sync::Mutex<project::Project>,
		revision: u64,
	) -> Result<()> {
		if self.stopping.load(Ordering::Acquire) {
			return Ok(()); // teardown: no re-arm after the drain
		}
		let uuid = lock(project).uuid.clone();
		if env::var_os("QUERCUS_DEBUG_SNAPSHOT").is_some() {
			eprintln!(
				"[snapshot] set_graph_snapshot uuid {uuid} revision {revision} key {:?}",
				*lock(&self.current_key)
			);
		}
		if *lock(&self.current_key) == Some((uuid.clone(), revision)) {
			return Ok(()); // unchanged state: no rewrite, no re-send
		}
		let path = self.snapshots.acquire(project, revision)?;
		if let Some(old) = lock(&self.current_snapshot).replace(path.clone()) {
			self.snapshots.release(&old);
		}
		self.dispatch.set_graph_snapshot(Some(path));
		// Keep a live graph handle for the inline backend's graph mode
		// (the same snapshot content, in-process, no file required).
		// `project` arrives by reference (the snapshot store's lifetime);
		// quercus-app installs the Arc via [`RenderManager::set_inline_project`]
		// — the inline graph slot is only armed there, never from a
		// borrowed reference.
		*lock(&self.current_key) = Some((uuid, revision));
		Ok(())
	}

	/// Installs the live project the inline backend's graph mode renders
	/// from (quercus-app calls this on project adoption; it also arms the uuid
	/// the snapshot dedups against). The process backend ignores it.
	pub fn set_inline_project(&self, project: std::sync::Arc<std::sync::Mutex<project::Project>>) {
		let uuid = match project.lock() {
			Ok(g) => g.uuid.clone(),
			Err(p) => p.into_inner().uuid.clone(),
		};
		*lock(&self.inline_graph) = Some((uuid, project));
	}

	/// M16 S1 graph mode: force the workers to re-load the current project
	/// snapshot even when the undo-stack revision is unchanged. The
	/// color-settings dialog writes project settings directly (no undo
	/// command), so the revision-based dedup in [`set_graph_snapshot`] would
	/// never re-send the snapshot — workers would keep rendering under the
	/// colors they loaded at project-load time. The snapshot file is
	/// rewritten (see [`GraphSnapshotStore::acquire_rewrite`]) and
	/// `load_graph` re-broadcast to every live worker (the dispatcher's
	/// re-send has no dedup).
	pub fn resync_graph_snapshot(
		&self,
		project: &std::sync::Mutex<project::Project>,
		revision: u64,
	) -> Result<()> {
		if self.stopping.load(Ordering::Acquire) {
			return Ok(()); // teardown: no re-arm after the drain
		}
		let path = self.snapshots.acquire_rewrite(project, revision)?;
		if let Some(old) = lock(&self.current_snapshot).replace(path.clone()) {
			self.snapshots.release(&old);
		}
		self.dispatch.set_graph_snapshot(Some(path));
		let uuid = lock(project).uuid.clone();
		*lock(&self.current_key) = Some((uuid, revision));
		Ok(())
	}

	/// M16 S1 graph mode: drop the current snapshot (project closed). The
	/// protocol has no clear message, so alive workers keep their loaded
	/// graph; new/restarted workers no longer load it and the snapshot file
	/// is retained (removed wholesale at manager shutdown).
	pub fn clear_graph_snapshot(&self) {
		if self.stopping.load(Ordering::Acquire) {
			return;
		}
		if let Some(old) = lock(&self.current_snapshot).take() {
			self.snapshots.release(&old);
		}
		*lock(&self.current_key) = None;
		*lock(&self.inline_graph) = None;
		self.dispatch.set_graph_snapshot(None);
	}

	/// Announce the current frame size to the manager (a sequence
	/// resolution change).
	///
	/// The process dispatcher re-evaluates the GPU-vram-aware worker count for
	/// the new size and resizes the pool: 1080p can run the full CPU-bound count,
	/// 4K only a vram-bounded fraction (see
	/// [`crate::procpool::worker_count_for_size`]). No-op on backends that hold
	/// no process pool.
	///
	/// # Arguments
	///
	/// * `width` / `height` - frame size in pixels; non-positive values are
	///   clamped to 1 before the per-slot byte size is computed.
	/// * `fps` - frame rate used by the GPU-capacity estimate.
	pub fn set_workspace_size(&self, width: i32, height: i32, fps: u32) {
		let Some(pool) = &self.process_pool else {
			return;
		};
		let slots = pool.slots_per_worker();
		let slot_bytes =
			crate::procpool::slot_bytes_for(width.max(1), height.max(1), pool.slot_format());
		let target =
			crate::procpool::worker_count_for_size(slots, slot_bytes, (width, height), fps);
		pool.set_target_workers(target);
	}

	/// Pump the video backend's control plane (M15 S2): the process
	/// dispatcher delivers ticket completions from its poll loop, so the
	/// UI tick and any blocking wait must call this regularly. No-op on
	/// backends that deliver inline.
	pub fn poll(&self) {
		self.dispatch.poll();
	}

	/// Release a consumed shm frame's slot back to its worker (M15 S2
	/// zero-copy onscreen path: slot release = cache eviction). No-op on
	/// backends that hold no slots.
	pub fn release_frame(&self, frame: &ShmFrameRef) {
		self.dispatch.release_frame(frame);
	}

	/// Release a consumed shm audio frame's slot (M15 S3; see
	/// [`RenderManager::release_frame`]).
	pub fn release_audio_frame(&self, frame: &ShmAudioRef) {
		self.dispatch.release_audio_frame(frame);
	}

	/// Cancel every pending AND claimed frame of `sequence` (M15 S2
	/// preview-window invalidation); their completions fire with
	/// `Error::State`. No-op on backends that schedule no window.
	pub fn cancel_preview_sequence(&self, sequence: u64) {
		self.dispatch.cancel_preview_sequence(sequence);
	}

	/// Aggressive-GC toggle (C++ `SetAggressiveGarbageCollection`).
	///
	/// Stores `on` in an atomic flag read by `aggressive_gc`. The port is a plain
	/// boolean, unlike the C++ counter that allows nested enable/disable pairs: a
	/// disable here always clears it. Note that no in-tree render path consults
	/// the flag yet; it exists for ABI/feature parity and tests.
	///
	/// # Arguments
	///
	/// * `on` - the new toggle value; no allocation or GC happens in this call.
	pub fn set_aggressive_gc(&self, on: bool) {
		self.aggressive_gc.store(on, Ordering::Release);
	}

	/// The aggressive-GC toggle.
	///
	/// Returns the flag last stored by `set_aggressive_gc` (`false` at manager
	/// creation). Reading it does not trigger a collection pass.
	pub fn aggressive_gc(&self) -> bool {
		self.aggressive_gc.load(Ordering::Acquire)
	}

	/// Submit a video ticket through the manager's arena (used by the
	/// auto-cacher and the FFI request path).
	///
	/// Allocates a fresh [`TicketId`], posts the render job to the active
	/// backend and arranges exactly-once completion: `done` fires with the
	/// rendered frame on success, and with `Error::State` when the ticket is
	/// cancelled, the pool shuts down, or the backend is already gone. The
	/// callback runs on the ticket delivery thread, so it must not block.
	///
	/// # Arguments
	///
	/// * `params` - the frame request (viewer node, time, size, format, cache
	///   keys).
	/// * `done` - `FnOnce` completion; consumed when the ticket finishes.
	///
	/// # Returns
	///
	/// The id of the submitted ticket, usable for cancellation/matching.
	pub fn submit_video(
		&self,
		params: crate::ticket::VideoTicketParams,
		done: crate::ticket::Completion,
	) -> TicketId {
		self.tickets.submit_video(params, done)
	}
}

/// Config key naming the disk-cache directory override (read by
/// [`quercus_core::filefunctions::default_disk_cache_path`]).
const DISK_CACHE_PATH_KEY: &str = "DiskCachePath";

/// Config key holding the disk-cache byte budget (`0` = unlimited).
const DISK_CACHE_MAX_BYTES_KEY: &str = "DiskCacheMaxBytes";

/// Minimum wall-clock gap between debounced quota sweeps (see
/// [`enforce_disk_cache_quota`]).
const DISK_CACHE_PRUNE_INTERVAL: Duration = Duration::from_secs(2);

/// A quota sweep is also forced every this many cache writes, so a burst of
/// frame writes cannot outrun the budget by more than this many files.
const DISK_CACHE_PRUNE_WRITES: u64 = 64;

/// Writes observed since the last quota sweep (debounce bookkeeping).
static DISK_CACHE_WRITES: AtomicU64 = AtomicU64::new(0);

/// When the last quota sweep started (`None` = no sweep yet); guarded by a
/// mutex only for the read/update, never held across the directory walk.
static DISK_CACHE_LAST_PRUNE: Mutex<Option<Instant>> = Mutex::new(None);

/// The default disk cache directory (C++ `DiskManager::
/// get_default_disk_cache_path`); shared with quercusnode via quercus_core
/// (single-lib unification).
pub fn disk_cache_path() -> String {
	filefunctions::default_disk_cache_path()
}

/// The configured disk-cache byte budget (`DiskCacheMaxBytes`).
///
/// `0` (the default) means unlimited; negative values are treated as `0`.
/// The value is parsed from the config store's textual form because the key
/// is not registered in `ConfigStore::set_defaults`, so a value loaded from
/// `config.toml` arrives as a string.
pub fn disk_cache_max_bytes() -> i64 {
	let raw = configstore::ConfigStore::instance()
		.get(None, DISK_CACHE_MAX_BYTES_KEY)
		.unwrap_or_default();
	raw.trim().parse::<i64>().unwrap_or(0).max(0)
}

/// Set the disk-cache byte budget (`0` = unlimited; negative clamps to `0`)
/// and immediately enforce it by pruning the default disk cache directory.
///
/// The value is written to the in-memory config store only; persisting it is
/// the job of the existing config-save path (`ConfigStore::save`). Also
/// resets the [`enforce_disk_cache_quota`] debounce so a lowered budget
/// applies on the next enforcement step.
pub fn set_disk_cache_max_bytes(max: i64) -> Result<()> {
	let max = max.max(0);
	configstore::ConfigStore::instance().set_int64(None, DISK_CACHE_MAX_BYTES_KEY, max);
	// A newly applied budget must not wait for the debounce window.
	reset_quota_debounce();
	if max > 0 {
		prune_disk_cache_to(max)?;
	}
	Ok(())
}

/// Point the disk cache at `path` (`DiskCachePath`), creating the directory
/// when missing.
///
/// `path` must be non-empty and absolute; surrounding whitespace is trimmed.
/// Only the config key changes: **existing sessions keep their already
/// resolved paths** — [`crate::cache::PlaybackCache`] copies `disk_dir` at
/// construction, so caches created before this call keep writing to the old
/// location until they are recreated.
///
/// Like [`set_disk_cache_max_bytes`], the value is only written to the
/// in-memory config store; the config-save path persists it.
pub fn set_disk_cache_path(path: &str) -> Result<()> {
	let path = path.trim();
	if path.is_empty() {
		return Err(Error::Invalid);
	}
	let root = path::Path::new(path);
	if !root.is_absolute() {
		return Err(Error::Failed(format!(
			"disk cache path must be absolute: {path}"
		)));
	}
	fs::create_dir_all(root)
		.map_err(|e| Error::Failed(format!("create disk cache dir {path}: {e}")))?;
	configstore::ConfigStore::instance().set(None, DISK_CACHE_PATH_KEY, path);
	Ok(())
}

/// Bytes consumed by the default disk cache folder (direct filesystem
/// scan; the C++ DiskManager index is replaced by the folder walk).
pub fn disk_cache_size() -> Result<i64> {
	let path = disk_cache_path();
	let root = path::Path::new(&path);
	if !root.exists() {
		return Ok(0);
	}
	let mut total: i64 = 0;
	for entry in walk(root) {
		total = total.saturating_add(entry.metadata().map(|m| m.len() as i64).unwrap_or(0));
	}
	Ok(total)
}

/// Clear the default disk cache folder (C++ `DiskManager::
/// clear_disk_cache`).
pub fn disk_cache_clear() -> Result<()> {
	let path = disk_cache_path();
	let root = path::Path::new(&path);
	if root.exists() {
		fs::remove_dir_all(root).map_err(|e| Error::Failed(format!("clear disk cache: {e}")))?;
	}
	fs::create_dir_all(root).map_err(|e| Error::Failed(format!("recreate disk cache: {e}")))?;
	Ok(())
}

/// Prune the default disk cache directory down to `max_bytes`, deleting the
/// oldest files (by mtime) first; returns the bytes freed.
///
/// `max_bytes <= 0` disables pruning and returns `0`. Missing directories are
/// a no-op. See [`prune_dir`] for the eviction rules.
pub fn prune_disk_cache_to(max_bytes: i64) -> Result<i64> {
	prune_dir(path::Path::new(&disk_cache_path()), max_bytes)
}

/// Enforce the configured disk-cache quota after a cache write.
///
/// No-op when [`disk_cache_max_bytes`] is `0`. The directory walk is
/// debounced so per-frame writes do not rescan the cache tree every time: a
/// sweep runs at most once every [`DISK_CACHE_PRUNE_INTERVAL`] (2 s), or
/// immediately every [`DISK_CACHE_PRUNE_WRITES`] (64) writes, so a burst of
/// frames may overshoot the budget by at most that many files.
///
/// Best-effort: failures are ignored (the next sweep retries) and only the
/// filesystem plus config are touched — no cache lock is taken, so callers
/// may invoke this while holding one without deadlock risk.
pub fn enforce_disk_cache_quota() {
	let max = disk_cache_max_bytes();
	if max <= 0 {
		return;
	}
	let writes = DISK_CACHE_WRITES
		.fetch_add(1, Ordering::AcqRel)
		.wrapping_add(1);
	{
		let mut last = lock(&DISK_CACHE_LAST_PRUNE);
		let now = Instant::now();
		let due = match *last {
			None => true,
			Some(at) => now.saturating_duration_since(at) >= DISK_CACHE_PRUNE_INTERVAL,
		};
		if !due && writes % DISK_CACHE_PRUNE_WRITES != 0 {
			return;
		}
		// Stamp before the walk and drop the lock: the sweep must not hold
		// the debounce mutex, and stamping first keeps concurrent writers
		// from all starting a sweep.
		*last = Some(now);
	}
	let _ = prune_disk_cache_to(max);
}

/// Reset the [`enforce_disk_cache_quota`] debounce (used after the budget is
/// changed so it takes effect immediately).
fn reset_quota_debounce() {
	DISK_CACHE_WRITES.store(0, Ordering::Release);
	*lock(&DISK_CACHE_LAST_PRUNE) = None;
}

/// Prune `dir` down to `max_bytes`, deleting the oldest files (by mtime)
/// first; returns the bytes freed.
///
/// `max_bytes <= 0` disables pruning and returns `0`; a missing directory is
/// a no-op. Only files are deleted — directories are never removed and files
/// whose metadata cannot be read (or that cannot be deleted) are skipped and
/// left in place. A file with an unreadable mtime is treated as oldest. The
/// newest file is always kept even when it alone exceeds the budget, so the
/// function can return with the directory still over `max_bytes`.
fn prune_dir(dir: &path::Path, max_bytes: i64) -> Result<i64> {
	if max_bytes <= 0 || !dir.exists() {
		return Ok(0);
	}

	// (mtime, path, size), oldest first. `walk` returns directory order,
	// which is filesystem-dependent, so sort explicitly before evicting.
	let mut entries: Vec<(std::time::SystemTime, path::PathBuf, i64)> = Vec::new();
	let mut total: i64 = 0;
	for path in walk(dir) {
		let meta = match fs::metadata(&path) {
			Ok(m) => m,
			Err(_) => continue, // unstattable: never delete blind
		};
		if !meta.is_file() {
			continue;
		}
		let size = meta.len().min(i64::MAX as u64) as i64;
		let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
		total = total.saturating_add(size);
		entries.push((mtime, path, size));
	}
	if total <= max_bytes {
		return Ok(0);
	}
	entries.sort_by_key(|(mtime, _, _)| *mtime);

	// Keep the newest entry unconditionally: `entries` is non-empty here
	// (total > max_bytes >= 0), so `take(len - 1)` leaves at least one file.
	let mut remaining = total;
	let mut freed: i64 = 0;
	for (_, path, size) in entries.iter().take(entries.len() - 1) {
		if remaining <= max_bytes {
			break;
		}
		if fs::remove_file(path).is_err() {
			continue; // in use / permission denied: leave it for next time
		}
		freed = freed.saturating_add(*size);
		remaining = remaining.saturating_sub(*size);
	}
	Ok(freed)
}

/// Recursively walk a directory (files only).
///
/// Yields every non-directory entry under `dir`, in filesystem order (not
/// sorted), depth-first. Read errors are swallowed: an unreadable or missing
/// directory contributes nothing, and an entry whose metadata cannot be read
/// is returned as a file. Used by the disk-cache size/clear paths, which
/// filter the result by extension.
///
/// # Arguments
///
/// * `dir` - root directory; symlinked directories are followed because the
///   directory test uses `Path::is_dir` (as are symlinked files).
fn walk(dir: &path::Path) -> Vec<path::PathBuf> {
	let mut out = Vec::new();
	if let Ok(rd) = fs::read_dir(dir) {
		for entry in rd.flatten() {
			let path = entry.path();
			if path.is_dir() {
				out.extend(walk(&path));
			} else {
				out.push(path);
			}
		}
	}
	out
}

#[cfg(test)]
mod tests;
