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

//! The single OpenFX host client (M3, design §3.2).
//!
//! One `quercus-worker --ofx-host` child process hosts every OFX plugin
//! instance; the render eval thread submits [`JobSpec::Plugin`] jobs to it
//! over the NDJSON control plane and the shm frame-slot data plane:
//!
//! - Input textures are read back to CPU and written into the host's
//!   **input pool** (the explicit CPU boundary of the plugin path);
//!   the host renders and publishes its output frame into the **output
//!   pool**, which this client copies out and re-uploads into the
//!   evaluator's texture value.
//! - `plugin_progress` lines from the host are forwarded to the
//!   process-wide progress callback (`procpool::set_plugin_progress_cb`);
//!   `plugin_cancel` is sent on [`OfxHost::cancel`].
//! - A dying host (EOF on stdout) fails the in-flight submit, which
//!   respawns the host and **re-posts the same job**; after
//!   [`OfxHostConfig::max_failures`] consecutive crashes the client stays
//!   permanently dead and the evaluator falls back to a purple frame.
//!
//! The client is single-slot by design (design §3.2): submissions are
//! synchronous, one job in flight, because the evaluator itself is
//! synchronous. The process-wide client is installed by the render
//! manager when the thread pipeline is selected ([`install_client`]);
//! with no client installed the evaluator keeps using the in-process
//! quercusplugin executor.

use quercus_core::miscutils;
use std::collections::HashMap;
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::ptr;
use std::result;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;

use quercus_core::frame::VideoParamsPod;
use quercus_core::texture::{Frame, Texture};
use quercus_core::PixelFormat;

use crate::error::{Error, Result};
use crate::eval::JobSpec;
use crate::ipc::{
	plugin_cancel_json, plugin_purge_caches_json, write_message, HandshakeMsg, OfxInputRef,
	OfxJobMsg, OfxResultMsg, PluginProgressMsg, WireEffectAnimation, WireEffectParam,
	WireNodeValue, TYPE_ERROR, TYPE_OFX_RESULT, TYPE_PLUGIN_PROGRESS, TYPE_SHUTDOWN,
};
use crate::procpool::{plugin_progress_cb, ShmRegionView};

/// Slots per direction (input/output pools). Two slots per direction is
/// the floor; the client restarts the host with a bigger pool when a job
/// needs more (plugins with many clip inputs), so the idle cost stays
/// small.
pub const HOST_SLOTS: u32 = 2;

/// Initial per-slot capacity. Plugin frames are render-size F32; a 1080p
/// frame is ~32 MiB, and the pool grows (with a host restart) when a job
/// needs more. Small enough that an idle host costs little memory.
pub const HOST_SLOT_BYTES: usize = 8 * 1024 * 1024;

/// Consecutive crash budget before the client is permanently dead
/// (acceptance: three consecutive crashes fall back to purple frames).
pub const HOST_MAX_FAILURES: u32 = 3;

/// Configuration for [`OfxHost`].
#[derive(Clone, Debug)]
pub struct OfxHostConfig {
	/// Host executable; `None` resolves `QUERCUS_WORKER_BIN` / the
	/// `quercus-worker` binary next to the current executable.
	pub host_bin: Option<PathBuf>,
	/// Slots per direction.
	pub slots: u32,
	/// Initial per-slot capacity in bytes.
	pub slot_bytes: usize,
	/// Consecutive crash budget (a successful job resets it).
	pub max_failures: u32,
	/// Extra host argv (test crash hooks).
	pub host_args: Vec<String>,
	/// Extra host environment (test plugin discovery).
	pub env: Vec<(String, String)>,
}

impl Default for OfxHostConfig {
	fn default() -> Self {
		Self {
			host_bin: None,
			slots: HOST_SLOTS,
			slot_bytes: HOST_SLOT_BYTES,
			max_failures: HOST_MAX_FAILURES,
			host_args: Vec::new(),
			env: Vec::new(),
		}
	}
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
	m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why a submit did not produce a frame: the host died (retryable) or it
/// reported a render failure (not a crash).
enum SubmitError {
	/// EOF/pipe error: the host is gone and the job can be re-posted.
	Died(String),
	/// A real plugin/render failure (the evaluator falls back).
	Failed(String),
}

struct HostInner {
	child: Option<Child>,
	stdin: Option<ChildStdin>,
	input: Option<Arc<ShmRegionView>>,
	output: Option<Arc<ShmRegionView>>,
	/// Current per-slot capacity (grows on demand).
	slot_bytes: usize,
	/// Input slots. Output capacity stays fixed across temporal requests.
	slots: u32,
	generation: u64,
	consecutive_failures: u32,
	permanently_dead: bool,
	reader: Option<JoinHandle<()>>,
	/// Total host respawns (tests/observability).
	restarts: u64,
}

/// Inclusive frame ranges requested per input clip.
pub type FrameRequests = Vec<(String, Vec<(f64, f64)>)>;
enum HostReply {
	Rendered(Frame),
	Planned(FrameRequests),
}

struct WaitState {
	results: HashMap<u64, result::Result<HostReply, String>>,
	dead: bool,
}

/// The single-host client.
pub struct OfxHost {
	config: OfxHostConfig,
	inner: Mutex<HostInner>,
	wait: Arc<(Mutex<WaitState>, Condvar)>,
	next_job: AtomicU64,
	/// Serializes submissions: the one-job-in-flight contract is enforced
	/// here, not left to the render thread being the only caller (a
	/// concurrent second submit would interleave input-pool writes).
	submit_lock: Mutex<()>,
}

/// Own CPU snapshots or retain the GPU lease through the last retry.
/// Only single-input jobs can defer a fallible read until slot acquisition:
/// a failed read must never strand earlier inputs in the ready ring.
struct HostJobFrames {
	direct: Option<(String, Texture)>,
	type_id: String,
	instance_key: u64,
	time: f64,
	effect_input_id: String,
	inputs: Vec<(String, Option<f64>, Arc<Frame>)>,
	metadata: crate::eval::ClipMetadata,
	project: crate::eval::ProjectMetadata,
	/// The main source frame (sent separately from the named inputs; the
	/// evaluator's `src` may not correspond to any named clip).
	src: Option<Arc<Frame>>,
	values: Vec<WireEffectParam>,
	animations: Vec<WireEffectAnimation>,
}

impl HostJobFrames {
	fn max_bytes(&self) -> usize {
		let output_size = if self.input_slots() == 0 {
			Some(self.project.generator_size())
		} else {
			self.project.render_size
		};
		self.inputs
			.iter()
			.map(|(_, _, f)| f.data.len())
			.chain(self.src.iter().map(|f| f.data.len()))
			.chain(self.direct.iter().map(|(_, t)| texture_bytes(t)))
			.chain(output_size.map(|(w, h)| {
				(w.max(0) as usize)
					.saturating_mul(h.max(0) as usize)
					.saturating_mul(16)
			}))
			.max()
			.unwrap_or(0)
	}

	/// Input-pool slots the job needs (named clips + the source).
	fn input_slots(&self) -> u32 {
		self.inputs.len() as u32 + u32::from(self.src.is_some()) + u32::from(self.direct.is_some())
	}
}

/// Bound the combined pixel payload before staging temporal textures or
/// reserving shared memory. The OS can impose a smaller mapping quota.
pub(crate) const MAX_POOL_BYTES: u64 = 4 * 1024 * 1024 * 1024;

fn pool_layout(config: &OfxHostConfig, inputs: u32, bytes: usize) -> Result<(u32, usize)> {
	let outputs = config.slots.max(1);
	let slots = inputs.max(outputs);
	let stride = bytes
		.max(config.slot_bytes)
		.max(1)
		.checked_next_multiple_of(4096)
		.ok_or(Error::NoMem)?;
	let total = (slots as u64 + outputs as u64)
		.checked_mul(stride as u64)
		.ok_or(Error::NoMem)?;
	// Reserve address space for both rings and metadata on 32-bit hosts.
	if total > MAX_POOL_BYTES
		|| total > isize::MAX as u64
		|| !crate::ipc::FrameSlotPool::fits_mapping(slots, stride)
		|| !crate::ipc::FrameSlotPool::fits_mapping(outputs, stride)
	{
		return Err(Error::NoMem);
	}
	Ok((slots, stride))
}

// Budget the memo, submitted job, host readback, shared slot, worker input,
// render job and clip snapshot together. CPU Texture::clone copies pixels.
pub(crate) const TEMPORAL_COPIES: u64 = 7;

/// Preflight the complete request before evaluating any neighbor. In-process
/// jobs also retain the source textures until the plugin finishes rendering.
pub(crate) fn check_temporal_capacity(
	src: &Texture,
	inputs: &[(String, Texture)],
	extra: usize,
) -> Result<()> {
	if extra == 0 {
		return Ok(());
	}
	let count = inputs
		.len()
		.checked_add(extra)
		.and_then(|n| n.checked_add(usize::from(!src.is_dummy())))
		.and_then(|n| u32::try_from(n).ok())
		.ok_or(Error::NoMem)?;
	let bytes = inputs
		.iter()
		.map(|(_, t)| t)
		.chain(std::iter::once(src))
		.map(texture_bytes)
		.max()
		.unwrap_or(0);
	if let Some(host) = client() {
		pool_layout(&host.config, count, bytes)?;
	}
	if (count as u64)
		.saturating_mul(bytes as u64)
		.saturating_mul(TEMPORAL_COPIES)
		> MAX_POOL_BYTES
	{
		return Err(Error::NoMem);
	}
	Ok(())
}

pub(crate) fn texture_bytes(texture: &Texture) -> usize {
	let (w, h) = texture.size();
	(w.max(0) as usize)
		.saturating_mul(h.max(0) as usize)
		.saturating_mul(16)
}

/// The OFX process boundary transports only tightly packed F32 RGBA.
/// Validate both producer and consumer metadata before touching slot data.
#[doc(hidden)]
pub fn ofx_f32_rgba_layout(
	width: i32,
	height: i32,
	format: i32,
	channels: i32,
	linesize: i32,
	data_size: i32,
) -> result::Result<usize, &'static str> {
	if format != PixelFormat::F32 as i32 || channels != 4 {
		return Err("expected F32 RGBA");
	}
	if width <= 0 || height <= 0 {
		return Err("width and height must be positive");
	}
	let expected_stride = (width as usize)
		.checked_mul(16)
		.ok_or("frame stride overflow")?;
	if linesize <= 0 || linesize as usize != expected_stride {
		return Err("stride is not tightly packed F32 RGBA");
	}
	let expected_len = expected_stride
		.checked_mul(height as usize)
		.ok_or("frame length overflow")?;
	if data_size < 0 || data_size as usize != expected_len {
		return Err("payload length does not match the frame geometry");
	}
	Ok(expected_len)
}

/// Reject graph frames which would be reinterpreted by the OFX worker.
#[doc(hidden)]
pub fn validate_ofx_frame(frame: &Frame) -> result::Result<usize, String> {
	let linesize = i32::try_from(frame.linesize_bytes())
		.map_err(|_| "invalid OFX frame: stride exceeds the metadata range".to_string())?;
	let data_size = i32::try_from(frame.data.len())
		.map_err(|_| "invalid OFX frame: payload exceeds the metadata range".to_string())?;
	ofx_f32_rgba_layout(
		frame.width,
		frame.height,
		frame.format as i32,
		frame.channels,
		linesize,
		data_size,
	)
	.map_err(|err| format!("invalid OFX frame: {err}"))
}

fn read_ofx_frame(texture: &Texture) -> Result<Arc<Frame>> {
	if texture.format() != PixelFormat::F32 {
		return Err(Error::Failed("OFX input must be F32".into()));
	}
	if let Texture::Gpu {ctx, token, ..} = texture {
		if let Some(gpu) = ctx.as_any().and_then(|any| any.downcast_ref::<quercus_core::backend::GpuContext>()) {
			if !gpu.is_working_texture(*token) {
				return Err(Error::Failed("OFX input must use RGBA32F storage".into()));
			}
		}
	}
	let frame = match texture {
		Texture::Cpu(frame) => Arc::clone(frame),
		other => Arc::new(other.to_frame()?),
	};
	validate_ofx_frame(&frame).map_err(Error::Failed)?;
	Ok(frame)
}

// A spawned child must be reaped even if stdio setup, handshake or
// reader thread creation fails before HostInner takes ownership.
struct StartingChild(Option<Child>);
impl Drop for StartingChild {
	fn drop(&mut self) {
		if let Some(child) = self.0.as_mut() {
			let _ = child.kill();
			let _ = child.wait();
		}
	}
}

impl OfxHost {
	/// A client for `config`; the host process starts lazily on the first
	/// submit (or via [`OfxHost::start`]).
	pub fn new(config: OfxHostConfig) -> Result<Arc<Self>> {
		pool_layout(&config, 1, 0)?;
		Ok(Arc::new(Self {
			config,
			inner: Mutex::new(HostInner {
				child: None,
				stdin: None,
				input: None,
				output: None,
				slot_bytes: 0,
				slots: 0,
				generation: 0,
				consecutive_failures: 0,
				permanently_dead: false,
				reader: None,
				restarts: 0,
			}),
			wait: Arc::new((
				Mutex::new(WaitState {
					results: HashMap::new(),
					dead: false,
				}),
				Condvar::new(),
			)),
			next_job: AtomicU64::new(1),
			submit_lock: Mutex::new(()),
		}))
	}

	/// Start (or restart) the host now instead of on the first submit.
	pub fn start(&self) -> Result<()> {
		let mut inner = lock(&self.inner);
		Self::ensure_started(&mut inner, &self.config, &self.wait)
	}

	/// True once the crash budget is exhausted.
	pub fn is_permanently_dead(&self) -> bool {
		lock(&self.inner).permanently_dead
	}

	/// Consecutive crashes since the last successful job.
	pub fn failures(&self) -> u32 {
		lock(&self.inner).consecutive_failures
	}

	/// Total host respawns (tests).
	pub fn restarts(&self) -> u64 {
		lock(&self.inner).restarts
	}

	/// Whether a host process is currently running.
	pub fn is_running(&self) -> bool {
		lock(&self.inner).child.is_some()
	}

	/// Submit one plugin job for `spec` (the evaluator's
	/// [`JobSpec::Plugin`]) against `src`, returning the rendered frame.
	/// Transparently re-posts the job across host crashes until the
	/// crash budget is exhausted.
	pub fn submit(&self, spec: &JobSpec, src: &Texture) -> Result<Frame> {
		match self.request(spec, src, false)? {
			HostReply::Rendered(frame) => Ok(frame),
			_ => Err(Error::Invalid),
		}
	}

	/// Query the isolated instance without loading its plug-in in the parent.
	pub fn plan(&self, spec: &JobSpec, src: &Texture) -> Result<FrameRequests> {
		match self.request(spec, src, true)? {
			HostReply::Planned(ranges) => Ok(ranges),
			_ => Err(Error::Invalid),
		}
	}

	fn request(&self, spec: &JobSpec, src: &Texture, plan: bool) -> Result<HostReply> {
		let _submit = lock(&self.submit_lock);
		let frames = Self::read_job_frames(&self.config, spec, src)?;
		let job = self.next_job.fetch_add(1, Ordering::Relaxed);
		loop {
			match self.attempt(job, &frames, plan) {
				Ok(frame) => {
					lock(&self.inner).consecutive_failures = 0;
					return Ok(frame);
				}
				Err(SubmitError::Failed(err)) => return Err(Error::Failed(err)),
				Err(SubmitError::Died(why)) => {
					let mut inner = lock(&self.inner);
					// Reap immediately: the crash budget may be exhausted
					// here, and a dead child must not linger (is_running
					// stays truthful) until shutdown.
					Self::reap(&mut inner);
					inner.consecutive_failures += 1;
					if inner.consecutive_failures >= self.config.max_failures {
						inner.permanently_dead = true;
						return Err(Error::Failed(format!(
							"OFX host crashed {} times in a row ({why}); giving up",
							inner.consecutive_failures
						)));
					}
					lock(&self.wait.0).dead = false;
					// Loop: ensure_started spawns a fresh host and the job
					// is sent again unchanged.
				}
			}
		}
	}

	/// Send `plugin_cancel` to the host (sticky flag; the host's progress
	/// reporter then answers false at the plugin's next progressUpdate).
	pub fn cancel(&self) {
		let mut inner = lock(&self.inner);
		if let Some(stdin) = inner.stdin.as_mut() {
			let _ = write_message(stdin, &plugin_cancel_json());
			let _ = stdin.flush();
		}
	}

	/// Ask the isolated host to purge every live instance's caches. This is a
	/// best-effort control message and deliberately does not start an idle host.
	pub fn purge_caches(&self) {
		let mut inner = lock(&self.inner);
		if let Some(stdin) = inner.stdin.as_mut() {
			let _ = write_message(stdin, &plugin_purge_caches_json());
			let _ = stdin.flush();
		}
	}

	/// Stop the host (idempotent). The client is permanently dead
	/// afterwards, mirroring the evaluation fallback.
	pub fn shutdown(&self) {
		let mut inner = lock(&self.inner);
		if let Some(stdin) = inner.stdin.as_mut() {
			let _ = write_message(stdin, &serde_json::json!({ "type": TYPE_SHUTDOWN }));
			let _ = stdin.flush();
		}
		// Give the worker a bounded grace period to run DestroyInstance/Unload.
		// The previous immediate reap could kill it before it even read the
		// shutdown message. A wedged plug-in still falls back to forced kill.
		if let Some(child) = inner.child.as_mut() {
			let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
			loop {
				match child.try_wait() {
					Ok(Some(_)) | Err(_) => break,
					Ok(None) if std::time::Instant::now() < deadline => {
						std::thread::sleep(std::time::Duration::from_millis(10));
					}
					Ok(None) => break,
				}
			}
		}
		Self::reap(&mut inner);
		inner.permanently_dead = true;
	}

	/// Runs one submit attempt: ensures a live host, writes the inputs, sends
	/// the job and waits for its result (or the host's death).
	///
	/// `job` is the caller-assigned id used to match the result, and `frames`
	/// carries the converted core texture frames and wire param values. The
	/// pools grow to fit the job (the host is reaped first when the job
	/// outgrows them), then the call blocks on the `wait` condvar until `job`'s
	/// result arrives or the host is flagged dead.
	///
	/// # Errors
	///
	/// [`SubmitError::Failed`] for a permanently dead host, an unwritable input
	/// or a failed result; [`SubmitError::Died`] when no host/pool/stdin is
	/// available, the stdin write fails, or the host exits while waiting.
	fn attempt(
		&self,
		job: u64,
		frames: &HostJobFrames,
		plan: bool,
	) -> result::Result<HostReply, SubmitError> {
		let mut inner = lock(&self.inner);
		if inner.permanently_dead {
			return Err(SubmitError::Failed(
				"OFX host is permanently dead".to_string(),
			));
		}
		// Size the pools before the first spawn (and restart the host when
		// a job outgrows them; no in-flight job exists — submits are
		// synchronous).
		let (slots, bytes) = pool_layout(&self.config, frames.input_slots(), frames.max_bytes())
			.map_err(|_| SubmitError::Failed("OFX shared memory request too large".into()))?;
		if bytes > inner.slot_bytes || slots > inner.slots {
			if inner.child.is_some() {
				Self::reap(&mut inner);
			}
			inner.slot_bytes = bytes;
			inner.slots = slots;
		}
		if let Err(err) = Self::ensure_started(&mut inner, &self.config, &self.wait) {
			if matches!(err, Error::NoMem) {
				// Retry the next job at its own size, without consuming a crash.
				inner.slot_bytes = 0;
				inner.slots = 0;
				return Err(SubmitError::Failed(
					"cannot reserve OFX shared memory".into(),
				));
			}
			return Err(SubmitError::Died(err.to_string()));
		}
		let input = inner
			.input
			.clone()
			.ok_or_else(|| SubmitError::Died("OFX host has no input pool".to_string()))?;
		let stdin = inner
			.stdin
			.as_mut()
			.ok_or_else(|| SubmitError::Died("OFX host has no stdin".to_string()))?;

		let mut inputs = Vec::with_capacity(frames.input_slots() as usize);
		if let Some((name, texture)) = &frames.direct {
			let slot = write_gpu_input(&input, texture).map_err(SubmitError::Failed)?;
			inputs.push(OfxInputRef {
				name: name.clone(),
				slot,
				time: None,
			});
		}
		for (name, time, frame) in &frames.inputs {
			let slot = match write_input_frame(&input, frame) {
				Ok(slot) => slot,
				Err(err) => return Err(SubmitError::Failed(err)),
			};
			inputs.push(OfxInputRef {
				name: name.clone(),
				slot,
				time: *time,
			});
		}
		let src_slot = match &frames.src {
			Some(frame) => match write_input_frame(&input, frame) {
				Ok(slot) => Some(slot),
				Err(err) => return Err(SubmitError::Failed(err)),
			},
			None => None,
		};
		let msg = OfxJobMsg {
			job,
			type_id: frames.type_id.clone(),
			instance_key: frames.instance_key,
			time: frames.time,
			effect_input_id: frames.effect_input_id.clone(),
			inputs,
			metadata: frames.metadata.clone(),
			values: frames.values.clone(),
			animations: frames.animations.clone(),
			project: frames.project,
			src_slot,
		};
		let mut request = msg.to_json();
		if plan {
			request["plan_only"] = true.into();
		}
		if let Err(err) = write_message(stdin, &request).and_then(|_| stdin.flush()) {
			return Err(SubmitError::Died(format!("OFX host stdin: {err}")));
		}
		drop(inner);

		let (wait_lock, cv) = &*self.wait;
		let mut wait = lock(wait_lock);
		loop {
			if let Some(result) = wait.results.remove(&job) {
				return result.map_err(SubmitError::Failed);
			}
			if wait.dead {
				return Err(SubmitError::Died("OFX host exited".to_string()));
			}
			wait = cv.wait(wait).unwrap_or_else(|e| e.into_inner());
		}
	}

	/// Read the job's textures back to CPU frames once (the explicit OFX
	/// boundary) and convert the scalar params to their wire form. The
	/// `src` frame is kept separate: plugin jobs may name no clip for it
	/// (montage) or the evaluator's `src` may be a clone the host cannot
	/// re-identify by pointer.
	fn read_job_frames(
		config: &OfxHostConfig,
		spec: &JobSpec,
		src: &Texture,
	) -> Result<HostJobFrames> {
		let JobSpec::Plugin {
			instance,
			type_id,
			time,
			effect_input_id,
			inputs,
			temporal_inputs,
			metadata,
			values,
			animations,
			project,
			..
		} = spec
		else {
			return Err(Error::Invalid);
		};
		// Reject oversized batches before duplicating the textures in CPU frames.
		let count = inputs
			.len()
			.checked_add(temporal_inputs.len())
			.and_then(|n| n.checked_add(usize::from(!src.is_dummy())))
			.and_then(|n| u32::try_from(n).ok())
			.ok_or(Error::NoMem)?;
		let bytes = inputs
			.iter()
			.map(|(_, t)| t)
			.chain(temporal_inputs.iter().map(|(_, _, t)| t))
			.chain(std::iter::once(src))
			.map(texture_bytes)
			.max()
			.unwrap_or(0);
		pool_layout(config, count, bytes)?;
		let direct = match inputs.as_slice() {
			[(name, texture)] if count == 1 && direct_gpu(texture).is_some() => {
				Some((name.clone(), texture.clone()))
			}
			_ => None,
		};
		let frames = inputs
			.iter()
			.filter(|_| direct.is_none())
			.map(|(name, texture)| (name, None, texture))
			.chain(
				temporal_inputs
					.iter()
					.map(|(name, time, texture)| (name, Some(*time), texture)),
			)
			.map(|(name, time, texture)| Ok((name.clone(), time, read_ofx_frame(texture)?)))
			.collect::<Result<Vec<_>>>()?;
		// A dummy source mirrors the in-process executor's rejection (the
		// host receives no src and fails the job the same way).
		let src = if src.is_dummy() {
			None
		} else {
			Some(read_ofx_frame(src)?)
		};
		let values = values
			.iter()
			.filter_map(|(input, value)| {
				WireNodeValue::from_node_value(value).map(|value| WireEffectParam {
					input: input.clone(),
					value,
				})
			})
			.collect();
		let animations = animations
			.iter()
			.map(|(input, track)| WireEffectAnimation::from_track(input, track))
			.collect();
		Ok(HostJobFrames {
			direct,
			type_id: type_id.clone(),
			instance_key: *instance,
			time: *time,
			effect_input_id: effect_input_id.clone().unwrap_or_default(),
			project: *project,
			inputs: frames,
			metadata: metadata.clone(),
			src,
			values,
			animations,
		})
	}

	/// Creates the shared pools and spawns the host process; no-op when it is
	/// already up.
	///
	/// `inner` holds the generation counter, slot sizing and process handles;
	/// `config` supplies default slot counts, the host binary/args/env and
	/// generation limits; `wait` is the condvar state handed to the stdout
	/// reader. The generation is bumped and embedded in the shared-memory keys,
	/// then the handshake is written and the reader thread is started.
	///
	/// # Errors
	///
	/// Returns an error when the host is permanently dead, shared memory cannot
	/// be created, the worker binary cannot be resolved/spawned, stdio is not
	/// piped, or the handshake write fails.
	fn ensure_started(
		inner: &mut HostInner,
		config: &OfxHostConfig,
		wait: &Arc<(Mutex<WaitState>, Condvar)>,
	) -> Result<()> {
		if inner.permanently_dead {
			return Err(Error::Failed("OFX host is permanently dead".into()));
		}
		if inner.child.is_some() {
			return Ok(());
		}
		if inner.slot_bytes == 0 {
			(inner.slots, inner.slot_bytes) = pool_layout(config, 1, 0)?;
		}
		inner.generation += 1;
		let generation = inner.generation;
		let slots = inner.slots.max(1);
		let input = ShmRegionView::create(
			&format!("quercus-ofx-in-{}-{generation}", std::process::id()),
			slots,
			inner.slot_bytes,
		)
		.map_err(|_| Error::NoMem)?;
		let output_slots = config.slots.max(1);
		let output = ShmRegionView::create(
			&format!("quercus-ofx-out-{}-{generation}", std::process::id()),
			output_slots,
			inner.slot_bytes,
		)
		.map_err(|_| Error::NoMem)?;
		let bin = resolve_host_bin(config)?;
		let mut command = Command::new(&bin);
		command
			.arg("--ofx-host")
			.args(&config.host_args)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::inherit());
		for (key, value) in &config.env {
			command.env(key, value);
		}
		// A GUI Quercus spawning a console child would flash a console window.
		miscutils::hide_console_window(&mut command);
		let child = command
			.spawn()
			.map_err(|e| Error::Failed(format!("spawn OFX host {}: {e}", bin.display())))?;
		let mut pending = StartingChild(Some(child));
		let child = pending.0.as_mut().unwrap();
		let mut stdin = child
			.stdin
			.take()
			.ok_or_else(|| Error::Failed("OFX host stdin not piped".into()))?;
		let stdout = child
			.stdout
			.take()
			.ok_or_else(|| Error::Failed("OFX host stdout not piped".into()))?;
		let handshake = HandshakeMsg {
			protocol_version: 1,
			shm_key: output.key().to_string(),
			input_shm_key: input.key().to_string(),
			input_slots: slots as i32,
			output_slots: output_slots as i32,
			slot_data_bytes: inner.slot_bytes as i64,
			input_slot_data_bytes: inner.slot_bytes as i64,
		};
		write_message(&mut stdin, &handshake.to_json())
			.and_then(|_| stdin.flush())
			.map_err(|e| Error::Failed(format!("OFX host handshake: {e}")))?;
		// An intentional resize joins the previous reader, which marked it dead.
		lock(&wait.0).dead = false;
		let reader = spawn_reader(stdout, output.clone(), wait.clone())?;
		inner.child = pending.0.take();
		inner.stdin = Some(stdin);
		inner.input = Some(input);
		inner.output = Some(output);
		inner.reader = Some(reader);
		Ok(())
	}

	/// Kills and joins the current host generation and drops its pools.
	///
	/// Takes and kills/waits the child (if any), drops stdin, joins the reader
	/// thread and clears the input/output regions; always increments
	/// `restarts`, which is how forced reaps show up in the restart count.
	fn reap(inner: &mut HostInner) {
		if let Some(mut child) = inner.child.take() {
			let _ = child.kill();
			let _ = child.wait();
		}
		inner.stdin = None;
		if let Some(reader) = inner.reader.take() {
			let _ = reader.join();
		}
		inner.input = None;
		inner.output = None;
		inner.restarts += 1;
	}
}

// ---------------------------------------------------------------------------
// Process-wide client slot
// ---------------------------------------------------------------------------

static CLIENT: OnceLock<Mutex<Option<Arc<OfxHost>>>> = OnceLock::new();

fn client_slot() -> &'static Mutex<Option<Arc<OfxHost>>> {
	CLIENT.get_or_init(|| Mutex::new(None))
}

/// Install (or clear) the process-wide host client. Installed by the
/// render manager when the thread pipeline is selected; the evaluator
/// prefers the client over the in-process plugin executor while it is
/// installed.
pub fn install_client(client: Option<Arc<OfxHost>>) {
	*lock(client_slot()) = client;
}

/// The process-wide installed host client, if any.
///
/// Returns a clone of the [`Arc`] set by [`install_client`]; the evaluator uses
/// it to prefer the out-of-process OFX host, and `None` means fall back to the
/// in-process executor. Also the entry point used by [`request_cancel_all`].
pub fn client() -> Option<Arc<OfxHost>> {
	lock(client_slot()).clone()
}

/// Broadcast `plugin_cancel` to the host (the app's cancel button; the
/// worker pool gets its own broadcast in `procpool`).
pub fn request_cancel_all() {
	if let Some(host) = client() {
		host.cancel();
	}
}

/// Broadcast a cache-purge request to the isolated OFX host, if installed.
pub fn request_purge_caches_all() {
	if let Some(host) = client() {
		host.purge_caches();
	}
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Resolve the host executable: the configured path, `QUERCUS_WORKER_BIN`, or
/// an `quercus-worker` binary next to the current executable (the host is a
/// mode of the worker binary, not a separate target).
fn resolve_host_bin(config: &OfxHostConfig) -> Result<PathBuf> {
	if let Some(path) = &config.host_bin {
		return Ok(path.clone());
	}
	if let Ok(path) = env::var("QUERCUS_WORKER_BIN") {
		return Ok(PathBuf::from(path));
	}
	let exe = env::current_exe()
		.map_err(|e| Error::Failed(format!("resolve quercus-worker: current exe: {e}")))?;
	let candidate = exe
		.parent()
		.ok_or_else(|| Error::Failed("resolve quercus-worker: no exe parent".into()))?
		.join(format!("quercus-worker{}", env::consts::EXE_SUFFIX));
	if candidate.exists() {
		return Ok(candidate);
	}
	Err(Error::Failed(format!(
		"quercus-worker binary not found at {}; set OfxHostConfig::host_bin or QUERCUS_WORKER_BIN",
		candidate.display()
	)))
}

fn direct_gpu(texture: &Texture) -> Option<(&quercus_core::backend::GpuContext, u64)> {
	let Texture::Gpu {
		ctx,
		token,
		format: PixelFormat::F32,
		..
	} = texture
	else {
		return None;
	};
	let gpu = ctx
		.as_any()?
		.downcast_ref::<quercus_core::backend::GpuContext>()?;
	gpu.is_working_texture(*token).then_some((gpu, *token))
}

/// Map the untransformed working raster into an acquired slot. The backend
/// strips row padding and reuses the staging buffer on subsequent reads.
fn write_gpu_input(region: &ShmRegionView, texture: &Texture) -> result::Result<u32, String> {
	let (gpu, token) = direct_gpu(texture).ok_or("invalid OFX working texture")?;
	let Texture::Gpu { timestamp, .. } = texture else {
		unreachable!()
	};
	let (width, height) = texture.size();
	let mut frame = Frame::new();
	frame.set_video_params(VideoParamsPod {
		width,
		height,
		format: PixelFormat::F32 as i32,
		..Default::default()
	});
	frame.timestamp = *timestamp;
	let bytes = texture_bytes(texture);
	ofx_f32_rgba_layout(
		width,
		height,
		frame.format as i32,
		frame.channels,
		width.checked_mul(16).ok_or("stride overflow")?,
		i32::try_from(bytes).map_err(|_| "frame too large")?,
	)?;
	fill_input(region, &frame, bytes, |dst| {
		let (prefix, floats, suffix) = unsafe {
			// SAFETY: MaybeUninit accepts every bit pattern. The slot stays
			// exclusively owned until the synchronous map has completed.
			dst.align_to_mut::<std::mem::MaybeUninit<f32>>()
		};
		if !prefix.is_empty() || !suffix.is_empty() {
			return Err("misaligned OFX slot".into());
		}
		gpu.read_display_f32(token, (width, height), floats)
			.map_err(|e| e.to_string())
	})
}

/// Writes one input frame into the host's input pool and returns its slot.
///
/// `region` is the shared input region; `frame` supplies the pixel bytes,
/// dimensions, linesize, F32 RGBA format and timestamp, which are copied into
/// the slot's data and metadata before publishing. The frame must have positive
/// dimensions, a tight stride and an exact payload length.
///
/// # Errors
///
/// Returns a message when the frame layout is invalid, the pool has no free
/// slot, the frame payload is larger than one slot, or publishing fails; an
/// acquired slot is released in every error path.
fn write_input_frame(region: &ShmRegionView, frame: &Frame) -> result::Result<u32, String> {
	let bytes = validate_ofx_frame(frame)?;
	fill_input(region, frame, bytes, |dst| {
		// SAFETY: the slot is exclusive, disjoint and exactly the validated length.
		unsafe {
			ptr::copy_nonoverlapping(frame.data.as_ptr(), dst.as_mut_ptr().cast(), bytes);
		}
		Ok(())
	})
}

fn fill_input(
	region: &ShmRegionView,
	frame: &Frame,
	bytes: usize,
	fill: impl FnOnce(&mut [std::mem::MaybeUninit<u8>]) -> result::Result<(), String>,
) -> result::Result<u32, String> {
	let pool = region.pool();
	let mut slot = 0u32;
	if !unsafe { pool.acquire(&mut slot) } {
		return Err("OFX host input pool is full".to_string());
	}
	if bytes > region.slot_data_bytes() {
		unsafe {
			pool.release(slot);
		}
		return Err(format!(
			"input frame is {bytes} bytes, larger than the OFX host slot ({})",
			region.slot_data_bytes()
		));
	}
	// SAFETY: `slot` was just acquired from this live pool; the copy and
	// meta fill are the producer side of the SPSC protocol.
	unsafe {
		let dst = std::slice::from_raw_parts_mut(pool.slot_data(slot).cast(), bytes);
		if let Err(err) = fill(dst) {
			pool.release(slot);
			return Err(err);
		}
		let meta = &mut *pool.meta(slot);
		*meta = Default::default();
		meta.set_ofx_aspect(frame.params.pixel_aspect_num, frame.params.pixel_aspect_den);
		meta.set_ofx_interlacing(frame.params.interlacing);
		meta.width = frame.width;
		meta.height = frame.height;
		meta.format = PixelFormat::F32 as i32;
		meta.channel_count = 4;
		meta.linesize = frame.linesize_bytes() as i32;
		meta.data_size = bytes as i32;
		meta.time_num = frame.timestamp.numerator();
		meta.time_den = frame.timestamp.denominator().max(1);
		if !pool.publish(slot) {
			pool.release(slot);
			return Err("OFX host input publish failed".to_string());
		}
	}
	Ok(slot)
}

/// Copies one output frame out of the host's output pool and releases its slot
/// (the consumer side of the SPSC protocol).
///
/// `region` is the shared output region and `slot` the slot index the host
/// announced. Reads the metadata, validates width/height/`data_size`, copies
/// the pixels into an F32 RGBA [`Frame`] and recycles the slot.
///
/// # Errors
///
/// Returns a message when the slot is missing or arrives out of order, the
/// metadata is invalid, or the announced size exceeds the region's slot.
/// No partial frame is returned.
fn read_output_frame(region: &ShmRegionView, slot: u32) -> result::Result<Frame, String> {
	let pool = region.pool();
	let mut consumed = 0u32;
	if !unsafe { pool.consume(&mut consumed) } {
		return Err("OFX host output slot missing".to_string());
	}
	if consumed != slot {
		// Keep the pool consistent: recycle the unexpected entry.
		unsafe {
			pool.release(consumed);
		}
		return Err(format!(
			"OFX host output slot mismatch: expected {slot}, got {consumed}"
		));
	}
	// SAFETY: the consumed slot is owned until release below.
	let meta = unsafe { *pool.meta_const(slot) };
	let len = match ofx_f32_rgba_layout(
		meta.width,
		meta.height,
		meta.format,
		meta.channel_count,
		meta.linesize,
		meta.data_size,
	) {
		Ok(len) => len,
		Err(err) => {
			unsafe {
				pool.release(slot);
			}
			return Err(format!("OFX host returned invalid frame metadata: {err}"));
		}
	};
	if len > region.slot_data_bytes() {
		unsafe {
			pool.release(slot);
		}
		return Err(format!(
			"OFX host output frame is {len} bytes, larger than the slot ({})",
			region.slot_data_bytes()
		));
	}
	let data = region.slot_bytes(slot)[..len].to_vec();
	unsafe {
		pool.release(slot);
	}
	let mut frame = Frame::new();
	let mut pod = VideoParamsPod::default();
	(pod.pixel_aspect_num, pod.pixel_aspect_den) = meta.ofx_aspect();
	pod.interlacing = meta.ofx_interlacing();
	pod.width = meta.width;
	pod.height = meta.height;
	pod.format = PixelFormat::F32 as i32;
	frame.set_video_params(pod);
	frame.data = data;
	Ok(frame)
}

/// Starts the host's stdout reader thread: forwards progress, delivers job
/// results and flags host death for the blocked submitter.
///
/// `stdout` is the child's piped stdout, `output` the shared output region used
/// to recover frames for result messages, and `wait` the condvar state that
/// results and death are published to. Parses JSON lines until EOF or an I/O
/// error, then marks `wait.dead` and wakes all waiters; the returned handle
/// joins the thread and is stored in the host's `reader` field.
fn spawn_reader(
	stdout: std::process::ChildStdout,
	output: Arc<ShmRegionView>,
	wait: Arc<(Mutex<WaitState>, Condvar)>,
) -> Result<JoinHandle<()>> {
	std::thread::Builder::new()
		.name("quercus-ofx-host-reader".into())
		.spawn(move || {
			let mut reader = BufReader::new(stdout);
			let mut line = String::new();
			loop {
				line.clear();
				match reader.read_line(&mut line) {
					Ok(0) | Err(_) => break,
					Ok(_) => {}
				}
				let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
					continue;
				};
				match value.get("type").and_then(|t| t.as_str()) {
					Some(TYPE_OFX_RESULT) => {
						let ranges = value.get("frames_needed").cloned();
						let msg: OfxResultMsg = serde_json::from_value(value).unwrap_or_default();
						let result = if let Some(ranges) = ranges {
							serde_json::from_value(ranges)
								.map(HostReply::Planned)
								.map_err(|e| e.to_string())
						} else if msg.slot >= 0 {
							read_output_frame(&output, msg.slot as u32).map(HostReply::Rendered)
						} else {
							Err(msg.error)
						};
						let (state, cv) = &*wait;
						lock(state).results.insert(msg.job, result);
						cv.notify_all();
					}
					Some(TYPE_PLUGIN_PROGRESS) => {
						let msg: PluginProgressMsg =
							serde_json::from_value(value).unwrap_or_default();
						if let Some(cb) = plugin_progress_cb() {
							cb(msg.label, msg.message, msg.fraction);
						}
					}
					Some(TYPE_ERROR) => {
						let message = value
							.get("message")
							.and_then(|m| m.as_str())
							.unwrap_or("unknown OFX host error");
						eprintln!("OFX host error: {message}");
					}
					_ => {}
				}
			}
			let (state, cv) = &*wait;
			lock(state).dead = true;
			cv.notify_all();
		})
		.map_err(|e| Error::Failed(format!("spawn OFX host reader: {e}")))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::eval::generate_frame;
	use crate::eval::ProjectMetadata;
	use quercus_core::Rational;

	#[test]
	fn worker_accepts_only_complete_tight_float_frames() {
		let f = PixelFormat::F32 as i32;
		assert_eq!(ofx_f32_rgba_layout(3, 2, f, 4, 48, 96), Ok(96));
		for (w, h, fmt, channels, pitch, bytes) in [
			(0, 2, f, 4, 48, 96),
			(3, -1, f, 4, 48, 96),
			(3, 2, PixelFormat::F16 as i32, 4, 48, 96),
			(3, 2, PixelFormat::U8 as i32, 4, 48, 96),
			(3, 2, f, 3, 48, 96),
			(3, 2, f, 4, 64, 128),
			(3, 2, f, 4, 48, 95),
			(3, 2, f, 4, 48, 97),
			(3, 2, f, 4, 48, -1),
			(i32::MAX, i32::MAX, f, 4, 48, 96),
		] {
			assert!(ofx_f32_rgba_layout(w, h, fmt, channels, pitch, bytes).is_err());
		}
	}

	fn plugin_spec(type_id: &str) -> JobSpec {
		JobSpec::Plugin {
			instance: 0,
			type_id: type_id.to_string(),
			time: 0.0,
			effect_input_id: None,
			inputs: Vec::new(),
			temporal_inputs: Vec::new(),

			values: Vec::new(),
			metadata: Default::default(),
			animations: Vec::new(),
			project: ProjectMetadata::default(),
		}
	}

	fn small_texture() -> Texture {
		Texture::wrap_frame(generate_frame(Rational::new(0, 1), (4, 4), PixelFormat::F32).unwrap())
	}

	#[cfg(unix)]
	#[test]
	fn early_handshake_failure_reaps_each_child() {
		for _ in 0..2 {
			let child = Command::new("false").stdin(Stdio::piped()).spawn().unwrap();
			let pid = child.id() as libc::pid_t;
			let mut guard = StartingChild(Some(child));
			let mut stdin = guard.0.as_mut().unwrap().stdin.take().unwrap();
			// Writing past pipe capacity guarantees a broken pipe even if
			// the child hasn't exited yet when the write starts.
			assert!(stdin.write_all(&vec![0; 2 * 1024 * 1024]).is_err());
			drop(guard);
			// SAFETY: wait for this test's child only, without an exit buffer.
			assert_eq!(
				unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
				-1
			);
			assert_eq!(
				std::io::Error::last_os_error().raw_os_error(),
				Some(libc::ECHILD)
			);
		}
	}

	#[test]
	#[cfg(unix)]
	fn submit_exhausts_the_crash_budget() {
		let host = OfxHost::new(OfxHostConfig {
			host_bin: Some(PathBuf::from("false")),
			max_failures: 3,
			..Default::default()
		})
		.unwrap();
		let spec = plugin_spec("org.quercus.missing");
		let src = small_texture();
		assert!(
			host.submit(&spec, &src).is_err(),
			"a host that never comes up must fail the submit"
		);
		assert_eq!(host.failures(), 3, "three consecutive crashes");
		assert!(host.is_permanently_dead());
		// Further submissions fail fast without spawning again.
		let restarts = host.restarts();
		assert!(host.submit(&spec, &src).is_err());
		assert_eq!(host.restarts(), restarts, "no more spawns after the budget");
	}

	#[test]
	#[cfg(unix)]
	fn shutdown_is_idempotent_and_marks_dead() {
		let host = OfxHost::new(OfxHostConfig {
			host_bin: Some(PathBuf::from("false")),
			..Default::default()
		})
		.unwrap();
		host.shutdown();
		host.shutdown();
		assert!(host.is_permanently_dead());
		assert!(!host.is_running());
	}

	#[test]
	fn temporal_pool_uses_exact_slot_counts_and_rejects_oversize_without_crashing() {
		let config = OfxHostConfig::default();
		let bytes = if usize::BITS >= 64 {
			3840 * 2160 * 16
		} else {
			1920 * 1080 * 16
		};
		let (slots, stride) = pool_layout(&config, 17, bytes).unwrap();
		assert_eq!(slots, 17);
		assert!((bytes..bytes + 4096).contains(&stride));
		assert!(pool_layout(&config, 258, bytes).is_err());
		assert!(pool_layout(&config, 2, usize::MAX).is_err());

		let host = OfxHost::new(config).unwrap();
		let mut spec = plugin_spec("test");
		if let JobSpec::Plugin {
			temporal_inputs, ..
		} = &mut spec
		{
			*temporal_inputs = vec![("Source".into(), 1.0, small_texture()); 512];
		}
		assert!(matches!(
			host.submit(&spec, &small_texture()),
			Err(Error::NoMem)
		));
		assert!(!host.is_permanently_dead());
		assert_eq!(host.failures(), 0);
		assert_eq!(host.restarts(), 0);
	}

	#[test]
	fn reject_oversized_pool_before_starting_worker() {
		let config = OfxHostConfig {
			slots: 2,
			slot_bytes: (isize::MAX as usize / 2) + 1,
			..Default::default()
		};
		assert!(OfxHost::new(config).is_err());
		assert!(!crate::ipc::FrameSlotPool::fits_mapping(2, usize::MAX));
	}

	#[test]
	fn generator_pool_uses_project_pixels_without_a_render_size() {
		let mut job = HostJobFrames {
			direct: None,
			metadata: Default::default(),
			instance_key: 0,
			type_id: String::new(),
			time: 0.0,
			effect_input_id: String::new(),
			inputs: vec![],
			src: None,
			values: vec![],
			animations: vec![],
			project: crate::eval::ProjectMetadata {
				width: 100.0,
				height: 40.0,
				pixel_aspect_ratio: 2.0,
				..Default::default()
			},
		};
		assert_eq!(job.max_bytes(), 50 * 40 * 16);
		job.project.render_size = Some((10, 8));
		assert_eq!(job.max_bytes(), 10 * 8 * 16);
	}

	#[test]
	fn direct_slot_recovers_from_failure_and_preserves_padded_gpu_rows() {
		let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("OFX direct readback") else {
			return;
		};
		let region =
			ShmRegionView::create(&format!("ofx-direct-{}", std::process::id()), 2, 4096).unwrap();
		let mut frame = generate_frame(Rational::new(1, 2), (7, 3), PixelFormat::F32).unwrap();
		for (i, channel) in frame.data.chunks_exact_mut(4).enumerate() {
			channel.copy_from_slice(&(i as f32 - 2.25).to_le_bytes());
		}
		// An acquired slot must be returned on failed transfers, even after
		// more failures than there are available slots.
		for _ in 0..4 {
			assert!(
				fill_input(&region, &frame, frame.data.len(), |_| Err(
					"failed transfer".into()
				))
				.is_err()
			);
		}
		let token = ctx.create_texture(7, 3).unwrap();
		ctx.upload(token, &frame).unwrap();
		let tex = Texture::gpu(ctx, token, 7, 3, PixelFormat::F32).with_timestamp(frame.timestamp);
		let mut spec = plugin_spec("test");
		if let JobSpec::Plugin { inputs, .. } = &mut spec {
			inputs.push(("Source".into(), tex.clone()));
		}
		let jobs =
			OfxHost::read_job_frames(&OfxHostConfig::default(), &spec, &Texture::dummy()).unwrap();
		assert_eq!(jobs.input_slots(), 1);
		assert_eq!(jobs.max_bytes(), frame.data.len());
		let (_, direct) = jobs.direct.unwrap();
		for _ in 0..3 {
			let slot = write_gpu_input(&region, &direct).unwrap();
			let actual = read_output_frame(&region, slot).unwrap();
			assert_eq!(actual.data, frame.data);
		}
		if let JobSpec::Plugin {
			temporal_inputs, ..
		} = &mut spec
		{
			temporal_inputs.push(("Source".into(), 0.5, tex));
		}
		let jobs =
			OfxHost::read_job_frames(&OfxHostConfig::default(), &spec, &Texture::dummy()).unwrap();
		assert!(jobs.direct.is_none());
		assert_eq!(jobs.inputs.len(), 2);
	}

	#[test]
	fn read_job_frames_keeps_the_source_mapping() {
		let mut source = generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
		source.data[0] = 0x7F;
		let source = Texture::wrap_frame(source);
		// The same texture value appears under the effect input name.
		let spec = JobSpec::Plugin {
			instance: 0,
			type_id: "org.quercus.test-plugin".into(),
			time: 1.0,
			effect_input_id: Some("Source".into()),
			inputs: vec![("Source".to_string(), source.clone())],
			temporal_inputs: vec![("Source".to_string(), 0.5, source.clone())],

			values: vec![(
				"gain".to_string(),
				quercus_node::value::NodeValue::Float(0.5),
			)],
			metadata: Default::default(),
			animations: Vec::new(),
			project: ProjectMetadata::default(),
		};
		let frames = OfxHost::read_job_frames(&OfxHostConfig::default(), &spec, &source).unwrap();
		assert!(frames.src.is_some(), "a real source is sent separately");
		assert_eq!(frames.src.as_ref().unwrap().data[0], 0x7F);
		assert_eq!(frames.effect_input_id, "Source");
		assert_eq!(frames.inputs[1].1, Some(0.5));
		assert_eq!(frames.inputs.len(), 2);
		assert_eq!(frames.inputs[0].2.data[0], 0x7F);
		assert!(Arc::ptr_eq(
			frames.src.as_ref().unwrap(),
			&frames.inputs[0].2
		));
		assert!(Arc::ptr_eq(&frames.inputs[1].2, &frames.inputs[0].2));
		assert_eq!(frames.input_slots(), 3, "named clips + source");
		assert_eq!(
			frames.values,
			vec![WireEffectParam {
				input: "gain".into(),
				value: WireNodeValue::Float(0.5),
			}]
		);
	}

	#[test]
	fn wait_state_wakes_on_result() {
		// The wait protocol itself (independent of a real host).
		let host = OfxHost::new(OfxHostConfig::default()).unwrap();
		let (state, cv) = &*host.wait;
		let mut wait = lock(state);
		// No result yet and not dead: a timed wait returns empty-handed.
		let (guard, timeout) = cv
			.wait_timeout(wait, std::time::Duration::from_millis(10))
			.unwrap();
		wait = guard;
		assert!(timeout.timed_out());
		assert!(!wait.dead);
		// A result wakes a waiter.
		let frame = Frame::dummy();
		wait.results.insert(7, Ok(HostReply::Rendered(frame)));
		let (guard, _) = cv
			.wait_timeout(wait, std::time::Duration::from_millis(10))
			.unwrap();
		wait = guard;
		assert!(wait.results.remove(&7).is_some());
	}
}
