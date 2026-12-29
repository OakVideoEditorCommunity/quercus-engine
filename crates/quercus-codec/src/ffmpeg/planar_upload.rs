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

//! Pixel-format mapping and borrowed-plane validation for raw YUV upload.

use ffmpeg_next::format::Pixel;
use quercus_core::backend::PlaneData;
use quercus_core::texture::{PlanarDescriptor, PlaneStorage, Subsampling};

/// Describe an FFmpeg format whose samples can be uploaded without conversion.
///
/// P010LE stores its 10-bit samples in the high bits of little-endian `u16`
/// values, matching the existing `U16` plane normalization and range handling.
pub(super) fn descriptor(format: Pixel) -> Option<PlanarDescriptor> {
	Some(match format {
		Pixel::YUV420P10LE => PlanarDescriptor::yuv_planar(Subsampling::Cs420, PlaneStorage::U16),
		Pixel::YUV422P10LE => PlanarDescriptor::yuv_planar(Subsampling::Cs422, PlaneStorage::U16),
		Pixel::YUV444P10LE => PlanarDescriptor::yuv_planar(Subsampling::Cs444, PlaneStorage::U16),
		Pixel::YUV420P => PlanarDescriptor::yuv_planar(Subsampling::Cs420, PlaneStorage::U8),
		Pixel::YUV422P => PlanarDescriptor::yuv_planar(Subsampling::Cs422, PlaneStorage::U8),
		Pixel::YUV444P => PlanarDescriptor::yuv_planar(Subsampling::Cs444, PlaneStorage::U8),
		Pixel::NV12 => PlanarDescriptor::yuv_semi_planar(Subsampling::Cs420, PlaneStorage::U8),
		Pixel::P010LE => PlanarDescriptor::yuv_semi_planar(Subsampling::Cs420, PlaneStorage::U16),
		_ => return None,
	})
}

/// Validate visible plane rows and borrow them for the raw upload API.
///
/// Every pitch must be positive and at least the packed visible row length.
/// The final row need only contain its visible bytes; trailing row padding is
/// optional. Chroma dimensions round up for odd luma dimensions.
pub(super) fn checked_planes<'a>(
	descriptor: PlanarDescriptor,
	width: i32,
	height: i32,
	planes: &[(&'a [u8], i32)],
) -> Option<Vec<PlaneData<'a>>> {
	if width <= 0 || height <= 0 || planes.len() != descriptor.plane_count() {
		return None;
	}
	let width = usize::try_from(width).ok()?;
	let height = usize::try_from(height).ok()?;
	let mut checked = Vec::with_capacity(planes.len());

	for (plane, &(data, pitch)) in planes.iter().enumerate() {
		let (plane_width, plane_height) = if plane == 0 {
			(width, height)
		} else if descriptor.model.is_yuv() {
			let chroma_width = match descriptor.subsampling {
				Subsampling::Cs420 | Subsampling::Cs422 => width / 2 + width % 2,
				Subsampling::Cs444 => width,
			};
			let chroma_height = match descriptor.subsampling {
				Subsampling::Cs420 => height / 2 + height % 2,
				Subsampling::Cs422 | Subsampling::Cs444 => height,
			};
			(chroma_width, chroma_height)
		} else {
			return None;
		};
		let components = descriptor.plane_source_components(plane)?;
		let row_bytes = plane_width
			.checked_mul(components)?
			.checked_mul(descriptor.storage.bytes_per_component())?;
		if pitch <= 0 {
			return None;
		}
		let stride = usize::try_from(pitch).ok()?;
		if stride < row_bytes {
			return None;
		}
		let required = plane_height
			.checked_sub(1)?
			.checked_mul(stride)?
			.checked_add(row_bytes)?;
		if data.len() < required {
			return None;
		}
		checked.push(PlaneData::strided(data, stride));
	}
	Some(checked)
}

/// Upload only progressive software frames with a representable chroma
/// location. Keep the owning reference alive until write_texture has staged
/// every plane. An unsupported layout uses the original decoder fallback.
pub(super) fn upload(
	f: &super::RefFrame,
	force_range: i32,
) -> Option<quercus_core::texture::Texture> {
	use super::sys::AVChromaLocation::*;
	use quercus_core::backend::GpuContext;
	use quercus_core::texture::{PlanarTexture, Texture};
	let ctx = GpuContext::shared()?;
	let video = f.to_video()?;
	let desc = descriptor(video.format())?;
	// SAFETY: video owns a live reference to this software AVFrame.
	let frame = unsafe { &*video.as_ptr() };
	if video.is_interlaced()
		|| frame.crop_left | frame.crop_right | frame.crop_top | frame.crop_bottom != 0
		|| (desc.subsampling != Subsampling::Cs444
			&& !matches!(
				frame.chroma_location,
				AVCHROMA_LOC_UNSPECIFIED | AVCHROMA_LOC_CENTER
			)) {
		return None;
	}
	let (width, height) = (frame.width, frame.height);
	let mut planes = Vec::with_capacity(desc.plane_count());
	for i in 0..desc.plane_count() {
		let stride = frame.linesize[i];
		if stride <= 0 || frame.data[i].is_null() {
			return None;
		}
		// FFmpeg may share one allocation between several planes. Check
		// the plane origin and remaining extent before borrowing any bytes.
		let (cols, rows) = desc.plane_size(i, width, height)?;
		let row_size = (cols as usize)
			.checked_mul(desc.plane_source_components(i)?)?
			.checked_mul(desc.storage.bytes_per_component())?;
		let pitch = stride as usize;
		if row_size > pitch {
			return None;
		}
		let len = pitch
			.checked_mul(rows as usize - 1)?
			.checked_add(row_size)?;
		// SAFETY: av_frame_get_plane_buffer only looks up the backing buffer.
		// The plane index is in range and no references escape this function.
		let buf = unsafe {
			super::sys::av_frame_get_plane_buffer(video.as_ptr().cast_mut(), i as i32).as_ref()?
		};
		let start = frame.data[i].addr().checked_sub(buf.data.addr())?;
		if start.checked_add(len)? > buf.size || len > isize::MAX as usize {
			return None;
		}
		// FFmpeg does not initialize row padding. Never create a Rust
		// byte slice over those gaps, even if the allocation covers them.
		let row = |n: usize| unsafe {
			// SAFETY: all visible rows lie within the checked range, and
			// video retains its buffers through upload_planar_matrix_frame.
			std::slice::from_raw_parts(frame.data[i].add(n * pitch), row_size)
		};
		let bytes = if pitch == row_size {
			// SAFETY: the visible pixels are contiguous and within buf.
			std::borrow::Cow::Borrowed(unsafe { std::slice::from_raw_parts(frame.data[i], len) })
		} else {
			let mut packed = Vec::with_capacity(row_size * rows as usize);
			for n in 0..rows as usize {
				packed.extend_from_slice(row(n));
			}
			std::borrow::Cow::Owned(packed)
		};
		planes.push((bytes, row_size as i32));
	}
	let raw: Vec<_> = planes
		.iter()
		.map(|(bytes, pitch)| (bytes.as_ref(), *pitch))
		.collect();
	let data = checked_planes(desc, width, height, &raw)?;
	let (primaries, trc, space, full) = super::frame_colorimetry(f.as_ptr(), force_range);
	let matrix = super::yuv_matrix_for(space, f.width(), f.height());
	let transform = crate::gpuinterop::decoded_transform(desc, matrix, full);
	let tokens = ctx
		.upload_planar_matrix_frame(desc, width, height, &data)
		.ok()?;
	match PlanarTexture::from_descriptor(
		ctx.clone(),
		desc,
		(width, height),
		&tokens,
		transform,
		(primaries, trc),
	) {
		Ok(planar) => Some(Texture::wrap_planar(planar)),
		Err(_) => {
			for token in tokens {
				ctx.destroy_texture(token);
			}
			None
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn descriptor_maps_only_direct_upload_formats() {
		for (format, expected) in [
			(
				Pixel::YUV420P,
				PlanarDescriptor::yuv_planar(Subsampling::Cs420, PlaneStorage::U8),
			),
			(
				Pixel::YUV422P,
				PlanarDescriptor::yuv_planar(Subsampling::Cs422, PlaneStorage::U8),
			),
			(
				Pixel::YUV444P,
				PlanarDescriptor::yuv_planar(Subsampling::Cs444, PlaneStorage::U8),
			),
			(
				Pixel::NV12,
				PlanarDescriptor::yuv_semi_planar(Subsampling::Cs420, PlaneStorage::U8),
			),
			(
				Pixel::P010LE,
				PlanarDescriptor::yuv_semi_planar(Subsampling::Cs420, PlaneStorage::U16),
			),
		] {
			assert_eq!(descriptor(format), Some(expected));
		}
	}

	#[test]
	fn descriptor_rejects_unhandled_formats() {
		for format in [
			Pixel::YUV420P16LE,
			Pixel::YUV422P12LE,
			Pixel::YUV444P10BE,
			Pixel::NV16,
			Pixel::RGBA,
		] {
			assert_eq!(descriptor(format), None);
		}
	}

	#[test]
	fn odd_420_accepts_padding_and_an_unpadded_final_row() {
		let descriptor = descriptor(Pixel::YUV420P).unwrap();
		let y = vec![0u8; 2 * 5 + 3];
		let u = vec![0u8; 2 * 4];
		let v = vec![0u8; 4 + 2];
		let checked = checked_planes(
			descriptor,
			3,
			3,
			&[(y.as_slice(), 5), (u.as_slice(), 4), (v.as_slice(), 4)],
		)
		.unwrap();

		assert_eq!(checked.len(), 3);
		assert_eq!(checked[0].stride, 5);
		assert_eq!(checked[1].stride, 4);
		assert_eq!(checked[2].stride, 4);
		assert_eq!(checked[0].data.as_ptr(), y.as_ptr());
		assert_eq!(checked[1].data.as_ptr(), u.as_ptr());
		assert_eq!(checked[2].data.as_ptr(), v.as_ptr());
	}

	#[test]
	fn odd_422_and_444_use_their_chroma_dimensions() {
		let y = [0u8; 9];
		let uv422 = [0u8; 6];
		let uv444 = [0u8; 9];
		let d422 = descriptor(Pixel::YUV422P).unwrap();
		let d444 = descriptor(Pixel::YUV444P).unwrap();

		assert!(checked_planes(
			d422,
			3,
			3,
			&[
				(y.as_slice(), 3),
				(uv422.as_slice(), 2),
				(uv422.as_slice(), 2)
			],
		)
		.is_some());
		assert!(checked_planes(
			d444,
			3,
			3,
			&[
				(y.as_slice(), 3),
				(uv444.as_slice(), 3),
				(uv444.as_slice(), 3)
			],
		)
		.is_some());
		assert!(checked_planes(
			d444,
			3,
			3,
			&[
				(y.as_slice(), 3),
				(uv422.as_slice(), 2),
				(uv422.as_slice(), 2)
			],
		)
		.is_none());
	}

	#[test]
	fn odd_nv12_counts_two_chroma_components() {
		let y = [0u8; 9];
		let uv = [0u8; 6 + 4];
		let checked = checked_planes(
			descriptor(Pixel::NV12).unwrap(),
			3,
			3,
			&[(y.as_slice(), 3), (uv.as_slice(), 6)],
		)
		.unwrap();
		assert_eq!(checked[0].stride, 3);
		assert_eq!(checked[1].stride, 6);

		let short_uv = [0u8; 9];
		assert!(checked_planes(
			descriptor(Pixel::NV12).unwrap(),
			3,
			3,
			&[(y.as_slice(), 3), (short_uv.as_slice(), 6)],
		)
		.is_none());
	}

	#[test]
	fn p010_rows_use_two_bytes_per_component() {
		let y = [0u8; 2 * 8 + 6];
		let uv = [0u8; 2 * 8];
		let checked = checked_planes(
			descriptor(Pixel::P010LE).unwrap(),
			3,
			3,
			&[(y.as_slice(), 8), (uv.as_slice(), 8)],
		)
		.unwrap();
		assert_eq!(checked[0].stride, 8);
		assert_eq!(checked[1].stride, 8);
		assert!(checked_planes(
			descriptor(Pixel::P010LE).unwrap(),
			3,
			3,
			&[(y.as_slice(), 3), (uv.as_slice(), 8)],
		)
		.is_none());
	}

	#[test]
	fn rejects_invalid_dimensions_counts_and_pitches() {
		let descriptor = descriptor(Pixel::YUV420P).unwrap();
		let y = [0u8; 9];
		let uv = [0u8; 4];
		let valid = [(y.as_slice(), 3), (uv.as_slice(), 2), (uv.as_slice(), 2)];

		for (width, height) in [(0, 1), (1, 0), (-1, 1), (1, -1)] {
			assert!(checked_planes(descriptor, width, height, &valid).is_none());
		}
		assert!(checked_planes(descriptor, 3, 3, &valid[..2]).is_none());
		let extra = [
			(y.as_slice(), 3),
			(uv.as_slice(), 2),
			(uv.as_slice(), 2),
			(uv.as_slice(), 2),
		];
		assert!(checked_planes(descriptor, 3, 3, &extra).is_none());

		for (plane, pitch) in [(0, 0), (1, -2), (2, 1)] {
			let mut invalid = valid;
			invalid[plane].1 = pitch;
			assert!(checked_planes(descriptor, 3, 3, &invalid).is_none());
		}
	}

	#[test]
	fn rejects_truncated_visible_rows_and_extreme_sizes() {
		let descriptor = descriptor(Pixel::YUV420P).unwrap();
		let y = [0u8; 9];
		let short_y = [0u8; 8];
		let uv = [0u8; 4];
		let short_uv = [0u8; 3];
		assert!(checked_planes(
			descriptor,
			3,
			3,
			&[
				(short_y.as_slice(), 3),
				(uv.as_slice(), 2),
				(uv.as_slice(), 2)
			],
		)
		.is_none());
		assert!(checked_planes(
			descriptor,
			3,
			3,
			&[
				(y.as_slice(), 3),
				(short_uv.as_slice(), 2),
				(uv.as_slice(), 2)
			],
		)
		.is_none());

		let empty: &[u8] = &[];
		let extreme = [(empty, i32::MAX); 3];
		assert!(checked_planes(descriptor, i32::MAX, i32::MAX, &extreme).is_none());
	}
}

/// A real FFmpeg frame with padded rows, odd dimensions and a scaled GPU
/// destination exercises the entire upload adapter, including its leases.
#[test]
fn software_yuv_to_float_on_gpu() {
	use quercus_core::backend::{gpu_transfer_counters, shared_gpu_or_skip};
	use std::sync::atomic::Ordering;
	if std::env::var_os("QUERCUS_GPU_TESTS").is_none() {
		return;
	}
	let _guard = crate::lock_tests();
	let Some(ctx) = shared_gpu_or_skip("software YUV upload") else {
		return;
	};
	for format in [
		Pixel::YUV420P,
		Pixel::YUV422P,
		Pixel::YUV444P,
		Pixel::NV12,
		Pixel::P010LE,
		Pixel::YUV420P10LE,
		Pixel::YUV422P10LE,
		Pixel::YUV444P10LE,
	] {
		let ten_bit = descriptor(format).unwrap().storage == PlaneStorage::U16;
		let mut video = ffmpeg_next::frame::Video::new(format, 11, 7);
		for i in 0..video.planes() {
			if ten_bit {
				for component in video.data_mut(i).chunks_exact_mut(2) {
					let code: u16 = if i == 0 { 1023 } else { 512 };
					let shift = if format == Pixel::P010LE { 6 } else { 0 };
					component.copy_from_slice(&(code << shift).to_le_bytes());
				}
			} else {
				video.data_mut(i).fill(if i == 0 { 235 } else { 128 });
			}
		}
		let raw = super::RefFrame::from_video(&video).unwrap();
		let before = gpu_transfer_counters();
		let sws = super::DECODE_SWSCALE_CALLS.load(Ordering::Relaxed);
		let range = if ten_bit {
			super::quercus_core_COLOR_RANGE_FULL
		} else {
			super::quercus_core_COLOR_RANGE_LIMITED
		};
		let texture = upload(&raw, range).unwrap();
		drop(raw);
		drop(video);
		let planar = texture.as_planar().unwrap();
		let tokens = planar.plane_tokens().to_vec();
		let dst = ctx.create_texture(5, 3).unwrap();
		assert!(ctx.is_working_texture(dst));
		ctx.run_planar_matrix_to_rgb(
			&tokens,
			dst,
			planar.descriptor,
			&planar.transform,
			(11, 7),
			(5, 3),
		)
		.unwrap();
		assert_eq!(
			gpu_transfer_counters(),
			(before.0 + tokens.len() as u64, before.1)
		);
		assert_eq!(super::DECODE_SWSCALE_CALLS.load(Ordering::Relaxed), sws);
		let image = ctx.download(dst).unwrap();
		ctx.destroy_texture(dst);
		drop(texture);
		assert!(tokens.iter().all(|id| !ctx.has_texture(*id)));
		assert_eq!(image.data.len(), 5 * 3 * 16);
		for bytes in image.data.chunks_exact(4) {
			let sample = f32::from_ne_bytes(bytes.try_into().unwrap());
			assert!((sample - 1.).abs() < 0.0001, "{format:?} {sample}");
		}
	}
}
