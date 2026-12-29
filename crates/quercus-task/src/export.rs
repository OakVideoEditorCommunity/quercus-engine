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

//! `ExportTask`, mirroring `src/task/src/export/export.h`.
//!
//! Renders the viewer output through [`crate::render::RenderTask`] and
//! writes it to a file via the direct quercuscodec encoder API
//! (`quercus_codec::encoder::{create_from_params, Encoder}` — single-lib
//! unification; the old encoder C ABI is gone), mapping each rendered
//! frame to an `Encoder::write_video` call and each rendered audio buffer
//! to `Encoder::write_audio`.
//!
//! The viewer and color-manager arguments of the deleted C ABI path are
//! replaced by a single [`crate::nodeops::NodeRef`] viewer (the color
//! manager no longer crosses into the render tickets — the direct ticket
//! arena performs no color management). Rendered frames arrive as
//! `quercus_core::texture::Texture` values and are converted to
//! `quercus_codec::frame::Frame` values for the encoder.
//!
//! **Simplifications over the C++**: no temporary-file rename dance (the
//! encoder writes straight to the requested filename), no sidecar subtitle
//! encoder (subtitles go through the main encoder), and no frame/audio
//! reordering maps — the [`RenderTask`] loop delivers frames and audio in
//! timestamp order (its reorder buffer), so the encoder is written directly.
//!
//! CPP-PARITY: src/task/src/export/export.h

use std::sync::Arc;

use quercus_codec::encoder::{create_from_params, Encoder};
use quercus_codec::encodingparams::EncodingParams as CodecEncodingParams;
use quercus_core::backend::{GpuContext, PackParams};
use quercus_core::texture::Texture;
use quercus_core::videoparams::VideoParams as CommonVideoParams;

use crate::error::{Error, Result};
use crate::nodeops::{self, NodeRef};
use crate::render::{ForceParams, RenderTask, RenderTaskBehavior};
use crate::task::{Task, TaskBehavior};
use quercus_core::{Rational, TimeRange};

/// An export task. Owns the encoder; the base [`RenderTask`] does the
/// frame/audio production.
pub struct ExportTask {
	/// The render base (itself a task).
	pub render: RenderTask,
	/// The node being exported (footage or sequence).
	pub viewer_node: NodeRef,
	/// The encoding parameters (mirror of the codec-side params).
	pub encoding_params: EncodingParams,
	/// The opened encoder (direct quercuscodec trait object).
	encoder: Option<Arc<dyn Encoder>>,
	frames: Option<std::sync::mpsc::SyncSender<quercus_codec::frame::Frame>>,
	/// GPU output packing (working F32 ACEScg → delivery RGB, 8/10-bit).
	/// `None` falls back to the legacy CPU color transform path.
	output_pack: Option<OutputPack>,
	/// Frames packed on the GPU so far (diagnostics: logs the active path
	/// once per export under `QUERCUS_PERF`).
	pack_frames: u64,
	output_origin: Rational,
}

/// The export boundary's GPU packing configuration: the working→delivery
/// gamut matrix plus the delivery transfer, and the delivery bit depth.
#[derive(Clone, Copy)]
struct OutputPack {
	params: PackParams,
	/// 8 for 8-bit delivery; anything above selects the 16-bit container
	/// (10/12-bit delivery).
	bit_depth: u8,
}

/// Mirror of the codec encoding params, kept as plain fields so the export
/// task can be configured without a codec-side handle. Only the fields the
/// task reads are declared; see `quercus_codec::encodingparams::EncodingParams`
/// for the full inventory.
pub struct EncodingParams {
	/// Output filename.
	pub filename: String,
	/// Export format id (`olive::ExportFormat::Format`).
	pub format: i32,
	/// Whether video is exported.
	pub video_enabled: bool,
	/// Video codec id.
	pub video_codec: i32,
	/// Output width.
	pub video_width: i32,
	/// Output height.
	pub video_height: i32,
	/// Frame duration rational (numerator/denominator).
	pub video_time_base_num: i32,
	/// Frame duration denominator.
	pub video_time_base_den: i32,
	/// Delivery pixel format (`quercus_core::PixelFormat` as int).
	pub video_pixel_format: i32,
	/// Whether audio is exported.
	pub audio_enabled: bool,
	/// Audio codec id.
	pub audio_codec: i32,
	/// Audio sample rate (Hz) the encoder opens with.
	pub audio_sample_rate: i32,
	/// ffmpeg-style channel layout mask the encoder opens with.
	pub audio_channel_layout: u64,
	/// Whether subtitles are exported.
	pub subtitles_enabled: bool,
	/// Export length numerator (seconds rational).
	pub export_length_num: i32,
	/// Export length denominator.
	pub export_length_den: i32,
	/// Whether a custom in/out export range is set (work-area export). When
	/// set, [`ExportTask::export_range`] renders exactly `[in, out)` instead
	/// of the whole viewer length.
	pub has_custom_range: bool,
	/// Custom range in, rational seconds.
	pub custom_range_in_num: i32,
	/// Custom range in denominator.
	pub custom_range_in_den: i32,
	/// Custom range out, rational seconds.
	pub custom_range_out_num: i32,
	/// Custom range out denominator.
	pub custom_range_out_den: i32,
	/// Video bit rate (bit/s; 0 = codec default).
	pub video_bit_rate: i64,
	/// Audio bit rate (bit/s; 0 = codec default).
	pub audio_bit_rate: i64,
	/// Delivery colorimetry override flags: `0` = use the project's output
	/// spec (legacy), `1` = apply the `color_*` code points from the export
	/// dialog (SDR 709 / HDR 2020 selection).
	pub color_override_enabled: bool,
	/// AVColorPrimaries (SDR 709 = 1, HDR BT.2020 = 9).
	pub color_primaries: i32,
	/// AVColorTransferCharacteristic (SDR 709 = 1, HDR PQ = 16).
	pub color_trc: i32,
	/// AVColorSpace (SDR 709 = 1, HDR BT.2020 = 9).
	pub color_space: i32,
	/// Video rate-control mode (`0` = Bitrate, `1` = CRF, `2` = CQP).
	pub video_rate_control: i32,
	/// Video quality value for CRF/CQP modes (lower = higher quality).
	pub video_quality: i32,
}

impl ExportTask {
	/// Build a new export task from the viewer node and the encoding
	/// params. The old `viewer: CHandle` / `color_manager: CHandle`
	/// signature is replaced by the domain viewer [`NodeRef`] (single-lib
	/// unification; the color manager is dropped with the C ABI — see the
	/// module docs).
	pub fn new(viewer: NodeRef, params: EncodingParams) -> ExportTask {
		let label = nodeops::node_label(&viewer.0, viewer.1);
		let title = format!("Exporting \"{label}\"");
		let base = Task::new(&title, None);
		// The render base needs the viewer's frame rate to step one frame
		// per video frame (the export range is in sequence/footage time);
		// without it the frame loop falls back to a 1/1 timebase and
		// exports one frame per second (observed in the facade's
		// `it_export` run).
		let video_params = nodeops::sequence_video_params(&viewer.0, viewer.1, 0)
			.or_else(|| nodeops::footage_video_params(&viewer.0, viewer.1, 0));
		let render = RenderTask::new(
			base,
			video_params,
			viewer.clone(),
			ForceParams::default(),
			None,
		);
		ExportTask {
			render,
			viewer_node: viewer,
			encoding_params: params,
			encoder: None,
			frames: None,
			output_pack: None,
			pack_frames: 0,
			output_origin: Rational::new(0, 1),
		}
	}

	/// Build the codec `EncodingParams` POD for the encoder from the Rust
	/// mirror (zeroed fields = disabled/defaults).
	fn build_codec_params(&self) -> Result<CodecEncodingParams> {
		let mut params = CodecEncodingParams::default();
		set_export_filename(&mut params, &self.encoding_params.filename)?;
		params.format = self.encoding_params.format;
		params.video_enabled = self.encoding_params.video_enabled as i32;
		params.video_codec = self.encoding_params.video_codec;
		params.video_width = self.encoding_params.video_width;
		params.video_height = self.encoding_params.video_height;
		params.video_time_base_num = self.encoding_params.video_time_base_num;
		params.video_time_base_den = self.encoding_params.video_time_base_den;
		params.video_pixel_format =
			crate::nodeops::pixel_format_from_code(self.encoding_params.video_pixel_format);
		params.audio_enabled = self.encoding_params.audio_enabled as i32;
		params.audio_codec = self.encoding_params.audio_codec;
		if self.encoding_params.audio_enabled {
			let (seq_rate, seq_layout) =
				nodeops::sequence_audio_params(&self.viewer_node.0, self.viewer_node.1);
			params.audio_sample_rate = if self.encoding_params.audio_sample_rate > 0 {
				self.encoding_params.audio_sample_rate
			} else {
				seq_rate
			};
			params.audio_channel_layout = if self.encoding_params.audio_channel_layout != 0 {
				self.encoding_params.audio_channel_layout
			} else {
				seq_layout
			};
		} else {
			params.audio_sample_rate = self.encoding_params.audio_sample_rate;
			params.audio_channel_layout = self.encoding_params.audio_channel_layout;
		}
		params.subtitles_enabled = self.encoding_params.subtitles_enabled as i32;
		params.export_length_num = self.encoding_params.export_length_num;
		params.export_length_den = self.encoding_params.export_length_den;
		params.video_bit_rate = self.encoding_params.video_bit_rate;
		params.video_rate_control = self.encoding_params.video_rate_control;
		params.video_quality = self.encoding_params.video_quality;
		params.audio_bit_rate = self.encoding_params.audio_bit_rate;
		// 10-bit delivery: ask the codec for a 10-bit pixel format when the
		// export dialog requested a 10/16-bit delivery format. HEVC's
		// VideoToolbox encoder takes P010; AV1 (software) takes yuv420p10le.
		// H.264 has no 10-bit hardware path here, so it keeps 8-bit.
		if params.video_pix_fmt.iter().all(|&b| b == 0) {
			use quercus_core::ocioutils::PixelFormat as DeliveryFormat;
			let depth10 = matches!(
				DeliveryFormat::from_code(self.encoding_params.video_pixel_format),
				DeliveryFormat::U10 | DeliveryFormat::U16
			);
			if depth10 {
				let name: &[u8] = match self.encoding_params.video_codec {
					3 => b"p010le",       // HEVC
					18 => b"yuv420p10le", // AV1
					_ => b"",
				};
				params.video_pix_fmt[..name.len()].copy_from_slice(name);
			}
		}
		// Delivery colorimetry: the EXPORT DIALOG's choice (SDR 709 8-bit /
		// HDR 2020 10-bit) wins when enabled; otherwise the project's
		// output colorspace (H.273 code points → mov `colr` atom / VUI).
		// Limited range is the video-delivery convention; the encoder's
		// RGB→YCbCr runs limited.
		if self.encoding_params.color_override_enabled {
			params.color_primaries = self.encoding_params.color_primaries;
			params.color_trc = self.encoding_params.color_trc;
			params.color_space = self.encoding_params.color_space;
			params.color_range = 1; // AVCOL_RANGE_MPEG (limited)
		} else {
			let (_working, spec) = self.delivery_color();
			params.color_primaries = spec.gamut.av_color_primaries();
			params.color_trc = spec.transfer.av_color_trc();
			params.color_space = spec.gamut.av_color_space();
			params.color_range = 1; // AVCOL_RANGE_MPEG (limited)
		}
		Ok(params)
	}

	/// Resolve the export range: the custom range when set, otherwise the
	/// whole viewer length (direct `quercusnode` domain query; the deleted
	/// `quercusnode_sequence_get_length` stub is gone). The custom range is the
	/// work-area / in-out export: `export_params_pod` copies it from the
	/// facade params handle, so `quercusengine_export_render_with_params` and the
	/// app's work-area export render exactly `[in, out)`.
	fn export_range(&self) -> TimeRange {
		if self.encoding_params.has_custom_range
			&& self.encoding_params.custom_range_in_den != 0
			&& self.encoding_params.custom_range_out_den != 0
		{
			let in_ = Rational::new(
				i64::from(self.encoding_params.custom_range_in_num),
				i64::from(self.encoding_params.custom_range_in_den),
			);
			let out = Rational::new(
				i64::from(self.encoding_params.custom_range_out_num),
				i64::from(self.encoding_params.custom_range_out_den),
			);
			if out > in_ {
				return TimeRange::new(in_, out);
			}
		}
		// The export dialog's explicit length (seconds) wins over the
		// viewer's full length. This was previously only forwarded to the
		// encoder and ignored by the range computation.
		if self.encoding_params.export_length_num > 0 && self.encoding_params.export_length_den > 0
		{
			let length = Rational::new(
				i64::from(self.encoding_params.export_length_num),
				i64::from(self.encoding_params.export_length_den),
			);
			if length > Rational::new(0, 1) {
				return TimeRange::new(Rational::new(0, 1), length);
			}
		}
		let length = nodeops::node_length(&self.viewer_node.0, self.viewer_node.1);
		TimeRange::new(Rational::new(0, 1), length)
	}

	/// The project's pipeline color settings (working colorspace + the
	/// delivery output spec) read off the exported node's project — the
	/// export renders to the project's delivery target, not to the display.
	fn delivery_color(
		&self,
	) -> (
		quercus_core::colormath::WorkingColorSpace,
		quercus_core::colormath::OutputColorSpec,
	) {
		let guard = self.viewer_node.0.lock().unwrap_or_else(|e| e.into_inner());
		(guard.working_color_space(), guard.output_color_spec())
	}

	/// Decide the GPU output pack configuration for this export.
	///
	/// `None` keeps the legacy CPU path: the working space is the legacy
	/// sRGB (the CPU transform is a no-op) or the delivery pixel format is
	/// not an integer depth the pack pass covers.
	fn build_output_pack(&self) -> Option<OutputPack> {
		// PNG needs unassociated floating-point samples before transfer encoding.
		if self.encoding_params.format == 5 {
			return None;
		}
		if !self.encoding_params.video_enabled {
			return None;
		}
		let (working, spec) = self.delivery_color();
		if working == quercus_core::colormath::WorkingColorSpace::SrgbLegacy {
			return None;
		}
		use quercus_core::ocioutils::PixelFormat as DeliveryFormat;
		let bit_depth = match DeliveryFormat::from_code(self.encoding_params.video_pixel_format) {
			DeliveryFormat::U8 => 8u8,
			// 10-bit delivery rides the 16-bit container (no float readback).
			DeliveryFormat::U10 | DeliveryFormat::U16 => 16u8,
			_ => return None,
		};
		Some(OutputPack {
			params: quercus_render::eval::display::pack_params(spec),
			bit_depth,
		})
	}

	/// Convert an F32 codec frame from the pipeline working space to the
	/// project's delivery colorspace (row-wise — the codec frame rows are
	/// 32-byte aligned, so each row is handled through the byte-based
	/// transform). A no-op for non-F32 frames and in the legacy sRGB
	/// working space.
	fn apply_output_node(&self, frame: &mut quercus_codec::frame::Frame) {
		if frame.format() != quercus_core::PixelFormat::F32 {
			return;
		}
		let (working, spec) = self.delivery_color();
		if working == quercus_core::colormath::WorkingColorSpace::SrgbLegacy {
			return;
		}
		let w = frame.width().max(0) as usize;
		let h = frame.height().max(0) as usize;
		if w == 0 || h == 0 {
			return;
		}
		let row_bytes = w * 16; // F32 RGBA
		let linesize = frame.linesize_bytes() as usize;
		let Some(data) = frame.data_mut() else {
			return;
		};
		for y in 0..h {
			let start = y * linesize;
			if start + row_bytes > data.len() {
				break;
			}
			quercus_core::colormath::acescg_to_output_bytes(
				&mut data[start..start + row_bytes],
				w,
				spec,
			);
		}
	}

	/// Copy a rendered `quercusrender` texture into an `quercuscodec` frame with
	/// the matching video params (row-wise copy — line sizes may differ
	/// between the render and codec frame layouts). A GPU texture is read
	/// back here: the encoder input is one of the three explicit CPU
	/// boundaries (M2).
	fn to_codec_frame(texture: &Texture) -> Result<quercus_codec::frame::Frame> {
		match texture {
			Texture::Cpu(frame) => Self::codec_frame_from_cpu(frame),
			Texture::Gpu { .. } => {
				let frame = texture.to_frame().map_err(|e| {
					Error::Failed(format!(
						"Render frame readback for the encoder failed: {e:?}"
					))
				})?;
				Self::owned_codec_frame(frame)
			}
			// Unresolved planar frames never reach an encoder; the decode
			// path resolves them before delivery.
			Texture::Planar(_) => Err(Error::Failed(
				"unresolved planar texture for the encoder".into(),
			)),
		}
	}

	/// GPU downloads already own their RGBA storage. Move it into the
	/// encoder when the row pitches match, including high-depth delivery.
	fn owned_codec_frame(
		mut frame: quercus_core::texture::Frame,
	) -> Result<quercus_codec::frame::Frame> {
		let format = quercus_core::ocioutils::PixelFormat::from_code(frame.format as i32);
		let mut out = quercus_codec::frame::Frame::with_params(CommonVideoParams::new_basic(
			frame.width,
			frame.height,
			format,
			4,
			1,
			1,
			0,
			1,
		));
		if frame.linesize_bytes() != out.linesize_bytes() as usize {
			return Self::codec_frame_from_cpu(&frame);
		}
		out.timestamp = frame.timestamp;
		out.adopt_pixels(std::mem::take(&mut frame.data))
			.map_err(|_| Error::Failed("Invalid GPU export buffer".into()))?;
		Ok(out)
	}

	/// Wrap a CPU frame (F32 working-space, or the GPU pack pass's
	/// delivery-encoded U8/U16 RGBA) into a codec frame.
	fn codec_frame_from_cpu(
		frame: &quercus_core::texture::Frame,
	) -> Result<quercus_codec::frame::Frame> {
		let params = CommonVideoParams::new_basic(
			frame.width,
			frame.height,
			quercus_core::ocioutils::PixelFormat::from_code(frame.format as i32),
			4,
			1,
			1,
			0,
			1,
		);
		let mut out = quercus_codec::frame::Frame::with_params(params);
		out.timestamp = frame.timestamp;
		out.allocate()
			.map_err(|e| Error::Failed(format!("Failed to allocate encoder frame: {e:?}")))?;
		let dst_stride = out.linesize_bytes() as usize;
		let dst = out.data_mut().ok_or_else(|| {
			Error::Failed("Encoder frame allocation produced no buffer".to_string())
		})?;
		let src = frame.data.as_slice();
		let src_stride = frame.linesize_bytes();
		let row_bytes = std::cmp::min(src_stride, dst_stride)
			.min(src.len())
			.min(dst.len());
		if src_stride == dst_stride && src.len() == dst.len() {
			dst.copy_from_slice(src);
		} else {
			for y in 0..frame.height as usize {
				let src_start = y * src_stride;
				let dst_start = y * dst_stride;
				if src_start + row_bytes > src.len() || dst_start + row_bytes > dst.len() {
					break;
				}
				dst[dst_start..dst_start + row_bytes]
					.copy_from_slice(&src[src_start..src_start + row_bytes]);
			}
		}
		Ok(out)
	}
}

/// A truncated output path can resolve to an unrelated existing file.
fn set_export_filename(params: &mut CodecEncodingParams, filename: &str) -> Result<()> {
	let bytes = filename.as_bytes();
	if bytes.is_empty() || bytes.len() >= params.filename.len() || bytes.contains(&0) {
		return Err(Error::Failed("Invalid export filename".into()));
	}
	params.filename[..bytes.len()].copy_from_slice(bytes);
	params.filename[bytes.len()] = 0;
	Ok(())
}

impl TaskBehavior for ExportTask {
	fn run(&mut self, task: &mut Task) -> Result<()> {
		// Share the caller's cancellation atom with the inner render base.
		self.render.base.cancel_atom = task.cancel_atom.clone();

		let mut codec_params = self.build_codec_params()?;
		if codec_params.video_enabled != 0 {
			codec_params.video_interlacing = self.render.export_field_order(self.export_range())?;
		}
		let Some(encoder) = create_from_params(&codec_params) else {
			task.error = Some(("Failed to create encoder").to_string());
			return Err(Error::Failed("Failed to create encoder".to_string()));
		};
		self.encoder = Some(encoder.clone());

		if let Err(e) = encoder.open() {
			let mut err = encoder.get_error();
			if err.is_empty() {
				err = e.to_string();
			}
			task.error = Some((&format!("Failed to open file: {err}")).to_string());
			let _ = e;
			return Err(Error::Failed(format!("Failed to open file: {err}")));
		}

		let export_range = self.export_range();
		self.output_origin = export_range.in_();
		// Decided once per export: the GPU pack pass replaces the CPU color
		// transform (and the F32→u8 conversion) at the encoder boundary.
		self.output_pack = self.build_output_pack();
		self.render
			.set_video_enabled(self.encoding_params.video_enabled);
		if self.encoding_params.video_enabled {
			self.render.set_video_end(Some(nodeops::video_length(
				&self.viewer_node.0,
				self.viewer_node.1,
			)));
		}

		// Force params: force the renderer to the requested output size and
		// pixel format (no color-matrix scaling in this simplified path).
		let mut force = ForceParams::default();
		if self.encoding_params.video_enabled {
			force.force_width = self.encoding_params.video_width;
			force.force_height = self.encoding_params.video_height;
			force.force_format = encoder
				.desired_pixel_format()
				.map(|f| f as i32)
				.unwrap_or(-1);
			force.force_channel_count = 4; // RGBA
		}
		self.render.force_params = force;
		if self.encoding_params.audio_enabled {
			self.render.set_audio_params(
				self.encoding_params.audio_sample_rate,
				self.encoding_params.audio_channel_layout,
			);
		}
		self.render.set_render_inputs(
			0, // RenderMode::k_online
			self.encoding_params.audio_enabled,
			export_range,
		);

		// Drive the render with `self` as the subclass behavior (the C++
		// virtual dispatch receiver). The render is temporarily moved out of
		// `self` to avoid a self-referential borrow; it is put back right
		// after, before the encoder flush below.
		let mut render =
			std::mem::replace(&mut self.render, crate::render::RenderTask::placeholder());
		// Overlap the next graph evaluation and GPU readback with FFmpeg
		// conversion/encoding. Audio is delivered first. Keep subtitle muxing
		// synchronous and avoid queuing extra large high-depth frames.
		let pipeline = self.encoding_params.video_enabled
			&& !self.encoding_params.subtitles_enabled
			&& self.output_pack.is_some_and(|pack| pack.bit_depth == 8);
		let writer = if pipeline {
			let (tx, rx) = std::sync::mpsc::sync_channel(1);
			let output = encoder.clone();
			let cancel = task.cancel_atom.clone();
			let worker = std::thread::Builder::new()
				.name("export-video".into())
				.spawn(move || {
					for frame in rx {
						if cancel.is_cancelled() {
							break;
						}
						write_frame(output.as_ref(), &frame)?;
					}
					Ok::<(), String>(())
				});
			if worker.is_ok() {
				self.frames = Some(tx);
			}
			worker.ok()
		} else {
			None
		};
		let result = render.render(task, self);
		self.render = render;
		// Disconnect and join even after cancellation or failed renders. A
		// writer failure must reach the caller before publication or flush.
		self.frames = None;
		if let Some(worker) = writer {
			if let Err(message) = worker
				.join()
				.unwrap_or_else(|_| Err("Video encoder panicked".into()))
			{
				task.error = Some(message.clone());
				return Err(Error::Failed(message));
			}
		}
		result?;

		// Flush the encoder and surface any trailing error.
		if encoder.flush().is_err() {
			// Fall through to the error read below (the flush error is
			// surfaced through `get_error()` like the C ABI did).
		}
		let err = encoder.get_error();
		if !err.is_empty() {
			task.error = Some((&err).to_string());
			return Err(Error::Failed("Encoder flush failed".to_string()));
		}

		Ok(())
	}
}

impl RenderTaskBehavior for ExportTask {
	fn frame_downloaded(&mut self, task: &mut Task, frame: &Texture) -> Result<()> {
		if !self.encoding_params.video_enabled {
			return Ok(());
		}
		let Some(encoder) = &self.encoder else {
			return Ok(());
		};
		// Export boundary: the render frame is F32 working-space (ACEScg by
		// default). With a GPU context the pack pass applies the delivery
		// gamut matrix + transfer on the GPU and reads back packed 8-bit or
		// 16-bit RGBA; otherwise the CPU row-wise transform runs as before.
		let mut codec_frame = match (self.output_pack, frame) {
			(
				Some(pack),
				Texture::Gpu {
					token,
					ctx,
					width,
					height,
					..
				},
			) => {
				let packed = ctx
					.as_any()
					.and_then(|any| any.downcast_ref::<GpuContext>())
					.and_then(|gpu| {
						gpu.pack_output_cpu(*token, *width, *height, pack.bit_depth, &pack.params)
							.ok()
					});
				match packed {
					Some(mut cpu) => {
						// The pack target texture is transient: carry the
						// source frame's presentation timestamp across the
						// GPU pack + readback.
						if let Texture::Gpu { timestamp, .. } = frame {
							cpu.timestamp = *timestamp;
						}
						self.pack_frames = self.pack_frames.saturating_add(1);
						if self.pack_frames == 1 && std::env::var_os("QUERCUS_PERF").is_some() {
							eprintln!(
								"[pack] GPU output pack active ({} bit, {}x{})",
								if pack.bit_depth > 8 { 10 } else { 8 },
								cpu.width,
								cpu.height
							);
						}
						Self::owned_codec_frame(cpu)?
					}
					None => {
						let mut cpu_frame = Self::to_codec_frame(frame)?;
						self.apply_output_node(&mut cpu_frame);
						cpu_frame
					}
				}
			}
			_ => {
				let mut cpu_frame = Self::to_codec_frame(frame)?;
				if self.encoding_params.format == 5 {
					if cpu_frame.format() != quercus_core::PixelFormat::F32 {
						return Err(Error::Failed("Expected floating point PNG source".into()));
					}
					let width = cpu_frame.width() as usize;
					let stride = cpu_frame.linesize_bytes() as usize;
					for row in cpu_frame
						.data_mut()
						.ok_or_else(|| Error::Failed("Empty PNG frame".into()))?
						.chunks_exact_mut(stride)
					{
						for pixel in row[..width * 16].chunks_exact_mut(16) {
							let a = f32::from_ne_bytes(pixel[12..].try_into().unwrap());
							for c in pixel[..12].chunks_exact_mut(4) {
								let x = f32::from_ne_bytes(c[..].try_into().unwrap());
								c.copy_from_slice(&if a > 0. { x / a } else { 0. }.to_ne_bytes());
							}
						}
					}
				}
				// No-op in the legacy sRGB working space.
				self.apply_output_node(&mut cpu_frame);
				cpu_frame
			}
		};
		// Render and caption lookup use sequence time. The audio encoder starts
		// counting samples at zero, so rebase video only at the mux boundary.
		codec_frame.timestamp = output_time(codec_frame.timestamp, self.output_origin);
		if let Some(tx) = &self.frames {
			tx.send(codec_frame)
				.map_err(|_| Error::Failed("Video encoder stopped".into()))?;
		} else if let Err(message) = write_frame(encoder.as_ref(), &codec_frame) {
			task.error = Some(message.clone());
			return Err(Error::Failed(message));
		}
		// Progress is reported by the render loop itself (native signalling).
		Ok(())
	}

	fn audio_downloaded(
		&mut self,
		task: &mut Task,
		samples: &quercus_render::ticket::AudioSamples,
	) -> Result<()> {
		let Some(encoder) = &self.encoder else {
			return Ok(());
		};
		let frame_count = if samples.channel_count > 0 {
			samples.samples.len() / samples.channel_count as usize
		} else {
			0
		};
		if encoder
			.write_audio(&samples.samples, frame_count as i32)
			.is_err()
		{
			let err = encoder.get_error();
			task.error = Some((&err).to_string());
			return Err(Error::Failed("Failed to write audio".to_string()));
		}
		Ok(())
	}

	fn encode_subtitle(&mut self, task: &mut Task, text: &str) -> Result<()> {
		if !self.encoding_params.subtitles_enabled {
			return Ok(());
		}
		let Some(encoder) = &self.encoder else {
			return Ok(());
		};
		// The simplified path does not carry the subtitle block's in/out
		// times; write with 0.0/0.0 (the encoder default interval).
		if encoder.write_subtitle(text, 0.0, 0.0).is_err() {
			let err = encoder.get_error();
			task.error = Some((&err).to_string());
			return Err(Error::Failed("Failed to write subtitle".to_string()));
		}
		Ok(())
	}
}

fn write_frame(
	encoder: &dyn Encoder,
	frame: &quercus_codec::frame::Frame,
) -> std::result::Result<(), String> {
	encoder.write_video(frame).map_err(|error| {
		let detail = encoder.get_error();
		if detail.is_empty() {
			format!("Failed to write frame: {error}")
		} else {
			format!("Failed to write frame: {detail}")
		}
	})
}

fn output_time(timestamp: Rational, origin: Rational) -> Rational {
	timestamp - origin
}

#[cfg(test)]
mod export_tests {
	use super::*;

	#[test]
	fn rebases_video_without_rounding_fractional_frames() {
		let origin = Rational::new(1, 5);
		let step = Rational::new(1001, 30000);
		assert_eq!(output_time(origin, origin), Rational::new(0, 1));
		assert_eq!(output_time(origin + step, origin), step);
		assert_eq!(output_time(step, Rational::new(0, 1)), step);
	}

	#[test]
	fn requires_complete_utf8_filename_and_terminator() {
		let mut params = CodecEncodingParams::default();
		let path = "字".repeat(341);
		set_export_filename(&mut params, &path).unwrap();
		assert_eq!(&params.filename[..1023], path.as_bytes());
		assert_eq!(params.filename[1023], 0);
		let saved = params.filename;
		for invalid in ["", "one\0two", &format!("{path}x"), &"字".repeat(342)] {
			assert!(set_export_filename(&mut params, invalid).is_err());
			assert_eq!(params.filename, saved);
		}
		set_export_filename(&mut params, "a").unwrap();
		assert_eq!(&params.filename[..2], b"a\0");
	}
}
