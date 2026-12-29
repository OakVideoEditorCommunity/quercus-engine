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

//! Clip instance: the clip ↔ quercusrender texture bridge.
//!
//! Corresponds to C++ `OliveClipInstance`. Texture data flows through
//! [`crate::render`] (the quercusrender value types: `Texture`/`Frame`); the
//! OFX side only ever sees [`crate::image::Image`] (the CPU path).
//!
//! `#[repr(C)]` + props at offset 0 (the handle convention, see
//! [`crate::suites::tag`]; the clip handle is `&props`).
//!
//! Since the single-library merge quercusrender's ffi is gone: frame access
//! goes through the [`quercus_core::texture::Texture::to_frame`] value path
//! (GPU textures are downloaded through the backend, CPU textures cloned), and
//! frames are released automatically when the value drops (the former
//! `texture_get_frame`/`frame_free` handle-call surface is gone with the stub).

use crate::host::{PROP_CONTINUOUS_SAMPLES, PROP_FRAME_RANGE, PROP_FRAME_RATE};
use crate::instance::{OfxRangeD, OfxRectD, RenderScale};

use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq)]
struct TimeKey(f64);

impl TimeKey {
	fn new(time: f64) -> Self {
		Self(if time == 0.0 { 0.0 } else { time })
	}
}

impl Eq for TimeKey {}

impl PartialOrd for TimeKey {
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}

impl Ord for TimeKey {
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		self.0.total_cmp(&other.0)
	}
}
use crate::property::{PropertySet, Value};
use quercus_render::eval::ClipMetadata;
use std::ffi::CString;

const UNMAPPED_RATE: &str = "OfxImageEffectPropUnmappedFrameRate";
const UNMAPPED_RANGE: &str = "OfxImageEffectPropUnmappedFrameRange";
const UNMAPPED_DEPTH: &str = "OfxImageClipPropUnmappedPixelDepth";
const UNMAPPED_COMPONENTS: &str = "OfxImageClipPropUnmappedComponents";

fn frame_bounds([start, end]: [f64; 2], rate: f64) -> [f64; 2] {
	// Timeline intervals are half open. OFX reports the last available frame.
	let first = start * rate;
	let count = ((end - start) * rate - 1e-9).ceil().max(1.0);
	[first, first + count - 1.0]
}

fn set_range(props: &PropertySet, name: &str, [min, max]: [f64; 2]) {
	props.define(name, vec![Value::Double(min), Value::Double(max)]);
}

fn format_names(format: i32, channels: i32) -> (&'static str, &'static str) {
	let depth = match format {
		0 => "OfxBitDepthByte",
		2 => "OfxBitDepthShort",
		3 => "OfxBitDepthHalf",
		_ => "OfxBitDepthFloat",
	};
	let comps = match channels {
		1 => "OfxImageComponentAlpha",
		3 => "OfxImageComponentRGB",
		_ => "OfxImageComponentRGBA",
	};
	(depth, comps)
}

// Repeated clipGetImage requests can use different regions and depths. Only
// memoize the immutable working raster, never a plugin-owned writable image.
// Keep temporal lookups uncached to bound retained memory per clip.
struct InputSample {
	texture: crate::render::Texture,
	current: bool,
	// Only the native full-frame RGBA32F input is eligible. OFX inputs
	// are read-only. Each fetch still gets a distinct property set.
	cuda: std::sync::Mutex<Option<std::sync::Arc<dyn crate::host::CudaMemory>>>,
	readback: std::sync::Mutex<Option<std::sync::Arc<crate::render::InputReadback>>>,
}

impl InputSample {
	fn fetch(&self) -> crate::error::Result<std::sync::Arc<crate::render::InputReadback>> {
		let mut cached = self.readback.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(frame) = cached.as_ref() {
			return Ok(frame.clone());
		}
		let frame = std::sync::Arc::new(crate::render::InputReadback::fetch(&self.texture)?);
		if self.current && frame.0.data.len() <= 128 * 1024 * 1024 {
			*cached = Some(frame.clone());
		}
		Ok(frame)
	}
}

/// A clip instance.
#[repr(C)]
pub struct ClipInstance {
	/// Instance-level clip properties (current components/bit depth/pixel aspect;
	/// negotiated results are written here; offset 0, handle convention).
	pub props: PropertySet,
	/// The clip name.
	pub name: String,
	/// Input textures keyed by OFX time in seconds. Replaced as one snapshot for
	/// each render job and released when that job finishes.
	input_frames: std::sync::Mutex<BTreeMap<TimeKey, std::sync::Arc<InputSample>>>,
	/// The current render time, used by the GL single-texture compatibility path.
	current_time: std::sync::Mutex<f64>,
	/// Frame rate used to expose the cached time domain in OFX frame units.
	input_frame_rate: std::sync::Mutex<f64>,
	pub(crate) continuous_default: i32,
	pub(crate) effect_tiles: std::sync::atomic::AtomicBool,
	/// Linux zero-copy: the GL texture imported from the input's
	/// `OPAQUE_FD` memory (same pixels, no CPU download/upload).
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	input_gl_texture: std::sync::Mutex<Option<crate::gl_bridge::GlMemoryTexture>>,
	/// The current output texture (phase 1's single slot for C++
	/// `output_textures_`; the write-back target of
	/// [`store_output_image`](Self::store_output_image); None for the input clip).
	output_texture: std::sync::Mutex<Option<crate::render::Texture>>,
}

/// Read the negotiated component layout back from the clip properties.
///
/// Reads `OfxImageEffectPropComponents`, written by `getClipPreferences`
/// (`OfxImageComponentRGBA` / `RGB` / `Alpha`); returns `None` when the property
/// is missing, the value is not a string, or the string is unknown. The caller
/// ([`ClipInstance::fetch_image`]) falls back to `Rgba` on `None`.
fn components_from_props(props: &PropertySet) -> Option<crate::image::Components> {
	use crate::property::Value;
	match props.get(crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS, 0)? {
		Value::String(s) => match s.to_string_lossy().as_ref() {
			"OfxImageComponentRGBA" => Some(crate::image::Components::Rgba),
			"OfxImageComponentRGB" => Some(crate::image::Components::Rgb),
			"OfxImageComponentAlpha" => Some(crate::image::Components::Alpha),
			_ => None,
		},
		_ => None,
	}
}

/// IEEE 754 half precision → single precision (a local alias for
/// [`crate::image::f16_to_f32`] that keeps the call sites readable).
fn f16_to_f32(bits: u16) -> f32 {
	crate::image::f16_to_f32(bits)
}

pub(crate) enum Fetch {
	Cpu(crate::image::Image),
	Cuda(crate::image::CudaImage),
}

impl ClipInstance {
	pub(crate) fn optional_mask(&self) -> bool {
		[
			crate::descriptor::CLIP_OPTIONAL,
			crate::descriptor::CLIP_IS_MASK,
		]
		.iter()
		.all(|key| matches!(self.props.get(key, 0), Some(Value::Int(1))))
	}
	/// Instantiate from a descriptor (called by the createInstance path; public:
	/// both the host and tests need to construct clip instances). The instance props
	/// are a deep copy of the descriptor props (HS: ClipBase's instance constructor,
	/// ofxhClip.cpp:57-70 — plugins read supported components etc. during the
	/// instance phase).
	///
	/// ofxColour (M11 §4): the host writes the input clip's
	/// kOfxImageClipPropColourspace as the working space (ACEScg, ofxColour.h
	/// "Hosts should set this property to the colourspace of the input clip.
	/// Typically it will be set to the working colourspace"); the output clip
	/// is written after the GetOutputColourspace action.
	pub fn from_descriptor(desc: &crate::descriptor::ClipDescriptor) -> Self {
		let props = desc.props.clone();
		let name = desc.name.clone();
		if name != "Output" {
			// The working colorspace follows the pipeline setting (project
			// property): ACEScg in the default pipeline, sRGB in the legacy
			// pass-through mode — plugins must be told the true space of the
			// pixels they receive.
			props.set_one(
				crate::host::PROP_CLIP_COLOURSPACE,
				crate::property::Value::String(
					std::ffi::CString::new(quercus_core::color::pipeline_working_ofx_name())
						.unwrap(),
				),
			);
		}
		// OfxImageClipPropConnected (ofxsImageEffect.cpp:1106's
		// `Clip::isConnected()` is a strong read without a default — when this property is missing,
		// plugins with an optional mask clip such as CImg immediately throw
		// PropertyUnknownToHost → MissingHostFeature purple frame). Default 0
		// (not connected); set_input_texture sets it to 1 when an input texture is attached.
		props.set_one(
			crate::host::PROP_CLIP_CONNECTED,
			crate::property::Value::Int(0),
		);
		let continuous_default = i32::from(matches!(
			props.get(PROP_CONTINUOUS_SAMPLES, 0),
			Some(Value::Int(1))
		));
		let clip = Self {
			continuous_default,
			props,
			name,
			effect_tiles: std::sync::atomic::AtomicBool::new(true),
			input_frames: std::sync::Mutex::new(BTreeMap::new()),
			current_time: std::sync::Mutex::new(0.0),
			input_frame_rate: std::sync::Mutex::new(24.0),
			#[cfg(any(target_os = "linux", target_os = "windows"))]
			input_gl_texture: std::sync::Mutex::new(None),
			output_texture: std::sync::Mutex::new(None),
		};
		clip.apply_metadata(&ClipMetadata::default(), None, 0.0, 24.0);
		clip
	}

	/// Install the job domain before preferences. Never infer source duration
	/// from a temporal cache, which only contains the frames needed right now.
	pub(crate) fn apply_metadata(
		&self,
		job: &ClipMetadata,
		texture: Option<&crate::render::Texture>,
		time: f64,
		rate: f64,
	) {
		self.install_metadata(job, texture, time, rate, texture.is_some());
	}

	pub(crate) fn apply_creation_metadata(
		&self,
		job: &ClipMetadata,
		texture: Option<&crate::render::Texture>,
		time: f64,
		rate: f64,
	) {
		self.install_metadata(job, texture, time, rate, true);
	}

	fn install_metadata(
		&self,
		job: &ClipMetadata,
		texture: Option<&crate::render::Texture>,
		time: f64,
		rate: f64,
		has_source: bool,
	) {
		let source = has_source.then(|| job.sources.get(&self.name)).flatten();
		let raw_rate = source
			.map(|s| s.frame_rate)
			.filter(|r| r.is_finite() && *r > 0.0)
			.unwrap_or(rate);
		let duration = source
			.map(|s| s.duration_seconds)
			.filter(|d| d.is_finite() && *d > 0.0);
		let interval = job
			.interval
			.filter(|[a, b]| a.is_finite() && b.is_finite() && a <= b)
			.or_else(|| duration.map(|d| [0.0, d]))
			.unwrap_or([time, time]);
		self.props
			.set_one(PROP_CONTINUOUS_SAMPLES, Value::Int(self.continuous_default));
		let mapped = frame_bounds(interval, rate);
		let raw = frame_bounds(duration.map(|d| [0.0, d]).unwrap_or(interval), raw_rate);
		self.props.set_one(PROP_FRAME_RATE, Value::Double(rate));
		self.props.set_one(UNMAPPED_RATE, Value::Double(raw_rate));
		set_range(&self.props, PROP_FRAME_RANGE, mapped);
		set_range(&self.props, UNMAPPED_RANGE, raw);
		// Unmapped means the upstream image before OFX clip preferences,
		// which may already have been decoded and composited in float.
		let (format, channels) = match texture {
			Some(crate::render::Texture::Cpu(frame)) => (frame.format as i32, frame.channels),
			Some(tex) => (tex.format() as i32, 4),
			None => source
				.map(|s| (s.pixel_format, s.channels))
				.unwrap_or((4, 4)),
		};
		let (depth, components) = format_names(format, channels);
		self.props
			.set_one(UNMAPPED_DEPTH, Value::String(CString::new(depth).unwrap()));
		self.props.set_one(
			UNMAPPED_COMPONENTS,
			Value::String(CString::new(components).unwrap()),
		);
	}

	pub(crate) fn set_output_preferences(&self, rate: f64, continuous: i32) {
		self.props.set_one(PROP_FRAME_RATE, Value::Double(rate));
		self.props
			.set_one(PROP_CONTINUOUS_SAMPLES, Value::Int(continuous));
	}

	pub(crate) fn negotiated_channels(&self) -> i32 {
		components_from_props(&self.props)
			.unwrap_or(crate::image::Components::Rgba)
			.channel_count() as i32
	}

	/// Write the negotiated pixel format (the props side of C++
	/// `OliveClipInstance::setParams`: setPixelDepth/setComponents,
	/// oliveclip.cpp:700-709). `format` is olive::PixelFormat::Format
	/// (0=u8, 2=u16, 3=f16, 4=f32); `channels` is the component count.
	pub fn set_video_params(&self, format: i32, channels: i32) {
		let (depth, comps) = format_names(format, channels);
		self.props.set_one(
			crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH,
			crate::property::Value::String(std::ffi::CString::new(depth).unwrap()),
		);
		self.props.set_one(
			crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS,
			crate::property::Value::String(std::ffi::CString::new(comps).unwrap()),
		);
	}

	/// Write the negotiated RoD (region of definition).
	///
	/// `rod` holds the four bounds in canonical (OFX canonical) pixel coordinates,
	/// written as `x1, y1, x2, y2` into `OfxImageEffectPropRegionOfDefinition`; the
	/// image effect suite's `clipGetRegionOfDefinition` reads them back, so the
	/// written value must match the image bounds [`Self::fetch_image`] actually
	/// returns. C++ `setRegionOfDefinition` stores a map keyed by time, whereas this
	/// driver has one slot per frame and `_time` is currently unused; repeated calls
	/// overwrite the previous value.
	pub fn set_region_of_definition(&self, rod: OfxRectD, _time: f64) {
		use crate::property::Value;
		self.props.define(
			"OfxImageEffectPropRegionOfDefinition",
			vec![
				Value::Double(rod.x1),
				Value::Double(rod.y1),
				Value::Double(rod.x2),
				Value::Double(rod.y2),
			],
		);
	}

	/// Attach one current input texture and sync OFX's "connected" state.
	///
	/// `Some` sets `OfxImageClipPropConnected` to 1 and `None` sets it to 0 (an
	/// optional mask clip has no input, so the plugin side's `Clip::isConnected()`
	/// returns false). Called by the param/render bridge when the input value of
	/// this clip changes on the quercusnode side; texture ownership moves into the
	/// clip. Use `set_input_frames` when a render job supplies temporal inputs.
	pub fn set_input_texture(&self, texture: Option<crate::render::Texture>, time: f64) {
		self.set_input_frames(
			texture.into_iter().map(|texture| (time, texture)),
			24.0,
			time,
		);
	}

	/// Replaces the clip's input snapshot with a time-keyed set of frames.
	pub fn set_input_frames(
		&self,
		frames: impl IntoIterator<Item = (f64, crate::render::Texture)>,
		frame_rate: f64,
		current_time: f64,
	) {
		let frame_rate = if frame_rate.is_finite() && frame_rate > 0.0 {
			frame_rate
		} else {
			24.0
		};
		let mut snapshot = BTreeMap::new();
		for (time, texture) in frames {
			if time.is_finite() {
				snapshot.insert(
					TimeKey::new(time),
					std::sync::Arc::new(InputSample {
						texture,
						current: time == current_time,
						cuda: Default::default(),
						readback: Default::default(),
					}),
				);
			}
		}
		let connected = i32::from(!snapshot.is_empty());
		self.props.set_one(
			crate::host::PROP_CLIP_CONNECTED,
			crate::property::Value::Int(connected),
		);
		*self.current_time.lock().unwrap_or_else(|e| e.into_inner()) = current_time;
		*self
			.input_frame_rate
			.lock()
			.unwrap_or_else(|e| e.into_inner()) = frame_rate;
		*self.input_frames.lock().unwrap_or_else(|e| e.into_inner()) = snapshot;
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	pub(crate) fn is_current_sample(&self, time: f64) -> bool {
		let current = *self.current_time.lock().unwrap_or_else(|e| e.into_inner());
		let rate = *self
			.input_frame_rate
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		(current - time).abs() * rate < 1e-9
	}

	/// Two fields may share a frame allocation. An explicitly supplied sample wins.
	pub(crate) fn alias_second_field(&self, time: f64, rate: f64) {
		let mut frames = self.input_frames.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(frame) = frames.get(&TimeKey::new(time)).cloned() {
			frames
				.entry(TimeKey::new(time + 0.5 / rate))
				.or_insert(frame);
		}
	}
	/// Returns whether this job supplied an input frame at exactly `time`.
	pub fn has_input_time(&self, time: f64) -> bool {
		self.input_at_time(time).is_some()
	}

	fn input_at_time(&self, time: f64) -> Option<std::sync::Arc<InputSample>> {
		let key = TimeKey::new(time);
		let frame_rate = *self
			.input_frame_rate
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		let frames = self.input_frames.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(texture) = frames.get(&key) {
			return Some(texture.clone());
		}
		// The host and plug-in may perform the same frame/second conversion in
		// a different order. Tolerate one nanosecond, never a different frame.
		frames
			.iter()
			.filter(|(candidate, _)| (candidate.0 - time).abs() * frame_rate < 1e-9)
			.min_by(|(a, _), (b, _)| (a.0 - time).abs().total_cmp(&(b.0 - time).abs()))
			.map(|(_, texture)| texture.clone())
	}

	/// Releases every input frame attached for the current render job.
	pub fn clear_input_frames(&self) {
		self.input_frames
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.clear();
	}

	/// Linux zero-copy: attach the GL texture imported from this clip's
	/// GPU input. `clipLoadTexture` then returns its real name without a
	/// `fetch_image` download.
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	pub fn set_input_gl_texture(&self, texture: Option<crate::gl_bridge::GlMemoryTexture>) {
		*self
			.input_gl_texture
			.lock()
			.unwrap_or_else(|e| e.into_inner()) = texture;
	}

	/// Linux zero-copy: the attached GL texture's `(name, width, height)`.
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	pub fn input_gl_texture_info(&self) -> Option<(i32, i32, i32)> {
		self.input_gl_texture
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.as_ref()
			.map(|t| (t.name, t.width, t.height))
	}

	/// A clone of the current input texture (keeps the backend token alive; used by
	/// the zero-copy input branch).
	pub fn input_texture_value(&self) -> Option<crate::render::Texture> {
		let time = *self.current_time.lock().unwrap_or_else(|e| e.into_inner());
		self.input_at_time(time).map(|t| t.texture.clone())
	}

	/// Attach this clip's output texture (passed in by the render driver after it
	/// creates one per frame).
	///
	/// `texture` ownership moves into the clip; `None` disconnects the output (this
	/// clip no longer produces image). C++ `setOutputTexture` stores multiple slots
	/// keyed by time; this driver's Phase 1 has a single slot, so `_time` is
	/// currently unused and per-frame texture selection is left to `// [P2]`.
	///
	/// Symmetric with the input side of [`Self::fetch_image`]: the output side is
	/// read by the image effect suite's `clipGetOutputTexture`/write-back path.
	pub fn set_output_texture(&self, texture: Option<crate::render::Texture>, _time: f64) {
		*self
			.output_texture
			.lock()
			.unwrap_or_else(|e| e.into_inner()) = texture;
	}

	pub(crate) fn supports_tiles(&self) -> bool {
		self.effect_tiles.load(std::sync::atomic::Ordering::Relaxed)
			&& !matches!(
				self.props.get(crate::host::PROP_SUPPORTS_TILES, 0),
				Some(Value::Int(0))
			)
	}

	pub(crate) fn pixel_aspect(&self) -> f64 {
		match self.props.get("OfxImagePropPixelAspectRatio", 0) {
			Some(Value::Double(par)) if par.is_finite() && par > 0. => par,
			_ => 1.,
		}
	}

	/// Fetch this clip's image at `time` (the host side of OFX clipGetImage).
	/// CPU path: read back the quercusrender texture into a [`crate::image::Image`]
	/// (pixel format per the negotiated result, F32 throughout the chain).
	/// `// [P2]` GL path: clipLoadTexture semantics are extended here.
	///
	/// Input frames may be U8/U16/F16/F32: non-F32 input is normalized to F32
	/// (matching oliveclip.cpp setInputTexture's format-conversion path); NaN/Inf
	/// values encountered during the conversion are scrubbed to 0 (oliveclip.cpp
	/// copy_pixels' scrub). Canonical regions are clipped to the scaled raster.
	pub fn fetch_image(
		&self,
		time: f64,
		scale: RenderScale,
		region: Option<OfxRectD>,
	) -> crate::error::Result<crate::image::Image> {
		self.fetch_with_depth(time, scale, region, true)
	}
	pub(crate) fn fetch_with_depth(
		&self,
		time: f64,
		scale: RenderScale,
		region: Option<OfxRectD>,
		negotiated_depth: bool,
	) -> crate::error::Result<crate::image::Image> {
		match self.fetch_target(time, scale, region, negotiated_depth, None)? {
			Fetch::Cpu(image) => Ok(image),
			Fetch::Cuda(_) => unreachable!("no CUDA target requested"),
		}
	}

	pub(crate) fn fetch_target(
		&self,
		time: f64,
		scale: RenderScale,
		region: Option<OfxRectD>,
		negotiated_depth: bool,
		cuda: Option<Option<*mut std::ffi::c_void>>,
	) -> crate::error::Result<Fetch> {
		use crate::error::Error;
		use crate::render::PIXEL_FORMAT_F32;

		if !(0. < scale.x && scale.x <= 2. && 0. < scale.y && scale.y <= 2.) {
			return Err(Error::Invalid);
		}
		if region.is_some_and(|r| {
			![r.x1, r.y1, r.x2, r.y2].iter().all(|v| v.is_finite()) || r.x1 >= r.x2 || r.y1 >= r.y2
		}) {
			return Err(Error::Failed("invalid canonical image region".into()));
		}
		if !time.is_finite() {
			return Err(Error::Failed("clip image time must be finite".into()));
		}
		let sample = self.input_at_time(time).ok_or(Error::NotFound)?;
		let texture = &sample.texture;
		// Placeholder texture (dummy): treated as no input.
		if texture.is_dummy() {
			return Err(Error::NotFound);
		}
		// OFX row zero is the bottom of the picture. Convert all attached
		// sources to that orientation for the duration of a fielded pass.
		let fielded=crate::suites::current_output().is_some_and(|out|matches!(out.props().get("OfxImagePropField",0),Some(crate::property::Value::String(f)) if f.to_bytes()!=b"OfxFieldNone"));
		let par = self.pixel_aspect();
		let graph = crate::render_driver::graph_scale();
		let sampling = RenderScale {
			x: scale.x / graph.x,
			y: scale.y / graph.y,
		};
		let (width, height) = texture.size();
		if region.is_some_and(|r| {
			r.x2 <= 0.
				|| r.y2 <= 0.
				|| r.x1 * graph.x >= width as f64 * par
				|| r.y1 * graph.y >= height as f64
		}) {
			return Err(Error::NotFound);
		}
		if width <= 0 || height <= 0 {
			return Err(Error::Invalid);
		}
		let rod = OfxRectD {
			x1: 0.,
			y1: 0.,
			x2: (width as f64 * sampling.x).ceil(),
			y2: (height as f64 * sampling.y).ceil(),
		};
		// OFX requests are canonical. Enclose fractional edges in pixel space.
		let bounds = region
			.filter(|_| !fielded && self.supports_tiles())
			.map_or(rod, |r| OfxRectD {
				x1: (r.x1 * scale.x / par).floor().max(0.),
				y1: (r.y1 * scale.y).floor().max(0.),
				x2: (r.x2 * scale.x / par).ceil().min(rod.x2),
				y2: (r.y2 * scale.y).ceil().min(rod.y2),
			});
		if bounds.x1 >= bounds.x2 || bounds.y1 >= bounds.y2 {
			return Err(Error::NotFound);
		}
		if rod.x2 > i32::MAX as f64 || rod.y2 > i32::MAX as f64 {
			return Err(Error::Invalid);
		}
		let w = (bounds.x2 - bounds.x1) as usize;
		let h = (bounds.y2 - bounds.y1) as usize;
		let components =
			components_from_props(&self.props).unwrap_or(crate::image::Components::Rgba);
		let channels = components.channel_count();
		let negotiated = self
			.props
			.get(crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH, 0)
			.and_then(|v| match v {
				crate::property::Value::String(s) => {
					crate::image::BitDepth::from_ofx(&s.to_string_lossy())
				}
				_ => None,
			})
			.unwrap_or(crate::image::BitDepth::Float);
		#[cfg(all(
			target_os = "linux",
			target_pointer_width = "64",
			target_endian = "little"
		))]
		if cuda.is_some()
			&& !fielded
			&& sampling.x == 1.
			&& sampling.y == 1.
			&& components == crate::image::Components::Rgba
			&& negotiated == crate::image::BitDepth::Float
			&& w == width as usize
			&& h == height as usize
			&& w % 16 == 0
			&& std::env::var_os("QUERCUS_OFX_CUDA_INPUT_HOST").is_none()
		{
			if let crate::render::Texture::Gpu {
				ctx,
				token,
				format: quercus_core::PixelFormat::F32,
				..
			} = texture
			{
				if let Some(gpu) = ctx
					.as_any()
					.and_then(|a| a.downcast_ref::<quercus_core::backend::GpuContext>())
					.filter(|g| g.is_working_texture(*token) && g.ofx_zerocopy_enabled())
				{
					let bytes = w * h * 16;
					let mut cache = sample.cuda.lock().unwrap_or_else(|e| e.into_inner());
					if let Some(memory) = cache
						.clone()
						.or_else(|| crate::host::CudaBuffer::from_gpu(gpu, *token, bytes))
					{
						if sample.current && bytes <= 128 * 1024 * 1024 {
							*cache = Some(memory.clone());
						}
						let image = crate::image::CudaImage::device_rgba(memory, bounds);
						crate::image::Image::set_geometry_props(&image.props, par, scale, rod);
						if std::env::var_os("QUERCUS_OFX_TRANSFER_TRACE").is_some() {
							eprintln!("[ofx] Vulkan -> CUDA device buffer {w}x{h}");
						}
						return Ok(Fetch::Cuda(image));
					}
				}
			}
		}
		// Borrow CPU pixels or share one GPU readback within this sample.
		let downloaded;
		let frame = match texture {
			crate::render::Texture::Cpu(frame) => frame,
			_ => {
				downloaded = sample.fetch()?;
				&downloaded.0
			}
		};
		let params = frame.video_params();
		if frame.width != width || frame.height != height {
			return Err(Error::Invalid);
		}
		let format = params.format;
		if format != PIXEL_FORMAT_F32
			&& format != crate::render::PIXEL_FORMAT_U8
			&& format != quercus_core::PixelFormat::U16 as i32
			&& format != quercus_core::PixelFormat::F16 as i32
		{
			return Err(Error::Failed(format!(
				"input frame format {format} not supported (only U8/U16/F16/F32)"
			)));
		}
		let source_channels = usize::try_from(frame.channels).map_err(|_| Error::Invalid)?;
		if !(1..=4).contains(&source_channels) || w > i32::MAX as usize / (channels * 4) {
			return Err(Error::Invalid);
		}
		let src_bpc = match format {
			f if f == crate::render::PIXEL_FORMAT_U8 => 1,
			f if f == quercus_core::PixelFormat::U16 as i32 => 2,
			f if f == quercus_core::PixelFormat::F16 as i32 => 2,
			_ => 4,
		};
		let row = frame.linesize_bytes();
		let src_bytes = frame.data.as_slice();
		if row
			.checked_mul(height as usize)
			.is_none_or(|len| len > src_bytes.len())
			|| row < (width as usize).saturating_mul(source_channels * src_bpc)
		{
			return Err(Error::Invalid);
		}
		if w.checked_mul(h)
			.and_then(|n| n.checked_mul(channels * 4))
			.is_none_or(|n| n > isize::MAX as usize)
		{
			return Err(Error::Invalid);
		}
		// Device upload is synchronous with respect to the borrowed bytes.
		// Only the exact native layout can skip staging. Nonfinite inputs
		// still go through the scrubber, as do tiles and converted layouts.
		if let Some(stream) = cuda {
			if !fielded
				&& format == PIXEL_FORMAT_F32
				&& source_channels == 4
				&& components == crate::image::Components::Rgba
				&& negotiated == crate::image::BitDepth::Float
				&& sampling.x == 1.
				&& sampling.y == 1.
				&& w == width as usize
				&& h == height as usize
				&& row == w * 16
				&& src_bytes.len() == row * h
			{
				let mut cache = sample.cuda.lock().unwrap_or_else(|e| e.into_inner());
				if cache.is_some()
					|| src_bytes
						.as_chunks::<4>()
						.0
						.iter()
						.fold(0_u32, |bad, bytes| {
							bad | u32::from(!f32::from_le_bytes(*bytes).is_finite())
						})
						== 0
				{
					let image = crate::image::CudaImage::upload_rgba(
						src_bytes,
						bounds,
						stream,
						(sample.current && src_bytes.len() <= 128 * 1024 * 1024)
							.then_some(&mut *cache),
					)?;
					crate::image::Image::set_geometry_props(&image.props, par, scale, rod);
					return Ok(Fetch::Cuda(image));
				}
			}
		}
		let mut image =
			crate::image::Image::allocate(crate::image::BitDepth::Float, components, bounds);
		let dst = image.data.as_mut_slice();
		let mut scrubbed = false;
		// Sample pixel centres on the full-frame grid so tiles share their phase.
		for y in 0..h {
			let sy =
				(((bounds.y1 + y as f64 + 0.5) / sampling.y) as usize).min(height as usize - 1);
			let s = if fielded {
				height as usize - 1 - sy
			} else {
				sy
			} * row;
			// At native density RGBA floats are already in the negotiated layout.
			// Keep the per-row origin (tiles, padding and field order), and scrub
			// non-finite channels without resampling or clamping HDR values.
			if format == PIXEL_FORMAT_F32
				&& source_channels == 4
				&& channels == 4
				&& sampling.x == 1.
				&& bounds.x1 >= 0.
				&& bounds.x1.fract() == 0.
				&& bounds.x1 + w as f64 <= width as f64
			{
				let start = s + bounds.x1 as usize * 16;
				let from = &src_bytes[start..start + w * 16];
				let into = &mut dst[y * w * 16..(y + 1) * w * 16];
				for (src, dest) in from.chunks_exact(4).zip(into.chunks_exact_mut(4)) {
					let bits = u32::from_le_bytes(src.try_into().unwrap());
					let finite = bits & 0x7f80_0000 != 0x7f80_0000;
					scrubbed |= !finite;
					dest.copy_from_slice(&if finite { bits } else { 0 }.to_le_bytes());
				}
				continue;
			}
			for x in 0..w {
				let sx =
					(((bounds.x1 + x as f64 + 0.5) / sampling.x) as usize).min(width as usize - 1);
				for channel in 0..channels {
					let d = ((y * w + x) * channels + channel) * 4;
					let c = if channels == 1 && source_channels == 4 {
						3
					} else {
						channel
					};
					if c >= source_channels {
						let fill = if c == 3 { 1.0_f32 } else { 0. };
						dst[d..d + 4].copy_from_slice(&fill.to_le_bytes());
						continue;
					}
					let i = sx * source_channels + c;
					let v = match format {
						f if f == crate::render::PIXEL_FORMAT_U8 => src_bytes[s + i] as f32 / 255.0,
						f if f == quercus_core::PixelFormat::U16 as i32 => {
							let off = s + i * 2;
							let bits = u16::from_le_bytes([src_bytes[off], src_bytes[off + 1]]);
							bits as f32 / 65535.0
						}
						f if f == quercus_core::PixelFormat::F16 as i32 => {
							let off = s + i * 2;
							let bits = u16::from_le_bytes([src_bytes[off], src_bytes[off + 1]]);
							let v = f16_to_f32(bits);
							if v.is_nan() || v.is_infinite() {
								scrubbed = true;
								0.0
							} else {
								v
							}
						}
						_ => {
							let off = s + i * 4;
							let v = f32::from_le_bytes([
								src_bytes[off],
								src_bytes[off + 1],
								src_bytes[off + 2],
								src_bytes[off + 3],
							]);
							if v.is_nan() || v.is_infinite() {
								scrubbed = true;
								0.0
							} else {
								v
							}
						}
					};

					dst[d..d + 4].copy_from_slice(&v.to_le_bytes());
				}
			}
		}
		if scrubbed {
			eprintln!("[PLUGIN] NaN/Inf scrubbed from input frame data during fetch");
		}
		// Bit-depth negotiation (design constraint: pipeline is ACEScg + F32 end-to-end;
		// when the plugin does not support F32 the input image is converted to the negotiated
		// depth — the output side converts back to F32 in the render driver). The clip props'
		// PixelDepth is written by the negotiation flow (set_video_params); default = F32.
		if negotiated_depth && negotiated != crate::image::BitDepth::Float {
			image = image.convert_depth(negotiated);
		}
		image.set_geometry(par, scale, rod);
		if fielded {
			return crate::render_driver::fields::extract(
				self,
				image,
				par,
				time,
				params.interlacing,
			)
			.map(Fetch::Cpu);
		}
		Ok(Fetch::Cpu(image))
	}

	/// Write the output image back into the quercusrender texture (used by the
	/// caller of [`crate::instance::Instance::render`] once the render finishes).
	///
	/// The output texture is created on the quercusrender side and attached through
	/// [`Self::set_output_texture`] — this function takes that texture's CPU frame
	/// (GPU textures are downloaded through the backend and, after write-back,
	/// uploaded again for `Texture::Gpu` through
	/// [`quercus_core::backend::GpuContextLike::upload`]), validates F32 and the
	/// size against the frame parameters, then copies the image pixels for the whole
	/// frame (F32 throughout the chain; C++ pluginrenderer's `readback/wrap` path is
	/// expressed as a CPU copy in phase 1, GL goes through [`crate::render`]'s
	/// `// [P2]`). With no output texture attached or a dummy texture →
	/// [`crate::error::Error::NotFound`]. On success the texture value is returned
	/// (a clone, released on drop).
	pub fn store_output_image(
		&self,
		image: &crate::image::Image,
	) -> crate::error::Result<crate::render::Texture> {
		use crate::error::Error;
		use crate::render::{texture_get_frame, PIXEL_FORMAT_F32};

		let mut texture = self
			.output_texture
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.clone()
			.ok_or(Error::NotFound)?;
		if texture.is_dummy() {
			return Err(Error::NotFound);
		}
		let mut frame = texture_get_frame(&texture)?;
		let params = frame.video_params();
		if params.format != PIXEL_FORMAT_F32 {
			return Err(Error::Failed(format!(
				"output frame format {} is not F32 (Phase 1 constraint)",
				params.format
			)));
		}
		let (w, h) = (params.width as usize, params.height as usize);
		// Image and frame must match in size (F32 end-to-end; validate width/height/row width/total length).
		let tight = w * image.components().channel_count() * 4;
		if tight != image.row_bytes() || tight * h != image.data.as_slice().len() {
			return Err(Error::Failed(
				"image size does not match the output frame".into(),
			));
		}
		let dst = frame.data_mut();
		if dst.is_null() {
			return Err(Error::Failed("output frame has no data".into()));
		}
		// Row-major copy (destination frame row stride read via linesize — real quercusrender
		// frames may have row padding; same M11 §4 fix as fetch_image).
		let row = frame.linesize_bytes();
		let row = if row > 0 { row } else { tight };
		let dst_bytes = unsafe { std::slice::from_raw_parts_mut(dst, row * h) };
		let pixels = image.data.as_slice();
		for y in 0..h {
			let d = y * row;
			let s = y * tight;
			dst_bytes[d..d + tight].copy_from_slice(&pixels[s..s + tight]);
		}
		// Write back to the destination texture: for a CPU texture `to_frame` is a deep copy, so the
		// modified frame must be put back into the original (same value-model fix as
		// render_driver::write_output_frame); for a GPU destination texture the copy only lands
		// on the downloaded frame, so upload it back through the backend.
		match &mut texture {
			crate::render::Texture::Cpu(f) => {
				*f = std::sync::Arc::new(frame);
			}
			crate::render::Texture::Gpu { token, ctx, .. } => {
				ctx.upload(*token, &frame)
					.map_err(|e| Error::Failed(format!("output texture upload failed: {e}")))?;
			}
			// Unresolved planar textures never become a plugin output target (the decode path resolves them first).
			crate::render::Texture::Planar(_) => {
				return Err(Error::Failed(
					"planar texture cannot be a plugin output target".into(),
				));
			}
		}
		Ok(texture)
	}

	/// The same inclusive frame range visible through the property suite.
	pub fn frame_range(&self) -> crate::error::Result<OfxRangeD> {
		match (
			self.props.get(PROP_FRAME_RANGE, 0),
			self.props.get(PROP_FRAME_RANGE, 1),
		) {
			(Some(Value::Double(min)), Some(Value::Double(max)))
				if min.is_finite() && max.is_finite() && min <= max =>
			{
				Ok(OfxRangeD { min, max })
			}
			_ => Err(crate::error::Error::Invalid),
		}
	}
}

#[cfg(test)]
mod tests;
