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

//! `FFmpegDecoder` / `FFmpegEncoder` — real FFmpeg-backed implementations.
//!
//! Mirrors `src/codec/src/ffmpeg/{ffmpegdecoder,ffmpegencoder}.{h,cpp}`.
//! Unlike the C++ side — which routes everything through the `ffmpeg_bridge`
//! C library — this module calls the [`ffmpeg_next`] crate directly. The
//! bridge existed only to absorb FFmpeg API churn (the `libquercusffmpeg`
//! dylib) and is deliberately not replicated. `// CPP-PARITY:` comments
//! point at the oracle lines each behavior mirrors.
//!
//! ## Delivery formats
//!
//! Video decode delivers **F32 RGBA** frames ([`PixelFormat::F32`], the
//! primary quercuscore pipeline format): the decoded frame is run through
//! swscale into a float-RGBA target and copied into the crate's [`Frame`]
//! (4 channels, linesize rounded to 32 bytes — see [`Frame`]). Audio is
//! delivered as interleaved `f32`, matching the C ABI.
//!
//! ## Deviations from the C++ oracle (all trait-shaped)
//!
//! * [`Decoder::retrieve_audio`] decodes directly (the C++ path goes
//!   through the ConformManager cache; the Rust trait carries no cache
//!   path or loop mode).
//! * [`RetrieveVideoParams`] drops `renderer`, `divider` and
//!   `maximum_format` (the Rust trait surface), so [`Decoder::retrieve_video`]
//!   only reports decode success — it returns a unit [`QuercusRenderTexture`]
//!   token, never a real texture — and there is no preview-divider scaling.
//! * Probing uses stream parameters (no second decode pass), so `is_still`
//!   is always false and field order follows stream metadata.
//! * Subtitle streams are counted but not added as subtitle entries.

use crate::error;
use crate::gpuinterop;
use crate::mediaio;
use crate::planarfiledevice;
use crate::timecodemetadata;
use quercus_core::cpuparallel;
use quercus_core::texture;
use std::collections::VecDeque;
use std::env;
use std::marker;
use std::mem;
use std::path::PathBuf;
use std::ptr;
use std::slice;
use std::str;
use std::sync::{Arc, Mutex, OnceLock};
use std::time;

mod planar_upload;

use ffmpeg::ffi as sys;
use ffmpeg::format::sample::Type as SampleType;
use ffmpeg::format::{Pixel, Sample};
use ffmpeg::media::Type as MediaType;
use ffmpeg::software::{resampling, scaling};
use ffmpeg::{ChannelLayout, Dictionary, Error as FfmpegError, Rational as FfRational};
use ffmpeg_next as ffmpeg;

use quercus_core::cancelatom::CancelAtom;
use quercus_core::colormath::YuvMatrix;
use quercus_core::ocioutils::PixelFormat as QuercusPixelFormat;
use quercus_core::videoparams::{Interlacing, VideoParams, VideoType};
use quercus_core::{PixelFormat, Rational, SampleFormat, TimeRange};

use crate::audioparams::AudioParams;
use crate::decoder::{
	CodecStream, Decoder, QuercusRenderTexture, RetrieveAudioStatus, RetrieveVideoParams,
};
use crate::encoder::Encoder;
use crate::encodingparams::{EncodingParams, VideoRateControl};
use crate::footagedescription::{FootageDescription, StreamEntry};
use crate::frame::Frame;
use crate::hwdecode::{HwFormatKey, HwStreamHealth};

/// `quercus_core_COLOR_RANGE_FULL`.
///
/// Both range constants keep the C ABI's spelling (they name the frozen
/// `quercus_core_COLOR_RANGE_*` values), hence the lint allowance.
#[allow(non_upper_case_globals)]
const quercus_core_COLOR_RANGE_FULL: i32 = 1;
/// `quercus_core_COLOR_RANGE_LIMITED`.
#[allow(non_upper_case_globals)]
const quercus_core_COLOR_RANGE_LIMITED: i32 = 0;
/// `AVCOL_RANGE_JPEG` (full range; AVCOL_RANGE_MPEG = 1 is limited).
const AVCOL_RANGE_JPEG: i32 = 2;
/// swscale colorspace ids (`SWS_CS_*`, libswscale/swscale.h).
const SWS_CS_ITU709: i32 = 1;
const SWS_CS_ITU601: i32 = 5;
const SWS_CS_SMPTE240M: i32 = 7;
const SWS_CS_BT2020: i32 = 9;
/// AVCOL_SPC_* code points that map onto each swscale colorspace.
const AVCOL_SPC_BT709: i32 = 1;
const AVCOL_SPC_BT470BG: i32 = 5;
const AVCOL_SPC_SMPTE170M: i32 = 6;
const AVCOL_SPC_SMPTE240M: i32 = 7;
const AVCOL_SPC_BT2020_NCL: i32 = 9;
const AVCOL_SPC_BT2020_CL: i32 = 10;
/// The format-level time base (microseconds), `FB_TIME_BASE` in the bridge.
const FB_TIME_BASE: i64 = 1_000_000;
/// `AV_NOPTS_VALUE`.
const AV_NOPTS_VALUE: i64 = i64::MIN;
/// Channel count of the internal RGBA pipeline layout.
const VIDEO_CHANNELS: i32 = 4;
/// Number of f32 samples in one RGBA pixel (R, G, B, A).
const PIXEL_F32_BYTES: usize = 16;

/// Lazily initialize the FFmpeg libraries (idempotent, at most once).
fn ffmpeg_init() -> error::Result<()> {
	static INIT: OnceLock<Result<(), String>> = OnceLock::new();
	if let Err(e) = INIT
		.get_or_init(|| ffmpeg::init().map_err(|e| format!("ffmpeg initialization failed: {e}")))
	{
		return Err(error::Error::Failed(e.clone()));
	}
	Ok(())
}

/// Wrap an FFmpeg error in the crate error type.
///
/// Returns [`crate::error::Error::Failed`] with the message
/// `"ffmpeg error: {e}"`, preserving the original `FfmpegError` text (and
/// errno) for logs. Applied at every call site that maps an FFmpeg result
/// into `crate::error::Result`; counterpart of [`fail`], which builds a
/// message-only error.
fn ffmpeg_err(e: FfmpegError) -> error::Error {
	error::Error::Failed(format!("ffmpeg error: {e}"))
}

fn display_order(order: sys::AVFieldOrder) -> Interlacing {
	match order {
		sys::AVFieldOrder::AV_FIELD_TT | sys::AVFieldOrder::AV_FIELD_BT => Interlacing::TopFirst,
		sys::AVFieldOrder::AV_FIELD_BB | sys::AVFieldOrder::AV_FIELD_TB => Interlacing::BottomFirst,
		_ => Interlacing::None,
	}
}
fn check_display_order(expected: Interlacing, actual: Interlacing) -> error::Result<()> {
	if expected == actual {
		Ok(())
	} else {
		Err(error::Error::FieldOrder)
	}
}
#[test]
fn unknown_order_cannot_describe_fielded_frames() {
	let unknown = display_order(sys::AVFieldOrder::AV_FIELD_UNKNOWN);
	assert!(check_display_order(unknown, Interlacing::TopFirst).is_err());
	assert!(check_display_order(unknown, Interlacing::BottomFirst).is_err());
	assert!(check_display_order(unknown, Interlacing::None).is_ok());
}
/// Build a generic failure from any message convertible to `String`.
///
/// `msg` becomes the payload of [`crate::error::Error::Failed`]; used for the
/// crate's own diagnostics where no FFmpeg error code is available (missing
/// track, unopenable file, unknown codec, ...). Counterpart of
/// [`ffmpeg_err`], which wraps an actual `FfmpegError`.
fn fail(msg: impl Into<String>) -> error::Error {
	error::Error::Failed(msg.into())
}

/// `cancel_atom_is_cancelled` — check of a cancel atom (borrowed pointer).
///
/// # CPP-PARITY
/// `src/codec/src/ffmpeg/ffmpegdecoder.cpp` (anonymous namespace helper).
fn cancel_atom_is_cancelled(cancelled: Option<&CancelAtom>) -> bool {
	cancelled.is_some_and(|atom| atom.is_cancelled())
}

/// Whether an FFmpeg error means "end of stream" or "try again".
fn is_eof_or_eagain(e: &FfmpegError) -> bool {
	matches!(e, FfmpegError::Eof)
		|| matches!(e, FfmpegError::Other { errno } if *errno == ffmpeg::error::EAGAIN)
}

/// Map a "JPEG" (full-range) pixel format to its regular counterpart,
/// mirroring the bridge `convert_jpeg_space_to_regular_space`.
fn convert_jpeg_space_to_regular_space(p: Pixel) -> Pixel {
	match p {
		Pixel::YUVJ420P => Pixel::YUV420P,
		Pixel::YUVJ422P => Pixel::YUV422P,
		Pixel::YUVJ444P => Pixel::YUV444P,
		Pixel::YUVJ440P => Pixel::YUV440P,
		Pixel::YUVJ411P => Pixel::YUV411P,
		other => other,
	}
}

/// Native `QuercusPixelFormat` for a decoded pixel format (probe reporting).
/// Mirrors `FFmpegDecoder::get_native_pixel_format`: 8-bit sources map to
/// [`PixelFormat::U8`], 16-bit to [`PixelFormat::U16`], float to
/// [`PixelFormat::F32`].
fn native_pixel_format(p: Pixel) -> PixelFormat {
	match p {
		Pixel::RGBF32BE
		| Pixel::RGBF32LE
		| Pixel::RGBAF32BE
		| Pixel::RGBAF32LE
		| Pixel::GBRPF32BE
		| Pixel::GBRPF32LE => PixelFormat::F32,
		Pixel::RGB48BE
		| Pixel::RGB48LE
		| Pixel::RGBA64BE
		| Pixel::RGBA64LE
		| Pixel::GBRP9BE
		| Pixel::GBRP9LE
		| Pixel::GBRP10BE
		| Pixel::GBRP10LE
		| Pixel::GBRP12BE
		| Pixel::GBRP12LE
		| Pixel::GBRP14BE
		| Pixel::GBRP14LE
		| Pixel::GBRP16BE
		| Pixel::GBRP16LE => PixelFormat::U16,
		_ => PixelFormat::U8,
	}
}

/// Build an ffmpeg channel layout from a legacy ffmpeg channel mask.
///
/// Dipped into `ffmpeg-sys-next`: `ffmpeg-next` 9 exposes `ChannelLayout`
/// as a wrapper around `AVChannelLayout` (no mask constructor).
fn channel_layout_from_mask(mask: u64) -> ChannelLayout {
	if mask == 0 {
		return ChannelLayout::default(2);
	}
	let channels = mask.count_ones() as i32;
	ChannelLayout(sys::AVChannelLayout {
		order: sys::AVChannelOrder::AV_CHANNEL_ORDER_NATIVE,
		nb_channels: channels,
		u: sys::AVChannelLayout__bindgen_ty_1 { mask },
		opaque: ptr::null_mut(),
	})
}

/// Resolve an FFmpeg stream's channel-layout bitmask, falling back to a default
/// mask from the channel count when containers like RIFF/WAV report an
/// unspecified layout (`bits() == 0`).
fn channel_layout_mask(raw: sys::AVChannelLayout) -> u64 {
	let layout = ChannelLayout::from(raw);
	if layout.bits() == 0 && layout.channels() > 0 {
		ChannelLayout::default(layout.channels()).bits()
	} else {
		layout.bits()
	}
}

/// Convert a raw `AVSampleFormat` discriminant (as stored in
/// `AVCodecParameters.format`) into an ffmpeg [`Sample`].
///
/// Dipped into `ffmpeg-sys-next`: bindgen emits the C enum as a `#[repr(i32)]`
/// Rust enum, which cannot be built from an `i32` with an `as` cast.
fn sample_from_raw(v: i32) -> Sample {
	// SAFETY: `v` is always a discriminant FFmpeg itself produced; the
	// `repr(i32)` C enum has the same size and layout as `i32`.
	Sample::from(unsafe { mem::transmute::<i32, sys::AVSampleFormat>(v) })
}

/// Convert a raw `AVPixelFormat` discriminant (as stored in
/// `AVCodecParameters.format`) into an ffmpeg [`Pixel`].
///
/// Dipped into `ffmpeg-sys-next` (see [`sample_from_raw`]).
fn pixel_from_raw(v: i32) -> Pixel {
	// SAFETY: see `sample_from_raw`.
	Pixel::from(unsafe { mem::transmute::<i32, sys::AVPixelFormat>(v) })
}

/// Convert an ffmpeg rational (a num/den pair in `AVRational` layout) into
/// the quercuscore [`Rational`] time base.
///
/// Used to hand a stream time base to `Rational::time_to_timestamp` /
/// `timestamp_to_time` and to the timecode parser; `r.1` must be non-zero,
/// which FFmpeg guarantees for a time base.
fn quercus_rational(r: FfRational) -> Rational {
	Rational::new(r.0 as i64, r.1 as i64)
}

// ---------------------------------------------------------------------------
// FFmpegDecoder
// ---------------------------------------------------------------------------

/// `olive::FFmpegDecoder` — FFmpeg-backed media decoder.
pub struct FFmpegDecoder {
	/// Opened stream (locked).
	stream: std::sync::Mutex<Option<CodecStream>>,
	/// The open FFmpeg decode session, if any.
	state: Mutex<Option<DecoderState>>,
}

impl FFmpegDecoder {
	/// New, closed decoder.
	pub fn new() -> Self {
		FFmpegDecoder {
			stream: std::sync::Mutex::new(None),
			state: Mutex::new(None),
		}
	}

	/// Prime an unopened cut's first frame in the native decoder cache. No
	/// conversion, GPU import or readback is performed on the lookahead thread.
	pub fn prime_video(&self, time: Rational) -> error::Result<()> {
		let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
		let state = guard.as_mut().ok_or(error::Error::State)?;
		if !matches!(state.inner, DecoderInner::Video(_)) {
			return Err(error::Error::Invalid);
		}
		state.retrieve_frame(&time, false, None).map(|_| ())
	}

	/// The hardware device driving this session (`None` = software
	/// decoding), as a display name (`videotoolbox` / `vaapi` /
	/// `cuda/nvdec` / `d3d11va`). An observability hook for the
	/// hardware-decode config and the first-frame fallback — tests
	/// assert on it to prove the hardware path is really taken (and
	/// really abandoned on fallback).
	pub fn hw_decoder_name(&self) -> Option<String> {
		let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		state
			.as_ref()
			.and_then(|s| s.hw_device.map(crate::hwdecode::device_type_name))
			.map(|name| name.to_string())
	}

	/// Test-only: how many `seek()` calls the open session has performed.
	/// Contiguous audio chunks must not increase this (they continue the
	/// decode without re-seeking); a non-contiguous chunk must.
	#[cfg(test)]
	pub(crate) fn audio_seek_count(&self) -> u64 {
		let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		state.as_ref().map(|s| s.audio_seeks).unwrap_or(0)
	}
}

impl Default for FFmpegDecoder {
	fn default() -> Self {
		Self::new()
	}
}

impl Decoder for FFmpegDecoder {
	fn id(&self) -> String {
		"ffmpeg".to_string()
	}

	fn supports_video(&self) -> bool {
		true
	}

	fn supports_audio(&self) -> bool {
		true
	}

	fn probe(&self, filename: &str, cancelled: Option<&CancelAtom>) -> Option<FootageDescription> {
		ffmpeg_init().ok()?;
		probe_file(filename, cancelled)
	}

	fn open(&self, stream: &CodecStream) -> error::Result<()> {
		ffmpeg_init()?;

		// # CPP-PARITY
		// `src/codec/src/decoder.cpp` `Decoder::open`: already-open decoders
		// accept the same stream again, reject a different one; on failure the
		// stream is unset again.
		let mut stream_guard = self.stream.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(cur) = stream_guard.as_ref() {
			if cur == stream {
				return Ok(());
			}
			return Err(error::Error::State);
		}
		if !stream.is_valid() {
			return Err(error::Error::Invalid);
		}
		if !stream.exists() {
			return Err(error::Error::NotFound);
		}

		let opened = DecoderState::open(stream)?;
		*self.state.lock().unwrap_or_else(|e| e.into_inner()) = Some(opened);
		*stream_guard = Some(stream.clone());
		Ok(())
	}

	fn close(&self) -> error::Result<()> {
		// C++ `Decoder::close` is void and safe when closed.
		*self.stream.lock().unwrap_or_else(|e| e.into_inner()) = None;
		*self.state.lock().unwrap_or_else(|e| e.into_inner()) = None;
		Ok(())
	}

	fn stream(&self) -> CodecStream {
		self.stream
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.clone()
			.unwrap_or_else(CodecStream::new)
	}

	fn hardware_decoding(&self) -> bool {
		let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		state.as_ref().is_some_and(|s| s.hw_device.is_some())
	}

	fn retrieve_video_frame(&self, p: &RetrieveVideoParams) -> error::Result<Arc<Frame>> {
		ffmpeg_init()?;
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		let state = state.as_mut().ok_or(error::Error::State)?;
		if !matches!(state.inner, DecoderInner::Video(_)) {
			return Err(fail("decoder is not open on a video stream"));
		}

		// # CPP-PARITY
		// `retrieve_video_frame_internal` (ffmpegdecoder.cpp): the decoded
		// frame is color-range-forced, scaled and copied into a `Frame` at
		// the requested timestamp.
		// Note: the Rust `RetrieveVideoParams` carries no cancellation atom
		// (dropped from the C++ struct), so decoding is not cancellable here.
		let any_timecode = p.time == crate::decoder::k_any_timecode();
		let mut decoded = state.retrieve_frame(&p.time, any_timecode, None);
		// A hardware session is not proof that libavcodec produced hardware
		// frames: on an unsupported profile it can silently fall back to
		// software inside the session (no error is returned). Inspect the
		// raw frame format and retry the next hardware candidate before
		// paying for CPU decoding — this is what makes 10-bit 4:2:2 H.264
		// move from VAAPI to NVDEC.
		let mut attempts = 0;
		let f = loop {
			match decoded {
				Err(err) => {
					if state.hw_device.is_some() && attempts < 4 {
						state.reopen_after_hw_failure()?;
						attempts += 1;
						decoded = state.retrieve_frame(&p.time, any_timecode, None);
						continue;
					}
					return Err(err);
				}
				Ok(None) => {
					return Err(fail("no video frame available at the requested time"));
				}
				Ok(Some(frame)) => {
					let raw_format = unsafe {
						mem::transmute::<i32, sys::AVPixelFormat>((*frame.as_ptr()).format)
					};
					if state.hw_device.is_some()
						&& !crate::hwdecode::is_hw_format(raw_format)
						&& attempts < 4
					{
						drop(frame);
						state.reopen_after_hw_failure()?;
						attempts += 1;
						decoded = state.retrieve_frame(&p.time, any_timecode, None);
						continue;
					}
					// A hardware surface on the CPU path is downloaded with
					// `av_hwframe_transfer_data`; for 4:2:2 10-bit that costs
					// more than decoding in software (measured), so count it
					// for the heuristic.
					if state.hw_device.is_some() && crate::hwdecode::is_hw_format(raw_format) {
						if let Some(key) = state.hw_key {
							crate::hwdecode::note_hw_import_unsupported(&key);
						}
					}
					break frame;
				}
			}
		};

		let field_order = f
			.to_video()
			.map(|v| {
				if !v.is_interlaced() {
					Interlacing::None
				} else if v.is_top_first() {
					Interlacing::TopFirst
				} else {
					Interlacing::BottomFirst
				}
			})
			.ok_or(error::Error::State)?;
		check_display_order(state.declared_order, field_order)?;
		// swscale may resize horizontally. Vertical resizing must never
		// interpolate between rows from different points in time.
		let target = if field_order == Interlacing::None {
			p.target_size
		} else {
			p.target_size
				.filter(|(w, h)| *w > 0 && *h > 0)
				.map(|(w, _)| (w, f.height()))
		};
		let (w, mut h, mut bytes, color_meta) =
			state.scale_video_to_f32(f, p.force_range, target)?;
		if field_order != Interlacing::None {
			if let Some((tw, th)) = p
				.target_size
				.filter(|(tw, th)| *tw > 0 && *th > 0 && *th != h)
			{
				if th % 2 != 0 || h % 2 != 0 || tw != w || h == 0 || th > i32::MAX as u32 {
					return Err(error::Error::Invalid);
				}
				let stride = w as usize * PIXEL_F32_BYTES;
				let size = stride
					.checked_mul(th as usize)
					.ok_or(error::Error::Invalid)?;
				let mut scaled = Vec::new();
				scaled
					.try_reserve_exact(size)
					.map_err(|_| error::Error::NoMem)?;
				for y in 0..th as usize {
					let sy = ((y / 2) * h as usize / th as usize) * 2 + y % 2;
					scaled.extend_from_slice(&bytes[sy * stride..][..stride]);
				}
				bytes = scaled;
				h = th;
			}
		}
		let mut frame = rgba_f32_frame(w, h, bytes, p.time)?;
		// Carry the source colorimetry on the frame params: the render
		// layer maps it to its input transform (source → working space).
		if let Some(params) = frame.params.as_mut() {
			params.interlacing = field_order;
			params.color_primaries = color_meta.color_primaries;
			params.color_transfer = color_meta.color_trc;
			params.color_range = if color_meta.full_range {
				quercus_core::videoparams::ColorRange::Full
			} else {
				quercus_core::videoparams::ColorRange::Limited
			};
		}
		Ok(Arc::new(frame))
	}

	fn retrieve_video_frame_gpu(
		&self,
		p: &RetrieveVideoParams,
	) -> error::Result<Option<texture::Texture>> {
		ffmpeg_init()?;
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		let state = state.as_mut().ok_or(error::Error::State)?;
		if !matches!(state.inner, DecoderInner::Video(_)) {
			return Err(fail("decoder is not open on a video stream"));
		}
		// A format whose hardware frames could not be imported (4:2:2 10-bit)
		// prefers software: switch this stream over instead of paying a 4K
		// download per frame.
		if state.hw_device.is_some()
			&& state
				.hw_key
				.is_some_and(|key| crate::hwdecode::prefer_software_for(&key))
		{
			state.pin_software_session()?;
		}
		// Software decode can upload native planes without expanding a
		// full RGBA frame on the CPU. With no consumer, skip the attempt.
		if !gpuinterop::gpu_import_enabled()
			|| quercus_core::backend::GpuContext::shared().is_none()
		{
			return Ok(None);
		}

		// Same session cache and first-frame hardware fallback as the CPU
		// path: an import attempt and its fallback share one decode.
		let mut decoded =
			state.retrieve_frame(&p.time, p.time == crate::decoder::k_any_timecode(), None);
		if decoded.is_err() && state.hw_device.is_some() {
			state.reopen_after_hw_failure()?;
			decoded =
				state.retrieve_frame(&p.time, p.time == crate::decoder::k_any_timecode(), None);
		}
		let Some(f) = decoded? else {
			// No frame at this time: the CPU path reports the error.
			return Ok(None);
		};
		// SAFETY: plain read of the frame's format field.
		let format = unsafe { mem::transmute::<i32, sys::AVPixelFormat>((*f.as_ptr()).format) };
		if !crate::hwdecode::is_hw_format(format) {
			return Ok(planar_upload::upload(&f, p.force_range));
		}
		// The planar import has no field-order metadata and scales across lines.
		if f.to_video().is_some_and(|v| v.is_interlaced()) {
			return Ok(None);
		}
		// Import the native hardware surface even when the caller asked
		// for a preview size: the render layer's descriptor-driven planar
		// matrix pass scales YUV->Rgba32Float on the GPU (arbitrary
		// source/target sizes), which is the whole point of the zero-copy
		// path. Only the staging fallback resizes with swscale.
		let native = (f.width(), f.height());
		let (primaries, trc, space, full_range) = frame_colorimetry(f.as_ptr(), p.force_range);
		let matrix = yuv_matrix_for(space, f.width(), f.height());
		let req = gpuinterop::HwImportRequest {
			frame: f.as_ptr(),
			_marker: marker::PhantomData,
			device_type: state.hw_device,
			luma_size: native,
			matrix,
			full_range,
			color_primaries: primaries,
			color_trc: trc,
		};
		let Some(imported) = gpuinterop::try_import_hw_frame(&req) else {
			// The CPU fallback records the download. Counting here as well
			// would turn one transient miss into two consecutive failures.
			return Ok(None);
		};
		if let Some(key) = state.hw_key {
			crate::hwdecode::note_hw_import_success(&key);
		}
		crate::hwdecode::HW_IMPORTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		let transform = imported.transform(matrix, full_range);
		let mut planar = if imported.borrowed_planes {
			let Some(guard) = imported.keep_alive.clone() else {
				return Ok(None);
			};
			texture::PlanarTexture::from_descriptor_borrowed(
				imported.ctx,
				imported.descriptor,
				(imported.width as i32, imported.height as i32),
				&imported.planes,
				transform,
				(primaries, trc),
				guard,
			)
		} else {
			texture::PlanarTexture::from_descriptor(
				imported.ctx,
				imported.descriptor,
				(imported.width as i32, imported.height as i32),
				&imported.planes,
				transform,
				(primaries, trc),
			)
		}
		.map_err(|e| error::Error::Failed(format!("planar import: {e}")))?;
		if !imported.borrowed_planes {
			if let Some(guard) = imported.keep_alive {
				planar.set_keep_alive(guard);
			}
		}
		Ok(Some(texture::Texture::wrap_planar(planar)))
	}

	fn retrieve_video(&self, p: &RetrieveVideoParams) -> error::Result<QuercusRenderTexture> {
		// The Rust `RetrieveVideoParams` carries no `QuercusRenderRenderer`, so
		// texture creation cannot be performed — the C++ failure path returns
		// an empty texture (ffmpegdecoder.cpp `process_frame_into_texture`).
		ffmpeg_init()?;
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		let state = state.as_mut().ok_or(error::Error::State)?;
		if !matches!(state.inner, DecoderInner::Video(_)) {
			return Err(fail("decoder is not open on a video stream"));
		}
		let _ = state.retrieve_frame(&p.time, p.time == crate::decoder::k_any_timecode(), None)?;
		Ok(QuercusRenderTexture)
	}

	fn retrieve_audio(
		&self,
		dest: &mut [f32],
		range: &TimeRange,
		sample_rate: i32,
		channel_layout: u64,
	) -> error::Result<RetrieveAudioStatus> {
		ffmpeg_init()?;
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		let state = state.as_mut().ok_or(error::Error::State)?;
		if !matches!(state.inner, DecoderInner::Audio(_)) {
			// The stream does not support audio.
			return Ok(RetrieveAudioStatus::Unsupported);
		}
		if sample_rate <= 0 || channel_layout == 0 {
			return Ok(RetrieveAudioStatus::Unsupported);
		}
		state.retrieve_audio_to(dest, range, sample_rate, channel_layout)
	}

	fn conform_audio(
		&self,
		output_filenames: &[String],
		sample_rate: i32,
		channel_layout: u64,
		sample_format: i32,
		cancelled: Option<&CancelAtom>,
	) -> error::Result<()> {
		ffmpeg_init()?;
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		let state = state.as_mut().ok_or(error::Error::State)?;
		if !matches!(state.inner, DecoderInner::Audio(_)) {
			return Err(fail("decoder is not open on an audio stream"));
		}
		state.conform_audio_to(
			output_filenames,
			sample_rate,
			channel_layout,
			sample_format,
			cancelled,
		)
	}

	fn get_audio_start_offset(&self) -> Rational {
		// # CPP-PARITY
		// `FFmpegDecoder::get_audio_start_offset`: format start minus stream
		// start, in seconds.
		let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		match state.as_ref() {
			Some(s) if s.format_start_time != AV_NOPTS_VALUE => {
				let fmt_start = Rational::new(s.format_start_time, FB_TIME_BASE);
				let str_start =
					quercus_rational(s.stream_time_base).timestamp_to_time(s.stream_start_time);
				fmt_start - str_start
			}
			_ => Rational::new(0, 1),
		}
	}
}

/// A decoded frame plus its media type.
enum DecodedFrame {
	Video(ffmpeg::frame::Video),
	Audio(ffmpeg::frame::Audio),
}

/// A reference-counted `AVFrame` with `av_frame_ref` clone semantics.
///
/// ffmpeg-next's `Video::clone` deep-copies with `av_frame_copy`, which
/// does **not** reproduce hardware-surface references (a cloned VAAPI
/// frame loses its buffers and `av_hwframe_transfer_data` then fails with
/// EINVAL). The M5 decode path keeps raw hardware frames in the frame
/// cache, so the cache stores `RefFrame` — cloning one only bumps the
/// buffer references.
pub(crate) struct RefFrame(*mut sys::AVFrame);

// SAFETY: an `AVFrame` is a plain refcounted buffer holder; FFmpeg
// itself allows moving/freeing frames across threads. Every access is
// serialized by the decoder's state mutex.
unsafe impl Send for RefFrame {}
unsafe impl Sync for RefFrame {}

impl RefFrame {
	/// Take a reference to a raw `AVFrame` (shallow, like
	/// [`RefFrame::from_video`]).
	pub(crate) fn clone_raw(frame: *const sys::AVFrame) -> Option<Self> {
		let ptr = unsafe { sys::av_frame_clone(frame) };
		if ptr.is_null() {
			None
		} else {
			Some(RefFrame(ptr))
		}
	}

	/// Take a reference to `video`'s `AVFrame` (shallow: buffer refs are
	/// incremented, pixel data is not copied).
	fn from_video(video: &ffmpeg::frame::Video) -> Option<Self> {
		let ptr = unsafe { sys::av_frame_clone(video.as_ptr()) };
		if ptr.is_null() {
			None
		} else {
			Some(RefFrame(ptr))
		}
	}

	/// A fresh owning `Video` sharing this frame's buffers (the CPU scale
	/// path and `av_hwframe_transfer_data` need the owned type).
	fn to_video(&self) -> Option<ffmpeg::frame::Video> {
		let video = ffmpeg::frame::Video::empty();
		unsafe {
			let dst = video.as_ptr() as *mut sys::AVFrame;
			sys::av_frame_unref(dst);
			if sys::av_frame_ref(dst, self.0) < 0 {
				return None;
			}
		}
		Some(video)
	}

	/// The raw frame (borrowed).
	fn as_ptr(&self) -> *const sys::AVFrame {
		self.0
	}

	/// Presentation timestamp.
	fn pts(&self) -> Option<i64> {
		let pts = unsafe { (*self.0).pts };
		if pts == AV_NOPTS_VALUE {
			None
		} else {
			Some(pts)
		}
	}

	/// Frame width in pixels.
	fn width(&self) -> u32 {
		unsafe { (*self.0).width as u32 }
	}

	/// Frame height in pixels.
	fn height(&self) -> u32 {
		unsafe { (*self.0).height as u32 }
	}
}

impl Clone for RefFrame {
	fn clone(&self) -> Self {
		let ptr = unsafe { sys::av_frame_clone(self.0) };
		assert!(!ptr.is_null(), "av_frame_clone failed");
		RefFrame(ptr)
	}
}

impl Drop for RefFrame {
	fn drop(&mut self) {
		unsafe {
			let mut ptr = self.0;
			sys::av_frame_free(&mut ptr);
		}
	}
}

impl std::fmt::Debug for RefFrame {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("RefFrame")
			.field("pts", &self.pts())
			.finish()
	}
}

/// Outcome of a single decoder receive attempt.
enum Pull {
	Frame(DecodedFrame),
	Eof,
	Eagain,
}

/// Whether feeding one packet advanced the decode.
enum PacketFeed {
	Sent,
	InputEof,
}

/// One opened (filename, stream) decode session.
struct DecoderState {
	declared_order: Interlacing,
	input: ffmpeg::format::context::Input,
	/// The media file (kept for the hardware-decode fallback reopen).
	filename: String,
	stream_index: usize,
	inner: DecoderInner,
	/// The hardware device in use (`None` = software decoding). Kept so
	/// a hardware surface can be detected and the first-frame fallback
	/// can reopen the session as software.
	hw_device: Option<sys::AVHWDeviceType>,
	stream_time_base: FfRational,
	stream_start_time: i64,
	/// Format start time in microseconds (`AV_TIME_BASE`).
	format_start_time: i64,
	input_sample_format: Sample,
	input_sample_rate: u32,
	input_channel_layout_mask: u64,
	/// True once the decoder has been drained.
	eof: bool,
	video: Option<VideoDecodeState>,
	audio: Option<AudioDecodeState>,
	/// Per-stream hardware decode health (L1/L2). Preserved across hardware
	/// session restarts so the retry budget is not reset by a reopen.
	hw_health: HwStreamHealth,
	/// The hardware format key this session opened with (`None` = software;
	/// the format-level negative cache and the L3 ratio breaker use it).
	hw_key: Option<HwFormatKey>,
	/// Hardware devices this stream already gave up on (per stream, not
	/// process-wide: the stream excludes them from its candidate scan).
	failed_hw_devices: Vec<sys::AVHWDeviceType>,
	/// Lazily opened software session used to decode a single frame when the
	/// hardware session fails on it (L1 frame-level fallback). Kept alive so a
	/// later failing frame does not pay a fresh open.
	software_escape: Option<Box<DecoderState>>,
	/// The last timestamp a hardware decode failed on; a restart is attempted
	/// once per timestamp (restarting and re-requesting the same frame fails
	/// deterministically, so the fallback takes over instead).
	last_failed_time: Option<Rational>,
	/// Test-only counter of `seek()` calls (proves contiguous audio chunks
	/// skip the seek).
	#[cfg(test)]
	audio_seeks: u64,
}

enum DecoderInner {
	Video(ffmpeg::codec::decoder::Video),
	Audio(ffmpeg::codec::decoder::Audio),
}

// SAFETY: `DecoderState` owns raw FFmpeg contexts that are not thread-safe
// themselves, but every access goes through the `FFmpegDecoder::state`
// `Mutex` (the C++ decoder uses the same lock-discipline around its bridge
// instance), so concurrent access never happens.
unsafe impl Send for DecoderState {}
unsafe impl Sync for DecoderState {}

fn standalone_image(format: &str, frames: i64, duration: i64) -> bool {
	// image2 counts duration in frame ticks. Do not freeze numbered
	// sequences, animated containers or continuous MJPEG streams.
	frames <= 1
		&& match format {
			"image2" => duration == 1,
			"jpeg_pipe" | "png_pipe" | "bmp_pipe" | "tiff_pipe" | "webp_pipe" | "exr_pipe"
			| "dpx_pipe" | "jxl_pipe" | "j2k_pipe" | "ppm_pipe" | "pgm_pipe" | "pbm_pipe"
			| "psd_pipe" | "svg_pipe" => duration <= 1,
			_ => false,
		}
}

/// Video decode state: the frame cache plus a cached swscale context.
struct VideoDecodeState {
	/// A single image has no seekable timeline. Its decoded surface is valid
	/// for every source time, including negative offsets after head extension.
	still: bool,
	scaler: Option<ScalingCache>,
	cache: VecDeque<RefFrame>,
	cache_at_zero: bool,
	cache_at_eof: bool,
	/// One second in the stream's time base.
	second_ts: i64,
	/// Whether the EOF-fallback warning has been printed for this session
	/// (the warning fires once, when the last cached frame is returned with
	/// a PTS far from the requested one).
	eof_fallback_warned: bool,
}

/// Cached swscale context (recreated when any dimension/format changes).
struct ScalingCache {
	ctx: scaling::Context,
	src_format: Pixel,
	src_width: u32,
	src_height: u32,
	dst_format: Pixel,
	dst_width: u32,
	dst_height: u32,
}

/// Audio decode state: a resampler keyed by (rate, layout).
struct AudioDecodeState {
	resampler: Option<(u32, u64, AudioResampler)>,
	/// The first sample of the next contiguous chunk: the sample index
	/// (at the current `sample_rate`) one past the last decoded chunk.
	/// Set on every successful `retrieve_audio_to`; cleared on every seek
	/// (any seek resets the decoder and resampler, breaking continuity).
	/// When the next chunk's start sample equals this, the decode can
	/// continue without re-seeking — skipping the per-chunk decoder flush
	/// and resampler reset that cause boundary artifacts (pops/clicks).
	contiguous_end_sample: Option<i64>,
	/// Tail of the last decoded codec frame that fell PAST the previous
	/// chunk's end, interleaved in the chunk's destination format;
	/// `carry_start` is the output-sample index `carry[0]` belongs to and
	/// `carry_format` the `(sample_rate, channel_layout)` it was rendered
	/// for. The decoder consumes whole codec frames, so without this
	/// carry the overflow (up to one codec frame — 1024 samples for AAC)
	/// would be lost and every chunk whose end does not align with the
	/// codec frame grid would start with a hole (a periodic stutter).
	/// Served at the start of the next contiguous chunk; cleared on
	/// seek, on format change, and on chunk failure.
	carry: Vec<f32>,
	carry_start: i64,
	carry_format: (u32, u64),
}

/// Thread count for a software codec. Hardware contexts explicitly use one
/// thread; software fallback uses the shared bounded CPU budget.
pub(crate) fn software_codec_threads() -> String {
	cpuparallel::thread_count().to_string()
}

/// A swresample conversion context.
struct AudioResampler {
	ctx: resampling::Context,
	dst_format: Sample,
	dst_layout: ChannelLayout,
	dst_rate: u32,
	dst_channels: usize,
}

impl DecoderState {
	/// Open `(filename, stream_index)` for decoding, preferring hardware
	/// decoding and probing the input.
	///
	/// MOV/MP4 carry indexed streams. A short probe avoids reading up to
	/// 20 MB at every cut. Retry with the full probe for incomplete headers.
	fn open(stream: &CodecStream) -> error::Result<DecoderState> {
		let extension = std::path::Path::new(stream.filename()).extension()
			.and_then(|s| s.to_str()).unwrap_or_default().to_ascii_lowercase();
		if matches!(extension.as_str(), "mov" | "mp4" | "m4v") {
			if let Ok(state) = Self::open_impl(stream, true, false) {
				return Ok(state);
			}
		}
		Self::open_impl(stream, true, true)
	}

	/// Open a decoder for `stream` with the hardware-decode preference
	/// explicitly on/off (the off path is the hardware fallback's software
	/// reopen).
	///
	/// `stream` names the file and the stream index to decode. `allow_hw`
	/// permits attaching a hardware device for video (VideoToolbox / VA-API /
	/// NVDEC / D3D11VA, config-gated; audio always opens software); `probe`
	/// selects the large analyze/probe window (5 s / 20 MB) instead of the
	/// minimal one, trading open latency for reliable stream detection. On
	/// success the returned state carries the opened codec plus the format,
	/// rate, layout and time base read from the stream.
	///
	/// # Errors
	///
	/// Fails when the input cannot be opened, the stream index is missing,
	/// the medium is neither video nor audio, or no decoder exists / can be
	/// opened for the codec.
	fn open_impl(stream: &CodecStream, allow_hw: bool, probe: bool) -> error::Result<DecoderState> {
		Self::open_impl_ex(stream, allow_hw, probe, None, &[])
	}

	/// [`DecoderState::open_impl`] with an explicit device preference and a
	/// per-stream device exclusion list.
	///
	/// `preferred` restricts the hardware candidate scan to one device (used by
	/// the L1 restart policy, which retries the same device instead of marking
	/// it unavailable); `exclude` lists devices this stream already gave up on.
	fn open_impl_ex(
		stream: &CodecStream,
		allow_hw: bool,
		probe: bool,
		preferred: Option<sys::AVHWDeviceType>,
		exclude: &[sys::AVHWDeviceType],
	) -> error::Result<DecoderState> {
		let mut dict = Dictionary::new();
		if probe {
			dict.set("analyzeduration", "5000000");
			dict.set("probesize", "20000000");
		} else {
			dict.set("analyzeduration", "0");
			dict.set("probesize", "32768");
		}
		let input_started = time::Instant::now();
		let input = mediaio::open_input(stream.filename(), Some(dict)).map_err(ffmpeg_err)?;
		if env::var_os("OAK_DEBUG_HW").is_some() {
			eprintln!(
				"[decode] open input probe={probe} took {}ms",
				input_started.elapsed().as_millis()
			);
		}

		let stream_index = stream.stream() as usize;
		let fstream = input
			.stream(stream_index)
			.ok_or_else(|| fail(format!("no stream {}", stream.stream())))?;
		let params = fstream.parameters();
		let medium = params.medium();
		let codec_id = params.id();

		// Hardware decode is the mandated default: on video streams open
		// the regular decoder with the platform's hardware device
		// attached (the FFmpeg 8 hwaccel model: VideoToolbox / VA-API /
		// NVDEC / D3D11VA, config-gated); pure software is the fallback
		// when no hardware device is available.
		let mut hw_device: Option<sys::AVHWDeviceType> = None;
		let source_codec_id = unsafe { (*params.as_ptr()).codec_id } as i32;
		let source_profile = unsafe { (*params.as_ptr()).profile };
		let source_pixel_format = unsafe { (*params.as_ptr()).format };
		// SAFETY: params belongs to the open input. Freeze before the demuxer
		// can update its stream parameters on an in-band order change.
		let declared_order = display_order(unsafe { (*params.as_ptr()).field_order });
		// A single image has no subsequent frames over which to amortize
		// device creation, hardware format negotiation or driver fallback.
		let single_image = standalone_image(input.format().name(), fstream.frames(), fstream.duration());
		let hw_opened = if allow_hw && !single_image
			&& declared_order == Interlacing::None
			&& matches!(medium, MediaType::Video)
			&& crate::hwdecode::hardware_decoding_enabled()
		{
			ffmpeg::decoder::find(codec_id).and_then(|codec| {
				let candidates: Vec<sys::AVHWDeviceType> = match preferred {
					Some(device) => vec![device],
					None => crate::hwdecode::candidates_for(&params),
				};
				candidates.iter().find_map(|device_type| {
					// L0: a device whose context creation failed is skipped
					// process-wide; `exclude` is the per-stream list.
					if crate::hwdecode::device_unavailable(*device_type)
						|| exclude.contains(device_type)
					{
						return None;
					}
					let key = HwFormatKey::new(
						*device_type,
						source_codec_id,
						source_profile,
						source_pixel_format,
					);
					// L3: a device+format combination whose hardware attempts
					// mostly failed stays skipped until its TTL expires.
					if crate::hwdecode::format_degraded(&key) {
						return None;
					}
					// 4:2:2 10-bit heuristic: hardware frames the GPU cannot
					// import pay a 4K download per frame — software decode is
					// cheaper, so the format is skipped while it prefers
					// software.
					if crate::hwdecode::prefer_software_for(&key) {
						return None;
					}
					crate::hwdecode::open_hw_accel(&params, codec, *device_type).map(
						|(opened, device_type)| {
							hw_device = Some(device_type);
							opened
						},
					)
				})
			})
		} else {
			None
		};

		// Per-medium stream parameters (mirroring the bridge stream info);
		// read before `params` is moved into the codec context below.
		let mut input_sample_format = Sample::None;
		let mut input_sample_rate = 0;
		let mut input_channel_layout_mask = 0u64;
		if matches!(medium, MediaType::Audio) {
			let raw = unsafe { params.as_ptr() };
			input_sample_format = sample_from_raw(unsafe { (*raw).format });
			input_sample_rate = unsafe { (*raw).sample_rate }.max(0) as u32;
			input_channel_layout_mask = channel_layout_mask(unsafe { (*raw).ch_layout });
		}

		let opened = match hw_opened {
			Some(opened) => {
				crate::hwdecode::HW_VIDEO_OPENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				opened
			}
			None => {
				crate::hwdecode::SW_DECODER_OPENS
					.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				if matches!(medium, MediaType::Video) {
					crate::hwdecode::SW_VIDEO_OPENS
						.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				} else {
					crate::hwdecode::SW_AUDIO_OPENS
						.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				}
				let codec = ffmpeg::decoder::find(codec_id)
					.ok_or_else(|| fail(format!("no decoder for codec {codec_id:?}")))?;
				let mut open_opts = Dictionary::new();
				open_opts.set("threads", &software_codec_threads());
				ffmpeg::codec::Context::from_parameters(params)
					.map_err(ffmpeg_err)?
					.decoder()
					.open_as_with(codec, open_opts)
					.map_err(ffmpeg_err)?
			}
		};

		let inner = match medium {
			MediaType::Video => DecoderInner::Video(ffmpeg::codec::decoder::Video(opened)),
			MediaType::Audio => DecoderInner::Audio(ffmpeg::codec::decoder::Audio(opened)),
			other => {
				return Err(fail(format!(
					"stream {} is {:?}, expected video or audio",
					stream.stream(),
					other
				)))
			}
		};

		let stream_time_base = fstream.time_base();
		let stream_start_time = fstream.start_time();
		let format_start_time = unsafe { (*input.as_ptr()).start_time };

		// One second in the stream's time base (round of den/num).
		let second_ts = (stream_time_base.1 as f64 / stream_time_base.0 as f64).round() as i64;
		let video = if matches!(medium, MediaType::Video) {
			Some(VideoDecodeState {
				still: single_image,
				scaler: None,
				cache: VecDeque::new(),
				cache_at_zero: false,
				cache_at_eof: false,
				second_ts,
				eof_fallback_warned: false,
			})
		} else {
			None
		};
		let audio = if matches!(medium, MediaType::Audio) {
			Some(AudioDecodeState {
				resampler: None,
				contiguous_end_sample: None,
				carry: Vec::new(),
				carry_start: 0,
				carry_format: (0, 0),
			})
		} else {
			None
		};

		let hw_key = hw_device.map(|device| {
			HwFormatKey::new(device, source_codec_id, source_profile, source_pixel_format)
		});

		Ok(DecoderState {
			declared_order,
			input,
			filename: stream.filename().to_string(),
			stream_index,
			inner,
			hw_device,
			hw_health: HwStreamHealth::new(),
			hw_key,
			failed_hw_devices: Vec::new(),
			software_escape: None,
			last_failed_time: None,
			stream_time_base,
			stream_start_time,
			format_start_time,
			input_sample_format,
			input_sample_rate,
			input_channel_layout_mask,
			eof: false,
			video,
			audio,
			#[cfg(test)]
			audio_seeks: 0,
		})
	}

	/// Reopen after a hardware session produced software frames (the device
	/// accepted the session but silently decoded on the CPU). The current
	/// device is excluded for this stream — never marked unavailable
	/// process-wide — the remaining candidates are tried (a 10-bit 4:2:2 H.264
	/// can fail on VAAPI while NVDEC/CUDA decodes it), and software is the
	/// final fallback. The stream's format key is recorded as a failure for
	/// the L3 ratio breaker.
	fn reopen_after_hw_failure(&mut self) -> error::Result<()> {
		crate::hwdecode::HW_FALLBACKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		// Per-stream exclusion, not the process-wide device cache: a frame
		// this device could not produce says nothing about the device type as
		// a whole (VideoToolbox decodes other profiles of the same codec).
		if let Some(failed) = self.hw_device {
			if !self.failed_hw_devices.contains(&failed) {
				self.failed_hw_devices.push(failed);
			}
		}
		if let Some(key) = self.hw_key {
			crate::hwdecode::note_format_attempt(&key, false);
		}
		self.hw_health.pin();
		crate::hwdecode::HW_STREAM_PINS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		let stream = CodecStream::with_block(self.filename.clone(), self.stream_index as i32, None);
		let exclude = self.failed_hw_devices.clone();
		let fresh = Self::open_impl_ex(&stream, true, false, None, &exclude)
			.or_else(|_| Self::open_impl_ex(&stream, false, false, None, &[]))?;
		self.adopt_reopened(fresh);
		Ok(())
	}

	/// Reopen the session as a pure software decode. Kept as the explicit
	/// software escape hatch (tests and callers that already decided).
	#[allow(dead_code)]
	fn reopen_software(&mut self) -> error::Result<()> {
		self.hw_health.pin();
		let stream = CodecStream::with_block(self.filename.clone(), self.stream_index as i32, None);
		let fresh = Self::open_impl_ex(&stream, false, false, None, &[])?;
		self.adopt_reopened(fresh);
		Ok(())
	}

	/// Restart the hardware session on the same device — the FFmpeg
	/// "needs reconfig, restarting" equivalent — without touching the device
	/// negative cache or the per-stream health budget.
	fn restart_hardware_session(&mut self) -> error::Result<()> {
		let Some(device) = self.hw_device else {
			return Err(fail("no hardware device to restart"));
		};
		let stream = CodecStream::with_block(self.filename.clone(), self.stream_index as i32, None);
		let fresh = Self::open_impl_ex(&stream, true, false, Some(device), &[])?;
		if fresh.hw_device != Some(device) {
			return Err(fail("hardware session could not be restarted"));
		}
		self.adopt_reopened(fresh);
		Ok(())
	}

	/// Pin this stream to software (L2) and reopen it on the CPU.
	fn pin_software_session(&mut self) -> error::Result<()> {
		self.hw_health.pin();
		let stream = CodecStream::with_block(self.filename.clone(), self.stream_index as i32, None);
		let fresh = Self::open_impl_ex(&stream, false, false, None, &[])?;
		self.adopt_reopened(fresh);
		Ok(())
	}

	/// Install a reopened session while preserving the per-stream hardware
	/// health (the retry budget must survive a reopen) and clearing the
	/// hardware key when the fresh session is software.
	fn adopt_reopened(&mut self, mut fresh: DecoderState) {
		fresh.hw_health = self.hw_health.clone();
		fresh.failed_hw_devices = self.failed_hw_devices.clone();
		// The escape session belongs to the old stream position; drop it and
		// reopen lazily if another frame needs it.
		fresh.software_escape = None;
		fresh.last_failed_time = None;
		if fresh.hw_device.is_none() {
			fresh.hw_key = None;
		}
		mem::swap(self, &mut fresh);
	}

	fn send_packet(&mut self, packet: &ffmpeg::packet::Packet) -> error::Result<()> {
		match &mut self.inner {
			DecoderInner::Video(d) => d.send_packet(packet).map_err(ffmpeg_err),
			DecoderInner::Audio(d) => d.send_packet(packet).map_err(ffmpeg_err),
		}
	}

	fn send_eof(&mut self) -> error::Result<()> {
		match &mut self.inner {
			DecoderInner::Video(d) => d.send_eof().map_err(ffmpeg_err),
			DecoderInner::Audio(d) => d.send_eof().map_err(ffmpeg_err),
		}
	}

	/// One receive attempt on the decoder.
	fn pull(&mut self) -> error::Result<Pull> {
		let result = match &mut self.inner {
			DecoderInner::Video(d) => {
				let mut scratch = ffmpeg::frame::Video::empty();
				d.receive_frame(&mut scratch).map(|_| {
					Pull::Frame(DecodedFrame::Video(mem::replace(
						&mut scratch,
						ffmpeg::frame::Video::empty(),
					)))
				})
			}
			DecoderInner::Audio(d) => {
				let mut scratch = ffmpeg::frame::Audio::empty();
				d.receive_frame(&mut scratch).map(|_| {
					Pull::Frame(DecodedFrame::Audio(mem::replace(
						&mut scratch,
						ffmpeg::frame::Audio::empty(),
					)))
				})
			}
		};
		match result {
			Ok(p) => Ok(p),
			Err(FfmpegError::Eof) => Ok(Pull::Eof),
			Err(FfmpegError::Other { errno }) if errno == ffmpeg::error::EAGAIN => Ok(Pull::Eagain),
			Err(e) => Err(ffmpeg_err(e)),
		}
	}

	/// Feed the next packet of the opened stream into the decoder.
	fn feed_packet(&mut self) -> error::Result<PacketFeed> {
		let mut pkt = ffmpeg::packet::Packet::empty();
		match pkt.read(&mut self.input) {
			Ok(()) => {
				if pkt.stream() == self.stream_index {
					self.send_packet(&pkt)?;
				}
				Ok(PacketFeed::Sent)
			}
			Err(FfmpegError::Eof) => {
				self.send_eof()?;
				Ok(PacketFeed::InputEof)
			}
			Err(e) => Err(ffmpeg_err(e)),
		}
	}

	/// Pull the next decoded frame, feeding packets as needed. Returns
	/// `Ok(None)` once the decoder is drained.
	fn next_frame(&mut self) -> error::Result<Option<DecodedFrame>> {
		if self.eof {
			return Ok(None);
		}
		loop {
			match self.pull()? {
				Pull::Frame(f) => return Ok(Some(f)),
				Pull::Eof => {
					self.eof = true;
					return Ok(None);
				}
				Pull::Eagain => {
					self.feed_packet()?;
				}
			}
		}
	}

	/// Seek to `timestamp` (in the stream's time base) and flush the decoder.
	///
	/// # CPP-PARITY
	/// `fb_decoder_seek` semantics (backward seek on the stream, decoder
	/// flushed afterwards).
	fn seek(&mut self, timestamp: i64) -> error::Result<()> {
		let stream_tb = self
			.input
			.stream(self.stream_index)
			.map(|s| s.time_base())
			.unwrap_or(FfRational(1, 1));
		let target =
			unsafe { sys::av_rescale_q(timestamp, self.stream_time_base.into(), stream_tb.into()) };
		let ret = unsafe {
			sys::av_seek_frame(
				self.input.as_mut_ptr(),
				self.stream_index as i32,
				target,
				sys::AVSEEK_FLAG_BACKWARD,
			)
		};
		if ret < 0 {
			return Err(ffmpeg_err(FfmpegError::from(ret)));
		}
		match &mut self.inner {
			DecoderInner::Video(d) => d.flush(),
			DecoderInner::Audio(d) => d.flush(),
		}
		#[cfg(test)]
		{
			self.audio_seeks += 1;
		}
		self.eof = false;
		// Any seek breaks audio continuity (decoder flush + resampler
		// reset): the next audio chunk must not skip its own seek, the
		// carried overflow belongs to the pre-seek position, and the
		// cached resampler's internal state is stale — drop it so a
		// post-seek decode is identical to a fresh one (reusing it
		// measurably shifted the output).
		if let Some(a) = &mut self.audio {
			a.contiguous_end_sample = None;
			a.carry.clear();
			a.resampler = None;
		}
		Ok(())
	}

	/// The smallest positive PTS gap between consecutive cached frames, in
	/// the stream's time base. `None` when it cannot be derived (fewer than
	/// two frames, or all frames share a PTS).
	fn frame_interval_ts(video: &VideoDecodeState) -> Option<u64> {
		let mut min: Option<u64> = None;
		for pair in video.cache.iter().zip(video.cache.iter().skip(1)) {
			let a = pair.0.pts().unwrap_or(AV_NOPTS_VALUE);
			let b = pair.1.pts().unwrap_or(AV_NOPTS_VALUE);
			if a != AV_NOPTS_VALUE && b != AV_NOPTS_VALUE {
				let gap = b.abs_diff(a);
				if gap > 0 {
					min = Some(min.map_or(gap, |m: u64| m.min(gap)));
				}
			}
		}
		min
	}

	/// Retrieve the video frame at (or before) `time`, mirroring the C++
	/// `retrieve_frame` seek/cache logic.
	///
	/// `time` is the requested position as a rational timecode, converted to
	/// a timestamp in the stream time base and offset by the container's
	/// start time. Cached frames are tried first; on a miss the decoder seeks
	/// up to `maximum_queue_size` frames early and, when the seek overshoots
	/// the target, steps back a second at a time. With `any_timecode` the
	/// first frame decoded at/after the seek point is accepted instead of
	/// requiring an exact match. `cancelled`, when set, aborts the loop. At
	/// EOF the last cached frame is returned (with a one-shot diagnostic when
	/// it is far from the requested time); the cache is kept for the next
	/// call.
	///
	/// # Returns
	///
	/// The best-matching frame, or `None` when `cancelled` fired or no frame
	/// was produced.
	///
	/// # Errors
	///
	/// Fails on `unexpected codec EOF` (an empty cache at EOF that a rewind
	/// does not fix) and on seek/feed errors.
	fn retrieve_frame(
		&mut self,
		time: &Rational,
		any_timecode: bool,
		cancelled: Option<&CancelAtom>,
	) -> error::Result<Option<RefFrame>> {
		// `any_timecode` is the drain / EOF-fallback request (last-frame
		// probing, truncated-file recovery), not a normal seek-to-time decode.
		// A fresh session returns EINVAL on the first pull of this form — an
		// FFmpeg receive-without-packet quirk, not a hardware failure — and the
		// historical behaviour reopens software and retries. Keep it: the L1
		// policy below applies to explicit-timestamp decodes only.
		if any_timecode {
			return match self.retrieve_frame_impl(time, any_timecode, cancelled) {
				Err(_) if self.hw_device.is_some() => {
					self.reopen_software()?;
					self.retrieve_frame_impl(time, any_timecode, cancelled)
				}
				result => result,
			};
		}

		// 4:2:2 10-bit heuristic: once the format prefers software (its
		// hardware frames must be downloaded per frame), switch before the
		// next decode so no frame is in flight during the reopen.
		if self.hw_device.is_some()
			&& self
				.hw_key
				.is_some_and(|key| crate::hwdecode::prefer_software_for(&key))
		{
			self.pin_software_session()?;
		}

		// L1/L2 policy. A hardware decode error does not disable hardware for
		// the stream. The order is:
		//   1. restart the same device and retry (once per failing timestamp;
		//      `retrieve_frame_impl` re-seeks, so the retry is keyframe-aligned),
		//   2. decode just that frame through the software escape session and
		//      keep hardware for the following frames,
		//   3. pin the stream to software once both budgets are spent.
		loop {
			match self.retrieve_frame_impl(time, any_timecode, cancelled) {
				Ok(Some(frame)) => {
					if self.hw_device.is_some() {
						self.hw_health.on_decode_success();
						self.last_failed_time = None;
						if let Some(key) = self.hw_key {
							crate::hwdecode::note_format_attempt(&key, true);
						}
					}
					return Ok(Some(frame));
				}
				Ok(None) => return Ok(None),
				Err(error) => {
					// A software session (pinned or the escape itself) has no
					// hardware left to retry: surface the error.
					let (Some(key), Some(_device)) = (self.hw_key, self.hw_device) else {
						return Err(error);
					};
					crate::hwdecode::HW_DECODE_FAILURES
						.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
					self.hw_health.note_decode_failure();
					let debug = env::var_os("OAK_DEBUG_HW").is_some();

					// L1a: retry the same device once per failing timestamp.
					let retried_this_frame = self.last_failed_time == Some(*time);
					if !retried_this_frame && self.hw_health.admit_restart() {
						if debug {
							eprintln!(
								"[hwpoll] hardware decode failed; restarting the session \
								 (consecutive {}, restarts {})",
								self.hw_health.consecutive_failures(),
								self.hw_health.session_restarts()
							);
						}
						crate::hwdecode::HW_SESSION_RESTARTS
							.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
						if self.restart_hardware_session().is_ok() {
							self.last_failed_time = Some(*time);
							continue;
						}
					}

					// L1b: decode this frame in software; hardware stays alive
					// for the rest of the stream.
					if self.hw_health.admit_frame_fallback() {
						if debug {
							eprintln!(
								"[hwpoll] frame {time:?} decoded through the software escape \
								 (frame fallbacks {})",
								self.hw_health.frame_fallbacks()
							);
						}
						if let Ok(Some(frame)) =
							self.decode_with_software_escape(time, any_timecode, cancelled)
						{
							crate::hwdecode::HW_FRAME_FALLBACKS
								.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
							return Ok(Some(frame));
						}
					}

					// L2: pin the stream to software.
					if debug {
						eprintln!(
							"[hwpoll] pinning the stream to software \
							 (consecutive {}, restarts {}, frame fallbacks {})",
							self.hw_health.consecutive_failures(),
							self.hw_health.session_restarts(),
							self.hw_health.frame_fallbacks()
						);
					}
					crate::hwdecode::HW_STREAM_PINS
						.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
					crate::hwdecode::note_format_attempt(&key, false);
					self.pin_software_session()?;
				}
			}
		}
	}

	/// Decode one frame through the lazily opened software session (L1
	/// frame-level fallback) while the hardware session is kept for the
	/// following frames.
	fn decode_with_software_escape(
		&mut self,
		time: &Rational,
		any_timecode: bool,
		cancelled: Option<&CancelAtom>,
	) -> error::Result<Option<RefFrame>> {
		if self.software_escape.is_none() {
			let stream =
				CodecStream::with_block(self.filename.clone(), self.stream_index as i32, None);
			self.software_escape = Some(Box::new(Self::open_impl_ex(
				&stream,
				false,
				false,
				None,
				&[],
			)?));
		}
		let escape = self.software_escape.as_mut().expect("opened above");
		escape.retrieve_frame_impl(time, any_timecode, cancelled)
	}

	fn retrieve_frame_impl(
		&mut self,
		time: &Rational,
		any_timecode: bool,
		cancelled: Option<&CancelAtom>,
	) -> error::Result<Option<RefFrame>> {
		// Move the video state out so `self.seek` / `self.pull` (which touch
		// other fields) can be called without conflicting borrows.
		let mut video = self
			.video
			.take()
			.expect("retrieve_frame requires a video session");

		// Every early return must hand the video state back: it was moved out
		// above, and a `?` that skipped the restore left `self.video` as None,
		// so every later request on this decoder panicked with
		// "retrieve_frame requires a video session".
		macro_rules! keep {
			($e:expr) => {
				match $e {
					Ok(value) => value,
					Err(error) => {
						self.video = Some(video);
						return Err(error);
					}
				}
			};
		}

		if video.still && !video.cache.is_empty() {
			let result = video.cache.front().cloned();
			self.video = Some(video);
			return Ok(result);
		}
		// Read the first packet directly. Even seeking to zero is unsupported
		// by some image2 inputs. The same path serves CPU and GPU requests.
		let any_timecode = any_timecode || video.still;
		let mut target_ts = quercus_rational(self.stream_time_base).time_to_timestamp(*time);
		if self.format_start_time != AV_NOPTS_VALUE {
			target_ts += unsafe {
				sys::av_rescale_q(
					self.format_start_time,
					FfRational(1, FB_TIME_BASE as i32).into(),
					self.stream_time_base.into(),
				)
			};
		}

		const MIN_SEEK: i64 = 0;
		let mut seek_ts = (target_ts - maximum_queue_size() as i64).max(MIN_SEEK);
		let mut still_seeking = false;

		if !any_timecode {
			// If the frame wasn't in the frame cache, see if this cache is
			// too old to use (CPP-PARITY ffmpegdecoder.cpp:975).
			if video.cache.is_empty()
				|| target_ts < pts_of(video.cache.front()).unwrap_or(AV_NOPTS_VALUE)
				|| target_ts
					> pts_of(video.cache.back()).unwrap_or(AV_NOPTS_VALUE) + 2 * video.second_ts
			{
				video.cache.clear();
				video.cache_at_eof = false;

				keep!(self.seek(seek_ts));
				if seek_ts == MIN_SEEK {
					video.cache_at_zero = true;
				}

				still_seeking = true;
			} else if let Some(cached) = get_frame_from_cache(&video, target_ts) {
				self.video = Some(video);
				return Ok(Some(cached));
			}
		}

		let mut retried_after_eof = false;
		let mut return_frame: Option<RefFrame> = None;

		loop {
			if cancel_atom_is_cancelled(cancelled) {
				break;
			}

			let frame = match keep!(self.pull()) {
				Pull::Frame(DecodedFrame::Video(f)) => {
					// Hardware surfaces stay as they are: the import path
					// (M5) and `scale_video_to_f32` decide between
					// zero-copy GPU import and the CPU transfer. Keeping
					// the raw frame in the cache lets an import attempt
					// and a CPU fallback share one decode.
					keep!(RefFrame::from_video(&f)
						.ok_or_else(|| fail("frame reference allocation failed")))
				}
				Pull::Frame(_) => unreachable!("video session yields only video frames"),
				Pull::Eof => {
					// Handle an "expected" EOF by using the last cached frame
					// (CPP-PARITY ffmpegdecoder.cpp:1043).
					video.cache_at_eof = true;
					if video.cache.is_empty() {
						if !retried_after_eof {
							retried_after_eof = true;
							video.cache.clear();
							keep!(self.seek(MIN_SEEK));
							video.cache_at_zero = true;
							still_seeking = true;
							continue;
						}
						self.video = Some(video);
						return Err(fail("unexpected codec EOF - unable to retrieve frame"));
					}
					return_frame = video.cache.back().cloned();
					// The returned frame is the last cached one, which may
					// sit far from the requested timestamp (e.g. a corrupt
					// or truncated file whose frames all decode to the
					// start). Warn once per session with the actual offsets
					// so the mismatch is diagnosable; skip files whose
					// frames carry no usable PTS spacing (still images).
					if !video.eof_fallback_warned {
						video.eof_fallback_warned = true;
						if let (Some(frame), Some(gap)) =
							(return_frame.as_ref(), Self::frame_interval_ts(&video))
						{
							let got = frame.pts().unwrap_or(AV_NOPTS_VALUE);
							if got != AV_NOPTS_VALUE && got.abs_diff(target_ts) > gap {
								eprintln!(
									"quercus-codec: EOF fallback in '{}': target {} got {} (frame gap {})",
									self.filename, target_ts, got, gap
								);
							}
						}
					}
					break;
				}
				Pull::Eagain => {
					keep!(self.feed_packet());
					continue;
				}
			};

			if cancel_atom_is_cancelled(cancelled) {
				break;
			}

			let frame_pts = frame.pts().unwrap_or(AV_NOPTS_VALUE);

			if still_seeking {
				// Handle a failed seek: step back by one second and retry
				// (CPP-PARITY ffmpegdecoder.cpp:1028).
				if !video.cache_at_zero && frame_pts > target_ts {
					seek_ts = (seek_ts - video.second_ts).max(MIN_SEEK);
					keep!(self.seek(seek_ts));
					if seek_ts == MIN_SEEK {
						video.cache_at_zero = true;
					}
					continue;
				}
				still_seeking = false;
			}

			// Cut the cache down to `maximum_queue_size` before pushing
			// (CPP-PARITY ffmpegdecoder.cpp:1065).
			if video.cache.len() > maximum_queue_size() {
				video.cache.pop_front();
				video.cache_at_zero = false;
			}

			let previous = video.cache.back().cloned();
			video.cache.push_back(frame);

			if frame_pts == target_ts || any_timecode {
				return_frame = video.cache.back().cloned();
				break;
			} else if frame_pts > target_ts {
				if previous.is_none() && video.cache_at_zero {
					return_frame = video.cache.back().cloned();
				} else {
					return_frame = previous;
				}
				break;
			}
		}

		self.video = Some(video);
		Ok(return_frame)
	}

	/// Scale a decoded frame to float RGBA (F32, 4 channels), returning the
	/// raw pixel bytes, dimensions, and the source colorimetry. Mirrors
	/// `pre_process_frame` + `retrieve_video_frame_internal` scaling; unlike
	/// the old bridge path the YUV→RGB honors the frame's own colorspace
	/// (BT.601/709/2020) and range instead of assuming BT.601 limited.
	/// `target_size` resizes in the same swscale pass (native → RGBA/F32 at
	/// the target size) instead of converting at native size first — the
	/// caller's downscale then degenerates to a plain copy, and no
	/// full-resolution float intermediate (~132 MB at 4K) ever exists.
	fn scale_video_to_f32(
		&mut self,
		f: RefFrame,
		force_range: i32,
		target_size: Option<(u32, u32)>,
	) -> error::Result<(u32, u32, Vec<u8>, crate::decoder::DecodedColorMeta)> {
		// The frame's own colorimetry (set by the decoder from the
		// bitstream); raw code points pass through to the render layer.
		let (raw_primaries, raw_trc, raw_space, full_range) =
			frame_colorimetry(f.as_ptr(), force_range);
		let f = f.to_video().ok_or_else(|| fail("frame reference failed"))?;
		// Hardware frames reaching the CPU path are downloaded here — the
		// per-frame staging fallback when the zero-copy import declined
		// the frame (or the caller explicitly wants CPU pixels).
		let f = if crate::hwdecode::is_hw_format(unsafe {
			mem::transmute::<i32, sys::AVPixelFormat>((*f.as_ptr()).format)
		}) {
			crate::hwdecode::HW_SURFACES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			crate::hwdecode::transfer_to_cpu(&f)?
		} else {
			f
		};
		let video = self
			.video
			.as_mut()
			.expect("scale_video_to_f32 requires a video session");

		// # CPP-PARITY ffmpegdecoder.cpp:376: disregard "JPEG" pixel formats
		// — but a YUVJ source is full range by definition, so remember it
		// for the range decision below.
		let orig_format = f.format();
		let src_format = convert_jpeg_space_to_regular_space(orig_format);
		let mut f = f;
		f.set_format(src_format);
		f.set_color_range(if full_range {
			ffmpeg::color::Range::JPEG
		} else {
			ffmpeg::color::Range::MPEG
		});

		let (src_w, src_h) = (f.width(), f.height());
		// 目标尺寸（None = 原生；0 边回退原生，swscale 不接受 0）。
		let (w, h) = match target_size {
			Some((tw, th)) if tw > 0 && th > 0 => (tw, th),
			_ => (src_w, src_h),
		};

		// swscale cannot reliably output float RGBA on every build:
		// float output is missing from some static FFmpeg swscale
		// builds ("128bpp not supported by yuv2rgb"), and creating a
		// float context there can abort instead of erroring — RGBA64 is
		// REPORTED supported but still aborts, so only RGBAF32LE is
		// probed (on the builds that have it, e.g. the system FFmpeg,
		// it works). High-bit-depth YUV sources fall back to 16-bit
		// planar YUV 4:4:4 (converted to F32 RGBA in Rust) so their
		// precision survives. Use planar GBR with alpha for high-depth
		// RGB to avoid both the packed RGBA64 path and 8-bit truncation.
		let supported = ffmpeg::software::scaling::support::output(Pixel::RGBAF32LE);
		let (depth, is_yuv) = pix_fmt_depth_and_yuv(src_format);
		// Keep planar integer RGB at source precision: expanding 10-bit
		// samples to 16 bits in swscale can map white to 65473, not 65535.
		let planar_rgb = planar_rgb_output(src_format);
		let meta = crate::decoder::DecodedColorMeta {
			color_primaries: raw_primaries,
			color_trc: raw_trc,
			full_range,
		};
		if can_convert_native_gbr(&f, w, h, full_range) {
			return Ok((w, h, convert_gbr_to_rgba_f32(&f), meta));
		}
		let (out_fmt, f32_ok) = if let Some(format) = planar_rgb {
			(format, false)
		} else if supported {
			(Pixel::RGBAF32LE, true)
		} else if depth > 8 && is_yuv {
			(Pixel::YUV444P16LE, false)
		} else if depth > 8 {
			(Pixel::GBRAP16LE, false)
		} else {
			(Pixel::RGBA, false)
		};
		let ctx = get_or_create_scaler(&mut video.scaler, src_format, src_w, src_h, out_fmt, w, h)?;
		if out_fmt == Pixel::YUV444P16LE {
			// YUV→YUV pass-through: the 16-bit code values must reach the
			// Rust matrix conversion bit-exact. sws_setColorspaceDetails
			// has to see the SAME coefficient table for source and
			// destination — differing tables would insert a cascaded
			// YUV→RGB→YUV round trip — and both ranges are set full so
			// the YUV→YUV range recompression is skipped entirely (it
			// only runs when src_range != dst_range). The matrix and
			// full/limited expansion happen later, in
			// convert_yuv444p16_to_rgba_f32.
			unsafe {
				let table = sys::sws_getCoefficients(sws_colorspace_for(raw_space, src_w, src_h));
				sys::sws_setColorspaceDetails(
					ctx.as_mut_ptr(),
					table,
					1, // src full range (no recompression)
					table,
					1, // dst full range (no recompression)
					0,
					1 << 16,
					1 << 16,
				);
			}
		} else {
			// The YUV→RGB matrix: BT.601/709/2020 per the frame's
			// colorspace tag, with the full/limited range decided above.
			// RGB sources are untouched by the colorspace tables (swscale
			// ignores them there).
			apply_sws_colorspace(ctx, raw_space, full_range, src_w, src_h);
		}
		let mut out = ffmpeg::frame::Video::empty();
		ctx.run(&f, &mut out).map_err(ffmpeg_err)?;
		DECODE_SWSCALE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		let bytes = if f32_ok {
			let stride = out.stride(0);
			convert_rgba_f32_le(out.data(0), w, h, stride)
		} else if planar_rgb.is_some() || out_fmt == Pixel::GBRAP16LE {
			convert_gbr_to_rgba_f32(&out)
		} else if out_fmt == Pixel::YUV444P16LE {
			convert_yuv444p16_to_rgba_f32(
				&out,
				w,
				h,
				yuv_matrix_for(raw_space, src_w, src_h),
				full_range,
			)
		} else {
			let stride = out.stride(0);
			convert_rgba8_to_f32(out.data(0), w, h, stride)
		};
		Ok((w, h, bytes, meta))
	}

	/// Fill `dest` (interleaved f32) with the decoded audio covering
	/// `range`, resampled to `sample_rate` / `channel_layout`. Samples
	/// outside the decoded media are left as silence.
	fn retrieve_audio_to(
		&mut self,
		dest: &mut [f32],
		range: &TimeRange,
		sample_rate: i32,
		channel_layout: u64,
	) -> error::Result<RetrieveAudioStatus> {
		let dst_layout = channel_layout_from_mask(channel_layout);
		let dst_channels = dst_layout.channels().max(0) as usize;
		if dst_channels == 0 {
			return Ok(RetrieveAudioStatus::Unsupported);
		}

		let start_sec = range.in_().to_f64();
		let end_sec = range.out().to_f64();
		let start_sample = (start_sec * sample_rate as f64).round() as i64;
		let end_sample = (end_sec * sample_rate as f64).round() as i64;
		if end_sample <= start_sample {
			return Ok(RetrieveAudioStatus::Success);
		}

		dest.fill(0.0);

		// Continuity fast path: when this chunk's start sample equals the
		// sample one past the previous chunk's end, the decoder and
		// resampler are still positioned exactly there — continue without
		// seeking. Skipping the per-chunk seek avoids the decoder flush and
		// resampler reset whose boundary artifacts (silence gaps, phase
		// resets) were audible as pops/clicks at chunk edges. The caller's
		// anchored sample grid (`round(out·rate) − round(in·rate)`) makes
		// the next chunk's start exactly the previous chunk's recorded end,
		// so exact comparison is correct.
		let contiguous = self
			.audio
			.as_ref()
			.map(|a| {
				a.contiguous_end_sample == Some(start_sample)
					&& a.carry_format == (sample_rate as u32, channel_layout)
			})
			.unwrap_or(false);
		if !contiguous {
			// Seek to just before the range start.
			let start_ts = quercus_rational(self.stream_time_base)
				.time_to_timestamp(Rational::from_double(start_sec));
			self.seek(start_ts)?;
		}

		// Serve the overflow tail carried over from the previous chunk:
		// it belongs exactly at this chunk's start (the anchored grid
		// makes positions exact). A stale or format-mismatched carry is
		// discarded (a pre-seek carry was already cleared by seek()).
		let dest_frames = (dest.len() / dst_channels) as i64;
		let mut carried_frames: i64 = 0;
		let valid_continuation = {
			let a = self.audio.as_mut().expect("audio session");
			let valid = contiguous
				&& a.carry_format == (sample_rate as u32, channel_layout)
				&& a.carry_start == start_sample;
			if valid && !a.carry.is_empty() {
				let n_frames = (a.carry.len() / dst_channels).min(dest_frames as usize);
				dest[..n_frames * dst_channels]
					.copy_from_slice(&a.carry[..n_frames * dst_channels]);
				carried_frames = n_frames as i64;
				// A chunk shorter than the carry (degenerate grid) keeps
				// the remainder for the next chunk.
				a.carry.drain(..n_frames * dst_channels);
				a.carry_start += n_frames as i64;
			} else {
				a.carry.clear();
			}
			if dest_frames > 0 && carried_frames >= dest_frames {
				a.contiguous_end_sample = Some(start_sample + dest_frames);
				return Ok(RetrieveAudioStatus::Success);
			}
			valid
		};

		// The fill+decode+flush body runs in a closure so the success path
		// can record the chunk's end sample (continuity) and an error path
		// can clear it (the decoder/resampler position is unknown after a
		// mid-chunk failure).
		let read = (|| -> error::Result<RetrieveAudioStatus> {
			// Take the cached resampler out (or create one) so the decode loop
			// below can borrow `self` freely; it is put back before returning.
			let src_layout = channel_layout_from_mask(self.input_channel_layout_mask);
			let mut resampler = match self.audio.as_mut().expect("audio session").resampler.take() {
				Some((rate, layout, rs))
					if rate == sample_rate as u32 && layout == channel_layout =>
				{
					rs
				}
				_ => AudioResampler::get(
					self.input_sample_format,
					src_layout,
					self.input_sample_rate,
					Sample::F32(SampleType::Packed),
					dst_layout,
					sample_rate as u32,
				)?,
			};
			let stream_time_base = self.stream_time_base;

			let mut next_sample: Option<i64> = if valid_continuation {
				Some(start_sample + carried_frames)
			} else {
				None
			};
			// Overflow past this chunk's end (see AudioDecodeState::carry):
			// the decoder consumes whole codec frames, so the tail of the
			// last frame crossing the chunk end would otherwise be lost
			// and the next chunk would start with a hole.
			let mut new_carry: Vec<f32> = Vec::new();
			let mut new_carry_start: i64 = start_sample + dest_frames;
			let mut hit_eof = true;

			while let Some(frame) = self.next_frame()? {
				let DecodedFrame::Audio(audio) = frame else {
					continue;
				};
				let converted = resample_to_interleaved_f32(&mut resampler, &audio)?;
				if converted.is_empty() {
					continue;
				}
				let chunk_samples = (converted.len() / dst_channels) as i64;
				let pts_sample = audio.pts().map(|pts| {
					let secs = quercus_rational(stream_time_base)
						.timestamp_to_time(pts)
						.to_f64();
					(secs * sample_rate as f64).round() as i64
				});
				let frame_start =
					resolve_audio_frame_start(next_sample, pts_sample, start_sample, sample_rate);
				let (offset, offset_end, frame_end) =
					audio_frame_position(frame_start, start_sample, chunk_samples)?;
				if offset < dest_frames && offset_end > 0 {
					let copy_start = offset.max(0) as usize;
					let copy_end = offset_end.min(dest_frames).max(0) as usize;
					if copy_end > copy_start {
						let src_off = (copy_start as i64 - offset) as usize * dst_channels;
						let n = (copy_end - copy_start) * dst_channels;
						let dst_off = copy_start * dst_channels;
						if dst_off + n <= dest.len() {
							dest[dst_off..dst_off + n]
								.copy_from_slice(&converted[src_off..src_off + n]);
						}
					}
				}
				if offset_end > dest_frames {
					let inside = (dest_frames - offset).clamp(0, chunk_samples) as usize;
					let pos = frame_start + inside as i64;
					if !new_carry.is_empty()
						&& pos != new_carry_start + (new_carry.len() / dst_channels) as i64
					{
						// Non-adjacent overflow (should not happen): keep
						// only the latest contiguous run.
						new_carry.clear();
						new_carry_start = pos;
					}
					if new_carry.is_empty() {
						new_carry_start = pos;
					}
					new_carry.extend_from_slice(&converted[inside * dst_channels..]);
				}
				next_sample = Some(frame_end);
				if offset_end >= dest_frames {
					hit_eof = false;
					break;
				}
			}

			// Put the resampler back into the cache for the next call.
			self.audio.as_mut().expect("audio session").resampler =
				Some((sample_rate as u32, channel_layout, resampler));

			// Flush any samples still buffered in the resampler (rate conversion
			// tail) only at real EOF, appending after the last decoded sample.
			if hit_eof {
				let resampler = self
					.audio
					.as_mut()
					.expect("audio session")
					.resampler
					.as_mut()
					.map(|r| &mut r.2)
					.unwrap();
				if let Some(flush) = flush_resampler_interleaved_f32(resampler)? {
					if !flush.is_empty() {
						let chunk_samples = (flush.len() / dst_channels) as i64;
						let frame_start = next_sample.unwrap_or(start_sample);
						let (offset, offset_end, _) =
							audio_frame_position(frame_start, start_sample, chunk_samples)?;
						if offset < dest_frames && offset_end > 0 {
							let copy_start = offset.max(0) as usize;
							let copy_end = offset_end.min(dest_frames).max(0) as usize;
							if copy_end > copy_start {
								let src_off = (copy_start as i64 - offset) as usize * dst_channels;
								let n = (copy_end - copy_start) * dst_channels;
								let dst_off = copy_start * dst_channels;
								if dst_off + n <= dest.len() {
									dest[dst_off..dst_off + n]
										.copy_from_slice(&flush[src_off..src_off + n]);
								}
							}
						}
						if offset_end > dest_frames {
							let inside = (dest_frames - offset).clamp(0, chunk_samples) as usize;
							let pos = frame_start + inside as i64;
							if !new_carry.is_empty()
								&& pos != new_carry_start + (new_carry.len() / dst_channels) as i64
							{
								new_carry.clear();
								new_carry_start = pos;
							}
							if new_carry.is_empty() {
								new_carry_start = pos;
							}
							new_carry.extend_from_slice(&flush[inside * dst_channels..]);
						}
					}
				}
			}

			// Record the end sample: the next chunk starting exactly here
			// continues without a seek — and is served the carried overflow
			// first (see the chunk entry above).
			{
				let a = self.audio.as_mut().expect("audio session");
				a.carry = new_carry;
				a.carry_start = new_carry_start;
				a.carry_format = (sample_rate as u32, channel_layout);
				a.contiguous_end_sample = Some(start_sample + dest_frames);
			}

			Ok(RetrieveAudioStatus::Success)
		})();

		match read {
			Ok(status) => Ok(status),
			Err(e) => {
				// A failed chunk leaves the decoder/resampler position
				// unknown: force a fresh seek on the next chunk.
				if let Some(a) = &mut self.audio {
					a.contiguous_end_sample = None;
					a.carry.clear();
				}
				Err(e)
			}
		}
	}

	/// Conform the open stream's audio into per-channel PCM files, mirroring
	/// `FFmpegDecoder::conform_audio_internal`.
	///
	/// `output_filenames` holds one path per output channel (written through
	/// `PlanarFileDevice`); `sample_rate` and `channel_layout` (an FFmpeg
	/// channel mask) define the written format and `sample_format` is a raw
	/// `SampleFormat` discriminant for the per-channel sample type. The
	/// decoder is rewound to the start, its audio is resampled in a single
	/// pass and the resampler tail is flushed at the end. A set `cancelled`
	/// atom stops the loop early.
	///
	/// # Errors
	///
	/// Fails when the input channel layout is unknown, `sample_format` is
	/// unsupported or produces no planes, the output files cannot be opened,
	/// or a decode/resample/write step fails; returns
	/// [`crate::error::Error::Cancelled`] when cancellation is observed.
	fn conform_audio_to(
		&mut self,
		output_filenames: &[String],
		sample_rate: i32,
		channel_layout: u64,
		sample_format: i32,
		cancelled: Option<&CancelAtom>,
	) -> error::Result<()> {
		if self.input_channel_layout_mask == 0 {
			return Err(fail(
				"could not determine the channel layout of the audio file",
			));
		}

		let target_fmt = crate::encodingparams::sample_format_from_i32(sample_format);
		let dst_sample = sample_format_to_ffmpeg(target_fmt)
			.ok_or_else(|| fail(format!("unsupported conform sample format {sample_format}")))?;
		let dst_layout = channel_layout_from_mask(channel_layout);
		let planar = dst_sample.is_planar();
		let planes = if planar {
			dst_layout.channels().max(0) as usize
		} else {
			1
		};
		if planes == 0 {
			return Err(fail("invalid conform channel layout"));
		}

		// Seek to the start (CPP-PARITY ffmpegdecoder.cpp:694).
		self.seek(0)?;

		let mut resampler = AudioResampler::get(
			self.input_sample_format,
			channel_layout_from_mask(self.input_channel_layout_mask),
			self.input_sample_rate,
			dst_sample,
			dst_layout,
			sample_rate as u32,
		)?;

		let filenames: Vec<PathBuf> = output_filenames.iter().map(PathBuf::from).collect();
		let mut wave_out = planarfiledevice::PlanarFileDevice::new();
		if !wave_out.open(&filenames, planarfiledevice::OpenMode::WriteOnly) {
			return Err(fail("failed to open conform output files"));
		}

		let bytes_per_sample = dst_sample.bytes();
		while let Some(frame) = self.next_frame()? {
			if cancel_atom_is_cancelled(cancelled) {
				break;
			}
			let DecodedFrame::Audio(audio) = frame else {
				continue;
			};
			let planes_buf = resampler.convert_to_planes(&audio)?;
			let written = planes_buf.first().map_or(0, Vec::len) / bytes_per_sample;
			if written > 0 {
				let refs: Vec<&[u8]> = planes_buf.iter().map(|p| p.as_slice()).collect();
				wave_out.write(&refs, written as i64 * bytes_per_sample as i64, 0);
			}
		}
		// Flush the resampler tail.
		for planes_buf in resampler.flush_planes()? {
			let written = planes_buf.first().map_or(0, Vec::len) / bytes_per_sample;
			if written > 0 {
				let refs: Vec<&[u8]> = planes_buf.iter().map(|p| p.as_slice()).collect();
				wave_out.write(&refs, written as i64 * bytes_per_sample as i64, 0);
			}
		}
		wave_out.close();

		if cancel_atom_is_cancelled(cancelled) {
			return Err(error::Error::Cancelled);
		}
		Ok(())
	}
}

impl AudioResampler {
	/// Create a resampler converting from the source definition to the
	/// destination definition.
	///
	/// `src_format`/`src_layout`/`src_rate` describe the decoder output and
	/// `dst_format`/`dst_layout`/`dst_rate` the requested output. Equal rates
	/// still go through swr, which then only converts format/layout and may
	/// buffer a small delay (so callers must flush via
	/// [`flush_resampler_interleaved_f32`]). The destination channel count is
	/// derived from `dst_layout`.
	///
	/// # Errors
	///
	/// Returns the error from `resampling::Context::get` for an unsupported
	/// format/layout combination.
	fn get(
		src_format: Sample,
		src_layout: ChannelLayout,
		src_rate: u32,
		dst_format: Sample,
		dst_layout: ChannelLayout,
		dst_rate: u32,
	) -> error::Result<AudioResampler> {
		let ctx = resampling::Context::get(
			src_format, src_layout, src_rate, dst_format, dst_layout, dst_rate,
		)
		.map_err(ffmpeg_err)?;
		Ok(AudioResampler {
			ctx,
			dst_format,
			dst_layout,
			dst_rate,
			dst_channels: dst_layout.channels().max(0) as usize,
		})
	}

	/// Convert one input frame, returning one byte buffer per output plane
	/// (plane 0 for packed destinations).
	fn convert_to_planes(&mut self, input: &ffmpeg::frame::Audio) -> error::Result<Vec<Vec<u8>>> {
		let (written, bufs) = self.swr_convert_buffers(input)?;
		let _ = written;
		Ok(bufs)
	}

	/// Convert one input frame into a freshly allocated output frame in the
	/// destination format, layout and rate.
	fn convert_to_frame(
		&mut self,
		input: &ffmpeg::frame::Audio,
	) -> error::Result<ffmpeg::frame::Audio> {
		let (written, bufs) = self.swr_convert_buffers(input)?;
		let mut out = ffmpeg::frame::Audio::new(self.dst_format, written, self.dst_layout);
		out.set_rate(self.dst_rate);
		for (plane, buf) in bufs.iter().enumerate() {
			let len = buf.len().min(out.data_mut(plane).len());
			out.data_mut(plane)[..len].copy_from_slice(&buf[..len]);
		}
		Ok(out)
	}

	/// Flush any samples still buffered inside the resampler, as planes.
	fn flush_planes(&mut self) -> error::Result<Vec<Vec<Vec<u8>>>> {
		let mut all: Vec<Vec<Vec<u8>>> = Vec::new();
		for _ in 0..32 {
			let out_samples = unsafe { sys::swr_get_out_samples(self.ctx.as_mut_ptr(), 0) };
			if out_samples <= 0 {
				break;
			}
			let (bufs, written) = self.swr_convert(out_samples as usize, None, 0)?;
			if written == 0 {
				break;
			}
			all.push(bufs);
		}
		Ok(all)
	}

	/// Run the swr conversion for `input`, returning the number of written
	/// samples and one byte buffer per output plane.
	fn swr_convert_buffers(
		&mut self,
		input: &ffmpeg::frame::Audio,
	) -> error::Result<(usize, Vec<Vec<u8>>)> {
		let in_samples = input.samples() as i32;
		let out_samples = unsafe { sys::swr_get_out_samples(self.ctx.as_mut_ptr(), in_samples) };
		if out_samples < 0 {
			return Err(ffmpeg_err(FfmpegError::from(out_samples)));
		}
		if out_samples == 0 {
			return Ok((0, Vec::new()));
		}
		let in_ptrs: Vec<*const u8> = (0..input.planes())
			.map(|i| input.data(i).as_ptr())
			.collect();
		let (bufs, written) = self.swr_convert(out_samples as usize, Some(&in_ptrs), in_samples)?;
		Ok((written, bufs))
	}

	/// Allocate output buffers for `out_samples` and run `swr_convert`
	/// (with the given input pointers, or a drain when `None`).
	fn swr_convert(
		&mut self,
		out_samples: usize,
		in_ptrs: Option<&[*const u8]>,
		in_samples: i32,
	) -> error::Result<(Vec<Vec<u8>>, usize)> {
		let planar = self.dst_format.is_planar();
		let planes = if planar { self.dst_channels.max(1) } else { 1 };
		let plane_len =
			out_samples * self.dst_format.bytes() * if planar { 1 } else { self.dst_channels };
		let mut bufs: Vec<Vec<u8>> = (0..planes).map(|_| vec![0u8; plane_len]).collect();
		let mut out_ptrs: Vec<*mut u8> = bufs.iter_mut().map(|b| b.as_mut_ptr()).collect();
		let written = unsafe {
			sys::swr_convert(
				self.ctx.as_mut_ptr(),
				out_ptrs.as_mut_ptr(),
				out_samples as i32,
				in_ptrs.map_or(ptr::null(), |p| p.as_ptr()),
				in_samples,
			)
		};
		if written < 0 {
			return Err(ffmpeg_err(FfmpegError::from(written)));
		}
		for buf in bufs.iter_mut() {
			let keep = written as usize
				* self.dst_format.bytes()
				* if planar { 1 } else { self.dst_channels };
			buf.truncate(keep);
		}
		Ok((bufs, written as usize))
	}
}

/// Convert a decoded audio frame to interleaved f32 at the resampler's
/// destination definition.
fn resample_to_interleaved_f32(
	resampler: &mut AudioResampler,
	input: &ffmpeg::frame::Audio,
) -> error::Result<Vec<f32>> {
	let in_samples = input.samples() as i32;
	let out_samples = unsafe { sys::swr_get_out_samples(resampler.ctx.as_mut_ptr(), in_samples) };
	if out_samples < 0 {
		return Err(ffmpeg_err(FfmpegError::from(out_samples)));
	}
	if out_samples == 0 {
		return Ok(Vec::new());
	}
	let out_samples = out_samples as usize;
	let channels = resampler.dst_channels;
	let mut buf = vec![0f32; out_samples * channels];
	let out_ptrs = [buf.as_mut_ptr() as *mut u8];
	let in_ptrs: Vec<*const u8> = (0..input.planes())
		.map(|i| input.data(i).as_ptr())
		.collect();
	let written = unsafe {
		sys::swr_convert(
			resampler.ctx.as_mut_ptr(),
			out_ptrs.as_ptr(),
			out_samples as i32,
			in_ptrs.as_ptr(),
			in_samples,
		)
	};
	if written < 0 {
		return Err(ffmpeg_err(FfmpegError::from(written)));
	}
	buf.truncate(written as usize * channels);
	Ok(buf)
}

/// Flush samples still buffered inside the resampler as interleaved f32.
///
/// `resampler` must already have consumed its input frames; `swr_convert` is
/// then called with a null input until it stops producing output (bounded to
/// 32 iterations so a broken build cannot spin forever). The samples are
/// interleaved and use the resampler's destination layout, so the caller can
/// append them to the last written chunk.
///
/// # Returns
///
/// `None` when the resampler had nothing buffered, otherwise the tail
/// samples.
///
/// # Errors
///
/// Returns the swr error when a conversion step fails.
fn flush_resampler_interleaved_f32(
	resampler: &mut AudioResampler,
) -> error::Result<Option<Vec<f32>>> {
	let channels = resampler.dst_channels;
	let mut out = Vec::new();
	for _ in 0..32 {
		let out_samples = unsafe { sys::swr_get_out_samples(resampler.ctx.as_mut_ptr(), 0) };
		if out_samples <= 0 {
			break;
		}
		let out_samples = out_samples as usize;
		let mut buf = vec![0f32; out_samples * channels];
		let out_ptrs = [buf.as_mut_ptr() as *mut u8];
		let written = unsafe {
			sys::swr_convert(
				resampler.ctx.as_mut_ptr(),
				out_ptrs.as_ptr(),
				out_samples as i32,
				ptr::null(),
				0,
			)
		};
		if written < 0 {
			return Err(ffmpeg_err(FfmpegError::from(written)));
		}
		if written == 0 {
			break;
		}
		buf.truncate(written as usize * channels);
		out.extend_from_slice(&buf);
	}
	if out.is_empty() {
		Ok(None)
	} else {
		Ok(Some(out))
	}
}

/// Successful decode-side swscale runs (process-wide, relaxed atomic).
///
/// Incremented only after `scaling::Context::run` returns successfully;
/// context creation, hardware downloads, and GPU scaling are excluded.
pub static DECODE_SWSCALE_CALLS: std::sync::atomic::AtomicU64 =
	std::sync::atomic::AtomicU64::new(0);

/// Successful encode-side swscale runs (process-wide, relaxed atomic).
///
/// Incremented only after `scaling::Context::run` returns successfully.
pub static ENCODE_SWSCALE_CALLS: std::sync::atomic::AtomicU64 =
	std::sync::atomic::AtomicU64::new(0);

/// Get the cached scaler for a (src → dst) pair, recreating it when the
/// parameters change.
///
/// `cache` holds at most one scaler per decoder. `src_format`,
/// `src_width`, `src_height`, `dst_format`, `dst_width` and `dst_height` are
/// compared with the cached parameters: any difference builds a new BILINEAR
/// context (bilinear matches the render layer's former Rust resampler; POINT
/// is visibly aliased), otherwise the existing context is reused. When the
/// sizes are equal the filter does not run and only the format conversion
/// happens.
///
/// # Errors
///
/// Returns the error from `scaling::Context::get` when the pair is not
/// supported.
fn get_or_create_scaler(
	cache: &mut Option<ScalingCache>,
	src_format: Pixel,
	src_width: u32,
	src_height: u32,
	dst_format: Pixel,
	dst_width: u32,
	dst_height: u32,
) -> error::Result<&mut scaling::Context> {
	let recreate = match cache.as_ref() {
		Some(s) => {
			s.src_format != src_format
				|| s.src_width != src_width
				|| s.src_height != src_height
				|| s.dst_format != dst_format
				|| s.dst_width != dst_width
				|| s.dst_height != dst_height
		}
		None => true,
	};
	if recreate {
		// BILINEAR：与渲染侧原 Rust 双线性重采样器等效（POINT 会
		// 明显锯齿）；同尺寸纯格式转换时滤波器不参与运算。
		let ctx = scaling::Context::get(
			src_format,
			src_width,
			src_height,
			dst_format,
			dst_width,
			dst_height,
			scaling::Flags::BILINEAR,
		)
		.map_err(ffmpeg_err)?;
		*cache = Some(ScalingCache {
			ctx,
			src_format,
			src_width,
			src_height,
			dst_format,
			dst_width,
			dst_height,
		});
	}
	Ok(&mut cache.as_mut().expect("set above").ctx)
}

/// Map a frame's `AVCOL_SPC_*` tag to a swscale colorspace id (the YUV→RGB
/// coefficient set).
///
/// `av_colorspace` is the frame tag and `src_w`/`src_h` the source
/// dimensions. Untagged frames fall back by size (HD material is
/// overwhelmingly BT.709, SD is BT.601 — the old code used BT.601 for
/// everything, tinting every HD source). The result is the `SWS_CS_*` value
/// that [`apply_sws_colorspace`] passes to `sws_getCoefficients`.
fn sws_colorspace_for(av_colorspace: i32, src_w: u32, src_h: u32) -> i32 {
	match av_colorspace {
		AVCOL_SPC_BT709 => SWS_CS_ITU709,
		AVCOL_SPC_BT470BG | AVCOL_SPC_SMPTE170M => SWS_CS_ITU601,
		AVCOL_SPC_SMPTE240M => SWS_CS_SMPTE240M,
		AVCOL_SPC_BT2020_NCL | AVCOL_SPC_BT2020_CL => SWS_CS_BT2020,
		// Untagged: HD → BT.709, SD → BT.601.
		_ => {
			if src_w >= 1280 || src_h > 576 {
				SWS_CS_ITU709
			} else {
				SWS_CS_ITU601
			}
		}
	}
}

/// The Rust-side YUV→RGB matrix for a frame's `AVCOL_SPC_*` tag.
///
/// `av_colorspace` is the frame tag; `src_w`/`src_h` select the fallback for
/// untagged frames (>= 1280 pixels wide or > 576 lines is treated as HD →
/// [`YuvMatrix::Bt709`], otherwise [`YuvMatrix::Bt601`]). Unlike
/// [`sws_colorspace_for`] only tags with an exact matrix in [`YuvMatrix`] are
/// honored; everything else (including SMPTE 240M and BT.2020 CL) falls back
/// by size. Consumed by the CPU scale paths, which apply the matrix
/// themselves instead of letting swscale do it.
fn yuv_matrix_for(av_colorspace: i32, src_w: u32, src_h: u32) -> YuvMatrix {
	match av_colorspace {
		AVCOL_SPC_BT709 => YuvMatrix::Bt709,
		AVCOL_SPC_BT470BG | AVCOL_SPC_SMPTE170M => YuvMatrix::Bt601,
		AVCOL_SPC_BT2020_NCL => YuvMatrix::Bt2020,
		_ => {
			if src_w >= 1280 || src_h > 576 {
				YuvMatrix::Bt709
			} else {
				YuvMatrix::Bt601
			}
		}
	}
}

/// The frame's raw colorimetry and effective range: `(color_primaries,
/// color_trc, colorspace, full_range)`. Shared by the CPU scale path and
/// the GPU import path so both hand the render layer identical
/// colorimetry. `force_range` wins when it is one of the explicit
/// `quercus_core_COLOR_RANGE_*` values; otherwise the frame's own metadata
/// decides (YUVJ sources are full range by definition — the caller
/// resolves the format before this call for the CPU path, but the raw
/// AVFrame format is also checked here).
fn frame_colorimetry(f: *const sys::AVFrame, force_range: i32) -> (i32, i32, i32, bool) {
	// SAFETY: plain reads of the frame's color fields.
	let (primaries, trc, space, range) = unsafe {
		(
			(*f).color_primaries as i32,
			(*f).color_trc as i32,
			(*f).colorspace as i32,
			(*f).color_range as i32,
		)
	};
	let format = unsafe { Pixel::from(mem::transmute::<i32, sys::AVPixelFormat>((*f).format)) };
	let yuvj_full = convert_jpeg_space_to_regular_space(format) != format;
	let full_range = if force_range == quercus_core_COLOR_RANGE_FULL {
		true
	} else if force_range == quercus_core_COLOR_RANGE_LIMITED {
		false
	} else {
		yuvj_full || range == AVCOL_RANGE_JPEG
	};
	(primaries, trc, space, full_range)
}

/// Bit depth (bits per component) and YUV-ness of a pixel format, from its
/// `AVPixFmtDescriptor` (8 and false for formats without one — none in
/// practice for decoder output).
fn pix_fmt_depth_and_yuv(fmt: Pixel) -> (i32, bool) {
	unsafe {
		let desc = sys::av_pix_fmt_desc_get(fmt.into());
		if desc.is_null() {
			(8, false)
		} else {
			(
				(*desc).comp[0].depth,
				(*desc).flags & sys::AV_PIX_FMT_FLAG_RGB as u64 == 0,
			)
		}
	}
}

/// Configure a swscale context's YUV→RGB matrix and range for decoding.
///
/// `ctx` is the YUV→RGB converter, `av_colorspace` the frame's `AVCOL_SPC_*`
/// tag (resolved by [`sws_colorspace_for`]), `full_range` whether the source
/// is full range, and `src_w`/`src_h` the source dimensions used to pick a
/// matrix when the tag is untagged. The range flag selects full/limited input
/// coefficients; the RGB output is always full range and
/// brightness/contrast/saturation stay at unity.
/// `sws_setColorspaceDetails` ignores the tables for non-YUV sources, so RGB
/// footage passes through unchanged.
fn apply_sws_colorspace(
	ctx: &mut scaling::Context,
	av_colorspace: i32,
	full_range: bool,
	src_w: u32,
	src_h: u32,
) {
	let sws_cs = sws_colorspace_for(av_colorspace, src_w, src_h);
	unsafe {
		let inv_table = sys::sws_getCoefficients(sws_cs);
		let dst_table = sys::sws_getCoefficients(SWS_CS_ITU601);
		// brightness 0, contrast/saturation unity (16.16 fixed point).
		sys::sws_setColorspaceDetails(
			ctx.as_mut_ptr(),
			inv_table,
			full_range as i32,
			dst_table,
			1, // RGB out is full range
			0,
			1 << 16,
			1 << 16,
		);
	}
}

/// The presentation timestamp of an optional cached frame.
///
/// Returns `None` when there is no frame, or when the frame carries no
/// timestamp (`AV_NOPTS_VALUE`); both are treated as "unknown" by the cache
/// lookups in `get_frame_from_cache` and `retrieve_frame`.
fn pts_of(f: Option<&RefFrame>) -> Option<i64> {
	f.and_then(|f| f.pts())
}

/// Search the frame cache for the frame at (or closest to) `t`.
///
/// # CPP-PARITY
/// `FFmpegDecoder::get_frame_from_cache`.
fn get_frame_from_cache(video: &VideoDecodeState, t: i64) -> Option<RefFrame> {
	let front = pts_of(video.cache.front()).unwrap_or(AV_NOPTS_VALUE);
	let back = pts_of(video.cache.back()).unwrap_or(AV_NOPTS_VALUE);
	if t < front {
		if video.cache_at_zero {
			return video.cache.front().cloned();
		}
	} else if t > back {
		if video.cache_at_eof {
			return video.cache.back().cloned();
		}
	} else {
		for (i, frame) in video.cache.iter().enumerate() {
			let this_pts = frame.pts().unwrap_or(AV_NOPTS_VALUE);
			let next_pts = video
				.cache
				.get(i + 1)
				.and_then(|f| f.pts())
				.unwrap_or(AV_NOPTS_VALUE);
			if this_pts == t || next_pts > t {
				return Some(frame.clone());
			}
		}
	}
	None
}

/// Maximum number of decoded frames kept in the decoder's frame cache.
///
/// Two frames (C++ `maximum_queue_size`, "fairly arbitrary size… this value
/// may be tweaked over time") is deliberately small: the cache only has to
/// cover the frame at the requested time plus one ahead, and larger values
/// multiply memory for 4K footage. Used by `retrieve_frame` as the seek
/// slack and as the cache eviction threshold.
fn maximum_queue_size() -> usize {
	// # CPP-PARITY ffmpegdecoder.cpp:1184 — "Fairly arbitrary size... This
	// value may be tweaked over time."
	2
}

/// Copy a packed F32-RGBA (little-endian) frame into an owned tightly packed
/// buffer with alpha forced to opaque.
///
/// `data` is the swscale `RGBAF32LE` plane, `w`/`h` the frame dimensions and
/// `stride` its row stride in bytes (rows may be padded). Every pixel's alpha
/// component is overwritten with `1.0` (CPP-PARITY ffmpegdecoder.cpp:428), so
/// the decoded frame is always fully opaque. Returns a `w * h * 16` byte
/// buffer.
fn convert_rgba_f32_le(data: &[u8], w: u32, h: u32, stride: usize) -> Vec<u8> {
	let mut out = vec![0u8; (w as usize) * (h as usize) * PIXEL_F32_BYTES];
	let row_bytes = (w as usize) * PIXEL_F32_BYTES;
	cpuparallel::for_each_row(&mut out, row_bytes, h as usize, w as usize, |y, dst| {
		let row = &data[y * stride..y * stride + row_bytes];
		dst.copy_from_slice(row);
		for px in dst.chunks_exact_mut(PIXEL_F32_BYTES) {
			px[12..16].copy_from_slice(&1.0f32.to_le_bytes());
		}
	});
	out
}

/// Normalize endianness without changing the nominal code range.
fn planar_rgb_output(format: Pixel) -> Option<Pixel> {
	Some(match format {
		Pixel::GBRP9LE | Pixel::GBRP9BE => Pixel::GBRP9LE,
		Pixel::GBRP10LE | Pixel::GBRP10BE => Pixel::GBRP10LE,
		Pixel::GBRP12LE | Pixel::GBRP12BE => Pixel::GBRP12LE,
		Pixel::GBRP14LE | Pixel::GBRP14BE => Pixel::GBRP14LE,
		Pixel::GBRP16LE | Pixel::GBRP16BE => Pixel::GBRP16LE,
		Pixel::GBRAP10LE | Pixel::GBRAP10BE => Pixel::GBRAP10LE,
		Pixel::GBRAP12LE | Pixel::GBRAP12BE => Pixel::GBRAP12LE,
		Pixel::GBRAP14LE | Pixel::GBRAP14BE => Pixel::GBRAP14LE,
		Pixel::GBRAP16LE | Pixel::GBRAP16BE => Pixel::GBRAP16LE,
		_ => return None,
	})
}

/// Skip an identity swscale pass only for tightly packed little-endian
/// planes. Negative strides, padded rows, range conversion and resize all
/// stay on the scaler path. No decoder-owned plane padding is read.
fn can_convert_native_gbr(frame: &ffmpeg::frame::Video, w: u32, h: u32, full_range: bool) -> bool {
	if !full_range
		|| w == 0
		|| h == 0
		|| (frame.width(), frame.height()) != (w, h)
		|| planar_rgb_output(frame.format()) != Some(frame.format())
	{
		return false;
	}
	// Each accepted planar RGB(A) format has one plane per component.
	let Some(desc) = frame.format().descriptor() else {
		return false;
	};
	let planes = usize::from(desc.nb_components());
	if !matches!(planes, 3 | 4) {
		return false;
	}
	frame.planes() == planes
		&& (w as usize).checked_mul(2).is_some_and(|bytes| {
			bytes <= i32::MAX as usize
				&& bytes
					.checked_mul(h as usize)
					.is_some_and(|len| len <= isize::MAX as usize)
				&& (0..planes).all(|i| {
					// SAFETY: frame owns a live AVFrame, and i is in 0..4.
					frame.stride(i) == bytes && unsafe { !(*frame.as_ptr()).data[i].is_null() }
				})
		})
}

/// Swscale stores planar GBR(A) in green, blue, red, alpha order.
fn convert_gbr_to_rgba_f32(frame: &ffmpeg::frame::Video) -> Vec<u8> {
	let (depth, _) = pix_fmt_depth_and_yuv(frame.format());
	let max = ((1u32 << depth) - 1) as f32;
	let (w, h) = (frame.width() as usize, frame.height() as usize);
	let rgb = [2, 0, 1].map(|p| (frame.data(p), frame.stride(p)));
	let alpha = (frame.planes() == 4).then(|| (frame.data(3), frame.stride(3)));
	let row_bytes = w * PIXEL_F32_BYTES;
	let mut out = vec![0; row_bytes * h];
	cpuparallel::for_each_row(&mut out, row_bytes, h, w, |y, dst| {
		for (x, pixel) in dst.chunks_exact_mut(PIXEL_F32_BYTES).enumerate() {
			let sample = |(data, stride): (&[u8], usize)| {
				let offset = y * stride + 2 * x;
				let code = u16::from_le_bytes([data[offset], data[offset + 1]]);
				f32::from(code) / max
			};
			for (channel, plane) in pixel.chunks_exact_mut(4).zip(rgb) {
				channel.copy_from_slice(&sample(plane).to_le_bytes());
			}
			pixel[12..16].copy_from_slice(&alpha.map_or(1.0, sample).to_le_bytes());
		}
	});
	out
}

/// Convert one packed 8-bit RGBA frame to F32 RGBA bytes.
///
/// `data` is the source plane, `w`/`h` the frame dimensions and `stride` its
/// row stride in bytes (rows may be padded). Each 8-bit component is divided
/// by 255 into an f32; the returned buffer is tightly packed and
/// `w * h * 16` bytes long. This is the universal swscale fallback because
/// some static FFmpeg builds lack float output formats (M12 P0).
fn convert_rgba8_to_f32(data: &[u8], w: u32, h: u32, stride: usize) -> Vec<u8> {
	let mut out = vec![0u8; (w as usize) * (h as usize) * PIXEL_F32_BYTES];
	let row_bytes = (w as usize) * PIXEL_F32_BYTES;
	cpuparallel::for_each_row(&mut out, row_bytes, h as usize, w as usize, |y, dst| {
		let row = &data[y * stride..y * stride + (w as usize) * 4];
		for (px, src_px) in dst
			.chunks_exact_mut(PIXEL_F32_BYTES)
			.zip(row.chunks_exact(4))
		{
			for c in 0..4 {
				px[c * 4..c * 4 + 4].copy_from_slice(&((src_px[c] as f32 / 255.0).to_le_bytes()));
			}
		}
	});
	out
}

/// Convert a 16-bit planar YUV 4:4:4 frame (YUV444P16LE, as emitted by the
/// high-bit-depth swscale fallback) to interleaved F32 RGBA little-endian
/// bytes. The YUV→RGB matrix and full/limited expansion run here instead of
/// inside swscale so the 16-bit code values survive intact: swscale only
/// converted the format (and resized), with identical source/destination
/// colorspace tables and full ranges on both sides, so no matrix and no
/// range recompression was applied. 10/12-bit sources arrive left-shifted
/// to 16-bit (code << 6 / code << 4) — exactly the code-value scale
/// [`quercus_core::colormath::yuv444p16_to_rgb_f32`] expects.
fn convert_yuv444p16_to_rgba_f32(
	out: &ffmpeg::frame::Video,
	w: u32,
	h: u32,
	matrix: YuvMatrix,
	full_range: bool,
) -> Vec<u8> {
	let mut rgba = vec![0.0f32; (w as usize) * (h as usize) * 4];
	quercus_core::colormath::yuv444p16_to_rgb_f32(
		out.data(0),
		out.stride(0),
		out.data(1),
		out.stride(1),
		out.data(2),
		out.stride(2),
		w as usize,
		h as usize,
		matrix,
		full_range,
		&mut rgba,
	);
	let mut bytes = vec![0u8; rgba.len() * 4];
	let row_bytes = (w as usize) * PIXEL_F32_BYTES;
	cpuparallel::for_each_row(&mut bytes, row_bytes, h as usize, w as usize, |y, row| {
		let samples = &rgba[y * (w as usize) * 4..(y + 1) * (w as usize) * 4];
		for (dst, v) in row.chunks_exact_mut(4).zip(samples) {
			dst.copy_from_slice(&v.to_le_bytes());
		}
	});
	bytes
}

/// Keep tightly packed RGBA pixels in place whenever the frame stride permits it.
/// Otherwise copy into the padded rows required by the frame ABI.
fn rgba_f32_frame(
	width: u32,
	height: u32,
	bytes: Vec<u8>,
	timestamp: Rational,
) -> error::Result<Frame> {
	let row_bytes = (width as usize)
		.checked_mul(PIXEL_F32_BYTES)
		.ok_or(error::Error::Invalid)?;
	if width == 0
		|| height == 0
		|| height > i32::MAX as u32
		|| row_bytes.checked_mul(height as usize) != Some(bytes.len())
	{
		return Err(error::Error::Invalid);
	}
	let mut params = VideoParams::new_basic(
		width as i32,
		height as i32,
		QuercusPixelFormat::from_code(0),
		4,
		1,
		1,
		0,
		1,
	);
	params.format = QuercusPixelFormat::from_code(PixelFormat::F32 as i32);
	params.channel_count = VIDEO_CHANNELS;
	let mut frame = Frame::with_params(params);
	frame.timestamp = timestamp;
	let linesize = usize::try_from(frame.linesize_bytes()).map_err(|_| error::Error::Invalid)?;
	if linesize < row_bytes || linesize.checked_mul(height as usize).is_none() {
		return Err(error::Error::Invalid);
	}
	if linesize == row_bytes {
		frame.adopt_pixels(bytes)?;
		return Ok(frame);
	}
	frame.allocate()?;
	let out = frame.data_mut().ok_or(error::Error::State)?;
	cpuparallel::for_each_row(out, linesize, height as usize, width as usize, |y, dst| {
		let src = &bytes[y * row_bytes..y * row_bytes + row_bytes];
		dst[..row_bytes].copy_from_slice(src);
	});
	Ok(frame)
}

// ---------------------------------------------------------------------------
// Probe
// ---------------------------------------------------------------------------

/// Matroska often has no AVStream duration. Prefer the track's DURATION
/// tag over the full container (a longer audio track must not extend video).
/// For a single stream the container is also a valid fallback.
fn video_duration_ticks(
	duration: i64,
	tag: Option<&str>,
	container_us: Option<i64>,
	tb: FfRational,
) -> i64 {
	if duration > 0 || tb.0 <= 0 || tb.1 <= 0 {
		return duration;
	}
	let tagged = tag.and_then(|text| {
		let mut parts = text.split(':');
		let hours = parts.next()?.parse::<u32>().ok()?;
		let minutes = parts.next()?.parse::<u32>().ok()?;
		let seconds = parts.next()?.parse::<f64>().ok()?;
		if parts.next().is_some() || minutes >= 60 || !(0.0..60.0).contains(&seconds) {
			return None;
		}
		let total = f64::from(hours) * 3600.0 + f64::from(minutes) * 60.0 + seconds;
		let micros = total * FB_TIME_BASE as f64;
		(micros > 0.0 && micros < i64::MAX as f64).then_some(micros.round() as i64)
	});
	let Some(us) = tagged.or(container_us).filter(|&us| us > 0) else {
		return duration;
	};
	// SAFETY: both time bases are positive and av_rescale_q takes values.
	let ticks =
		unsafe { sys::av_rescale_q(us, FfRational(1, FB_TIME_BASE as i32).into(), tb.into()) };
	if ticks > 0 {
		ticks
	} else {
		duration
	}
}

/// Probe `filename`, building a [`FootageDescription`].
///
/// # CPP-PARITY
/// `FFmpegDecoder::probe` (ffmpegdecoder.cpp:484). Differences: video
/// stream details are taken from stream parameters (no second decode pass),
/// so `is_still` is always false and field order follows stream metadata;
/// subtitle streams are counted but not added.
fn probe_file(filename: &str, cancelled: Option<&CancelAtom>) -> Option<FootageDescription> {
	let mut dict = Dictionary::new();
	dict.set("analyzeduration", "5000000");
	dict.set("probesize", "20000000");
	let input = mediaio::open_input(filename, Some(dict)).ok()?;

	let mut desc = FootageDescription::new("ffmpeg");
	let footage_duration = input.duration();

	let file_meta: Vec<(String, String)> = input
		.metadata()
		.iter()
		.map(|(k, v)| (k.to_string(), v.to_string()))
		.collect();
	// SMPTE FF counts video frames, not container ticks. A 30 fps MOV
	// may have a 1/15360 timebase. Its frame 15 still means half a second.
	// Container and tmcd metadata also need the picture stream's cadence.
	let frame_period = |s: &ffmpeg::Stream<'_>| {
		if s.parameters().medium() != MediaType::Video {
			return None;
		}
		[s.avg_frame_rate(), s.rate()]
			.into_iter()
			.find(|r| r.0 > 0 && r.1 > 0)
			.map(|r| FfRational(r.1, r.0))
	};
	let picture_period = input.streams().find_map(|s| frame_period(&s));
	let audio_rate = input
		.streams()
		.find_map(|s| {
			let params = s.parameters();
			// SAFETY: the stream owns params while the input remains open.
			(params.medium() == MediaType::Audio).then(|| unsafe { (*params.as_ptr()).sample_rate })
		})
		.unwrap_or(0);
	let mut source_start_time = extract_source_start_time(
		&file_meta,
		picture_period.unwrap_or(FfRational(0, 1)),
		audio_rate,
	);

	let stream_count = input.nb_streams();
	for i in 0..stream_count {
		if cancel_atom_is_cancelled(cancelled) {
			return None;
		}
		let Some(stream) = input.stream(i as usize) else {
			continue;
		};
		let params = stream.parameters();
		let medium = params.medium();

		if !source_start_time.valid {
			let stream_meta: Vec<(String, String)> = stream
				.metadata()
				.iter()
				.map(|(k, v)| (k.to_string(), v.to_string()))
				.collect();
			let raw = unsafe { params.as_ptr() };
			source_start_time = extract_source_start_time(
				&stream_meta,
				frame_period(&stream)
					.or(picture_period)
					.unwrap_or(FfRational(0, 1)),
				unsafe { (*raw).sample_rate },
			);
		}

		// Only proceed if a decoder exists for this stream
		// (CPP-PARITY ffmpegdecoder.cpp:530).
		if ffmpeg::decoder::find(params.id()).is_none() {
			continue;
		}

		let raw = unsafe { params.as_ptr() };
		match medium {
			MediaType::Video => {
				// Skip embedded cover art / thumbnail stills (e.g. camera
				// thumbnails or audio album art) so they are not exposed as
				// playable video streams.
				// SAFETY: `stream` borrows a live `AVStream` from `input`.
				let disposition = unsafe { (*stream.as_ptr()).disposition };
				if (disposition & sys::AV_DISPOSITION_ATTACHED_PIC as i32) != 0 {
					continue;
				}
				let pixel = pixel_from_raw(unsafe { (*raw).format });
				let native = native_pixel_format(pixel);
				let frame_rate = stream.avg_frame_rate();
				let tb = stream.time_base();

				let mut vp =
					VideoParams::new_basic(1, 1, QuercusPixelFormat::from_code(0), 4, 1, 1, 0, 1);
				vp.stream_index = i as i32;
				// SAFETY: `raw` points at the live stream's parameters (from
				// `params.as_ptr()` above), valid for the duration of `probe_file`.
				unsafe {
					vp.width = (*raw).width;
					vp.height = (*raw).height;
				}
				vp.video_type = VideoType::Video;
				vp.format = QuercusPixelFormat::from_code(native as i32);
				vp.channel_count = VIDEO_CHANNELS;
				// SAFETY: raw still belongs to the probed stream. The second
				// letter denotes display order when coded and display order differ.
				vp.interlacing = display_order(unsafe { (*raw).field_order });
				// SAFETY: stream and raw are borrowed from the live input above.
				let mut sar = unsafe { (*stream.as_ptr()).sample_aspect_ratio };
				if sar.num <= 0 || sar.den <= 0 {
					// SAFETY: codec parameters remain valid throughout this iteration.
					sar = unsafe { (*raw).sample_aspect_ratio };
				}
				if sar.num > 0 && sar.den > 0 {
					vp.set_pixel_aspect_ratio(sar.num, sar.den);
				} else {
					vp.set_pixel_aspect_ratio(1, 1);
				}
				vp.set_frame_rate(frame_rate.0, frame_rate.1);
				vp.start_time = stream.start_time();
				vp.set_time_base(tb.0, tb.1);
				vp.duration = if stream
					.disposition()
					.contains(ffmpeg::format::stream::Disposition::ATTACHED_PIC)
				{
					stream.duration()
				} else {
					video_duration_ticks(
						stream.duration(),
						stream.metadata().get("DURATION"),
						(stream_count == 1).then_some(footage_duration),
						tb,
					)
				};
				vp.premultiplied_alpha = false;
				// Stream colorimetry (drives the input→working transform
				// and lets the UI show what the footage is).
				unsafe {
					vp.color_primaries = (*raw).color_primaries as i32;
					vp.color_transfer = (*raw).color_trc as i32;
					vp.color_range = if (*raw).color_range as i32 == AVCOL_RANGE_JPEG {
						quercus_core::videoparams::ColorRange::Full
					} else {
						quercus_core::videoparams::ColorRange::Limited
					};
				}
				desc.push_stream(StreamEntry::Video(vp));
			}
			MediaType::Audio => {
				let mut stream_duration = stream.duration();
				if stream_duration == AV_NOPTS_VALUE && footage_duration != AV_NOPTS_VALUE {
					// Fall back to the container duration rescaled into the
					// stream time base (CPP-PARITY ffmpegdecoder.cpp:621).
					stream_duration = unsafe {
						sys::av_rescale_q(
							footage_duration,
							FfRational(1, FB_TIME_BASE as i32).into(),
							stream.time_base().into(),
						)
					};
				}
				let sample_rate = unsafe { (*raw).sample_rate };
				let layout_mask = channel_layout_mask(unsafe { (*raw).ch_layout });
				let tb = stream.time_base();
				desc.push_stream(StreamEntry::Audio(AudioParams {
					sample_rate,
					channel_layout: layout_mask,
					format: 0,
					stream_index: i as i32,
					duration: stream_duration,
					time_base: (tb.0, tb.1),
				}));
			}
			_ => {}
		}
	}

	desc.total_stream_count = stream_count as usize;
	if source_start_time.valid {
		desc.set_source_start_time(source_start_time.time, 0);
	}
	Some(desc)
}

/// Parsed source start time.
struct SourceTime {
	valid: bool,
	time: Rational,
}

/// Extract a source start time from `timecode` / `time_reference` metadata,
/// mirroring `extract_source_start_time` (ffmpegdecoder.cpp:176).
fn extract_source_start_time(
	metadata: &[(String, String)],
	timebase: FfRational,
	sample_rate: i32,
) -> SourceTime {
	let mut out = SourceTime {
		valid: false,
		time: Rational::new(0, 1),
	};
	for (key, value) in metadata {
		if key.eq_ignore_ascii_case("timecode") && timebase.0 > 0 && timebase.1 > 0 {
			let parsed = timecodemetadata::SourceTime::from_timecode_string(
				value,
				&quercus_rational(timebase),
			);
			if parsed.valid {
				out.valid = true;
				out.time = parsed.time;
				return out;
			}
		} else if key.eq_ignore_ascii_case("time_reference") {
			let parsed = timecodemetadata::SourceTime::from_bwf_time_reference(value, sample_rate);
			if parsed.valid {
				out.valid = true;
				out.time = parsed.time;
				return out;
			}
		}
	}
	out
}

// ---------------------------------------------------------------------------
// FFmpegEncoder
// ---------------------------------------------------------------------------

/// `olive::FFmpegEncoder` — FFmpeg-backed media encoder.
pub struct FFmpegEncoder {
	/// The encoding parameters this encoder was configured with.
	pub params: EncodingParams,
	/// Encoder session state.
	state: Mutex<EncoderState>,
}

/// Encoder session state.
struct EncoderState {
	/// Parameters from [`Encoder::configure`] (overrides `params`).
	configured: Option<EncodingParams>,
	/// The open output, if any.
	output: Option<OutputState>,
	/// Last error detail.
	last_error: String,
}

/// One opened output file.
struct OutputState {
	output: ffmpeg::format::context::Output,
	video: Option<VideoEncoderState>,
	audio: Option<AudioEncoderState>,
	/// Audio presentation timestamp in 1/sample_rate time base units.
	audio_pts: i64,
	flushed: bool,
}

// SAFETY: `EncoderState` owns raw FFmpeg contexts (output + encoders) that
// are not thread-safe themselves, but every access goes through the
// `FFmpegEncoder::state` `Mutex`, so concurrent access never happens.
unsafe impl Send for EncoderState {}
unsafe impl Sync for EncoderState {}

/// Opened video encoder + its conversion scaler.
struct VideoEncoderState {
	encoder: ffmpeg::codec::encoder::video::Encoder,
	stream_index: usize,
	/// swscale from the incoming frame format (F32 RGBA, the GPU pack's
	/// packed RGBA, or RGBA64 for 10-bit delivery) to the encoder pixel
	/// format. Recreated when the incoming format changes.
	scaler: Option<ScalingCache>,
	/// The encoder's destination pixel format.
	pix_fmt: Pixel,
	width: u32,
	height: u32,
	/// The encoder's time base after `open` (the frame PTS are expressed
	/// in it; see `FFmpegEncoder::open`).
	time_base: FfRational,
	/// One frame in the encoder's time base (the last packet's duration;
	/// see `FFmpegEncoder::open`).
	frame_duration: i64,
	/// The output stream's time base as left by `write_header`. The muxer
	/// may re-set it while writing the header (mp4/mov force a video
	/// timescale >= 10000) and FFmpeg 9 no longer rescales packet
	/// timestamps to match, so every packet must be rescaled into this
	/// value before `write_interleaved` (see `EncoderState::open`).
	stream_time_base: FfRational,
}

/// Opened audio encoder + its conversion resampler.
struct AudioEncoderState {
	stream_time_base: FfRational,
	encoder: ffmpeg::codec::encoder::audio::Encoder,
	stream_index: usize,
	/// swr from interleaved f32 to the encoder sample format.
	resampler: AudioResampler,
}

impl FFmpegEncoder {
	/// New encoder configured with `params`.
	pub(crate) fn with_params(params: EncodingParams) -> Self {
		FFmpegEncoder {
			params,
			state: Mutex::new(EncoderState {
				configured: None,
				output: None,
				last_error: String::new(),
			}),
		}
	}

	/// The effective encoding parameters (configured overrides construction).
	fn effective_params(&self) -> EncodingParams {
		let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		state
			.configured
			.clone()
			.unwrap_or_else(|| self.params.clone())
	}
}

impl Encoder for FFmpegEncoder {
	fn id(&self) -> String {
		"ffmpeg".to_string()
	}

	fn supports_video(&self) -> bool {
		true
	}

	fn supports_audio(&self) -> bool {
		true
	}

	fn supports_subtitles(&self) -> bool {
		true
	}

	fn supports_image_sequences(&self) -> bool {
		false
	}

	fn is_configurable(&self) -> bool {
		true
	}

	fn configure(&self, params: &EncodingParams) -> error::Result<()> {
		if !is_ffmpeg_format(params.format) {
			return Err(fail(format!("unknown export format {}", params.format)));
		}
		// `configure` cannot write the public `params` field through `&self`;
		// the configured copy is stored in the session state and used by
		// `open` (CPP-PARITY encoder.cpp `configure` stores the params).
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		state.configured = Some(params.clone());
		state.last_error.clear();
		Ok(())
	}

	fn open(&self) -> error::Result<()> {
		let params = self.effective_params();
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		state.open(&params)
	}

	fn close(&self) -> error::Result<()> {
		// `Encoder::close` is documented idempotent; flush if needed.
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		state.close()
	}

	fn write_video(&self, frame: &Frame) -> error::Result<()> {
		let params = self.effective_params();
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		state.write_video(frame, &params)
	}

	fn write_audio(&self, samples: &[f32], frame_count: i32) -> error::Result<()> {
		let params = self.effective_params();
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		state.write_audio(samples, frame_count, &params)
	}

	fn write_subtitle(
		&self,
		_text: &str,
		_in_seconds: f64,
		_out_seconds: f64,
	) -> error::Result<()> {
		// Subtitle muxing is not exposed by the crate's encoder trait flow
		// (the C++ writes through the bridge's SRT encoder); report the same
		// unsupported state the stub did.
		Err(fail(
			"subtitle encoding is not supported by the ffmpeg encoder",
		))
	}

	fn flush(&self) -> error::Result<()> {
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		state.close()
	}

	fn desired_pixel_format(&self) -> Option<PixelFormat> {
		// The encoder accepts (and converts) F32 RGBA frames.
		Some(PixelFormat::F32)
	}

	fn desired_sample_format(&self) -> Option<SampleFormat> {
		// The encoder accepts interleaved f32 audio.
		Some(SampleFormat::F32)
	}

	fn filename(&self) -> String {
		c_string_1024(&self.params.filename)
	}

	fn get_error(&self) -> String {
		self.state
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.last_error
			.clone()
	}
}

/// Apply the export's delivery color metadata (H.273 code points, carried
/// in [`EncodingParams`]) to the video encoder before it opens. The values
/// are FFmpeg's own enum numbering, so each is re-interpreted into the
/// matching sys enum and handed to the typed setter; 0 (unset) fields keep
/// the codec default.
fn set_encoder_color_metadata(
	encoder: &mut ffmpeg::codec::encoder::video::Video,
	params: &EncodingParams,
) {
	if params.color_primaries != 0 {
		let v: sys::AVColorPrimaries = unsafe { mem::transmute(params.color_primaries) };
		encoder.set_color_primaries(v.into());
	}
	if params.color_trc != 0 {
		let v: sys::AVColorTransferCharacteristic = unsafe { mem::transmute(params.color_trc) };
		encoder.set_color_transfer_characteristic(v.into());
	}
	if params.color_space != 0 {
		let v: sys::AVColorSpace = unsafe { mem::transmute(params.color_space) };
		encoder.set_colorspace(v.into());
	}
	if params.color_range != 0 {
		let v: sys::AVColorRange = unsafe { mem::transmute(params.color_range) };
		encoder.set_color_range(v.into());
	}
}

/// Configure the encoder's RGB→YUV scaler so the produced YUV matches the
/// delivery tag written by [`set_encoder_color_metadata`] (otherwise swscale
/// defaults to BT.601/limited regardless of the tag, and players decode with
/// the wrong matrix). `params.color_space` is the `AVCOL_SPC_*` value; the
/// range follows `params.color_range` (1 = limited, 2 = full; 0 → limited).
fn apply_sws_output_colorspace(scaler: &mut scaling::Context, params: &EncodingParams) {
	let sws_cs = match params.color_space {
		1 => SWS_CS_ITU709,      // AVCOL_SPC_BT709
		9 | 10 => SWS_CS_BT2020, // AVCOL_SPC_BT2020_NCL / _CL
		_ => SWS_CS_ITU601,
	};
	let full_range = params.color_range == 2; // AVCOL_RANGE_JPEG
	unsafe {
		let table = sys::sws_getCoefficients(sws_cs);
		// src is RGB (always full range); dst is YUV with the delivery
		// matrix and range.
		sys::sws_setColorspaceDetails(
			scaler.as_mut_ptr(),
			table, // inv_table unused for an RGB source
			1,
			table,
			full_range as i32,
			0,
			1 << 16,
			1 << 16,
		);
	}
}

/// Hardware encoder implementations to try before the codec's default
/// software encoder. VAAPI encoding is intentionally absent: the export
/// pipeline currently supplies CPU frames and has no VAAPI upload chain.
fn hardware_video_encoder_names(export_codec: i32) -> &'static [&'static str] {
	#[cfg(target_os = "macos")]
	{
		match export_codec {
			1 => &["h264_videotoolbox"],
			3 => &["hevc_videotoolbox"],
			_ => &[],
		}
	}
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		match export_codec {
			1 => &["h264_nvenc", "h264_qsv", "h264_amf"],
			3 => &["hevc_nvenc", "hevc_qsv", "hevc_amf"],
			18 => &["av1_nvenc", "av1_qsv", "av1_amf"],
			_ => &[],
		}
	}
	#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
	{
		let _ = export_codec;
		&[]
	}
}

/// Hardware candidates in platform priority order, followed by the original
/// default encoder as the software fallback. H.264 RGB and non-video codecs
/// have no hardware candidates.
fn video_encoder_candidates(export_codec: i32, codec_id: ffmpeg::codec::Id) -> Vec<ffmpeg::Codec> {
	let mut candidates: Vec<ffmpeg::Codec> = hardware_video_encoder_names(export_codec)
		.iter()
		.filter_map(|name| ffmpeg::encoder::find_by_name(name))
		.collect();
	if let Some(software) = ffmpeg::encoder::find(codec_id) {
		candidates.push(software);
	}
	candidates
}

/// Pick a CPU pixel format accepted by the selected encoder. QSV requires
/// NV12 for system-memory input, so an empty/YUV420P request becomes NV12
/// (the same 8-bit 4:2:0 layout in a different memory arrangement). Other
/// explicit export settings always win.
fn pixel_format_for_video_encoder(
	params: &EncodingParams,
	codec_id: ffmpeg::codec::Id,
	encoder_name: &str,
) -> Pixel {
	let explicit = pixel_format_from_name(&params.video_pix_fmt);
	if encoder_name.ends_with("_qsv")
		&& matches!(explicit, None | Some(Pixel::YUV420P) | Some(Pixel::NV12))
	{
		Pixel::NV12
	} else {
		explicit.unwrap_or_else(|| default_pixel_format_for_codec(codec_id))
	}
}

/// Encoder-specific rate-control configuration derived from
/// [`VideoRateControl`] and `video_quality`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VideoRateControlPlan {
	/// Whether `encoder.set_bit_rate` should be called when `video_bit_rate > 0`.
	apply_bitrate: bool,
	/// Encoder-private `AVDictionary` options passed to `encoder.open_with`.
	opts: Vec<(&'static str, String)>,
	/// Optional qscale value for encoders driven by `AV_CODEC_FLAG_QSCALE`
	/// and `global_quality = qscale * FF_QP2LAMBDA` (VideoToolbox, QSV CQP).
	qscale_quality: Option<i32>,
}

/// Maps `(encoder_name, rate_control, quality)` into the encoder-specific
/// FFmpeg options. Encoders that do not support CRF/CQP (ProRes, DNxHD,
/// CineForm, MPEG-2, unknown codecs) fall back cleanly to bitrate mode so
/// opening never fails with an unsupported option.
fn video_rate_control_plan(
	encoder_name: &str,
	rate_control: VideoRateControl,
	quality: i32,
) -> VideoRateControlPlan {
	if rate_control == VideoRateControl::Bitrate {
		return VideoRateControlPlan {
			apply_bitrate: true,
			opts: Vec::new(),
			qscale_quality: None,
		};
	}

	match encoder_name {
		// Software H.264 / H.265: CRF/QP 0..=51 (lower = higher quality).
		"libx264" | "libx264rgb" | "libx265" => {
			let q = quality.clamp(0, 51).to_string();
			let key = match rate_control {
				VideoRateControl::Crf => "crf",
				VideoRateControl::Cqp => "qp",
				VideoRateControl::Bitrate => unreachable!(),
			};
			VideoRateControlPlan {
				apply_bitrate: false,
				opts: vec![(key, q)],
				qscale_quality: None,
			}
		}
		// Software SVT-AV1: CRF/QP 0..=63.
		"libsvtav1" => {
			let q = quality.clamp(0, 63).to_string();
			let key = match rate_control {
				VideoRateControl::Crf => "crf",
				VideoRateControl::Cqp => "qp",
				VideoRateControl::Bitrate => unreachable!(),
			};
			VideoRateControlPlan {
				apply_bitrate: false,
				opts: vec![(key, q)],
				qscale_quality: None,
			}
		}
		// Software libaom-av1: CRF 0..=63 with b:v 0 (apply_bitrate = false).
		"libaom-av1" => {
			let q = quality.clamp(0, 63).to_string();
			VideoRateControlPlan {
				apply_bitrate: false,
				opts: vec![("crf", q)],
				qscale_quality: None,
			}
		}
		// NVIDIA NVENC: VBR + cq (1..=max_q; cq=0 means automatic) for CRF,
		// constqp + qp for CQP (av1_nvenc qp uses 0..=255 AV1 qindex scale).
		"h264_nvenc" | "hevc_nvenc" | "av1_nvenc" => {
			let is_av1 = encoder_name == "av1_nvenc";
			let max_q = if is_av1 { 63 } else { 51 };
			let opts = match rate_control {
				VideoRateControl::Crf => {
					let cq = quality.clamp(1, max_q).to_string();
					vec![("rc", "vbr".to_string()), ("cq", cq)]
				}
				VideoRateControl::Cqp => {
					let qp = if is_av1 {
						((quality.clamp(0, 63) * 255 + 31) / 63).to_string()
					} else {
						quality.clamp(0, 51).to_string()
					};
					vec![("rc", "constqp".to_string()), ("qp", qp)]
				}
				VideoRateControl::Bitrate => unreachable!(),
			};
			VideoRateControlPlan {
				apply_bitrate: false,
				opts,
				qscale_quality: None,
			}
		}
		// Intel QSV: ICQ via global_quality (1..=51) for CRF, qscale for CQP.
		"h264_qsv" | "hevc_qsv" | "av1_qsv" => match rate_control {
			VideoRateControl::Crf => {
				let q = quality.clamp(1, 51).to_string();
				VideoRateControlPlan {
					apply_bitrate: false,
					opts: vec![("global_quality", q)],
					qscale_quality: None,
				}
			}
			VideoRateControl::Cqp => VideoRateControlPlan {
				apply_bitrate: false,
				opts: Vec::new(),
				qscale_quality: Some(quality.clamp(1, 51)),
			},
			VideoRateControl::Bitrate => unreachable!(),
		},
		// AMD AMF: CQP via rc=cqp + qp_i/qp_p (plus qp_b for H.264 and AV1;
		// hevc_amf does not expose qp_b; av1_amf qp uses 0..=255 AV1 qindex).
		"h264_amf" | "hevc_amf" | "av1_amf" => {
			let q = if encoder_name == "av1_amf" {
				((quality.clamp(0, 63) * 255 + 31) / 63).to_string()
			} else {
				quality.clamp(0, 51).to_string()
			};
			let mut opts = vec![
				("rc", "cqp".to_string()),
				("qp_i", q.clone()),
				("qp_p", q.clone()),
			];
			if encoder_name != "hevc_amf" {
				opts.push(("qp_b", q));
			}
			VideoRateControlPlan {
				apply_bitrate: false,
				opts,
				qscale_quality: None,
			}
		}
		// Apple VideoToolbox: inverted 1..=100 qscale (100 = highest quality).
		"h264_videotoolbox" | "hevc_videotoolbox" => {
			let clamped = quality.clamp(0, 51);
			let vt_q = (100 - (clamped * 99 / 51)).clamp(1, 100);
			VideoRateControlPlan {
				apply_bitrate: false,
				opts: Vec::new(),
				qscale_quality: Some(vt_q),
			}
		}
		// Unsupported codecs (ProRes, DNxHD, CineForm, MPEG-2, etc.) safely
		// fall back to bitrate mode.
		_ => VideoRateControlPlan {
			apply_bitrate: true,
			opts: Vec::new(),
			qscale_quality: None,
		},
	}
}

impl EncoderState {
	/// Open the output file and its streams, then write the container
	/// header.
	///
	/// `params` is the C-ABI encoding request: `filename` (NUL-terminated
	/// `[u8; 1024]`), the `video_enabled`/`audio_enabled` flags, the raw
	/// `export_codec_to_id` codec ids, video width/height, time base, pixel
	/// aspect, frame rate, bit rates, `video_pix_fmt` and the delivery color
	/// tags, plus audio sample rate, channel-layout mask and bit rate. One
	/// encoder is created per enabled track (plus a scaler and frame duration
	/// for video); the header is written and the stream time base the muxer
	/// actually settled on is recorded for packet rescaling. Idempotent:
	/// returns `Ok(())` immediately when an output is already open.
	///
	/// # Errors
	///
	/// Fails when no filename or no track is enabled, when a codec id has no
	/// mapping or no encoder is available, when a stream cannot be added, or
	/// when the header cannot be written.
	fn open(&mut self, params: &EncodingParams) -> error::Result<()> {
		if self.output.is_some() {
			return Ok(());
		}
		let filename = c_string_1024(&params.filename);
		if filename.is_empty() {
			return Err(fail("no output filename"));
		}
		if params.video_enabled == 0 && params.audio_enabled == 0 {
			return Err(fail("no output tracks enabled"));
		}

		let mut output = ffmpeg::format::output(&filename)
			.map_err(|e| fail(format!("failed to create output '{filename}': {e}")))?;

		let mut video = None;
		if params.video_enabled != 0 {
			let codec_id = export_codec_to_id(params.video_codec)
				.ok_or_else(|| fail(format!("unknown video codec {}", params.video_codec)))?;

			let width = params.video_width.max(1) as u32;
			let height = params.video_height.max(1) as u32;
			let time_base = FfRational(params.video_time_base_num, params.video_time_base_den);
			let frame_rate = FfRational(
				params.video_time_base_den,
				params.video_time_base_num.max(1),
			);

			let mut opened_video = None;
			let mut failures = Vec::new();
			for codec in video_encoder_candidates(params.video_codec, codec_id) {
				let pix_fmt = if params.video_interlacing != 0 {
					if codec.name() != "libx264"
						|| height % 2 != 0
						|| !matches!(params.video_interlacing, 1 | 2)
					{
						failures.push(format!(
							"{}: interlaced delivery requires libx264 and even height",
							codec.name()
						));
						continue;
					}
					// Keep adjacent lines' chroma independent across the two fields.
					Pixel::YUV422P
				} else {
					pixel_format_for_video_encoder(params, codec_id, codec.name())
				};
				let mut encoder = match ffmpeg::codec::Context::new_with_codec(codec)
					.encoder()
					.video()
				{
					Ok(encoder) => encoder,
					Err(error) => {
						failures.push(format!("{}: {error}", codec.name()));
						continue;
					}
				};
				// Matroska needs H.264 parameter sets in CodecPrivate at header time.
				if params.format == crate::exportformat::Format::Matroska as i32 {
					encoder.set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
				}
				encoder.set_width(width);
				encoder.set_height(height);
				encoder.set_aspect_ratio(FfRational(
					params.video_pixel_aspect_num.max(1),
					params.video_pixel_aspect_den.max(1),
				));
				encoder.set_frame_rate(Some(frame_rate));
				// The codecs' packet timestamps use a fine tick (x264 encodes at
				// 1024 ticks per frame); give H.264 an encoder time base scaled
				// to that so the frame PTS stay integral. Other codecs (e.g.
				// MPEG-2) reject the scaled rate and keep the nominal
				// frame-duration time base. The stream is synced to this value
				// below (pre-header); packets are rescaled into the stream's
				// post-header time base when written (`stream_time_base`).
				let tick = if codec_id == ffmpeg::codec::Id::H264 {
					FfRational(time_base.0, time_base.1 * 1024)
				} else {
					time_base
				};
				encoder.set_time_base(tick);
				let rate_control = VideoRateControl::from(params.video_rate_control);
				let rc_plan =
					video_rate_control_plan(codec.name(), rate_control, params.video_quality);
				if rc_plan.apply_bitrate {
					if params.video_bit_rate > 0 {
						encoder.set_bit_rate(params.video_bit_rate as usize);
					}
				} else {
					// Clear FFmpeg's default 200 kbps avctx->bit_rate so CRF/CQ
					// encoders (libaom-av1, NVENC VBR+CQ, QSV, VideoToolbox) run
					// in unconstrained quality mode rather than capped VBR/CQ.
					encoder.set_bit_rate(0);
				}
				if params.video_max_bit_rate > 0 {
					encoder.set_max_bit_rate(params.video_max_bit_rate as usize);
				}
				if let Some(qscale) = rc_plan.qscale_quality {
					unsafe {
						let ctx = encoder.as_mut_ptr();
						(*ctx).flags |= sys::AV_CODEC_FLAG_QSCALE as i32;
						(*ctx).global_quality = qscale * sys::FF_QP2LAMBDA as i32;
					}
				}
				encoder.set_format(pix_fmt);
				set_encoder_color_metadata(&mut encoder, params);
				let hardware = hardware_video_encoder_names(params.video_codec)
					.iter()
					.any(|name| *name == codec.name());
				let threads = if hardware {
					"1".to_string()
				} else {
					software_codec_threads()
				};
				let mut open_opts = Dictionary::new();
				open_opts.set("threads", &threads);
				if params.video_interlacing != 0 {
					let top = params.video_interlacing == 1;
					// SAFETY: exclusive access to the unopened codec context.
					unsafe {
						let ctx = encoder.as_mut_ptr();
						(*ctx).flags |= (sys::AV_CODEC_FLAG_INTERLACED_DCT
							| sys::AV_CODEC_FLAG_INTERLACED_ME)
							as i32;
						(*ctx).field_order = if top {
							sys::AVFieldOrder::AV_FIELD_TT
						} else {
							sys::AVFieldOrder::AV_FIELD_BB
						};
					}
					open_opts.set("x264-params", if top { "tff=1" } else { "bff=1" });
				}
				for (key, value) in &rc_plan.opts {
					open_opts.set(key, value);
				}

				if env::var_os("OAK_DEBUG_HW").is_some() {
					eprintln!("[encode] trying {}", codec.name());
				}
				match encoder.open_with(open_opts) {
					Ok(opened) => {
						if env::var_os("OAK_DEBUG_HW").is_some() {
							eprintln!("[encode] selected {}", codec.name());
						}
						opened_video = Some((codec, opened, pix_fmt));
						break;
					}
					Err(error) => {
						if env::var_os("OAK_DEBUG_HW").is_some() {
							eprintln!("[encode] {} failed: {error}", codec.name());
						}
						failures.push(format!("{}: {error}", codec.name()));
					}
				}
			}
			let (codec, opened, pix_fmt) = opened_video.ok_or_else(|| {
				fail(format!(
					"no usable encoder for codec {codec_id:?}: {}",
					failures.join("; ")
				))
			})?;

			let mut stream = output.add_stream(codec).map_err(ffmpeg_err)?;
			let stream_index = stream.index();
			stream.set_parameters(&opened);
			// The encoder may adjust the time base during `open` (x264
			// picks its own); sync the stream to the encoder's ACTUAL time
			// base. This is only the pre-header value though: the muxer
			// re-sets the stream time base inside `write_header` (mp4/mov
			// force a video timescale >= 10000, so a 10 fps stream's 1/10
			// becomes 1/10240) and FFmpeg 9 no longer rescales packet
			// timestamps for us, so the packets written after that point
			// must already be in the stream's final time base. `open`
			// records that post-header value and every video packet is
			// rescaled into it (identity when both match, e.g. mkv).
			let time_base = opened.time_base();
			stream.set_time_base(time_base);
			// One frame in the encoder's time base, used to fill the last
			// packet's duration: the muxer normally derives it from the
			// codec context attached to the stream, but the ffmpeg-next
			// flow never attaches one, so the final frame would carry
			// duration 0 and the track would be one frame short.
			let frame_duration = (time_base.1 as i64 * i64::from(frame_rate.1))
				/ (i64::from(time_base.0) * i64::from(frame_rate.0)).max(1);

			// The conversion scaler is created lazily in `write_video` from
			// the incoming frame format (F32, packed 8-bit, or RGBA64 for
			// 10-bit delivery).
			video = Some(VideoEncoderState {
				encoder: opened,
				stream_index,
				scaler: None,
				pix_fmt,
				width,
				height,
				time_base,
				frame_duration,
				// Overwritten below with the stream's real post-header value.
				stream_time_base: time_base,
			});
		}

		let mut audio = None;
		if params.audio_enabled != 0 {
			let codec_id = export_codec_to_id(params.audio_codec)
				.ok_or_else(|| fail(format!("unknown audio codec {}", params.audio_codec)))?;
			let codec = ffmpeg::encoder::find(codec_id)
				.ok_or_else(|| fail(format!("no encoder for codec {:?}", codec_id)))?;

			let sample_rate = params.audio_sample_rate.max(1) as u32;
			let layout = channel_layout_from_mask(params.audio_channel_layout);

			let mut stream = output.add_stream(codec).map_err(ffmpeg_err)?;
			let stream_index = stream.index();
			stream.set_time_base(FfRational(1, sample_rate as i32));

			let mut encoder = ffmpeg::codec::Context::new_with_codec(codec)
				.encoder()
				.audio()
				.map_err(ffmpeg_err)?;
			stream.set_parameters(&encoder);

			if params.format == crate::exportformat::Format::Matroska as i32 {
				encoder.set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
			}
			encoder.set_time_base(FfRational(1, sample_rate as i32));
			encoder.set_rate(sample_rate as i32);
			encoder.set_channel_layout(layout);
			if params.audio_bit_rate > 0 {
				encoder.set_bit_rate(params.audio_bit_rate as usize);
			}
			// The encoder always runs in the codec's native sample
			// format (the params' delivery format is bridged by the
			// resampler below); forcing an incompatible format here
			// makes `open` fail with Invalid argument.
			let sample_fmt = default_sample_format_for_codec(codec_id);
			encoder.set_format(sample_fmt);

			let mut open_opts = Dictionary::new();
			open_opts.set("threads", &software_codec_threads());
			let opened = encoder.open_with(open_opts).map_err(ffmpeg_err)?;
			stream.set_parameters(&opened);

			let resampler = AudioResampler::get(
				Sample::F32(SampleType::Packed),
				layout,
				sample_rate,
				sample_fmt,
				layout,
				sample_rate,
			)?;

			audio = Some(AudioEncoderState {
				stream_time_base: FfRational(1, sample_rate as i32),
				encoder: opened,
				stream_index,
				resampler,
			});
		}

		output.write_header().map_err(ffmpeg_err)?;

		// The muxer may have adjusted the stream time base while writing
		// the header (see the note above); read the value the container
		// actually uses so packets can be rescaled into it.
		if let Some(video) = video.as_mut() {
			if let Some(tb) = stream_time_base_after_header(&output, video.stream_index) {
				video.stream_time_base = tb;
			}
		}

		if let Some(audio) = audio.as_mut() {
			if let Some(tb) = stream_time_base_after_header(&output, audio.stream_index) {
				audio.stream_time_base = tb
			}
		}
		self.output = Some(OutputState {
			output,
			video,
			audio,
			audio_pts: 0,
			flushed: false,
		});
		Ok(())
	}

	/// Encode one strided U8, U16 or F32 RGBA frame at the configured size.
	///
	/// Float samples are packed at 8 or 16 bits according to the selected
	/// encoder format. The scaler applies the delivery colorimetry from
	/// `_params`. Packets use the frame timestamp in the encoder time base.
	///
	/// # Errors
	///
	/// Fails when the encoder is not open, was already flushed, or has no
	/// video track, when the frame carries no pixel data, when its size
	/// differs from the encoder's, and on scaler/encode/mux errors.
	fn write_video(&mut self, frame: &Frame, _params: &EncodingParams) -> error::Result<()> {
		let output = self
			.output
			.as_mut()
			.ok_or_else(|| fail("encoder is not open"))?;
		if output.flushed {
			return Err(fail("encoder is already flushed"));
		}
		let video = output
			.video
			.as_mut()
			.ok_or_else(|| fail("encoder has no video track"))?;

		let (w, h) = (frame.width() as u32, frame.height() as u32);
		if w != video.width || h != video.height {
			return Err(fail(format!(
				"frame size {w}x{h} does not match the encoder size {}x{}",
				video.width, video.height
			)));
		}

		let src = encoder_source(frame, video.pix_fmt)?;

		let mut scaled = ffmpeg::frame::Video::empty();
		let src_format = src.format();
		let scaler =
			get_or_create_scaler(&mut video.scaler, src_format, w, h, video.pix_fmt, w, h)?;
		// Match the RGB→YUV conversion to the delivery color tag so players
		// decode with the matrix/range the container declares.
		apply_sws_output_colorspace(scaler, _params);
		scaler.run(&src, &mut scaled).map_err(ffmpeg_err)?;
		ENCODE_SWSCALE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

		// # CPP-PARITY
		// `FFmpegEncoder::write_frame` passes the frame time in seconds; the
		// Rust `Frame` carries the timestamp as a rational. The frame PTS
		// given to the encoder stays in the encoder's own time base
		// (captured at open) — the encoder validates them against its own
		// rate — and the packets it emits are rescaled into the stream's
		// post-`write_header` time base when written (`drain_video_packets`).
		let secs = frame.timestamp.to_f64();
		let tb = video.time_base;
		let pts = (secs * tb.1 as f64 / tb.0 as f64).round() as i64;
		if _params.video_interlacing != 0 {
			// SAFETY: the scaled AVFrame is uniquely held until send_frame.
			unsafe {
				let f = scaled.as_mut_ptr();
				(*f).flags |= sys::AV_FRAME_FLAG_INTERLACED as i32;
				if _params.video_interlacing == 1 {
					(*f).flags |= sys::AV_FRAME_FLAG_TOP_FIELD_FIRST as i32;
				}
			}
		}
		scaled.set_pts(Some(pts));

		video.encoder.send_frame(&scaled).map_err(ffmpeg_err)?;
		drain_video_packets(&mut output.output, video)
	}

	/// Encode one buffer of interleaved f32 audio into the open output.
	///
	/// `samples` is interleaved with the output stream's channel count, and
	/// `params` supplies the channel-layout mask used to build each input
	/// frame; `_frame_count` is part of the C-ABI call shape and is ignored —
	/// the frame count comes from `samples.len() / channels`. The buffer is
	/// split into encoder-sized chunks (AAC: 1024 samples), resampled to the
	/// encoder's native sample format, and each converted frame is stamped
	/// with the running `output.audio_pts` and muxed immediately.
	///
	/// # Errors
	///
	/// Fails when the encoder is not open, was already flushed by `close`, or
	/// has no audio track, and propagates resampler, encode and mux errors.
	fn write_audio(
		&mut self,
		samples: &[f32],
		_frame_count: i32,
		params: &EncodingParams,
	) -> error::Result<()> {
		let output = self
			.output
			.as_mut()
			.ok_or_else(|| fail("encoder is not open"))?;
		if output.flushed {
			return Err(fail("encoder is already flushed"));
		}
		let audio = output
			.audio
			.as_mut()
			.ok_or_else(|| fail("encoder has no audio track"))?;

		if samples.is_empty() {
			return Ok(());
		}
		let channels = audio.resampler.dst_channels.max(1);
		let in_frames = samples.len() / channels;

		// The encoder accepts at most `frame_size` samples per frame (AAC:
		// 1024), so the (possibly whole-range) input buffer is split into
		// chunks. The resampler converts at the same rate (the rendered
		// audio rate equals the encoder rate), but swr may buffer a small
		// delay, so the input chunk is shrunk until its predicted output
		// fits `frame_size`.
		let frame_size = audio.encoder.frame_size().max(1) as usize;
		let mut offset = 0usize;
		while offset < in_frames {
			let mut take = frame_size.min(in_frames - offset);
			loop {
				let out = unsafe {
					sys::swr_get_out_samples(audio.resampler.ctx.as_mut_ptr(), take as i32)
				};
				if out >= 0 && out as usize <= frame_size {
					break;
				}
				take = take.saturating_sub(1);
				if take == 0 {
					take = 1;
					break;
				}
			}

			// Presentation timestamp in the encoder time base (1/sample_rate).
			let pts = output.audio_pts;
			let layout = channel_layout_from_mask(params.audio_channel_layout);
			let chunk = &samples[offset * channels..(offset + take) * channels];
			let mut input =
				ffmpeg::frame::Audio::new(Sample::F32(SampleType::Packed), take, layout);
			let bytes =
				unsafe { slice::from_raw_parts(chunk.as_ptr() as *const u8, chunk.len() * 4) };
			input.data_mut(0)[..bytes.len()].copy_from_slice(bytes);

			let mut converted = audio.resampler.convert_to_frame(&input).map_err(|e| {
				eprintln!("DBG-AUD: convert failed: {e:?}");
				fail(format!("{e:?}"))
			})?;
			if converted.samples() > 0 {
				converted.set_pts(Some(pts));
				output.audio_pts += converted.samples() as i64;
				audio.encoder.send_frame(&converted).map_err(|e| {
					eprintln!("DBG-AUD: send failed: {e:?}");
					ffmpeg_err(e)
				})?;
				drain_audio_packets(&mut output.output, audio)?;
			}
			offset += take;
		}
		Ok(())
	}

	/// Flush encoders, write the trailer and close the output (idempotent).
	fn close(&mut self) -> error::Result<()> {
		let Some(output) = self.output.as_mut() else {
			return Ok(());
		};
		if !output.flushed {
			if let Some(v) = output.video.as_mut() {
				drain_video_encoder(&mut output.output, v)?;
			}
			if let Some(a) = output.audio.as_mut() {
				drain_audio_encoder(&mut output.output, a)?;
			}
			output.output.write_trailer().map_err(ffmpeg_err)?;
			output.flushed = true;
		}
		// Drop the output (closes the file).
		self.output = None;
		Ok(())
	}
}

/// Flush the video encoder after EOF and write the packets it emits.
///
/// `video` is the open video encoder state. EOF is sent to the encoder, then
/// the emitted packets are muxed with the same handling as
/// [`drain_video_packets`] (missing duration filled from
/// `video.frame_duration`, timestamps rescaled into the stream time base).
/// Called once from `EncoderState::close`, before the trailer is written.
///
/// # Errors
///
/// Propagates the encoder or muxing error; a clean EOF just ends the loop.
fn drain_video_encoder(
	output: &mut ffmpeg::format::context::Output,
	video: &mut VideoEncoderState,
) -> error::Result<()> {
	video.encoder.send_eof().map_err(ffmpeg_err)?;
	let mut pkt = ffmpeg::packet::Packet::empty();
	loop {
		match video.encoder.receive_packet(&mut pkt) {
			Ok(()) => {
				pkt.set_stream(video.stream_index);
				if pkt.duration() <= 0 {
					pkt.set_duration(video.frame_duration);
				}
				// Same rescale as `drain_video_packets`: the final flushed
				// frame is emitted with encoder time base, which the muxer
				// cannot consume directly.
				pkt.rescale_ts(video.time_base, video.stream_time_base);
				pkt.write_interleaved(output).map_err(ffmpeg_err)?;
			}
			Err(e) if is_eof_or_eagain(&e) => break,
			Err(e) => return Err(ffmpeg_err(e)),
		}
	}
	Ok(())
}

/// Flush the audio encoder after EOF and write the packets it emits.
///
/// `audio` is the open audio encoder state. EOF is sent to the encoder and
/// the loop drains and muxes every packet until the encoder reports end of
/// stream; called once from `EncoderState::close`, before the trailer is
/// written. Counterpart of [`drain_audio_packets`], which drains without
/// sending EOF.
///
/// # Errors
///
/// Propagates the encoder or muxing error; a clean EOF just ends the loop.
fn drain_audio_encoder(
	output: &mut ffmpeg::format::context::Output,
	audio: &mut AudioEncoderState,
) -> error::Result<()> {
	audio.encoder.send_eof().map_err(ffmpeg_err)?;
	let mut pkt = ffmpeg::packet::Packet::empty();
	loop {
		match audio.encoder.receive_packet(&mut pkt) {
			Ok(()) => {
				pkt.set_stream(audio.stream_index);
				pkt.rescale_ts(audio.encoder.time_base(), audio.stream_time_base);
				pkt.write_interleaved(output).map_err(ffmpeg_err)?;
			}
			Err(e) if is_eof_or_eagain(&e) => break,
			Err(e) => return Err(ffmpeg_err(e)),
		}
	}
	Ok(())
}

/// Write every packet the video encoder already has ready into the muxer.
///
/// `video` is the open video encoder state. Each packet is stamped with
/// `video.stream_index`; the final frame's packet carries duration 0, so a
/// zero duration is replaced with `video.frame_duration` to keep the track
/// the full export length. Timestamps are then rescaled from the encoder's
/// time base into the stream's post-`write_header` time base
/// (`video.stream_time_base`) before the packet is written.
///
/// # Errors
///
/// Propagates the muxing error when a packet cannot be written; "end of
/// stream" and `EAGAIN` simply end the loop.
fn drain_video_packets(
	output: &mut ffmpeg::format::context::Output,
	video: &mut VideoEncoderState,
) -> error::Result<()> {
	let mut pkt = ffmpeg::packet::Packet::empty();
	loop {
		match video.encoder.receive_packet(&mut pkt) {
			Ok(()) => {
				pkt.set_stream(video.stream_index);
				// The final frame carries no duration (see the
				// `frame_duration` note); fill it so the track length is
				// the full export range.
				if pkt.duration() <= 0 {
					pkt.set_duration(video.frame_duration);
				}
				// The encoder emits timestamps in its own time base; the
				// muxer expects them in the stream's post-`write_header`
				// time base (see `EncoderState::open`), so rescale the
				// whole packet (pts/dts/duration) before writing.
				pkt.rescale_ts(video.time_base, video.stream_time_base);
				pkt.write_interleaved(output).map_err(ffmpeg_err)?;
			}
			Err(e) if is_eof_or_eagain(&e) => break,
			Err(e) => return Err(ffmpeg_err(e)),
		}
	}
	Ok(())
}

/// Write every packet the audio encoder already has ready into the muxer.
///
/// `audio` is the open audio encoder state; each packet is stamped with its
/// `stream_index` and written interleaved (so A/V ordering is preserved).
/// Only produced packets are drained — nothing is sent to the encoder, so
/// the caller must have just fed a frame; `EncoderState::close` uses
/// [`drain_audio_encoder`] for the final flush.
///
/// # Errors
///
/// Propagates the muxing error when a packet cannot be written; "end of
/// stream" and `EAGAIN` simply end the loop.
fn drain_audio_packets(
	output: &mut ffmpeg::format::context::Output,
	audio: &mut AudioEncoderState,
) -> error::Result<()> {
	let mut pkt = ffmpeg::packet::Packet::empty();
	loop {
		match audio.encoder.receive_packet(&mut pkt) {
			Ok(()) => {
				pkt.set_stream(audio.stream_index);
				pkt.rescale_ts(audio.encoder.time_base(), audio.stream_time_base);
				pkt.write_interleaved(output).map_err(ffmpeg_err)?;
			}
			Err(e) if is_eof_or_eagain(&e) => break,
			Err(e) => return Err(ffmpeg_err(e)),
		}
	}
	Ok(())
}

/// The stream's time base as recorded in the container after
/// `write_header` (the muxer may have re-set it).
///
/// `output` is the muxer's live context and `index` a stream index returned
/// by `add_stream` on that same context. The value is read back from the
/// `AVStream` because containers such as mp4/mov force their own timescale
/// (a 1/10 stream becomes 1/10240), and FFmpeg 9 no longer rescales packet
/// timestamps for the caller. `EncoderState::open` stores it in
/// `VideoEncoderState::stream_time_base` for `drain_video_packets`.
///
/// # Returns
///
/// `None` if the stream is missing or the muxer left the time base unset
/// (num/den == 0).
fn stream_time_base_after_header(
	output: &ffmpeg::format::context::Output,
	index: usize,
) -> Option<FfRational> {
	// SAFETY: `output` is a live `AVFormatContext`; `nb_streams` bounds the
	// `streams` array, and `index` came from the same context's
	// `add_stream`. Reading the (muxer-owned) stream time base is a plain
	// field read with no aliasing.
	unsafe {
		let ctx = output.as_ptr();
		let streams = slice::from_raw_parts((*ctx).streams, (*ctx).nb_streams as usize);
		let st = *streams.get(index)?;
		let tb = (*st).time_base;
		if tb.num == 0 || tb.den == 0 {
			None
		} else {
			Some(FfRational(tb.num, tb.den))
		}
	}
}

/// Map an `ExportCodec::Codec` raw value to an FFmpeg codec id
/// (CPP-PARITY `FFmpegEncoder::export_codec_to_bridge`). Values are the
/// documented `ExportCodec::Codec` discriminants (see `exportcodec.rs`).
fn export_codec_to_id(codec: i32) -> Option<ffmpeg::codec::Id> {
	match codec {
		0 => Some(ffmpeg::codec::Id::DNXHD),       // DNxHD
		1 | 2 => Some(ffmpeg::codec::Id::H264),    // H264 / H264 RGB
		3 => Some(ffmpeg::codec::Id::HEVC),        // H265
		6 => Some(ffmpeg::codec::Id::PRORES),      // ProRes
		7 => Some(ffmpeg::codec::Id::CFHD),        // CineForm
		9 => Some(ffmpeg::codec::Id::VP9),         // VP9
		10 => Some(ffmpeg::codec::Id::MPEG2VIDEO), // MP2
		11 => Some(ffmpeg::codec::Id::MP3),        // MP3
		12 => Some(ffmpeg::codec::Id::AAC),        // AAC
		13 => Some(ffmpeg::codec::Id::PCM_S16LE),  // PCM
		14 => Some(ffmpeg::codec::Id::OPUS),       // Opus
		15 => Some(ffmpeg::codec::Id::VORBIS),     // Vorbis
		16 => Some(ffmpeg::codec::Id::FLAC),       // FLAC
		17 => Some(ffmpeg::codec::Id::SUBRIP),     // SRT
		18 => Some(ffmpeg::codec::Id::AV1),        // AV1
		_ => None,
	}
}

/// Whether `format` is a container the FFmpeg encoder handles
/// (CPP-PARITY `Encoder::create_from_params` format mapping).
fn is_ffmpeg_format(format: i32) -> bool {
	matches!(format, 0 | 1 | 2 | 4 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14)
}

/// The pixel format an encoder should be opened with when
/// `EncodingParams::video_pix_fmt` is empty.
///
/// ProRes, CineForm and DNxHD get `YUV422P10LE`; every
/// other codec gets 8-bit 4:2:0 (`YUV420P`).
fn default_pixel_format_for_codec(codec: ffmpeg::codec::Id) -> Pixel {
	match codec {
		ffmpeg::codec::Id::PRORES | ffmpeg::codec::Id::DNXHD | ffmpeg::codec::Id::CFHD => {
			Pixel::YUV422P10LE
		}
		_ => Pixel::YUV420P,
	}
}

/// The sample format an encoder should be opened with when
/// `EncodingParams` does not force one.
///
/// PCM and FLAC use packed 16-bit samples, libopus uses packed f32,
/// and libmp3lame, Vorbis and AAC use planar f32 — the format the
/// audio resampler is configured to produce in `EncoderState::open`.
fn default_sample_format_for_codec(codec: ffmpeg::codec::Id) -> Sample {
	match codec {
		ffmpeg::codec::Id::PCM_S16LE => Sample::I16(SampleType::Packed),
		ffmpeg::codec::Id::FLAC => Sample::I16(SampleType::Packed),
		ffmpeg::codec::Id::OPUS => Sample::F32(SampleType::Packed),
		_ => Sample::F32(SampleType::Planar),
	}
}

/// Convert packed render rows directly into the scaler's aligned source.
/// Use the negotiated destination depth, including codec defaults when no
/// pixel format was requested explicitly (e.g. ProRes 4:2:2).
fn encoder_source(frame: &Frame, destination: Pixel) -> error::Result<ffmpeg::frame::Video> {
	let data = frame.data().ok_or(error::Error::State)?;
	let width = usize::try_from(frame.width()).map_err(|_| error::Error::Invalid)?;
	let height = usize::try_from(frame.height()).map_err(|_| error::Error::Invalid)?;
	let stride = usize::try_from(frame.linesize_bytes()).map_err(|_| error::Error::Invalid)?;
	let (input_bytes, wide) = match frame.format() {
		PixelFormat::U8 => (4, false),
		PixelFormat::U16 => (8, true),
		PixelFormat::F32 => (PIXEL_F32_BYTES, pix_fmt_depth_and_yuv(destination).0 > 8),
		_ => return Err(error::Error::Invalid),
	};
	if !frame.has_current_format()
		|| width == 0
		|| height == 0
		|| width.checked_mul(input_bytes).is_none_or(|n| n > stride)
		|| stride.checked_mul(height) != Some(data.len())
	{
		return Err(error::Error::Invalid);
	}
	let format = if wide { Pixel::RGBA64LE } else { Pixel::RGBA };
	let mut src = ffmpeg::frame::Video::empty();
	// SAFETY: src owns a fresh AVFrame. Check initialization and allocation
	// before requesting a mutable slice from ffmpeg-next.
	unsafe {
		if src.as_ptr().is_null() {
			return Err(error::Error::NoMem);
		}
		src.set_format(format);
		src.set_width(width as u32);
		src.set_height(height as u32);
		if sys::av_frame_get_buffer(src.as_mut_ptr(), 32) < 0 {
			return Err(error::Error::NoMem);
		}
	}
	let pitch = src.stride(0);
	let output_bytes = if wide { 8 } else { 4 };
	if pitch < width * output_bytes || pitch > i32::MAX as usize {
		return Err(error::Error::NoMem);
	}
	let len = pitch
		.checked_mul(height)
		.filter(|&n| n <= isize::MAX as usize)
		.ok_or(error::Error::Invalid)?;
	// Packed GPU output already has the encoder source layout. Initialize
	// the AVFrame once instead of zeroing the entire frame before copying.
	if input_bytes == output_bytes && pitch == stride {
		// SAFETY: the fresh, non-aliasing AVFrame has pitch * height writable
		// bytes. The source length was validated against the same stride.
		unsafe {
			std::ptr::copy_nonoverlapping(data.as_ptr(), (*src.as_mut_ptr()).data[0], len);
		}
		return Ok(src);
	}
	// SAFETY: av_frame_get_buffer allocated this exclusively owned, packed
	// plane with pitch bytes per row. Initialize padding as well as samples
	// before constructing a Rust byte slice over the whole plane.
	unsafe { (*src.as_mut_ptr()).data[0].write_bytes(0, len) };
	cpuparallel::for_each_row(src.data_mut(0), pitch, height, width, |y, dst| {
		let row = &data[y * stride..][..width * input_bytes];
		let dst = &mut dst[..width * output_bytes];
		if input_bytes == output_bytes {
			dst.copy_from_slice(row);
		} else if wide {
			for (out, float) in dst.chunks_exact_mut(2).zip(row.chunks_exact(4)) {
				let v = f32::from_le_bytes(float.try_into().unwrap());
				let q = (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
				out.copy_from_slice(&q.to_le_bytes());
			}
		} else {
			for (out, float) in dst.iter_mut().zip(row.chunks_exact(4)) {
				let v = f32::from_le_bytes(float.try_into().unwrap());
				*out = (v * 255.0).clamp(0.0, 255.0) as u8;
			}
		}
	});
	Ok(src)
}

/// Parse a pixel-format name (e.g. `yuv420p`) from a fixed-size,
/// NUL-terminated C-string buffer.
///
/// `buf` is the 64-byte `EncodingParams::video_pix_fmt` field; parsing stops
/// at the first NUL. Returns `None` when the name is empty, is not valid
/// UTF-8, or is not a pixel-format name FFmpeg recognizes — the caller then
/// falls back to [`default_pixel_format_for_codec`].
fn pixel_format_from_name(buf: &[u8; 64]) -> Option<Pixel> {
	let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
	let name = str::from_utf8(&buf[..end]).ok()?;
	if name.is_empty() {
		return None;
	}
	name.parse::<Pixel>().ok()
}

/// Map a quercuscore sample format to the equivalent FFmpeg [`Sample`],
/// keeping planar and packed layouts distinct.
///
/// `f` is a delivery sample format (e.g. one decoded from
/// `EncodingParams`); every variant has a direct FFmpeg counterpart, so only
/// [`SampleFormat::Invalid`] returns `None` — callers turn that into an
/// "unsupported sample format" error.
fn sample_format_to_ffmpeg(f: SampleFormat) -> Option<Sample> {
	match f {
		SampleFormat::U8Planar => Some(Sample::U8(SampleType::Planar)),
		SampleFormat::S16Planar => Some(Sample::I16(SampleType::Planar)),
		SampleFormat::S32Planar => Some(Sample::I32(SampleType::Planar)),
		SampleFormat::S64Planar => Some(Sample::I64(SampleType::Planar)),
		SampleFormat::F32Planar => Some(Sample::F32(SampleType::Planar)),
		SampleFormat::F64Planar => Some(Sample::F64(SampleType::Planar)),
		SampleFormat::U8 => Some(Sample::U8(SampleType::Packed)),
		SampleFormat::S16 => Some(Sample::I16(SampleType::Packed)),
		SampleFormat::S32 => Some(Sample::I32(SampleType::Packed)),
		SampleFormat::S64 => Some(Sample::I64(SampleType::Packed)),
		SampleFormat::F32 => Some(Sample::F32(SampleType::Packed)),
		SampleFormat::F64 => Some(Sample::F64(SampleType::Packed)),
		SampleFormat::Invalid => None,
	}
}

/// Read a NUL-terminated C string out of the `EncodingParams.filename` byte
/// buffer, stopping at the first NUL (empty string when unset).
fn c_string_1024(buf: &[u8; 1024]) -> String {
	let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
	String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// Choose the starting sample index for a decoded audio frame.
///
/// When both a contiguous stream `cursor` and a packet `pts` are known,
/// resampled frames stay contiguous across packet boundaries unless the
/// stream PTS genuinely jumped past filter delay (`max_drift`). Uses
/// [`i64::abs_diff`] so corrupt or extreme timestamps (such as `i64::MIN`
/// or large opposite-sign deltas) never overflow.
fn resolve_audio_frame_start(
	next_sample: Option<i64>,
	pts_sample: Option<i64>,
	start_sample: i64,
	sample_rate: i32,
) -> i64 {
	match (next_sample, pts_sample) {
		(Some(cursor), Some(pts)) => {
			// `.max(256)` guarantees `max_drift` is strictly positive even for
			// non-positive sample rates, so converting to `u64` cannot wrap.
			let max_drift = (sample_rate as i64 / 20).max(256) as u64;
			if pts.abs_diff(cursor) <= max_drift {
				cursor
			} else {
				pts
			}
		}
		(Some(cursor), None) => cursor,
		(None, Some(pts)) => pts,
		(None, None) => start_sample,
	}
}

/// Calculate a decoded frame's position relative to the destination chunk.
///
/// All three values are checked together: corrupt timestamps must return an
/// error instead of overflowing the copy, carry, or continuity calculations.
/// The returned `frame_end` also guarantees that later `frame_start + inside`
/// calculations are safe because `inside <= chunk_samples`.
fn audio_frame_position(
	frame_start: i64,
	start_sample: i64,
	chunk_samples: i64,
) -> error::Result<(i64, i64, i64)> {
	let offset = frame_start
		.checked_sub(start_sample)
		.ok_or_else(|| fail("audio sample position overflow"))?;
	let offset_end = offset
		.checked_add(chunk_samples)
		.ok_or_else(|| fail("audio sample position overflow"))?;
	let frame_end = frame_start
		.checked_add(chunk_samples)
		.ok_or_else(|| fail("audio sample position overflow"))?;
	Ok((offset, offset_end, frame_end))
}

#[cfg(test)]
mod tests;

#[test]
fn standalone_image_excludes_sequences_and_timed_video() {
	assert!(standalone_image("image2", 0, 1));
	assert!(standalone_image("jpeg_pipe", 0, AV_NOPTS_VALUE));
	assert!(standalone_image("png_pipe", 1, 0));
	assert!(!standalone_image("image2", 0, 2));
	assert!(!standalone_image("webp_pipe", 2, 1));
	assert!(!standalone_image("mjpeg", 0, 0));
	assert!(!standalone_image("mov,mp4,m4a,3gp,3g2,mj2", 1, 1));
}
