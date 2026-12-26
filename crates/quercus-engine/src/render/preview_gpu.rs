use quercus_core::PixelFormat;
use quercus_core::backend::{GpuContext, PACK_TRANSFER_PQ, PACK_TRANSFER_SRGB, PackParams};
use quercus_core::colormath::{
	PRIMARIES_AP1, PRIMARIES_BT2020, PRIMARIES_SRGB, WorkingColorSpace, rgb_to_rgb_matrix,
};
use quercus_core::texture::Texture;
use quercus_render::eval::PREVIEW_WHITE;

/// Final display boundary only. Never cache the encoded output as a graph
/// image. On failure the caller retains the original linear RGBA32F texture.
pub(crate) fn display_texture(
	src: &Texture,
	working: WorkingColorSpace,
	pq: bool,
) -> Option<Texture> {
	if working != WorkingColorSpace::AcesCg {
		return None;
	}
	let Texture::Gpu {
		token,
		ctx,
		width,
		height,
		format,
		timestamp,
		..
	} = src
	else {
		return None;
	};
	if *format != PixelFormat::F32 {
		return None;
	}
	let gpu = ctx
		.as_any()
		.and_then(|any| any.downcast_ref::<GpuContext>())?;
	// The texture wrapper may report F32 for a presentation-only F16
	// texture that is expanded during readback. Check actual storage too.
	if !gpu.is_working_texture(*token) {
		return None;
	}
	let dst = gpu.create_texture(*width, *height).ok()?;
	let output = Texture::gpu(ctx.clone(), dst, *width, *height, PixelFormat::F32)
		.with_timestamp(*timestamp);
	let (primaries, transfer) = if pq {
		(PRIMARIES_BT2020, PACK_TRANSFER_PQ)
	} else {
		(PRIMARIES_SRGB, PACK_TRANSFER_SRGB)
	};
	let mut matrix = rgb_to_rgb_matrix(PRIMARIES_AP1, primaries);
	if pq {
		for row in &mut matrix {
			for coefficient in row {
				*coefficient *= PREVIEW_WHITE;
			}
		}
	}
	gpu.pack_preview(*token, dst, &PackParams { matrix, transfer })
		.ok()?;
	Some(output)
}

#[cfg(test)]
mod tests {
	use super::*;
	use quercus_core::backend::{gpu_or_skip, gpu_transfer_counters};
	use quercus_core::colormath::{OutputColorSpec, working_to_display_target};
	use quercus_core::frame::VideoParamsPod;
	use quercus_core::texture::Frame;
	use std::sync::{Arc, Mutex};

	static GPU_COUNTER_LOCK: Mutex<()> = Mutex::new(());
	const TOLERANCE: f32 = 1e-4;

	fn gpu_token(texture: &Texture) -> u64 {
		let Texture::Gpu { token, .. } = texture else {
			panic!("expected a GPU texture")
		};
		*token
	}

	fn upload(ctx: &Arc<GpuContext>, width: i32, height: i32, pixels: &[[f32; 4]]) -> Texture {
		assert_eq!(pixels.len(), (width * height) as usize);
		let token = ctx.create_texture(width, height).unwrap();
		let mut frame = Frame::new();
		frame.set_video_params(VideoParamsPod {
			width,
			height,
			..Default::default()
		});
		assert!(frame.allocate());
		for (dst, src) in frame.data.chunks_exact_mut(16).zip(pixels) {
			for (channel, value) in dst.chunks_exact_mut(4).zip(src) {
				channel.copy_from_slice(&value.to_le_bytes());
			}
		}
		ctx.upload(token, &frame).unwrap();
		Texture::gpu(ctx.clone(), token, width, height, PixelFormat::F32)
	}

	fn assert_display_matches_cpu(
		ctx: &Arc<GpuContext>,
		src: &Texture,
		pixels: &[[f32; 4]],
		pq: bool,
	) {
		let before = gpu_transfer_counters();
		let output = display_texture(src, WorkingColorSpace::AcesCg, pq).unwrap();
		let src_token = gpu_token(src);
		let dst_token = gpu_token(&output);
		assert_ne!(src_token, dst_token, "display output is a separate texture");
		assert_eq!(output.size(), src.size());
		assert_eq!(output.format(), PixelFormat::F32);
		assert!(ctx.has_texture(src_token));
		assert!(ctx.has_texture(dst_token));
		assert_eq!(ctx.texture_format(dst_token), ctx.texture_format(src_token));
		assert_eq!(
			gpu_transfer_counters(),
			before,
			"display transform has no intermediate CPU transfer"
		);

		let mut expected: Vec<f32> = pixels.iter().flatten().copied().collect();
		let spec = if pq {
			for pixel in expected.chunks_exact_mut(4) {
				for channel in &mut pixel[..3] {
					*channel *= PREVIEW_WHITE;
				}
			}
			OutputColorSpec::from_settings("bt2020", "pq")
		} else {
			OutputColorSpec::from_settings("srgb", "srgb")
		};
		working_to_display_target(&mut expected, WorkingColorSpace::AcesCg, spec);
		let frame = output.to_frame().unwrap();
		let actual: Vec<f32> = frame
			.data
			.chunks_exact(4)
			.map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
			.collect();
		// Exercise both tight and padded row pitches, slot reuse, and failure
		// before writing any part of the caller's buffer.
		let mut out = vec![std::mem::MaybeUninit::new(-42.0f32); actual.len() + 1];
		let size = output.size();
		assert!(ctx.read_display_f32(dst_token, size, &mut out).is_err());
		let (pixels_out, sentinel) = out.split_at_mut(actual.len());
		assert!(
			ctx.read_display_f32(dst_token, (size.0 + 1, size.1), pixels_out)
				.is_err()
		);
		for _ in 0..2 {
			ctx.read_display_f32(dst_token, size, pixels_out).unwrap();
			for (value, reference) in pixels_out.iter().zip(&actual) {
				// SAFETY: all entries were initialized before the call.
				assert_eq!(unsafe { value.assume_init() }, *reference);
			}
		}
		if !pq {
			let mut bgra = vec![std::mem::MaybeUninit::new(0u8); actual.len()];
			ctx.read_display_bgra8(dst_token, size, &mut bgra).unwrap();
			for (packed, rgba) in bgra.chunks_exact(4).zip(actual.chunks_exact(4)) {
				for (byte, value) in packed.iter().zip([rgba[2], rgba[1], rgba[0], 1.0]) {
					let expected = (value.clamp(0., 1.) * 255.).round() as u8;
					// SAFETY: initialized above and the readback succeeded.
					assert!(unsafe { byte.assume_init() }.abs_diff(expected) <= 1);
				}
			}
		}
		// SAFETY: initialized sentry lies outside the destination slice.
		assert_eq!(unsafe { sentinel[0].assume_init() }, -42.0);
		assert_eq!(actual.len(), expected.len());
		for (index, (got, want)) in actual.iter().zip(&expected).enumerate() {
			assert!(
				(got - want).abs() <= TOLERANCE,
				"pq={pq} sample {index}: got {got}, expected {want}"
			);
		}

		drop(output);
		assert!(
			!ctx.has_texture(dst_token),
			"output lease releases its token"
		);
		assert!(
			ctx.has_texture(src_token),
			"output drop preserves the source"
		);
	}

	#[test]
	fn cpu_input_returns_none() {
		let mut frame = Frame::new();
		frame.set_video_params(VideoParamsPod {
			width: 1,
			height: 1,
			..Default::default()
		});
		assert!(frame.allocate());
		let src = Texture::wrap_frame(frame);
		assert!(display_texture(&src, WorkingColorSpace::AcesCg, false).is_none());
	}

	#[test]
	fn legacy_gpu_returns_none_and_preserves_source() {
		let _guard = GPU_COUNTER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
		let Some(ctx) = gpu_or_skip("preview GPU legacy rejection") else {
			return;
		};
		let src = upload(&ctx, 1, 1, &[[0.2, 0.4, 0.6, 0.5]]);
		let token = gpu_token(&src);
		let before = gpu_transfer_counters();
		assert!(display_texture(&src, WorkingColorSpace::SrgbLegacy, false).is_none());
		assert!(display_texture(&src, WorkingColorSpace::SrgbLegacy, true).is_none());
		assert_eq!(gpu_transfer_counters(), before);
		assert!(ctx.has_texture(token));
	}

	#[test]
	fn srgb_and_pq_match_cpu_with_alpha_and_no_intermediate_readback() {
		let _guard = GPU_COUNTER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
		let Some(ctx) = gpu_or_skip("preview GPU display transform") else {
			return;
		};
		let row = [
			[0.0, 0.0, 0.0, 0.0],
			[0.001, 0.0031308, 0.02, 0.25],
			[-0.2, 0.1, 1.4, 0.5],
			[1.0, 1.0, 1.0, 1.0],
			[0.18, -0.05, 0.75, 1.2],
		];
		let mut pixels = Vec::new();
		for row_index in 0..3 {
			let gain = 1.0 + row_index as f32 * 0.25;
			for pixel in row {
				pixels.push([pixel[0] * gain, pixel[1] * gain, pixel[2] * gain, pixel[3]]);
			}
		}
		pixels[0] = [0.50012, 0.50023, 0.50017, -0.25];
		let src = upload(&ctx, 5, 3, &pixels);
		assert_display_matches_cpu(&ctx, &src, &pixels, false);
		assert_display_matches_cpu(&ctx, &src, &pixels, true);
		let tight = vec![[0.4, 0.5, 0.6, 1.0]; 32];
		let src = upload(&ctx, 16, 2, &tight);
		assert_display_matches_cpu(&ctx, &src, &tight, false);
	}
}
