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

//! OFX image: an OFX view of a frame buffer (CPU path).
//!
//! Counterpart of the C++ `OliveImage`. Pixel memory is owned by this
//! crate (this was historically a hotspot of memory bugs: ownership
//! must be single, and lifetime is guaranteed by this type).
//! GL texture views are deferred to phase 2 (`// [P2]`).
//!
//! Property writes mirror the C++ `Image::allocate`
//! (image.cpp:132-172) and the HostSupport image property table
//! (HS: ofxhClip.cpp:458-472): Data/RowBytes/Bounds/
//! RegionOfDefinition/Components/PixelDepth/UniqueIdentifier.
//! This struct does not distinguish bounds from ROD (unified), and
//! does not model field/renderScale/pixelAspect/premultiplication
//! (`// [P2]`).

use std::ffi::{c_void, CString};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::host::{CudaBuffer, CudaMemory};
use crate::instance::OfxRectD;
use crate::property::{PropertySet, Value};

// ---- OFX property names (macro strings of ofxCore.h / ofxImageEffect.h) ----

/// kOfxImagePropData (ofxCore.h:1275): pixel data pointer.
pub(crate) const K_IMAGE_PROP_DATA: &str = "OfxImagePropData";
/// kOfxImagePropRowBytes (ofxCore.h:1322): row byte count.
pub(crate) const K_IMAGE_PROP_ROW_BYTES: &str = "OfxImagePropRowBytes";
/// kOfxImagePropBounds (ofxCore.h:1291): pixel coordinates, Int x 4.
pub(crate) const K_IMAGE_PROP_BOUNDS: &str = "OfxImagePropBounds";
/// kOfxImagePropRegionOfDefinition (ofxCore.h:1307): pixel coordinates, Int x 4.
pub(crate) const K_IMAGE_PROP_ROD: &str = "OfxImagePropRegionOfDefinition";
/// kOfxImageEffectPropComponents (ofxImageEffect.h:915).
pub(crate) const K_IMAGE_EFFECT_PROP_COMPONENTS: &str = "OfxImageEffectPropComponents";
/// kOfxImageEffectPropPixelDepth (ofxImageEffect.h:901).
pub(crate) const K_IMAGE_EFFECT_PROP_PIXEL_DEPTH: &str = "OfxImageEffectPropPixelDepth";
/// kOfxImagePropUniqueIdentifier (ofxCore.h:927): host-assigned unique id.
pub(crate) const K_IMAGE_PROP_UNIQUE_ID: &str = "OfxImagePropUniqueIdentifier";

/// Process-wide monotonically increasing id (zero-dependency
/// replacement for HostSupport's UUID generation).
static NEXT_IMAGE_ID: AtomicU64 = AtomicU64::new(0);

/// Pixel bit depth (OFX kOfxBitDepth*; the full pipeline only uses
/// Float, the rest are kept for compatibility).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitDepth {
	/// 8-bit integer (compat).
	Byte,
	/// 16-bit integer (compat).
	Short,
	/// 16-bit half float (compat).
	Half,
	/// 32-bit float (main path).
	Float,
}

impl BitDepth {
	/// The number of bytes one component occupies at this depth: 1 for `Byte`,
	/// 2 for `Short` and `Half`, 4 for `Float`.
	///
	/// Multiplied by the component count it gives the pixel size used for row
	/// strides and buffer sizing in [`Image::allocate`]. Pairs with
	/// [`BitDepth::to_ofx`] / [`BitDepth::from_ofx`], which map the depth to and
	/// from its OFX string.
	pub(crate) fn bytes_per_component(self) -> usize {
		match self {
			BitDepth::Byte => 1,
			BitDepth::Short | BitDepth::Half => 2,
			BitDepth::Float => 4,
		}
	}

	/// OFX bit depth string (kOfxBitDepth*, ofxCore.h:866-880).
	pub(crate) fn to_ofx(self) -> &'static str {
		match self {
			BitDepth::Byte => "OfxBitDepthByte",
			BitDepth::Short => "OfxBitDepthShort",
			BitDepth::Half => "OfxBitDepthHalf",
			BitDepth::Float => "OfxBitDepthFloat",
		}
	}

	/// Parse a kOfxBitDepth* string (the clip-preferences negotiation
	/// value); `None` for unknown depths.
	pub(crate) fn from_ofx(s: &str) -> Option<BitDepth> {
		match s {
			"OfxBitDepthByte" => Some(BitDepth::Byte),
			"OfxBitDepthShort" => Some(BitDepth::Short),
			"OfxBitDepthHalf" => Some(BitDepth::Half),
			"OfxBitDepthFloat" => Some(BitDepth::Float),
			_ => None,
		}
	}
}

/// IEEE 754 half → single (no `half` dependency; subnormals/Inf/NaN
/// follow the standard expansion).
pub(crate) fn f16_to_f32(bits: u16) -> f32 {
	let sign = ((bits >> 15) & 0x1) as u32;
	let exp = ((bits >> 10) & 0x1f) as u32;
	let mant = (bits & 0x3ff) as u32;
	let f32_bits = if exp == 0 {
		if mant == 0 {
			sign << 31
		} else {
			// Subnormal: normalize into the f32 exponent domain.
			let mut m = mant;
			let mut e = 127 - 15;
			while m & 0x400 == 0 {
				m <<= 1;
				e -= 1;
			}
			let m = (m & 0x3ff) << 13;
			(sign << 31) | (((e + 1) as u32) << 23) | m
		}
	} else if exp == 0x1f {
		(sign << 31) | (0xff << 23) | (mant << 13)
	} else {
		(sign << 31) | ((exp + 127 - 15) << 23) | (mant << 13)
	};
	f32::from_bits(f32_bits)
}

/// Converts a single-precision float to its IEEE 754 binary16 bit pattern.
///
/// `value` is any `f32`; the result is the raw `u16` half representation,
/// using round-to-nearest-even so finite values match a hardware/`half`
/// conversion. Overflow saturates to signed infinity, values below the half
/// subnormal range flush to signed zero, and a NaN payload collapses to a
/// quiet NaN with the sign preserved, per the standard. Inverse of
/// [`f16_to_f32`]; used by [`Image::convert_depth`] when a plugin negotiates
/// `Half` output.
pub(crate) fn f32_to_f16(value: f32) -> u16 {
	let bits = value.to_bits();
	let sign = ((bits >> 16) & 0x8000) as u16;
	let exp = ((bits >> 23) & 0xff) as i32;
	let mant = bits & 0x7fffff;
	if exp == 255 {
		// Inf/NaN.
		return sign | 0x7c00 | if mant != 0 { 0x200 } else { 0 };
	}
	let e = exp - 127 + 15;
	if e >= 31 {
		return sign | 0x7c00; // overflow → Inf
	}
	if e <= 0 {
		// Half subnormal or zero.
		if e < -10 {
			return sign;
		}
		let mant = mant | 0x800000;
		let shift = (14 - e) as u32;
		let mut half = (mant >> shift) as u16;
		let halfway = 1u32 << (shift - 1);
		if mant & halfway != 0 && ((half & 1) == 1 || mant & (halfway - 1) != 0) {
			half += 1;
		}
		return sign | half;
	}
	let mut half = ((e as u16) << 10) | ((mant >> 13) as u16);
	let rem = mant & 0x1fff;
	if rem > 0x1000 || (rem == 0x1000 && (half & 1) == 1) {
		half += 1;
	}
	sign | half
}

/// Component layout (OFX kOfxImageComponent*).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Components {
	/// RGBA.
	Rgba,
	/// RGB.
	Rgb,
	/// Single-channel Alpha.
	Alpha,
}

impl Components {
	/// The number of channels this layout stores per pixel: 4 for RGBA, 3 for
	/// RGB, 1 for Alpha.
	///
	/// Used together with [`BitDepth::bytes_per_component`] to size rows and
	/// buffers in [`Image::allocate`]; matches the OFX `kOfxImageComponent*`
	/// counts.
	pub(crate) fn channel_count(self) -> usize {
		match self {
			Components::Rgba => 4,
			Components::Rgb => 3,
			Components::Alpha => 1,
		}
	}

	/// OFX component string (kOfxImageComponent*, ofxImageEffect.h:46-55).
	pub(crate) fn to_ofx(self) -> &'static str {
		match self {
			Components::Rgba => "OfxImageComponentRGBA",
			Components::Rgb => "OfxImageComponentRGB",
			Components::Alpha => "OfxImageComponentAlpha",
		}
	}
}

/// A single frame. `data` is row-major; the row stride may be padded
/// for alignment; bounds are in pixel coordinates.
/// `#[repr(C)]` with `props` at offset 0 (handle convention,
/// see [`crate::suites::tag`]).
#[repr(C)]
pub struct Image {
	/// Image-level properties (bounds, row bytes, depth, components,
	/// unique identifier).
	pub props: PropertySet,
	/// Pixel buffer (length = row_bytes * height).
	pub data: Vec<u8>,
	/// Bit depth.
	depth: BitDepth,
	/// Components.
	components: Components,
	/// Pixel bounds.
	bounds: OfxRectD,
	/// Row byte count.
	row_bytes: usize,
}

impl Image {
	/// Allocate by format (zero-initialized pixels).
	///
	/// Property writes mirror the C++ `Image::allocate`
	/// (image.cpp:156-172): Data/RowBytes/Bounds/RegionOfDefinition/
	/// Components/PixelDepth; UniqueIdentifier is also written per the
	/// image property table (HS: ofxhClip.cpp:470).
	/// ROD is unified with bounds (this struct does not distinguish
	/// the two; both are pixel coordinates). A zero-size or inverted
	/// rectangle yields an empty buffer (mirrors the
	/// `buffer_size < 0 -> 0` guard in image.cpp:147-149).
	pub fn allocate(depth: BitDepth, components: Components, bounds: OfxRectD) -> Self {
		let (row_bytes, height) = Self::layout(depth, components, bounds);
		let mut data = vec![0u8; row_bytes * height];
		let props = Self::make_props(
			depth,
			components,
			bounds,
			row_bytes,
			data.as_mut_ptr() as *mut c_void,
		);
		Self {
			props,
			data,
			depth,
			components,
			bounds,
			row_bytes,
		}
	}

	fn layout(depth: BitDepth, components: Components, bounds: OfxRectD) -> (usize, usize) {
		let (w, h) = {
			let width = (bounds.x2 - bounds.x1).round();
			let height = (bounds.y2 - bounds.y1).round();
			if width > 0.0 && height > 0.0 {
				(width as usize, height as usize)
			} else {
				(0, 0)
			}
		};
		(
			w * components.channel_count() * depth.bytes_per_component(),
			h,
		)
	}

	fn make_props(
		depth: BitDepth,
		components: Components,
		bounds: OfxRectD,
		row_bytes: usize,
		data: *mut c_void,
	) -> PropertySet {
		let props = PropertySet::new();
		props.define(K_IMAGE_PROP_DATA, vec![Value::Pointer(data)]);
		props.define(K_IMAGE_PROP_ROW_BYTES, vec![Value::Int(row_bytes as i32)]);
		let b = |v: f64| Value::Int(v.round() as i32);
		props.define(
			K_IMAGE_PROP_BOUNDS,
			vec![b(bounds.x1), b(bounds.y1), b(bounds.x2), b(bounds.y2)],
		);
		props.define(
			K_IMAGE_PROP_ROD,
			vec![b(bounds.x1), b(bounds.y1), b(bounds.x2), b(bounds.y2)],
		);
		props.define(
			K_IMAGE_EFFECT_PROP_COMPONENTS,
			vec![Value::String(CString::new(components.to_ofx()).unwrap())],
		);
		props.define(
			K_IMAGE_EFFECT_PROP_PIXEL_DEPTH,
			vec![Value::String(CString::new(depth.to_ofx()).unwrap())],
		);
		props.define(
			K_IMAGE_PROP_UNIQUE_ID,
			vec![Value::String(unique_identifier())],
		);
		// OfxPropType="OfxTypeImage": the image instance's type identifier (required by the support
		// library's validateImageBaseProperties, with a checkable default value).
		props.define(
			"OfxPropType",
			vec![Value::String(
				std::ffi::CString::new("OfxTypeImage").unwrap(),
			)],
		);
		// OFX required image properties (strong reads without defaults in the support library's
		// ImageBase/Image constructors; missing → PropertyUnknownToHost → MissingHostFeature purple frame):
		// square pixels 1.0; premultiplied declaration (this pipeline treats alpha as premultiplied); no field.
		props.define("OfxImagePropPixelAspectRatio", vec![Value::Double(1.0)]);
		props.define(
			"OfxImageEffectPropPreMultiplication",
			// the real string value of kOfxImagePreMultiplied is
			// "OfxImageAlphaPremultiplied" (ofxImageEffect.h);
			// ofxs mapStrToPreMultiplicationEnum accepts only these three exact values.
			vec![Value::String(
				std::ffi::CString::new("OfxImageAlphaPremultiplied").unwrap(),
			)],
		);
		props.define(
			"OfxImagePropField",
			vec![Value::String(
				std::ffi::CString::new("OfxFieldNone").unwrap(),
			)],
		);
		// OfxImageEffectPropRenderScale: openfx-misc's
		// checkBadRenderScaleOrField compares the render params against it (1:1).
		props.define(
			"OfxImageEffectPropRenderScale",
			vec![Value::Double(1.0), Value::Double(1.0)],
		);
		props
	}

	pub(crate) fn set_geometry(
		&self,
		par: f64,
		scale: crate::instance::RenderScale,
		rod: OfxRectD,
	) {
		Self::set_geometry_props(&self.props, par, scale, rod);
	}

	pub(crate) fn set_geometry_props(
		props: &PropertySet,
		par: f64,
		scale: crate::instance::RenderScale,
		rod: OfxRectD,
	) {
		props.set_one("OfxImagePropPixelAspectRatio", Value::Double(par));
		props.define(
			"OfxImageEffectPropRenderScale",
			vec![Value::Double(scale.x), Value::Double(scale.y)],
		);
		props.define(
			K_IMAGE_PROP_ROD,
			[rod.x1, rod.y1, rod.x2, rod.y2]
				.map(|v| Value::Int(v as i32))
				.to_vec(),
		);
	}

	/// Pixel bounds (canonical coordinates; the Image keeps bounds and
	/// ROD unified).
	pub fn bounds(&self) -> OfxRectD {
		self.bounds
	}

	/// The image's pixel bit depth (Byte, Short, Half or Float).
	///
	/// One component occupies `BitDepth::bytes_per_component` bytes. The
	/// pipeline works in `Float` throughout; plugins that negotiate another depth
	/// see converted buffers (see `Image::convert_depth`).
	pub fn depth(&self) -> BitDepth {
		self.depth
	}

	/// The image's component layout (RGBA, RGB or Alpha).
	///
	/// Fixed at allocation time by [`Image::allocate`]. Together with
	/// [`Self::depth`] it determines the bytes per pixel, and through
	/// `Components::channel_count` how many samples a row holds.
	pub fn components(&self) -> Components {
		self.components
	}

	/// The number of bytes in one pixel row.
	///
	/// [`Image::allocate`] sets this to `width * components.channel_count() *
	/// depth.bytes_per_component()`; the struct allows a padded stride, so stride
	/// over [`Self::pixels`] with this value rather than recomputing the width
	/// from the bounds.
	pub fn row_bytes(&self) -> usize {
		self.row_bytes
	}

	/// Convert the pixel buffer to another bit depth. The pipeline's
	/// working format is ACEScg + F32 end to end; an OFX plugin that
	/// negotiates Byte/Short/Half gets its inputs converted down before
	/// the render action and its output converted back afterwards
	/// (values are [0,1]-normalized across depths; same-depth calls just
	/// re-allocate and copy).
	pub(crate) fn convert_depth(&self, depth: BitDepth) -> Image {
		let mut out = Image::allocate(depth, self.components, self.bounds);
		if depth == self.depth {
			out.data.copy_from_slice(&self.data);
			return out;
		}
		let sb = self.depth.bytes_per_component();
		let n = self.data.len() / sb;
		let read = |i: usize| -> f32 {
			let o = i * sb;
			match self.depth {
				BitDepth::Byte => self.data[o] as f32 / 255.0,
				BitDepth::Short | BitDepth::Half => {
					let bits = u16::from_le_bytes([self.data[o], self.data[o + 1]]);
					if self.depth == BitDepth::Half {
						f16_to_f32(bits)
					} else {
						bits as f32 / 65535.0
					}
				}
				BitDepth::Float => f32::from_le_bytes(self.data[o..o + 4].try_into().unwrap()),
			}
		};
		let ob = depth.bytes_per_component();
		let od = &mut out.data;
		for i in 0..n {
			let v = read(i);
			let o = i * ob;
			match depth {
				BitDepth::Byte => od[o] = (v.clamp(0.0, 1.0) * 255.0).round() as u8,
				BitDepth::Short => {
					let q = (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
					od[o..o + 2].copy_from_slice(&q.to_le_bytes());
				}
				BitDepth::Half => {
					od[o..o + 2].copy_from_slice(&f32_to_f16(v).to_le_bytes());
				}
				BitDepth::Float => od[o..o + 4].copy_from_slice(&v.to_le_bytes()),
			}
		}
		out
	}
}

/// An OFX image whose pixel allocation resides in CUDA device memory.
///
/// The property set has the same layout and metadata as a CPU [`Image`], but
/// `OfxImagePropData` contains the device pointer. The allocation remains
/// alive through `memory` until every image handle and the render driver have
/// released their references.
pub struct CudaImage {
	/// OFX metadata; `OfxImagePropData` points to CUDA device memory.
	pub props: PropertySet,
	memory: Arc<dyn CudaMemory>,
	depth: BitDepth,
	components: Components,
	bounds: OfxRectD,
}

impl CudaImage {
	/// For GPU graphs, bypass the temporary CPU frame and queue.write_texture copy.
	pub(crate) fn stage_output(
		&self,
		src: &crate::render::Texture,
		timestamp: quercus_core::Rational,
	) -> Option<crate::render::Texture> {
		use crate::render::Texture;
		let Texture::Gpu { ctx, .. } = src else {
			return None;
		};
		let gpu = ctx
			.as_any()?
			.downcast_ref::<quercus_core::backend::GpuContext>()?;
		let (w, h) = src.size();
		if self.depth != BitDepth::Float
			|| self.components != Components::Rgba
			|| self.bounds.x1 != 0.
			|| self.bounds.y1 != 0.
			|| self.bounds.x2 != w as f64
			|| self.bounds.y2 != h as f64
			|| w % 16 != 0
		{
			return None;
		}
		let token = gpu.create_texture(w, h).ok()?;
		let texture = Texture::gpu(ctx.clone(), token, w, h, quercus_core::PixelFormat::F32)
			.with_timestamp(timestamp);
		#[cfg(target_os = "linux")]
		if std::env::var_os("QUERCUS_OFX_CUDA_STAGE_HOST").is_none()
			&& self.memory.stage_device(gpu, token)
		{
			if std::env::var_os("QUERCUS_OFX_TRACE").is_some() {
				eprintln!("[ofx] CUDA -> Vulkan device buffer {w}x{h}");
			}
			return Some(texture);
		}
		gpu.stage_working_pixels(token, |mut view| {
			// SAFETY: the exclusive mapping stays alive for this synchronous transfer.
			unsafe {
				self.memory
					.copy_to_host(view.as_raw_element_ptr().as_ptr(), view.len())
			}
		})
		.then_some(texture)
	}

	/// Allocates and zeroes a CUDA image directly in device memory.
	///
	/// This output path does not create a temporary CPU image or perform a
	/// host-to-device copy. Metadata is built with the same helper as CPU images.
	pub fn allocate(
		depth: BitDepth,
		components: Components,
		bounds: OfxRectD,
		stream: Option<*mut c_void>,
	) -> Result<Self> {
		let (row_bytes, height) = Image::layout(depth, components, bounds);
		let size = row_bytes
			.checked_mul(height)
			.ok_or_else(|| Error::Failed("CUDA image dimensions overflow".into()))?;
		if size == 0 {
			return Err(Error::Failed("cannot allocate an empty CUDA image".into()));
		}
		let memory = CudaBuffer::zeroed(size, stream)?;
		let props = Image::make_props(
			depth,
			components,
			bounds,
			row_bytes,
			memory.device_ptr() as usize as *mut c_void,
		);
		Ok(Self {
			props,
			memory,
			depth,
			components,
			bounds,
		})
	}

	/// Upload a validated full-frame float raster without staging a second CPU image.
	pub(crate) fn upload_rgba(
		bytes: &[u8],
		bounds: OfxRectD,
		stream: Option<*mut c_void>,
		cache: Option<&mut Option<Arc<dyn CudaMemory>>>,
	) -> Result<Self> {
		let depth = BitDepth::Float;
		let components = Components::Rgba;
		let (row_bytes, height) = Image::layout(depth, components, bounds);
		if bytes.is_empty() || row_bytes.checked_mul(height) != Some(bytes.len()) {
			return Err(Error::Invalid);
		}
		// from_bytes synchronizes the upload before returning, including
		// when a plugin requests this input from multiple threads.
		let memory = match cache {
			Some(Some(memory)) => memory.clone(),
			slot => {
				let memory = CudaBuffer::from_bytes(bytes, stream)?;
				if let Some(slot) = slot {
					*slot = Some(memory.clone());
				}
				memory
			}
		};
		Ok(Self::device_rgba(memory, bounds))
	}

	pub(crate) fn device_rgba(memory: Arc<dyn CudaMemory>, bounds: OfxRectD) -> Self {
		let depth = BitDepth::Float;
		let components = Components::Rgba;
		let (row_bytes, _) = Image::layout(depth, components, bounds);
		let props = Image::make_props(
			depth,
			components,
			bounds,
			row_bytes,
			memory.device_ptr() as usize as *mut c_void,
		);
		Self {
			props,
			memory,
			depth,
			components,
			bounds,
		}
	}

	/// Uploads an existing CPU image, preserving its negotiated metadata.
	pub fn from_image(image: &Image) -> Result<Self> {
		Self::from_image_on_stream(image, None)
	}

	/// Uploads an image and waits only for the supplied stream before the CPU
	/// source storage can be released.
	pub fn from_image_on_stream(image: &Image, stream: Option<*mut c_void>) -> Result<Self> {
		let memory = CudaBuffer::from_bytes(image.data.as_slice(), stream)?;
		Ok(Self::from_image_with_memory(image, memory))
	}

	pub(crate) fn from_image_with_memory(image: &Image, memory: Arc<dyn CudaMemory>) -> Self {
		let props = image.props.clone();
		props.set_one(
			K_IMAGE_PROP_DATA,
			Value::Pointer(memory.device_ptr() as usize as *mut c_void),
		);
		Self {
			props,
			memory,
			depth: image.depth,
			components: image.components,
			bounds: image.bounds,
		}
	}

	/// Downloads the CUDA allocation on the supplied stream. The memory
	/// implementation synchronizes that stream before exposing host bytes.
	pub fn read_image(&self, stream: Option<*mut c_void>) -> Result<Image> {
		self.read_image_after_sync(stream)
	}

	/// Downloads after the caller has synchronized the plug-in's preceding
	/// work. The readback itself is still completed on `stream`.
	pub fn read_image_after_sync(&self, stream: Option<*mut c_void>) -> Result<Image> {
		let bytes = self.memory.download(stream)?;
		let (row_bytes, height) = Image::layout(self.depth, self.components, self.bounds);
		let expected = row_bytes
			.checked_mul(height)
			.ok_or_else(|| Error::Failed("CUDA image size overflow".into()))?;
		if bytes.len() != expected {
			return Err(Error::Failed(format!(
				"CUDA image size mismatch: expected {}, got {}",
				expected,
				bytes.len()
			)));
		}
		let mut data = bytes;
		let props = Image::make_props(
			self.depth,
			self.components,
			self.bounds,
			row_bytes,
			data.as_mut_ptr() as *mut c_void,
		);
		Ok(Image {
			props,
			data,
			depth: self.depth,
			components: self.components,
			bounds: self.bounds,
			row_bytes,
		})
	}
}

/// Pixel backing returned by `clipGetImage` for the current render mode.
#[derive(Clone)]
pub enum ImageBacking {
	/// Host CPU allocation used when `CudaEnabled=0`.
	Cpu(Arc<Image>),
	/// CUDA device allocation used when `CudaEnabled=1`.
	Cuda(Arc<CudaImage>),
	/// OpenCL buffer used with the host command queue.
	OpenCl(Arc<crate::opencl::Buffer>),
}

impl ImageBacking {
	/// Returns the stable metadata source cloned into each OFX image handle.
	pub(crate) fn props(&self) -> &PropertySet {
		match self {
			Self::Cpu(image) => &image.props,
			Self::OpenCl(image) => &image.props,
			Self::Cuda(image) => &image.props,
		}
	}
}

/// Unique identifier string (monotonically increasing per process,
/// hexadecimal; corresponds to the `uniqueIdentifier` parameter of
/// HS: ofxhClip.cpp:537).
pub(crate) fn unique_identifier() -> CString {
	let n = NEXT_IMAGE_ID.fetch_add(1, Ordering::Relaxed);
	// Hexadecimal ASCII, no NUL; unwrap cannot fail.
	CString::new(format!("{:x}", n)).unwrap()
}

#[cfg(test)]
mod tests {
	use super::*;

	struct FakeCudaMemory {
		ptr: u64,
		bytes: std::sync::Mutex<Vec<u8>>,
		streams: std::sync::Mutex<Vec<Option<usize>>>,
	}

	impl CudaMemory for FakeCudaMemory {
		fn device_ptr(&self) -> u64 {
			self.ptr
		}

		fn download(&self, stream: Option<*mut c_void>) -> Result<Vec<u8>> {
			self.streams
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.push(stream.map(|stream| stream as usize));
			Ok(self.bytes.lock().unwrap_or_else(|e| e.into_inner()).clone())
		}
	}

	fn f32_image(values: &[f32]) -> Image {
		let mut img = Image::allocate(
			BitDepth::Float,
			Components::Alpha,
			crate::instance::OfxRectD {
				x1: 0.0,
				y1: 0.0,
				x2: values.len() as f64,
				y2: 1.0,
			},
		);
		for (i, v) in values.iter().enumerate() {
			img.data.as_mut_slice()[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
		}
		img
	}

	fn samples(img: &Image) -> Vec<f32> {
		let f = img.convert_depth(BitDepth::Float);
		f.data
			.as_slice()
			.chunks_exact(4)
			.map(|c| f32::from_le_bytes(c.try_into().unwrap()))
			.collect()
	}

	/// F32 → U8/U16/F16 → F32 round-trips preserve [0,1] normalized
	/// semantics (the OFX low-bit-depth negotiation path that converts plugin
	/// inputs down and outputs back).
	#[test]
	fn convert_depth_roundtrips() {
		let src = f32_image(&[0.0, 0.25, 0.5, 1.0]);

		let u8img = src.convert_depth(BitDepth::Byte);
		assert_eq!(u8img.depth(), BitDepth::Byte);
		assert_eq!(u8img.data.as_slice(), &[0, 64, 128, 255]);
		let back = samples(&u8img);
		for (a, b) in back.iter().zip([0.0, 0.25, 0.5, 1.0]) {
			assert!((a - b).abs() < 0.003, "u8 roundtrip: {a} vs {b}");
		}

		let u16img = src.convert_depth(BitDepth::Short);
		assert_eq!(u16img.depth(), BitDepth::Short);
		let back = samples(&u16img);
		for (a, b) in back.iter().zip([0.0, 0.25, 0.5, 1.0]) {
			assert!((a - b).abs() < 0.0001, "u16 roundtrip: {a} vs {b}");
		}

		let f16img = src.convert_depth(BitDepth::Half);
		assert_eq!(f16img.depth(), BitDepth::Half);
		let back = samples(&f16img);
		for (a, b) in back.iter().zip([0.0, 0.25, 0.5, 1.0]) {
			assert!((a - b).abs() < 0.001, "f16 roundtrip: {a} vs {b}");
		}

		// Same depth = reallocate + copy (the props' data pointer must point into a new buffer).
		let same = src.convert_depth(BitDepth::Float);
		assert_eq!(same.data.as_slice(), src.data.as_slice());
		assert!(!std::ptr::eq(
			same.data.as_slice().as_ptr(),
			src.data.as_slice().as_ptr()
		));
	}

	/// f16 conversion edges: zero/subnormal/Inf/NaN.
	#[test]
	fn f16_edges() {
		assert_eq!(f32_to_f16(0.0), 0);
		assert_eq!(f16_to_f32(0), 0.0);
		assert!(f16_to_f32(f32_to_f16(1.0)) == 1.0);
		assert!(f16_to_f32(f32_to_f16(f32::INFINITY)).is_infinite());
		assert!(f16_to_f32(f32_to_f16(f32::NAN)).is_nan());
		// Beyond half range → Inf.
		assert!(f16_to_f32(f32_to_f16(1e10)).is_infinite());
	}

	#[test]
	fn cuda_image_uses_device_pointer_and_roundtrips_pixels() {
		let cpu = f32_image(&[0.0, 0.25, 0.5, 1.0]);
		let memory = Arc::new(FakeCudaMemory {
			ptr: 0xabcd_1234,
			bytes: std::sync::Mutex::new(cpu.data.clone()),
			streams: std::sync::Mutex::new(Vec::new()),
		});
		let cuda = CudaImage::from_image_with_memory(&cpu, memory.clone());
		assert!(matches!(
			cuda.props.get(K_IMAGE_PROP_DATA, 0),
			Some(Value::Pointer(ptr)) if ptr as usize == 0xabcd_1234
		));
		assert!(matches!(
			cuda.props.get(K_IMAGE_PROP_ROW_BYTES, 0),
			Some(Value::Int(row_bytes)) if row_bytes > 0
		));

		let stream = 0x5678_usize as *mut c_void;
		let downloaded = cuda.read_image(Some(stream)).expect("CUDA readback");
		assert_eq!(downloaded.data.as_slice(), cpu.data.as_slice());
		assert_eq!(downloaded.depth(), cpu.depth());
		assert_eq!(downloaded.components(), cpu.components());
		assert_eq!(downloaded.bounds().x2, cpu.bounds().x2);
		assert_eq!(
			memory
				.streams
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.as_slice(),
			&[Some(0x5678)]
		);
	}

	#[test]
	fn cuda_image_real_device_roundtrip() {
		if std::env::var_os("QUERCUS_CUDA_TESTS").is_none() {
			eprintln!("SKIP: set QUERCUS_CUDA_TESTS=1 to enable CUDA device tests");
			return;
		}
		if !crate::host::Host::global().cuda_capabilities().render {
			panic!("QUERCUS_CUDA_TESTS=1 requires a usable CUDA runtime, device, and buffer path");
		}
		let cpu = f32_image(&[0.0, 0.25, 0.5, 1.0]);
		let cuda = CudaImage::from_image(&cpu).expect("CUDA upload requires a working device");
		let stream = crate::host::CudaStream::new().expect("CUDA stream probe");
		let raw_stream = stream.as_ref().map(|stream| stream.raw());
		let downloaded = cuda.read_image(raw_stream).expect("CUDA readback");
		assert_eq!(downloaded.data.as_slice(), cpu.data.as_slice());

		let output = CudaImage::allocate(
			BitDepth::Float,
			Components::Rgba,
			OfxRectD {
				x1: 0.0,
				y1: 0.0,
				x2: 2.0,
				y2: 2.0,
			},
			None,
		)
		.expect("direct CUDA output allocation");
		let cleared = output.read_image(None).expect("cleared CUDA readback");
		assert!(cleared.data.as_slice().iter().all(|byte| *byte == 0));
	}
}
