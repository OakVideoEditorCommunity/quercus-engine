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

//! Render driver: the rendering flow of
//! `src/render/src/plugin/pluginrenderer.cpp`
//! `PluginRenderer::render_plugin` (part of 1857 lines of C++) is
//! incorporated here semantically (M11 §4).
//!
//! Goal: all quercusrender PluginJob semantics are incorporated into this
//! module (after the single-library unification the original
//! `quercusplugin_instance_render_job` C ABI was removed, and the facade
//! constructs a [`RenderJob`] directly and calls [`render_frame`]); this
//! module carries the entire OFX host rendering flow. The C++ line numbers
//! cross-referenced section by section are noted in comments.
//!
//! ## Flow (render_frame, corresponding to render_plugin)
//!
//! 1. Instance lock (pluginrenderer.cpp:1436-1444) + cancellation check;
//! 2. use_opengl decision (pluginrenderer.cpp:1446-1457): the plugin
//!    descriptor's kOfxImageEffectPropOpenGLRenderSupported ∈ {true, needed}
//!    and the renderer is OpenGL and the destination texture has a GL id;
//! 3. Input texture collection (pluginrenderer.cpp:1518-1552): effect_input_id
//!    match → job.src; otherwise the texture table keyed by clip name;
//!    SimpleSource fallback;
//! 4. getClipPreferences (pluginrenderer.cpp:1554-1594);
//! 5. RoI/RoD setup (pluginrenderer.cpp:1596-1607): region_of_interest
//!    = destination size (canonical coordinates); the output clip's RoD is
//!    attached along with the output texture;
//! 6. Input clip RoD and format (pluginrenderer.cpp:1627-1665; Phase 2
//!    F32 end to end → no conversion);
//! 7. getRegionOfInterest (pluginrenderer.cpp:1666-1680): RoI is a
//!    suggestion; any failure continues with the default full frame (C++
//!    does the same for BadHandle; Phase 2 likewise continues for the other
//!    statuses — RoI only affects the upstream render range, and this
//!    pipeline's input is provided full-frame by quercusrender);
//! 8. Output clip format (pluginrenderer.cpp:1686-1697);
//! 9. **isIdentity fast path** (ofxRendering "Identity Effects"):
//!    isIdentity hit → copy the referenced input clip's frame at the
//!    passthrough time straight into the output (without calling the render
//!    action);
//! 10. Parameter overrides (pluginrenderer.cpp:132-290 apply_param_overrides);
//! 11. render action: the CPU path goes through
//!     [`crate::instance::Instance::render`] (output assembly: image →
//!     destination texture frame, row-stride aware); the GL path goes
//!     through [`crate::instance::Instance::render_gl`] + [`crate::gl_bridge`]
//!     (option B: the host creates an offscreen context, the plugin draws
//!     into the output GL texture attached to an FBO, and after render
//!     returns glReadPixels reads it back for assembly — the output format
//!     matches the CPU path; GL failure falls back to CPU).
//!
//! ## begin/end sequence brackets
//!
//! ofxRendering documentation: "All calls to the render action are bracketed
//! by a pair of begin/end sequence render actions". quercusrender brackets a
//! batch of frames for the same instance with [`begin_sequence`] first and
//! [`end_sequence`] last, calling [`render_frame`] once per frame in between.

mod colour;
pub(crate) mod fields;
use crate::image::Image;
use crate::instance::{Instance, OfxRangeD, OfxRectD, RenderScale};
use crate::property::Value;
use crate::render::{self, Renderer, Texture};
use crate::suites::gl_render::pick_gl_pixel_depth;
use std::sync::Arc;

/// Inputs for one frame's render job (the Rust-side view of a quercusrender PluginJob).
pub struct RenderJob {
	/// Frame time (seconds).
	pub time: f64,
	/// Destination texture (output; created on the quercusrender side and passed in by value).
	pub dst: Texture,
	/// Primary input texture (effect_input_id / SimpleSource; `None` when absent).
	pub src: Option<Texture>,
	/// The effect input clip name (where job.src lands; C++ `node->get_effect_input_id()`).
	pub effect_input_id: Option<String>,
	/// Texture table for the remaining input clips (clip name → texture).
	pub inputs: Vec<(String, Texture)>,
	/// Additional named inputs with sample times in seconds.
	pub temporal_inputs: Vec<(String, f64, Texture)>,
	/// Composition interval and original clip parameters.
	pub metadata: quercus_render::eval::ClipMetadata,
	/// Parameter overrides (parameter name → quercusnode_value POD; corresponds to NodeValueRow).
	pub values: Vec<(String, crate::node::Value)>,
	/// Non-empty keyframe tracks for animatable parameters (render-time snapshot).
	pub animations: Vec<(String, quercus_node::keyframe::KeyframeTrack)>,
	/// Project/composition metadata for this render.
	pub project: quercus_render::eval::ProjectMetadata,
	/// GL renderer (`None` → CPU path; `Some` → subject to the use_opengl decision).
	pub renderer: Option<Renderer>,
	/// Whether to clear the destination before rendering (informational — C++ render_plugin
	/// does not handle it either; the upper-layer renderer does; see the plugin renderer notes).
	pub clear_destination: bool,
	/// Interactive render flag. Draft quality is independent.
	pub interactive: bool,
}

impl Default for RenderJob {
	fn default() -> Self {
		Self {
			time: 0.0,
			dst: Texture::dummy(),
			src: None,
			effect_input_id: None,
			inputs: Vec::new(),
			temporal_inputs: Vec::new(),
			metadata: Default::default(),
			values: Vec::new(),
			animations: Vec::new(),
			project: quercus_render::eval::ProjectMetadata::default(),
			renderer: None,
			clear_destination: false,
			interactive: false,
		}
	}
}

/// Scoped guard that installs render-time keyframe track snapshots onto an
/// instance's parameters and restores their prior state on drop (preventing
/// cross-job leakage on shared worker instances and overriding bound nodes
/// or stale local tracks during `render_frame`).
struct AnimationSnapshotGuard<'a> {
	saved: Vec<(
		&'a crate::param::ParamInstance,
		Option<Option<quercus_node::keyframe::KeyframeTrack>>,
		Option<Value>,
	)>,
}

impl<'a> AnimationSnapshotGuard<'a> {
	fn install(
		inst: &'a Instance,
		animations: &[(String, quercus_node::keyframe::KeyframeTrack)],
		values: &[(String, crate::node::Value)],
	) -> Self {
		let mut saved = Vec::with_capacity(animations.len() + values.len());
		for (name, _) in values {
			let Some(param) = inst.params.find(name) else {
				continue;
			};
			// Static values are snapshots too. Falling back to a bound node
			// during inline evaluation would re-lock the live project.
			if !animations.iter().any(|(anim_name, _)| anim_name == name) && param.can_animate() {
				let prev_override = param.render_animation_override();
				let prev_anim = param.props.get(crate::param::P_IS_ANIMATING, 0);
				param.set_render_animation_override(Some(None));
				param.set_is_animating(false);
				saved.push((param, prev_override, prev_anim));
			}
		}
		for (name, track) in animations {
			let Some(param) = inst.params.find(name) else {
				continue;
			};
			let prev_override = param.render_animation_override();
			let prev_anim = param.props.get(crate::param::P_IS_ANIMATING, 0);
			let animating = !track.keys().is_empty();
			param.set_render_animation_override(Some(Some(track.clone())));
			param.set_is_animating(animating);
			saved.push((param, prev_override, prev_anim));
		}
		Self { saved }
	}
}

struct InputFramesGuard<'a> {
	clips: &'a [Box<crate::clip::ClipInstance>],
}

impl Drop for InputFramesGuard<'_> {
	fn drop(&mut self) {
		for clip in self.clips {
			clip.clear_input_frames();
		}
	}
}

impl Drop for AnimationSnapshotGuard<'_> {
	fn drop(&mut self) {
		for (param, prev_override, prev_anim) in self.saved.drain(..).rev() {
			param.set_render_animation_override(prev_override);
			if let Some(v) = prev_anim {
				param.props.set_one(crate::param::P_IS_ANIMATING, v);
			}
		}
	}
}

/// beginSequenceRender bracket (ofxRendering: "bracketed by a pair of
/// begin/end sequence render actions"; in ofxGPURender.h's GL mode this
/// action's in args also carry kOfxImageEffectPropOpenGLEnabled).
/// `gl` non-empty selects GL mode. Otherwise CUDA is selected when the host
/// and current instance both support it; its stream is retained until the
/// matching [`end_sequence`] call.
pub fn begin_sequence(
	inst: &Instance,
	range: OfxRangeD,
	gl: Option<Renderer>,
) -> crate::error::Result<()> {
	let _lock = inst.render_lock.lock().unwrap_or_else(|e| e.into_inner());
	let _clock = crate::suites::FrameClock::enter(inst.creation_project.frame_rate)?;
	inst.set_project_metadata(inst.creation_project);
	begin_sequence_locked(inst, range, gl)
}

fn acquire_gl() -> crate::error::Result<Option<crate::gl_bridge::GlGuard>> {
	#[cfg(test)]
	if let Some(fail) = TEST_GL_ACQUIRE.with(|result| result.get()) {
		if fail {
			return Err(crate::error::Error::Failed(
				"injected GL acquisition failure".into(),
			));
		}
		return Ok(None);
	}
	crate::gl_bridge::acquire().map(Some)
}

#[cfg(test)]
thread_local! {
	static TEST_GL_ACQUIRE: std::cell::Cell<Option<bool>> =
		const { std::cell::Cell::new(None) };
}

#[cfg(test)]
struct GlAcquireTestGuard {
	previous: Option<bool>,
}

#[cfg(test)]
impl GlAcquireTestGuard {
	fn new(fail: bool) -> Self {
		let previous = TEST_GL_ACQUIRE.with(|result| result.replace(Some(fail)));
		Self { previous }
	}
}

#[cfg(test)]
impl Drop for GlAcquireTestGuard {
	fn drop(&mut self) {
		TEST_GL_ACQUIRE.with(|result| result.set(self.previous));
	}
}

pub(crate) fn begin_sequence_locked(
	inst: &Instance,
	range: OfxRangeD,
	gl: Option<Renderer>,
) -> crate::error::Result<()> {
	inst.lifecycle
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.fallback = None;
	if fields::active(inst) || cpu_requested(inst, range.min) {
		if !instance_supports_cpu(inst) {
			return Err(crate::error::Error::Invalid);
		}
		return inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::Cpu, None);
	}
	let mut gl_error = None;
	if should_use_opengl(inst, &gl) {
		// GL mode: ofxGPURender.h "OpenGL Current Context" requires the
		// context to be current during BeginSequenceRender (the plugin may
		// allocate GL resources here). acquire covers the whole action; on return it clears current.
		let gl_result = (|| {
			let _guard = acquire_gl()?;
			inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::OpenGl, None)
		})();
		match gl_result {
			Ok(()) => return Ok(()),
			Err(err) => {
				eprintln!("[ofx] OpenGL sequence setup failed, trying another backend: {err}");
				inst.backend_fallback("OpenGL", &err);
				gl_error = Some(err);
			}
		}
	}
	if crate::host::Host::global().cuda_capabilities().render && instance_supports_cuda(inst) {
		let provide_stream =
			should_provide_cuda_stream(crate::host::Host::global().cuda_capabilities(), inst);
		let cuda_result = (|| {
			let stream = if provide_stream {
				Some(crate::host::CudaStream::new()?.ok_or_else(|| {
					crate::error::Error::Failed(
						"CUDA stream support was negotiated but creation failed".into(),
					)
				})?)
			} else {
				None
			};
			inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::Cuda, stream)
		})();
		match cuda_result {
			Ok(()) => return Ok(()),
			Err(err)
				if instance_supports_cpu(inst)
					&& !matches!(err, crate::error::Error::OfxAction { .. }) =>
			{
				inst.backend_fallback("CUDA", &err);
				eprintln!("[ofx] CUDA sequence setup failed, using CPU: {err}");
			}
			Err(err) => return Err(err),
		}
	}
	if use_opencl(inst) {
		let begin =
			inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::OpenCl, None);
		if !begin.as_ref().is_err_and(crate::opencl::recoverable) || !instance_supports_cpu(inst) {
			return begin;
		}
		if let Err(err) = begin {
			inst.backend_fallback("OpenCL", &err);
		}
	}
	if instance_supports_cpu(inst) {
		inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::Cpu, None)
	} else if let Some(err) = gl_error {
		Err(err)
	} else {
		Err(crate::error::Error::Failed(
			"no permitted sequence-render backend".into(),
		))
	}
}

/// endSequenceRender bracket, paired with [`begin_sequence`] to close one
/// sequence render.
///
/// When `gl` is `Some`, runs in GL mode: first acquire the GL context
/// (`gl_bridge::acquire`, covering the whole action, since the plugin may
/// release GL resources during it), then call the plugin's GL
/// endSequenceRender; an active CUDA sequence takes its retained-stream path;
/// otherwise take the CPU path. Call once per successful `begin_sequence`,
/// with `range` matching that call.
///
/// # Arguments
///
/// * `inst` - the instance being rendered.
/// * `range` - the sequence's `[min, max]` frame times, in seconds.
/// * `gl` - `Some` selects the GL render path, `None` the CPU path.
///
/// # Errors
///
/// Returns an error when the GL context cannot be acquired or the plugin
/// returns a non-`OK` status.
pub fn end_sequence(
	inst: &Instance,
	range: OfxRangeD,
	_gl: Option<Renderer>,
) -> crate::error::Result<()> {
	let _lock = inst.render_lock.lock().unwrap_or_else(|e| e.into_inner());
	let _clock = crate::suites::FrameClock::enter(inst.creation_project.frame_rate)?;
	end_sequence_locked(inst, range)
}

pub(crate) fn end_sequence_locked(inst: &Instance, range: OfxRangeD) -> crate::error::Result<()> {
	match inst.sequence_mode() {
		Some(crate::instance::RenderMode::OpenGl) => {
			let _guard = acquire_gl()?;
			inst.end_sequence_inner_locked(range, crate::instance::RenderMode::OpenGl)
		}
		Some(crate::instance::RenderMode::Cuda) => {
			inst.end_sequence_inner_locked(range, crate::instance::RenderMode::Cuda)
		}
		Some(crate::instance::RenderMode::OpenCl) => {
			inst.end_sequence_inner_locked(range, crate::instance::RenderMode::OpenCl)
		}
		Some(crate::instance::RenderMode::Cpu) | None => {
			inst.end_sequence_inner_locked(range, crate::instance::RenderMode::Cpu)
		}
	}
}

/// Render one frame (the Rust port of `render_plugin`; see the module docs
/// for the section-by-section line references).
///
/// Returns the assembled output texture and the RoI of each input clip
/// (clip name → rectangle; with value-type textures the output is written
/// into a local copy of `job.dst` and delivered with the return value —
/// CPU texture `to_frame` is a copy and cannot write back into the read-only
/// `job.dst`). The host does not crop inputs by RoI — inputs are provided
/// full-frame by quercusrender, matching the C++ renderer's behavior.
pub fn render_frame(
	inst: &Instance,
	job: &RenderJob,
) -> crate::error::Result<(Texture, Vec<(String, OfxRectD)>)> {
	let _lock =
		crate::param::lock_instance_action(inst, true).map_err(|_| crate::error::Error::State)?;
	let _clock = crate::suites::FrameClock::enter(job.project.sanitized().frame_rate)?;
	inst.check_frame_order(job.time)?;
	prepare_clips(inst, job);
	render_frame_locked(inst, job)
}

// A plugin may cache its temporal radius in InstanceChanged. Install the
// same time-dependent state before planning and validating the render.
fn notify_animated_params(
	inst: &Instance,
	animations: &[(String, quercus_node::keyframe::KeyframeTrack)],
	time: f64,
) -> crate::error::Result<()> {
	let mut time_params: Vec<&str> = Vec::new();
	for (name, track) in animations {
		let name = name.as_str();
		if !track.keys().is_empty()
			&& inst
				.params
				.find(name)
				.is_some_and(|param| param.can_animate())
			&& !time_params.contains(&name)
		{
			time_params.push(name);
		}
	}
	for param_name in time_params {
		if let Err(error) = inst.time_changed(param_name, time, RenderScale { x: 1.0, y: 1.0 }) {
			eprintln!("[ofx] TimeChanged for {param_name} failed: {error}");
			return Err(error);
		}
	}

	Ok(())
}

/// Runs GetFramesNeeded with the same parameter snapshot used for rendering.
pub(crate) fn frames_needed_for_job(
	inst: &Instance,
	values: &[(String, crate::node::Value)],
	animations: &[(String, quercus_node::keyframe::KeyframeTrack)],
	time: f64,
	project: quercus_render::eval::ProjectMetadata,
	metadata: &quercus_render::eval::ClipMetadata,
	inputs: &[(String, Texture)],
) -> crate::error::Result<Vec<(String, Vec<(f64, f64)>)>> {
	let rate = project.sanitized().frame_rate;
	let _clock = crate::suites::FrameClock::enter(rate)?;
	inst.set_project_metadata(project);
	for clip in &inst.clips {
		let input = inputs
			.iter()
			.find(|(name, t)| name == &clip.name && usable(t))
			.map(|(_, t)| t);
		clip.apply_metadata(metadata, input, time, rate);
		prepare_aspect(inst, clip, input, project, metadata);
		fields::set_order(clip, input.map_or(0, fields::order));
		if clip.name != "Output" {
			clip.props.set_one(
				crate::host::PROP_CLIP_CONNECTED,
				crate::property::Value::Int(i32::from(input.is_some())),
			);
		}
	}
	let _anim_guard = AnimationSnapshotGuard::install(inst, animations, values);
	apply_param_overrides(inst, values);
	notify_animated_params(inst, animations, time)?;
	inst.get_time_domain()?;
	Ok(fields::needs(
		inst,
		time,
		rate,
		fields::active(inst) && fields::twice(inst, animations),
	)?
	.into_iter()
	.map(|(clip, ranges)| {
		(
			clip,
			ranges
				.into_iter()
				.map(|range| (range.min, range.max))
				.collect(),
		)
	})
	.collect())
}
fn prepare_aspect(
	inst: &Instance,
	clip: &crate::clip::ClipInstance,
	texture: Option<&Texture>,
	project: quercus_render::eval::ProjectMetadata,
	metadata: &quercus_render::eval::ClipMetadata,
) {
	let par = match texture {
		_ if metadata
			.project_inputs
			.iter()
			.any(|name| name == &clip.name) =>
		{
			project.sanitized().pixel_aspect_ratio
		}
		Some(Texture::Cpu(frame))
			if clip.name != "Output"
				&& frame.params.pixel_aspect_num > 0
				&& frame.params.pixel_aspect_den > 0 =>
		{
			pixel_aspect(&frame.params)
		}
		_ => project.sanitized().pixel_aspect_ratio,
	};
	clip.props.set_one(
		"OfxImagePropPixelAspectRatio",
		crate::property::Value::Double(
			metadata
				.mask_aspects
				.get(&clip.name)
				.copied()
				.or_else(|| {
					metadata
						.sources
						.get(&clip.name)
						.filter(|_| !metadata.project_inputs.contains(&clip.name))?
						.pixel_aspect
						.filter(|p| p.is_finite() && *p > 0.)
				})
				.filter(|_| {
					metadata.mask_aspects.contains_key(&clip.name)
						|| matches!(
							inst.plugin
								.descriptor
								.props
								.get("OfxImageEffectPropSupportsMultipleClipPARs", 0),
							Some(crate::property::Value::Int(1))
						)
				})
				.unwrap_or(par),
		),
	);
}

pub(crate) fn prepare_clips(inst: &Instance, job: &RenderJob) {
	inst.set_interactive(job.interactive || job.project.interactive);
	inst.lifecycle
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.draft = job.project.draft;
	inst.lifecycle
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.half_step = fields::job_order(job) != 0 && fields::twice(inst, &job.animations);
	let rate = job.project.sanitized().frame_rate;
	// Refresh disconnected clips too: instances can be reused across jobs.
	for clip in &inst.clips {
		let input = clip_input(clip, job).filter(|t| usable(t));
		let texture = if clip.name == "Output" {
			Some(&job.dst)
		} else {
			input
		};
		clip.apply_metadata(&job.metadata, texture, job.time, rate);
		prepare_aspect(inst, clip, texture, job.project, &job.metadata);
		fields::set_order(
			clip,
			if clip.name == "Output" {
				fields::job_order(job)
			} else {
				texture.map_or(0, fields::order)
			},
		);
		if clip.name != "Output" {
			// Drop any pre-bound snapshot even when cancellation or sequence
			// negotiation prevents this job from reaching the render guard.
			clip.clear_input_frames();
			// Only publish connection state before Begin. The guarded render
			// scope owns the actual textures, including all temporal samples.
			clip.props.set_one(
				crate::host::PROP_CLIP_CONNECTED,
				crate::property::Value::Int(i32::from(input.is_some())),
			);
		}
	}
}

thread_local! {
 static GRAPH_SCALE: std::cell::Cell<Option<RenderScale>> = const {std::cell::Cell::new(None)};
}
/// A graph job receives inputs already sampled at the ticket resolution.
/// Direct region requests instead supply native inputs.
pub(crate) struct GraphScale(Option<RenderScale>);
impl GraphScale {
	pub(crate) fn inherit(scale: RenderScale) -> Self {
		Self(GRAPH_SCALE.replace(Some(scale)))
	}
	pub(crate) fn enter(job: &RenderJob) -> Self {
		let p = job.project.sanitized();
		let scale = p
			.render_size
			.filter(|size| *size == job.dst.size())
			.map(|(w, h)| RenderScale {
				x: w as f64 / (p.width / p.pixel_aspect_ratio).round(),
				y: h as f64 / p.height,
			})
			.filter(|s| s.x > 0. && s.y > 0. && s.x <= 1. && s.y <= 1.);
		Self(GRAPH_SCALE.replace(scale))
	}
}
impl Drop for GraphScale {
	fn drop(&mut self) {
		GRAPH_SCALE.set(self.0);
	}
}
pub(crate) fn graph_scale() -> RenderScale {
	GRAPH_SCALE.get().unwrap_or(RenderScale { x: 1., y: 1. })
}
pub(crate) fn render_frame_locked(
	inst: &Instance,
	job: &RenderJob,
) -> crate::error::Result<(Texture, Vec<(String, OfxRectD)>)> {
	render_request_locked(inst, job, graph_scale(), None)
}

/// Render a CPU proxy or tile. The destination is the full scaled raster.
/// Inputs are full resolution. The optional window uses half-open pixel
/// coordinates on the destination. Pixels outside it retain their values.
/// Scale components must be in (0, 1]. Use outside an active sequence.
pub fn render_frame_region(
	inst: &Instance,
	job: &RenderJob,
	scale: RenderScale,
	window: Option<OfxRectD>,
) -> crate::error::Result<(Texture, Vec<(String, OfxRectD)>)> {
	let _lock =
		crate::param::lock_instance_action(inst, true).map_err(|_| crate::error::Error::State)?;
	let _clock = crate::suites::FrameClock::enter(job.project.sanitized().frame_rate)?;
	if !(scale.x > 0. && scale.x <= 1. && scale.y > 0. && scale.y <= 1.)
		|| inst.sequence_mode().is_some()
	{
		return Err(crate::error::Error::Invalid);
	}
	let (w, h) = job.dst.size();
	if !(w as f64 / scale.x).is_finite() || !(h as f64 / scale.y).is_finite() {
		return Err(crate::error::Error::Invalid);
	}
	if window.is_some_and(|r| {
		![r.x1, r.y1, r.x2, r.y2]
			.iter()
			.all(|v| v.is_finite() && v.fract() == 0.)
			|| r.x1 < 0.
			|| r.y1 < 0.
			|| r.x2 > w as f64
			|| r.y2 > h as f64
			|| r.x2 <= r.x1
			|| r.y2 <= r.y1
	}) {
		return Err(crate::error::Error::Invalid);
	}
	prepare_clips(inst, job);
	render_request_locked(inst, job, scale, window)
}

fn render_request_locked(
	inst: &Instance,
	job: &RenderJob,
	scale: RenderScale,
	window: Option<OfxRectD>,
) -> crate::error::Result<(Texture, Vec<(String, OfxRectD)>)> {
	if inst.sequence_mode().is_none() {
		inst.lifecycle
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.fallback = None;
	}
	let (mut output, rois) = render_pixels_locked(inst, job, scale, window)?;
	if let Texture::Cpu(frame) = &mut output {
		let clip = inst
			.clips
			.iter()
			.find(|c| c.name == "Output")
			.ok_or(crate::error::Error::NotFound)?;
		let ratio = quercus_core::Rational::from_double(clip.pixel_aspect());
		if ratio.numerator() <= 0 || ratio.denominator() <= 0 {
			return Err(crate::error::Error::Invalid);
		}
		let frame = std::sync::Arc::make_mut(frame);
		frame.params.interlacing = fields::job_order(job);
		frame.params.pixel_aspect_num = ratio.numerator() as i32;
		frame.params.pixel_aspect_den = ratio.denominator() as i32;
	}
	Ok((output, rois))
}

fn render_pixels_locked(
	inst: &Instance,
	job: &RenderJob,
	scale: RenderScale,
	window: Option<OfxRectD>,
) -> crate::error::Result<(Texture, Vec<(String, OfxRectD)>)> {
	fields::validate(job)?;
	let fielded = fields::job_order(job) != 0;
	let spatial =
		window.is_some() || (GRAPH_SCALE.get().is_none() && (scale.x != 1. || scale.y != 1.));
	use crate::error::Error;

	// Cancel check must precede any plugin call (entry points are unloaded after shutdown).
	if inst.cancel.load(std::sync::atomic::Ordering::Relaxed) {
		return Err(Error::Failed("cancelled".into()));
	}

	// Before the GL context is first created, tell the bridge which GPU
	// the engine is on (multi-GPU Linux). This is a preference only; a
	// mismatch falls back to the first usable device.
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	if let Texture::Gpu { ctx, .. } = &job.dst {
		if let Some(gpu) = ctx
			.as_any()
			.and_then(|a| a.downcast_ref::<quercus_core::backend::GpuContext>())
		{
			if let Some(name) = gpu.adapter_name() {
				crate::gl_bridge::set_preferred_renderer(&name);
			}
		}
	}

	if fielded
		&& (spatial
			|| !instance_supports_cpu(inst)
			|| inst.requires_order()
			|| inst.ordered_sequence()
			|| inst
				.sequence_mode()
				.is_some_and(|m| m != crate::instance::RenderMode::Cpu)
			|| !matches!(job.dst, Texture::Cpu(_)))
	{
		return Err(Error::Failed(
			"fielded OFX requires full-frame CPU rendering without sequential state".into(),
		));
	}
	// 2. use_opengl (pluginrenderer.cpp:1446-1457): plugin declares GL support
	// and renderer is OpenGL and pixel-depth negotiation is viable (pipeline
	// F32 satisfies the plugin's kOfxOpenGLPropPixelDepth declaration) and the
	// destination texture has a valid GL name (= bridge can create a real GL
	// texture for the destination frame ⟺ offscreen context available, [`crate::gl_bridge`]).
	// Any unmet condition → fall back to CPU path (GL branch does the actual render below).
	let mut use_opengl = !fielded && !spatial && should_use_opengl(inst, &job.renderer);
	let mut gl_available_for_fallback = use_opengl;
	// `Host::global()` initializes and probes CUDA only once. These operations
	// merely read the cached host property set on subsequent frames.
	let host_cuda = crate::host::Host::global().cuda_capabilities();

	// Read the current instance values on every frame: they may differ from the
	// descriptor after describeInContext or a later instance-level update.
	let mut cuda_requested =
		!fielded && !spatial && host_cuda.render && instance_supports_cuda(inst);
	// Match begin_sequence_locked's GL-over-CUDA precedence for direct,
	// unbracketed renders. The selected backend must also select the depth.
	if use_opengl {
		cuda_requested = false;
	}
	if let Some(mode) = inst.sequence_mode() {
		match mode {
			crate::instance::RenderMode::Cpu | crate::instance::RenderMode::OpenCl => {
				use_opengl = false;
				cuda_requested = false;
			}
			crate::instance::RenderMode::OpenGl => {
				use_opengl = true;
				cuda_requested = false;
			}
			crate::instance::RenderMode::Cuda => {
				use_opengl = false;
				cuda_requested = true;
			}
		}
	}

	// CudaStream is present only when both sides support streams. When this is
	// false, the property must be absent from the action in-args, not null.
	let provide_cuda_stream = should_provide_cuda_stream(host_cuda, inst);

	// CUDA unavailability does not imply that CPU rendering is permitted.
	let allow_cpu_render = instance_supports_cpu(inst);
	// Destination frame and params (F32 validation; basis for output assembly). dst takes a local copy:
	// value-type textures: assembly writes back to the copy and returns it (job.dst read-only).
	let (dst_params, w, h) = read_dst(&job.dst)?;
	let mut dst = job.dst.clone();
	// 3. Input texture collection (pluginrenderer.cpp:1518-1552).
	for clip in &inst.clips {
		if clip.name == "Output" {
			continue;
		}
		let current = clip_input(clip, job).filter(|tex| usable(tex));
		let mut frames = Vec::new();
		if let Some(texture) = current {
			frames.push((job.time, texture.clone()));
		}
		frames.extend(
			job.temporal_inputs
				.iter()
				.filter(|(name, _, texture)| name == &clip.name && usable(texture))
				.map(|(_, time, texture)| (*time, texture.clone())),
		);
		clip.set_input_frames(frames, job.project.sanitized().frame_rate, job.time);
		if fielded {
			clip.alias_second_field(job.time, job.project.sanitized().frame_rate);
		}
	}
	let _input_frames = InputFramesGuard { clips: &inst.clips };

	// Install render-time keyframe snapshots before any plugin actions
	// (getTimeDomain, getFramesNeeded, getClipPreferences, getRoI, isIdentity, render) and
	// restore on drop.
	let _anim_guard = AnimationSnapshotGuard::install(inst, &job.animations, &job.values);

	// Apply this job's metadata before any plugin action or input fetch. The
	// same instance may be reused by another project on a shared worker.
	inst.set_project_metadata(job.project);
	inst.set_interactive(job.project.interactive || job.interactive);
	inst.lifecycle
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.draft = job.project.draft;
	apply_param_overrides(inst, &job.values);

	// CUDA capability is not the current per-frame GPU preference. In
	// particular, handing device pointers to a plug-in while Use GPU
	// is off can crash its CPU path on scaled previews.
	if cpu_requested(inst, job.time) {
		if !allow_cpu_render {
			return Err(Error::Failed(
				"GPU disabled but CPU rendering unavailable".into(),
			));
		}
		transition_gpu_to_cpu(inst)?;
		cuda_requested = false;
		use_opengl = false;
	}

	if cuda_requested && std::env::var_os("QUERCUS_OFX_TRACE").is_some() {
		eprintln!(
			"[ofx] CUDA negotiated: stream={provide_cuda_stream} cpu_fallback={allow_cpu_render} opengl={use_opengl}"
		);
	}

	let mut time_params: Vec<&str> = Vec::new();
	for (name, track) in &job.animations {
		let name = name.as_str();
		if !track.keys().is_empty()
			&& inst
				.params
				.find(name)
				.is_some_and(|param| param.can_animate())
			&& !time_params.contains(&name)
		{
			time_params.push(name);
		}
	}
	for param_name in time_params {
		if let Err(error) = inst.time_changed(param_name, job.time, scale) {
			eprintln!("[ofx] TimeChanged for {param_name} failed: {error}");
			return Err(error);
		}
	}
	inst.check_frame_order(job.time)?;
	inst.get_time_domain()?;

	// Fetching an image outside the ranges requested here is an explicit error;
	// missing frames in a requested range are a job construction error, never a
	// silent substitution of the current frame.
	for (clip_name, ranges) in fields::needs(
		inst,
		job.time,
		job.project.sanitized().frame_rate,
		fielded && fields::twice(inst, &job.animations),
	)? {
		let Some(clip) = inst.clips.iter().find(|clip| clip.name == clip_name) else {
			continue;
		};
		if !matches!(
			clip.props.get(crate::host::PROP_CLIP_CONNECTED, 0),
			Some(crate::property::Value::Int(1))
		) {
			continue;
		}
		for frame in
			quercus_render::eval::temporal_samples(ranges.into_iter().map(|r| (r.min, r.max)))
				.map_err(|e| Error::Failed(e.to_string()))?
		{
			let time = frame / job.project.sanitized().frame_rate;
			if !clip.has_input_time(time) {
				return Err(Error::Failed(format!(
					"missing input frame {frame} for clip {clip_name} (time {time})"
				)));
			}
		}
	}
	// 4. getClipPreferences (pluginrenderer.cpp:1554-1594).
	let prefs = inst.get_clip_preferences()?;
	let output_space = colour::negotiate(inst)?;
	if std::env::var_os("QUERCUS_OFX_TRACE").is_some() {
		eprintln!(
			"[ofx] clip prefs: components={} (inst {})",
			prefs.output_components, inst.plugin.identifier
		);
	}
	let components = match prefs.output_components.as_str() {
		"OfxImageComponentRGBA" => crate::image::Components::Rgba,
		"OfxImageComponentRGB" => crate::image::Components::Rgb,
		"OfxImageComponentAlpha" => crate::image::Components::Alpha,
		_ => return Err(Error::Failed("unknown negotiated components".into())),
	};
	// Snapshot negotiated input formats before a GL attempt overwrites
	// them. A CPU retry must restore each clip independently.
	let input_formats = inst
		.clips
		.iter()
		.map(|clip| {
			match clip
				.props
				.get(crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH, 0)
			{
				Some(Value::String(s)) => {
					cpu_depth_format(&s.to_string_lossy()).map(|(_, fmt)| fmt)
				}
				_ => Err(Error::Invalid),
			}
		})
		.collect::<Result<Vec<_>, _>>()?;
	// Both the imported and uploaded GL input paths require RGBA. Never
	// hand a packed plane to an RGBA texture or retry CUDA through GL with it.
	if (use_opengl || gl_available_for_fallback)
		&& inst.clips.iter().any(|clip| {
			clip.name != "Output"
				&& clip.negotiated_channels() != 4
				&& matches!(
					clip.props.get(crate::host::PROP_CLIP_CONNECTED, 0),
					Some(Value::Int(1))
				)
		}) {
		gl_available_for_fallback = false;
		if use_opengl {
			if !allow_cpu_render || inst.ordered_sequence() {
				return Err(Error::Failed(
					"OpenGL requires RGBA inputs and cannot switch to CPU".into(),
				));
			}
			inst.backend_fallback("OpenGL", &"RGBA inputs required");
			transition_gpu_to_cpu(inst)?;
			use_opengl = false;
		}
	}
	// A GL-only plugin can have a different precision list from its
	// CPU implementation. Convert only at the plugin texture boundary.
	let gl_format = || {
		let name = pick_gl_pixel_depth(&inst.plugin.descriptor.props).ok_or(Error::Invalid)?;
		cpu_depth_format(name)
	};
	let (mut depth, mut depth_format) = if use_opengl {
		gl_format()?
	} else {
		cpu_depth_format(&prefs.output_bit_depth)?
	};

	// 5. Output clip: RoD + output texture attachment (pluginrenderer.cpp:1603-1606).
	let output_clip = inst
		.clips
		.iter()
		.find(|c| c.name == "Output")
		.ok_or_else(|| Error::Failed("instance has no Output clip".into()))?;
	let par = output_clip.pixel_aspect();
	if !matches!(
		inst.plugin
			.descriptor
			.props
			.get("OfxImageEffectPropSupportsMultipleClipPARs", 0),
		Some(crate::property::Value::Int(1))
	) && inst.clips.iter().any(|c| {
		c.name != "Output"
			&& matches!(
				c.props.get(crate::host::PROP_CLIP_CONNECTED, 0),
				Some(crate::property::Value::Int(1))
			)
			&& (c.pixel_aspect() - par).abs() > 1e-9 * par
	}) {
		return Err(Error::Failed(
			"OFX effect does not support mixed clip pixel aspect ratios".into(),
		));
	}
	let full = OfxRectD {
		x1: 0.,
		y1: 0.,
		x2: w,
		y2: h,
	};
	let tile_enabled = !matches!(
		inst.props.get(crate::host::PROP_SUPPORTS_TILES, 0),
		Some(crate::property::Value::Int(0))
	);
	let requested = window.unwrap_or(full);
	let render_window = if tile_enabled && output_clip.supports_tiles() {
		requested
	} else {
		full
	};
	let canonical = |r: OfxRectD| OfxRectD {
		x1: r.x1 * par / scale.x,
		y1: r.y1 / scale.y,
		x2: r.x2 * par / scale.x,
		y2: r.y2 / scale.y,
	};
	let region_of_interest = canonical(render_window);
	let rod = canonical(full);
	if !rod.x2.is_finite() || !rod.y2.is_finite() || rod.x2 <= 0. || rod.y2 <= 0. {
		return Err(Error::Invalid);
	}
	output_clip.set_region_of_definition(canonical(full), job.time);
	output_clip.set_output_texture(Some(dst.clone()), job.time);

	// 6. Input clips: RoD and format (pluginrenderer.cpp:1627-1665; depth per
	// negotiation — input images for non-F32 plugins are converted down on fetch).
	for (clip, fmt) in inst.clips.iter().zip(&input_formats) {
		if clip.name == "Output" {
			continue;
		}
		clip.effect_tiles
			.store(tile_enabled, std::sync::atomic::Ordering::Relaxed);
		if let Some(input) = clip_input(clip, job).filter(|t| usable(t)) {
			if !(input.size().0 as f64 * clip.pixel_aspect()).is_finite() {
				return Err(Error::Invalid);
			}
			let (iw, ih) = input.size();
			clip.set_region_of_definition(
				OfxRectD {
					x1: 0.,
					y1: 0.,
					x2: iw as f64 * clip.pixel_aspect() / graph_scale().x,
					y2: ih as f64 / graph_scale().y,
				},
				job.time,
			);
		}
		clip.set_video_params(
			if use_opengl { depth_format } else { *fmt },
			clip.negotiated_channels(),
		);
	}

	// 7. getRegionOfInterest (pluginrenderer.cpp:1666-1680). RoI is advisory:
	// on failure continue with the default full frame (C++ does the same for BadHandle; this pipeline
	// supplies full-frame inputs, RoI is recorded only).
	let rois = inst
		.get_regions_of_interest(job.time, scale, region_of_interest)
		.unwrap_or_else(|_| inst.clips.iter().map(|_| region_of_interest).collect());

	// 8. Output clip format (pluginrenderer.cpp:1686-1697; depth per negotiation).
	output_clip.set_video_params(depth_format, components.channel_count() as i32);

	let finish = |mut texture: Texture| -> crate::error::Result<_> {
		colour::restore(&mut texture, &output_space, requested, colour::alpha(inst)?)?;
		Ok((texture, zip_rois(inst, &rois)))
	};
	if fielded {
		fields::render(inst, job, depth, components, par, full, &mut dst)?;
		return finish(dst);
	}
	// Ordered effects need every action, and spatial requests need the requested window.
	if !spatial && !inst.ordered_sequence() && !inst.requires_order() {
		if let Some((t, clip_name)) = inst.identity_in_window(job.time, scale, render_window)? {
			passthrough(inst, &clip_name, t, &mut dst)?;
			return Ok((dst, zip_rois(inst, &rois)));
		}
	}
	// Parameter overrides were applied before GetTimeDomain.

	inst.check_frame_order(job.time)?;
	// 11. render action.
	let mut cuda_error = None;
	if cuda_requested {
		match prepare_cuda_output(
			scale,
			inst,
			depth,
			components,
			OfxRectD {
				x1: 0.0,
				y1: 0.0,
				x2: w,
				y2: h,
			},
			provide_cuda_stream,
		) {
			Ok((output, stream)) => {
				let raw_stream = stream.as_ref().map(|stream| stream.raw());
				let render_result = inst.render_cuda_locked(
					job.time,
					scale,
					render_window,
					output.clone(),
					raw_stream,
				);
				match render_result {
					Ok(()) => {
						// The shared preview needs a GPU texture. Only skip CPU assembly
						// when the plugin already delivered associated working pixels.
						if let (Some(src), Texture::Cpu(frame)) = (&job.src, &dst) {
							let working = quercus_core::color::pipeline_working_ofx_name();
							if (output_space.eq_ignore_ascii_case(working)
								|| output_space == "ofx_scene_linear" && working == "ACEScg")
								&& colour::alpha(inst)? == colour::Alpha::Associated
								&& job.project.interactive
								&& src.size() == dst.size()
							{
								if let Some(texture) = output.stage_output(src, frame.timestamp) {
									return finish(texture);
								}
							}
						}
						let output = output.read_image_after_sync(raw_stream)?;
						let output = if depth == crate::image::BitDepth::Float {
							output
						} else {
							output.convert_depth(crate::image::BitDepth::Float)
						};
						// CUDA readback owns a full raster. Transfer its storage
						// directly when the destination is tightly packed RGBA.
						match &mut dst {
							Texture::Cpu(frame)
								if components.channel_count() == 4
									&& frame.channels == 4
									&& frame.linesize_bytes() == output.row_bytes()
									&& frame.data.len() == output.data.len() =>
							{
								*frame = std::sync::Arc::new(quercus_core::texture::Frame {
									data: output.data,
									..**frame
								})
							}
							_ => write_output_frame(&mut dst, &output)?,
						}
						return finish(dst);
					}
					Err(err)
						if is_recoverable_cuda_error(&err)
							&& (allow_cpu_render || gl_available_for_fallback) =>
					{
						cuda_error = Some(err);
					}
					Err(err) => return Err(err),
				}
			}
			Err(cuda_err) if allow_cpu_render || gl_available_for_fallback => {
				cuda_error = Some(cuda_err);
			}
			Err(cuda_err) => {
				return Err(Error::Failed(format!(
					"CUDA preparation failed and no fallback is permitted: {cuda_err}"
				)));
			}
		}
		if inst.ordered_sequence() && cuda_error.is_some() {
			return Err(cuda_error.unwrap());
		}
		if let Some(err) = &cuda_error {
			inst.backend_fallback("CUDA", err);
			if let Err(transition_error) = transition_cuda_fallback(inst, gl_available_for_fallback)
			{
				eprintln!("[ofx] CUDA fallback transition failed: {transition_error}");
				return Err(cuda_error.unwrap());
			}
			use_opengl = if inst.sequence_mode().is_some() {
				inst.sequence_mode() == Some(crate::instance::RenderMode::OpenGl)
			} else {
				gl_available_for_fallback
			};
			if use_opengl {
				(depth, depth_format) = gl_format()?;
				set_backend_formats(inst, depth_format, components, None);
			}
		}
	}

	let fallback_result = (|| -> crate::error::Result<(Texture, Vec<(String, OfxRectD)>)> {
		if !use_opengl {
			if !allow_cpu_render && !use_opencl(inst) {
				return Err(Error::Failed(
				"no permitted render path: OpenGL is unavailable and the instance disables CPU rendering"
					.into(),
			));
			}
			render_cpu_frame(
				inst,
				job.time,
				scale,
				par,
				requested,
				render_window,
				depth,
				components,
				w,
				h,
				&mut dst,
			)?;
		} else {
			// Linux/OpenFX true GPU zero-copy: input/output are the same Vulkan allocation,
			// the plugin writes the output GL texture directly, no glReadPixels / CPU frame. When
			// unavailable, fall back to the old GL read-back path below.
			#[cfg(any(target_os = "linux", target_os = "windows"))]
			{
				match try_render_gl_zerocopy(inst, job, scale, render_window, w, h, &dst_params) {
					Ok(true) => return finish(dst),
					Ok(false) => {}
					Err(err) => {
						if inst.ordered_sequence() {
							return Err(err);
						}
						eprintln!("[ofx] GPU zero-copy render failed, falling back: {err}");
					}
				}
			}
			// GL path (option B, see [`crate::gl_bridge`]): host creates its own offscreen
			// context, creates a GL texture + FBO for the output frame (plugin draws directly
			// into the attached output texture, equivalent to C++ attach_output_texture); after
			// render returns, glReadPixels read-back assembles the frame (GL branch of
			// pluginrenderer.cpp:1784-1834 + this implementation's read-back assembly). GL failure
			// falls back to CPU (matching existing failure semantics; final failure is still propagated).
			match render_gl_frame(inst, job, scale, render_window, w, h, &dst_params) {
				Ok(image) => {
					write_output_frame(&mut dst, &image)?;
					if std::env::var_os("QUERCUS_OFX_GL_TRACE").is_some() {
						eprintln!("[ofx-gl] readback complete: {}", inst.plugin.identifier);
					}
				}
				Err(gl_err) => {
					if inst.ordered_sequence() {
						return Err(gl_err);
					}
					if !allow_cpu_render {
						return Err(Error::Failed(format!(
						"OpenGL render failed and the instance disables CPU rendering: {gl_err}"
					)));
					}
					inst.backend_fallback("OpenGL", &gl_err);
					transition_gpu_to_cpu(inst)?;
					(depth, depth_format) = cpu_depth_format(&prefs.output_bit_depth)?;
					set_backend_formats(inst, depth_format, components, Some(&input_formats));
					eprintln!("[PLUGIN] GL render failed, falling back to CPU: {gl_err}");
					render_cpu_frame(
						inst,
						job.time,
						scale,
						par,
						requested,
						render_window,
						depth,
						components,
						w,
						h,
						&mut dst,
					)?;
				}
			}
		}

		finish(dst)
	})();
	match (fallback_result, cuda_error) {
		(Err(fallback_error), Some(original)) => {
			eprintln!("[ofx] fallback render failed after CUDA error: {fallback_error}");
			Err(original)
		}
		(result, _) => result,
	}
}

fn is_recoverable_cuda_error(err: &crate::error::Error) -> bool {
	matches!(
		err.ofx_status(),
		Some(
			crate::suites::status::ERR_MEMORY
				| crate::suites::status::GPU_OUT_OF_MEMORY
				| crate::suites::status::GPU_RENDER_FAILED
		)
	)
}

fn transition_cuda_fallback(
	inst: &Instance,
	use_opengl_fallback: bool,
) -> crate::error::Result<()> {
	if inst.sequence_mode() != Some(crate::instance::RenderMode::Cuda) {
		return Ok(());
	}
	let range = inst
		.sequence_range
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.unwrap_or_default();
	end_sequence_locked(inst, range)?;
	if use_opengl_fallback {
		let gl_result = (|| {
			let _guard = acquire_gl()?;
			inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::OpenGl, None)
		})();
		match gl_result {
			Ok(()) => Ok(()),
			Err(gl_err) if instance_supports_cpu(inst) => {
				eprintln!("[ofx] OpenGL fallback setup failed, using CPU: {gl_err}");
				inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::Cpu, None)
			}
			Err(err) => Err(err),
		}
	} else {
		if instance_supports_cpu(inst) {
			inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::Cpu, None)
		} else {
			Err(crate::error::Error::Failed(
				"CPU fallback is disabled for this instance".into(),
			))
		}
	}
}

fn transition_gpu_to_cpu(inst: &Instance) -> crate::error::Result<()> {
	if matches!(inst.sequence_mode(), None | Some(crate::instance::RenderMode::Cpu)) {
		return Ok(());
	}
	let range = inst
		.sequence_range
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.unwrap_or_default();
	end_sequence_locked(inst, range)?;
	inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::Cpu, None)
}

fn cpu_depth_format(output_bit_depth: &str) -> crate::error::Result<(crate::image::BitDepth, i32)> {
	let depth = crate::image::BitDepth::from_ofx(output_bit_depth).ok_or_else(|| {
		crate::error::Error::Failed(format!("unknown negotiated bit depth: {output_bit_depth}"))
	})?;
	let format = match depth {
		crate::image::BitDepth::Byte => 0,
		crate::image::BitDepth::Short => 2,
		crate::image::BitDepth::Half => 3,
		crate::image::BitDepth::Float => 4,
	};
	Ok((depth, format))
}

fn set_backend_formats(
	inst: &Instance,
	depth_format: i32,
	output_components: crate::image::Components,
	inputs: Option<&[i32]>,
) {
	for (index, clip) in inst.clips.iter().enumerate() {
		let components = if clip.name == "Output" {
			output_components.channel_count() as i32
		} else {
			clip.negotiated_channels()
		};
		clip.set_video_params(inputs.map_or(depth_format, |fmts| fmts[index]), components);
	}
}

#[allow(clippy::too_many_arguments)]
fn render_cpu_frame(
	inst: &Instance,
	time: f64,
	scale: RenderScale,
	par: f64,
	requested: OfxRectD,
	render_window: OfxRectD,
	depth: crate::image::BitDepth,
	components: crate::image::Components,
	w: f64,
	h: f64,
	dst: &mut Texture,
) -> crate::error::Result<()> {
	let mut output = Arc::new(Image::allocate(
		depth,
		components,
		OfxRectD {
			x1: 0.0,
			y1: 0.0,
			x2: w,
			y2: h,
		},
	));
	output.set_geometry(par, scale, output.bounds());
	if !cpu_requested(inst, time) && use_opencl(inst) {
		let result = (|| {
			let buffer = Arc::new(crate::opencl::Buffer::upload(&output)?);
			inst.render_with_backing_locked(
				time,
				scale,
				render_window,
				crate::image::ImageBacking::OpenCl(buffer.clone()),
				crate::instance::RenderMode::OpenCl,
				None,
			)?;
			if inst.cancel.load(std::sync::atomic::Ordering::Relaxed) {
				return Err(crate::error::Error::State);
			}
			buffer.download(Arc::get_mut(&mut output).ok_or(crate::error::Error::State)?)
		})();
		if let Err(err) = result {
			if !crate::opencl::recoverable(&err)
				|| !instance_supports_cpu(inst)
				|| inst.ordered_sequence()
				|| inst.requires_order()
				|| inst.cancel.load(std::sync::atomic::Ordering::Relaxed)
			{
				return Err(err);
			}
			inst.backend_fallback("OpenCL", &err);
			if inst.sequence_mode().is_some() {
				let range = inst
					.sequence_range
					.lock()
					.unwrap_or_else(|e| e.into_inner())
					.ok_or(crate::error::Error::State)?;
				end_sequence_locked(inst, range)?;
				inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::Cpu, None)?;
			}
			inst.render_locked(time, scale, render_window, output.clone())?;
		}
	} else {
		inst.render_locked(time, scale, render_window, output.clone())?;
	}
	if std::env::var_os("QUERCUS_OFX_TRACE").is_some() && depth == crate::image::BitDepth::Float {
		let p = output.data.as_slice();
		let dump: Vec<f32> = p
			.chunks_exact(4)
			.take(4)
			.map(|c| f32::from_le_bytes(c.try_into().unwrap()))
			.collect();
		eprintln!(
			"[ofx] render_frame: output buffer at {:p}, pixels[0..4] = {dump:?}",
			p.as_ptr()
		);
	}
	let f32_output;
	let output_f32 = if depth == crate::image::BitDepth::Float {
		&*output
	} else {
		f32_output = output.convert_depth(crate::image::BitDepth::Float);
		&f32_output
	};
	write_output_window(dst, output_f32, requested)
}

fn prepare_cuda_output(
	scale: RenderScale,
	inst: &Instance,
	depth: crate::image::BitDepth,
	components: crate::image::Components,
	bounds: OfxRectD,
	provide_stream: bool,
) -> crate::error::Result<(
	Arc<crate::image::CudaImage>,
	Option<Arc<crate::host::CudaStream>>,
)> {
	let stream = if inst.cuda_sequence_active() {
		inst.cuda_sequence_stream()
	} else if provide_stream {
		Some(crate::host::CudaStream::new()?.ok_or_else(|| {
			crate::error::Error::Failed(
				"CUDA stream support was negotiated but creation failed".into(),
			)
		})?)
	} else {
		None
	};
	let raw_stream = stream.as_ref().map(|stream| stream.raw());
	let output = Arc::new(crate::image::CudaImage::allocate(
		depth, components, bounds, raw_stream,
	)?);
	output.props.define(
		crate::host::PROP_RENDER_SCALE,
		vec![
			crate::property::Value::Double(scale.x),
			crate::property::Value::Double(scale.y),
		],
	);
	if let Some(clip) = inst.clips.iter().find(|c| c.name == "Output") {
		output.props.set_one(
			"OfxImagePropPixelAspectRatio",
			crate::property::Value::Double(clip.pixel_aspect()),
		);
	}
	Ok((output, stream))
}

/// Render one frame on the GL path (the body of render_frame's GL branch;
/// returns the read-back, assembled F32 RGBA image).
///
/// Flow: acquire an offscreen context (current on this thread, globally
/// serialized) → create the output GL texture (size = destination frame,
/// format from `dst_params`) → attach and bind the FBO → viewport →
/// [`Instance::render_gl`] (the plugin draws into the attached texture; the
/// real texture name is injected through GlCtx and clipLoadTexture(Output)
/// returns it) → glReadPixels read-back for assembly (vertical flip + format
/// conversion) → clean up the FBO/texture. Any failing step returns Err and
/// the caller falls back to CPU.
fn render_gl_frame(
	inst: &Instance,
	job: &RenderJob,
	scale: RenderScale,
	window: OfxRectD,
	w: f64,
	h: f64,
	dst_params: &render::VideoParams,
) -> crate::error::Result<std::sync::Arc<Image>> {
	use crate::error::Error;

	#[cfg(test)]
	if matches!(inst.props.get("test.gl_fail", 0), Some(Value::Int(1))) {
		return Err(Error::Failed("injected GL render failure".into()));
	}
	#[cfg(test)]
	if matches!(inst.props.get("test.gl_succeed", 0), Some(Value::Int(1))) {
		inst.render_gl_locked(
			job.time,
			scale,
			window,
			job.renderer.clone().unwrap(),
			job.dst.clone(),
			None,
		)?;
		return Ok(std::sync::Arc::new(Image::allocate(
			crate::image::BitDepth::Float,
			crate::image::Components::Rgba,
			OfxRectD {
				x1: 0.0,
				y1: 0.0,
				x2: w,
				y2: h,
			},
		)));
	}
	// Offscreen context (process-wide shared; current on this thread until guard drop).
	let _guard = acquire_gl()?;
	let (wpx, hpx) = (w as i32, h as i32);
	// Let GL quantize at the texture boundary. The graph destination
	// and the readback buffer remain full precision for every depth.
	let depth = pick_gl_pixel_depth(&inst.plugin.descriptor.props)
		.and_then(crate::image::BitDepth::from_ofx).ok_or(Error::Invalid)?;
	let gl_tex = crate::gl_bridge::create_output_texture_depth(wpx, hpx, depth)?;
	let fbo = crate::gl_bridge::create_fbo(gl_tex, wpx, hpx).inspect_err(|_| {
		crate::gl_bridge::delete_gl_texture(gl_tex);
	})?;
	crate::gl_bridge::bind_fbo(fbo);
	crate::gl_bridge::set_viewport(wpx, hpx);

	// render action (OpenGLEnabled=1; real output texture name injected via GlCtx).
	let render_res = inst.render_gl_locked(
		job.time,
		scale,
		window,
		job.renderer.clone().unwrap(),
		job.dst.clone(),
		Some(gl_tex),
	);

	// Defensively rebind FBO + viewport before read-back (per spec the plugin does not unbind the output,
	// but some may rebind/change the viewport — rebinding ensures glReadPixels reads the output texture).
	crate::gl_bridge::bind_fbo(fbo);
	crate::gl_bridge::set_viewport(wpx, hpx);

	// Read-back (FBO still bound, output GL texture still alive).
	let readback = crate::gl_bridge::read_pixels_to_image(wpx, hpx, dst_params);

	// Cleanup (guard drop clears current and releases the lock).
	crate::gl_bridge::delete_fbo(fbo);
	crate::gl_bridge::delete_gl_texture(gl_tex);

	render_res?;
	readback.map_err(|e| Error::Failed(format!("GL readback failed: {e}")))
}

/// Linux/OpenFX GL zero-copy: import the destination and every GPU
/// input from the same Vulkan allocation (`OPAQUE_FD` -> GL memory
/// object), let the plugin render into the destination GL texture, and
/// skip `glReadPixels` entirely.
///
/// Returns `Ok(false)` when the path is not applicable or an allocation
/// lacks exportable memory; the caller then uses the existing GL-readback
/// or CPU path. `Ok(true)` means the plugin rendered into `job.dst`
/// in-place.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn try_render_gl_zerocopy(
	inst: &Instance,
	job: &RenderJob,
	scale: RenderScale,
	window: OfxRectD,
	w: f64,
	h: f64,
	dst_params: &render::VideoParams,
) -> crate::error::Result<bool> {
	use crate::error::Error;
	use quercus_core::backend::{GlMemoryExport, GpuContext};

	// Shared images expose the original RGBA32F storage. Lower-depth
	// effects require a dedicated, correctly typed GL texture.
	if pick_gl_pixel_depth(&inst.plugin.descriptor.props) != Some("OfxBitDepthFloat") {
		return Ok(false);
	}

	fn export_for(texture: &Texture) -> Option<GlMemoryExport> {
		let Texture::Gpu { token, ctx, .. } = texture else {
			return None;
		};
		let gpu = ctx.as_any()?.downcast_ref::<GpuContext>()?;
		if !gpu.supports_gl_zerocopy() {
			return None;
		}
		gpu.export_gl_memory(*token).ok()
	}

	// The destination must be an exportable GPU texture. We only need the
	// concrete context for the wgpu operations; retrieve it directly.
	let Texture::Gpu { token, ctx, .. } = &job.dst else {
		return Ok(false);
	};
	let gpu = match ctx.as_any().and_then(|a| a.downcast_ref::<GpuContext>()) {
		Some(g) if g.supports_gl_zerocopy() => g,
		_ => return Ok(false),
	};
	let dst_export = match gpu.export_gl_memory(*token) {
		Ok(e) => e,
		Err(_) => return Ok(false),
	};
	// Output tracker starts UNINITIALIZED; a wgpu clear moves it to
	// COLOR_TARGET/COLOR_ATTACHMENT_OPTIMAL before GL writes, so the later
	// sample transition does not discard the plugin's pixels.
	if !gpu.wait_idle_for(std::time::Duration::from_secs(2)) {
		return Ok(false);
	}
	gpu.clear_texture(*token)
		.map_err(|e| Error::Failed(format!("zero-copy output clear failed: {e}")))?;
	if !gpu.wait_idle_for(std::time::Duration::from_secs(2)) {
		return Ok(false);
	}

	let _guard = acquire_gl()?;
	let (wpx, hpx) = (w as i32, h as i32);
	let dst_gl = crate::gl_bridge::import_memory_texture(&dst_export, wpx, hpx, dst_params)?;
	let fbo = crate::gl_bridge::create_fbo(dst_gl.name, wpx, hpx)?;
	crate::gl_bridge::bind_fbo(fbo);
	crate::gl_bridge::set_viewport(wpx, hpx);

	let mut imported: Vec<crate::gl_bridge::GlMemoryTexture> = Vec::new();
	let mut attached: Vec<&crate::clip::ClipInstance> = Vec::new();
	let mut unsupported = false;
	for clip in &inst.clips {
		if clip.name == "Output" {
			continue;
		}
		let Some(tex) = clip_input(clip, job) else {
			continue;
		};
		if !usable(tex) {
			continue;
		}
		match &tex {
			Texture::Cpu(_) => {}
			Texture::Planar(_) => {
				unsupported = true;
				break;
			}
			Texture::Gpu { .. } => {
				let Some(export) = export_for(tex) else {
					unsupported = true;
					break;
				};
				let params = render::texture_get_params(tex);
				if params.format != render::PIXEL_FORMAT_F32 {
					unsupported = true;
					break;
				}
				match crate::gl_bridge::import_memory_texture(
					&export,
					params.width,
					params.height,
					&params,
				) {
					Ok(gl) => {
						clip.set_input_gl_texture(Some(gl.clone()));
						imported.push(gl);
						attached.push(clip);
					}
					Err(err) => {
						eprintln!("[ofx] zero-copy input import failed, falling back: {err}");
						unsupported = true;
						break;
					}
				}
			}
		}
	}

	if unsupported {
		for clip in attached {
			clip.set_input_gl_texture(None);
		}
		for gl in imported {
			crate::gl_bridge::delete_memory_texture(&gl);
		}
		crate::gl_bridge::delete_fbo(fbo);
		crate::gl_bridge::delete_memory_texture(&dst_gl);
		return Ok(false);
	}

	let render_res = inst.render_gl_locked(
		job.time,
		scale,
		window,
		job.renderer.clone().unwrap(),
		job.dst.clone(),
		Some(dst_gl.name),
	);
	crate::gl_bridge::gl_memory_barrier();
	crate::gl_bridge::gl_finish();

	for clip in attached {
		clip.set_input_gl_texture(None);
	}
	for gl in imported {
		crate::gl_bridge::delete_memory_texture(&gl);
	}
	crate::gl_bridge::delete_fbo(fbo);
	crate::gl_bridge::delete_memory_texture(&dst_gl);
	if !gpu.wait_idle_for(std::time::Duration::from_secs(2)) {
		return Err(Error::Failed(
			"zero-copy GL render: GPU did not finish within 2s".into(),
		));
	}
	render_res.map_err(|e| Error::Failed(format!("zerocopy GL render: {e}")))?;
	Ok(true)
}

/// Pair input clip names with the RoI list, for passing render results back
/// to the engine.
///
/// Skips the clip named `Output`; the paired index is the **original** index
/// in `inst.clips` (still counted in the order that includes `Output`), and
/// `rois` must be supplied in the same order; missing RoIs are filled with an
/// all-zero rectangle, so a length mismatch is not an error.
///
/// # Arguments
///
/// * `inst` - an instance that has been created and has its clips set.
/// * `rois` - RoI list in clip order.
fn zip_rois(inst: &Instance, rois: &[OfxRectD]) -> Vec<(String, OfxRectD)> {
	inst.clips
		.iter()
		.enumerate()
		.filter(|(_, c)| c.name != "Output")
		.map(|(i, c)| (c.name.clone(), rois.get(i).copied().unwrap_or_default()))
		.collect()
}

/// Read the destination texture `dst`'s parameters and validate F32,
/// returning `(params, width, height)`.
///
/// Width and height are returned as `f64` so they can directly participate
/// in RoI and pixel-aspect arithmetic; only `PIXEL_FORMAT_F32` output frames
/// are accepted (a Phase 2 constraint).
///
/// # Errors
///
/// Returns `Error::Failed` when the frame format is not F32, and
/// `Error::Invalid` when width or height is not positive.
fn read_dst(dst: &Texture) -> crate::error::Result<(render::VideoParams, f64, f64)> {
	use crate::error::Error;
	let params = render::texture_get_params(dst);
	if params.format != render::PIXEL_FORMAT_F32 {
		return Err(Error::Failed(format!(
			"output frame format {} is not F32 (Phase 2 constraint)",
			params.format
		)));
	}
	let (w, h) = (params.width as f64, params.height as f64);
	if w <= 0.0 || h <= 0.0 {
		return Err(Error::Invalid);
	}
	Ok((params, w, h))
}

/// Pixel aspect ratio of the destination frame
/// (`pixel_aspect_num / pixel_aspect_den`).
///
/// Returns `1.0` (square pixels) when the denominator is 0, the default when
/// `VideoParams` has no pixel ratio set.
///
/// # Arguments
///
/// * `params` - destination frame parameters (as read by [`read_dst`]).
fn pixel_aspect(params: &render::VideoParams) -> f64 {
	if params.pixel_aspect_den != 0 {
		params.pixel_aspect_num as f64 / params.pixel_aspect_den as f64
	} else {
		1.0
	}
}

/// Whether the plugin descriptor declares GL render support
/// (ofxGPURender.h:397-408: "true"/"needed").
pub(crate) fn plugin_supports_opengl(inst: &Instance) -> bool {
	inst.plugin
		.descriptor
		.props
		.get(crate::host::PROP_GL_RENDER_SUPPORTED, 0)
		.map(|v| match v {
			Value::String(s) => {
				let s = s.to_string_lossy();
				s == "true" || s == "needed"
			}
			_ => false,
		})
		.unwrap_or(false)
}

fn should_use_opengl(inst: &Instance, renderer: &Option<Renderer>) -> bool {
	if pick_gl_pixel_depth(&inst.plugin.descriptor.props).is_none() {
		return false;
	}
	#[cfg(test)]
	if matches!(inst.props.get("test.gl_succeed", 0), Some(Value::Int(1)))
		&& renderer.as_ref().is_some_and(render::renderer_is_open_gl)
	{
		return plugin_supports_opengl(inst);
	}
	match renderer.as_ref() {
		Some(renderer)
			if render::renderer_is_open_gl(renderer)
				&& std::env::var_os("QUERCUS_OFX_GL").is_some() =>
		{
			let plugin_gl = plugin_supports_opengl(inst);
			let depth_ok = pick_gl_pixel_depth(&inst.plugin.descriptor.props).is_some();
			let gl_name_ok = crate::gl_bridge::gl_available();
			if std::env::var_os("QUERCUS_OFX_TRACE").is_some() {
				let raw = inst
					.plugin
					.descriptor
					.props
					.get(crate::host::PROP_GL_RENDER_SUPPORTED, 0);
				eprintln!(
					"[ofx] use_opengl decision: plugin_gl={plugin_gl} depth_ok={depth_ok} gl_available={gl_name_ok} (raw GL prop: {raw:?})"
				);
			}
			plugin_gl && depth_ok && gl_name_ok
		}
		_ => false,
	}
}

/// Reads a string-valued OFX enum from the current effect instance.
///
/// CUDA capabilities are instance properties inherited from the descriptor.
/// The instance may have changed them after `describeInContext`, so this must
/// not fall back to `inst.plugin.descriptor.props`.
fn instance_enum_is(inst: &Instance, name: &str, expected: &str) -> bool {
	matches!(
		inst.props.get(name, 0),
		Some(Value::String(value)) if value.to_bytes() == expected.as_bytes()
	)
}

/// Whether the current instance accepts CUDA rendering.
fn instance_supports_cuda(inst: &Instance) -> bool {
	instance_enum_is(inst, crate::host::PROP_CUDA_RENDER_SUPPORTED, "true")
}

/// Whether the current instance accepts a host-provided CUDA stream.
fn instance_supports_cuda_stream(inst: &Instance) -> bool {
	instance_enum_is(inst, crate::host::PROP_CUDA_STREAM_SUPPORTED, "true")
}

fn should_provide_cuda_stream(host: crate::host::CudaCapabilities, inst: &Instance) -> bool {
	host.render
		&& host.stream
		&& instance_supports_cuda(inst)
		&& instance_supports_cuda_stream(inst)
}

// useGPU is a vendor parameter, not a standard OFX capability.
// Use the same snapshot as the parameter suite, never the live project.
fn cpu_requested(inst: &Instance, time: f64) -> bool {
	// Match explicit Boolean switches only. A choice index of zero may
	// mean Auto, and a GPU device selector is not an enable switch.
	let mut switches = inst.params.params.iter().filter(|p| {
		p.def.ofx_type == crate::param::TYPE_BOOLEAN
			&& ["useGPU", "use_gpu", "enableGPU", "enable_gpu"]
				.iter()
				.any(|id| p.def.name.eq_ignore_ascii_case(id))
	});
	switches.any(|param| gpu_disabled_at(param, time))
}

fn gpu_disabled_at(param: &crate::param::ParamInstance, time: f64) -> bool {
	if let Some(Some(track)) = param.render_animation_override() {
		if let Some(quercus_node::value::NodeValue::Boolean(enabled)) =
			crate::node::ofx_time_to_rational(time).and_then(|t| track.value_at(t))
		{
			return !enabled;
		}
	}
	matches!(param.get(), crate::param::ParamValue::Bool(false))
}

fn use_opencl(inst: &Instance) -> bool {
	if let Some(mode) = inst.sequence_mode() {
		return mode == crate::instance::RenderMode::OpenCl;
	}
	matches!(inst.props.get(crate::opencl::SUPPORT,0),Some(Value::String(v)) if v.to_bytes()==b"true")
		&& crate::opencl::runtime().is_some()
}

/// Whether the current instance can render with CPU buffers.
///
/// Absence means true for compatibility with plug-ins created before
/// `kOfxImageEffectPropCPURenderSupported` was introduced in OFX 1.5.1.
/// An explicitly false or malformed property is not overridden by the host.
fn instance_supports_cpu(inst: &Instance) -> bool {
	match inst.props.get(crate::host::PROP_CPU_RENDER_SUPPORTED, 0) {
		None => true,
		Some(Value::String(value)) => value.to_bytes() == b"true",
		Some(_) => false,
	}
}
/// Whether an input texture is usable (not a placeholder; is_usable_input
/// from pluginrenderer.cpp:1504-1513 — Phase 2 only checks that it is not a
/// dummy; frame/Renderer are guaranteed by quercusrender).
fn usable(tex: &Texture) -> bool {
	!tex.is_dummy()
}

/// Optional masks only receive an explicitly connected named input.
fn clip_input<'a>(clip: &crate::clip::ClipInstance, job: &'a RenderJob) -> Option<&'a Texture> {
	if clip.optional_mask() {
		return job
			.inputs
			.iter()
			.find(|(name, _)| name == &clip.name)
			.map(|(_, t)| t);
	}
	pick_input(&clip.name, job)
}

/// Pick a texture for an input clip using the priority order of C++
/// pluginrenderer.cpp:1527-1543.
///
/// Order: if `clip_name` equals `job.effect_input_id` and `job.src` exists,
/// use `job.src`; otherwise look it up by name in `job.inputs`; finally, a
/// clip named `Source` falls back to `job.src` (the SimpleSource
/// convention).
///
/// # Arguments
///
/// * `clip_name` - the input clip name requested by the plugin.
/// * `job` - the input set for this render (`src`, `inputs` and
///   `effect_input_id`).
///
/// # Returns
///
/// A borrow of the matched texture; `None` when none of
/// the three rules matches.
fn pick_input<'a>(clip_name: &str, job: &'a RenderJob) -> Option<&'a Texture> {
	if job.effect_input_id.as_deref() == Some(clip_name) {
		if let Some(src) = &job.src {
			return Some(src);
		}
	}
	for (name, tex) in &job.inputs {
		if name == clip_name {
			return Some(tex);
		}
	}
	// SimpleSource fallback (pluginrenderer.cpp:1534-1543:
	// kOfxImageEffectSimpleSourceClipName resolves to k_texture_input, then falls back
	// to job.src).
	if clip_name == "Source" {
		return job.src.as_ref();
	}
	None
}

/// isIdentity fast path: copy the input clip referenced by `clip_name` at
/// time `t` straight into the output texture, skipping plugin rendering.
///
/// The image is fetched at the graph render scale and then written into `dst`
/// through [`write_output_frame`] (a CPU copy; the destination frame must be
/// F32).
///
/// # Arguments
///
/// * `inst` - the instance that provides the clip.
/// * `clip_name` - the input clip name referenced by the plugin's
///   `isIdentity` action.
/// * `t` - frame fetch time, in seconds.
/// * `dst` - output frame texture, overwritten in place.
///
/// # Errors
///
/// Returns an error when the clip name does not exist, fetching the frame
/// fails, or the output frame is not F32 / its size does not match the
/// image.
fn passthrough(
	inst: &Instance,
	clip_name: &str,
	t: f64,
	dst: &mut Texture,
) -> crate::error::Result<()> {
	use crate::error::Error;
	let clip = inst
		.clips
		.iter()
		.find(|c| c.name == clip_name)
		.ok_or_else(|| Error::Failed(format!("isIdentity references unknown clip {clip_name}")))?;
	let image = clip.fetch_with_depth(t, graph_scale(), None, false)?;
	write_output_frame(dst, &image)
}

/// Parameter overrides (the Rust port of pluginrenderer.cpp:132-290
/// `apply_param_overrides`): inject each frame's node values into the
/// instance parameters so this render uses the node's current values.
///
/// For each `(key, node value)`: find the parameter by name, skipping
/// unknown parameters; convert the value to the parameter type with
/// `param_value_from_node`, skipping values that cannot be expressed (the
/// string family String/StrChoice goes through the dedicated
/// `set_param_string` path). Single-value Double parameters get extra
/// cleaning: NaN/Inf falls back to the property default and logs a warning,
/// then the value is clamped to `kOfxParamPropMin`/`kOfxParamPropMax`
/// (multi-dimensional Double families do not get this check, matching C++).
/// The function returns nothing; a failure is only visible as the
/// corresponding parameter not being overridden.
///
/// # Arguments
///
/// * `inst` - target instance whose parameter table is modified in place.
/// * `values` - the node's current value list `(parameter name, node value)`.
fn apply_param_overrides(inst: &Instance, values: &[(String, crate::node::Value)]) {
	for (key, v) in values {
		let Some(p) = inst.params.find(key) else {
			continue;
		};
		let Some(mut pv) = crate::param::param_value_from_node(v, &p.def.ofx_type) else {
			continue;
		};
		// Double scalar NaN/Inf cleaning + Min/Max clamping
		// (pluginrenderer.cpp:155-177: bad values fall back to the default with a warning, then clamp to
		// kOfxParamPropMin/Max; multi-dimensional Double families get no such check in C++).
		if p.def.ofx_type == crate::param::TYPE_DOUBLE {
			if let crate::param::ParamValue::Double(d, 1) = &mut pv {
				if d[0].is_nan() || d[0].is_infinite() {
					eprintln!("[PLUGIN] NaN/Inf in double param {key} replacing with default");
					d[0] = prop_double(&p.props, crate::param::P_DEFAULT, 0);
				}
				if let Some(Value::Double(min)) = p.props.get(crate::param::P_MIN, 0) {
					if d[0] < min {
						d[0] = min;
					}
				}
				if let Some(Value::Double(max)) = p.props.get(crate::param::P_MAX, 0) {
					if d[0] > max {
						d[0] = max;
					}
				}
			}
		}
		p.set_ofx(pv);
	}
}

/// Read the Double value of component `index` of property `name`.
///
/// Missing properties, non-numeric types and out-of-range indexes all fall
/// back to `0.0`; `Int` values are promoted to `f64`. Used to read numeric
/// properties such as default/min/max from parameter definitions.
///
/// # Arguments
///
/// * `props` - property set (usually a parameter definition or the plugin
///   descriptor's props).
/// * `name` - property name (a `kOfxParamProp*`-style key).
/// * `index` - component index for multi-value properties, 0-based; pass 0
///   for single-value properties.
fn prop_double(props: &crate::property::PropertySet, name: &str, index: usize) -> f64 {
	match props.get(name, index) {
		Some(Value::Double(v)) => v,
		Some(Value::Int(v)) => v as f64,
		_ => 0.0,
	}
}

/// Write a CPU image into the destination texture (row-major, row-stride
/// aware; F32 validated). The common landing point for Phase 2 output
/// assembly (shared by the CPU render path and isIdentity passthrough). GPU
/// destination textures are written back through the backend upload
/// (`Texture::Gpu` branch).
pub(crate) fn write_output_frame(dst: &mut Texture, image: &Image) -> crate::error::Result<()> {
	write_output_window(dst, image, image.bounds())
}

fn write_output_window(
	dst: &mut Texture,
	image: &Image,
	window: OfxRectD,
) -> crate::error::Result<()> {
	use crate::error::Error;
	// CPU texture: write in place; GPU texture: modify the downloaded frame then upload it back.
	let mut frame = render::texture_get_frame(dst)?;
	let params = frame.video_params();
	if params.format != render::PIXEL_FORMAT_F32 {
		return Err(Error::Failed(
			"output frame format is not F32 (Phase 2 constraint)".into(),
		));
	}
	let (w, h) = (params.width as usize, params.height as usize);
	let tight = w * image.components().channel_count() * 4;
	if tight != image.row_bytes() || tight * h != image.data.as_slice().len() {
		return Err(Error::Failed(
			"image size does not match the output frame".into(),
		));
	}
	let row = frame.linesize_bytes();
	let channels = image.components().channel_count();
	if frame.channels != 4
		|| row.checked_mul(h).is_none_or(|len| len > frame.data.len())
		|| window.x2 > w as f64
		|| window.y2 > h as f64
	{
		return Err(Error::Invalid);
	}
	let pixels = image.data.as_slice();
	for y in window.y1 as usize..window.y2 as usize {
		if channels == 4 {
			let a = window.x1 as usize * 16;
			let b = window.x2 as usize * 16;
			frame.data[y * row + a..y * row + b]
				.copy_from_slice(&pixels[y * tight + a..y * tight + b]);
			continue;
		}
		for x in window.x1 as usize..window.x2 as usize {
			let d = y * row + x * 16;
			let s = y * tight + x * channels * 4;
			let pixel = &mut frame.data[d..d + 16];
			match channels {
				3 => {
					pixel[..12].copy_from_slice(&pixels[s..s + 12]);
					pixel[12..].copy_from_slice(&1f32.to_le_bytes());
				}
				_ => {
					pixel[..12].fill(0);
					pixel[12..].copy_from_slice(&pixels[s..s + 4]);
				}
			}
		}
	}
	match dst {
		// Write back in place (value-type CPU texture: to_frame is a copy, must write back into the original).
		Texture::Cpu(f) => {
			*f = std::sync::Arc::new(frame);
		}
		// GPU destination texture: the copy only lands in the downloaded frame, upload it back via the backend.
		Texture::Gpu { token, ctx, .. } => {
			ctx.upload(*token, &frame)
				.map_err(|e| Error::Failed(format!("output texture upload failed: {e}")))?;
		}
		// Unresolved planar textures never become a plugin output target (the decode path resolves them first).
		Texture::Planar(_) => {
			return Err(Error::Failed(
				"planar texture cannot be a plugin output target".into(),
			));
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;
