use super::*;
use crate::image::{BitDepth, Components};
use crate::render::VideoParams;

/// Skips when GL is unavailable (headless environment without a GPU);
/// returns a guard when available.
///
/// macOS real-CGL acceptance shares the same gate as the integration GL
/// tests: CI is headless and tests run in parallel, so by default only an
/// availability probe is done; set `QUERCUS_GPU_TESTS=1` to run real GL
/// cases (same convention as
/// `crates/quercus-ofx-plugin/tests/gl_render_test.rs`).
fn maybe_gl() -> Option<GlGuard> {
	#[cfg(target_os = "macos")]
	if std::env::var_os("QUERCUS_GPU_TESTS").is_none() {
		println!("SKIP: real GL bridge cases require QUERCUS_GPU_TESTS (local GPU acceptance; always skipped in CI)");
		return None;
	}
	match acquire() {
		Ok(g) => Some(g),
		Err(e) => {
			println!("SKIP: GL context unavailable: {e}");
			None
		}
	}
}

fn f32_params(w: i32, h: i32) -> VideoParams {
	let mut p = VideoParams::default();
	p.width = w;
	p.height = h;
	p.format = crate::render::PIXEL_FORMAT_F32;
	p
}

fn u8_params(w: i32, h: i32) -> VideoParams {
	let mut p = VideoParams::default();
	p.width = w;
	p.height = h;
	p.format = crate::render::PIXEL_FORMAT_U8;
	p
}

fn f32_samples(bytes: &[u8]) -> Vec<f32> {
	bytes
		.chunks_exact(4)
		.map(|c| f32::from_ne_bytes(c.try_into().unwrap()))
		.collect()
}

fn texture_roundtrip_f32(tex: i32, w: i32, h: i32, clear: Option<[f32; 4]>) -> Vec<f32> {
	let fbo = create_fbo(tex, w, h).expect("depth texture FBO should be complete");
	bind_fbo(fbo);
	if let Some([r, g, b, a]) = clear {
		gl_clear_color(r, g, b, a);
		gl_clear();
	}
	let img = read_pixels_to_image(w, h, &f32_params(w, h)).expect("F32 readback should succeed");
	delete_fbo(fbo);
	f32_samples(&img.data.as_slice()[..w as usize * h as usize * 16])
}

/// Real GL context evidence: a non-empty version string is available after
/// acquire.
#[test]
fn gl_context_is_real() {
	let Some(_g) = maybe_gl() else {
		return;
	};
	let v = gl_version_string();
	assert!(v.is_some(), "real CGL context should return GL_VERSION");
	let v = v.unwrap();
	// On macOS, Apple's OpenGL implementation is built on top of Metal;
	// GL_VERSION looks like "4.1 Metal - 90.5" (headless or not) — only assert non-empty.
	assert!(
		!v.trim().is_empty(),
		"GL_VERSION should be non-empty, got {v:?}"
	);
	assert!(
		gl_available(),
		"gl_available should be true once the context is available"
	);
}

/// Context singleton and cross-thread current serialization: two threads
/// acquiring in turns both get a real context (no crash, same version).
#[test]
fn gl_context_thread_serialized() {
	let mut handles = Vec::new();
	for _ in 0..4 {
		handles.push(std::thread::spawn(|| {
			let Some(_g) = maybe_gl() else {
				return;
			};
			let v = gl_version_string().unwrap_or_default();
			assert!(!v.is_empty());
		}));
	}
	for h in handles {
		h.join().unwrap();
	}
}

/// Output texture + FBO + clear + readback round-trip (F32 target): clear
/// to a known color → read back with glReadPixels, assert pixel by pixel.
#[test]
fn fbo_clear_readback_f32() {
	let Some(_g) = maybe_gl() else {
		return;
	};
	let (w, h) = (4i32, 2i32);
	let params = f32_params(w, h);
	let tex = create_output_texture(w, h, &params).expect("output texture creation should succeed");
	assert!(
		tex > 0,
		"GL texture name must be a real non-zero GL name, got {tex}"
	);
	let fbo = create_fbo(tex, w, h).expect("FBO should be complete");
	bind_fbo(fbo);
	set_viewport(w, h);
	gl_clear_color(0.1, 0.2, 0.3, 1.0);
	gl_clear();
	let img = read_pixels_to_image(w, h, &params).expect("readback should succeed");
	delete_fbo(fbo);
	delete_gl_texture(tex);
	assert_eq!(img.components(), Components::Rgba);
	assert_eq!(img.depth(), BitDepth::Float);
	assert_eq!(img.bounds().x2, w as f64);
	assert_eq!(img.bounds().y2, h as f64);
	let px = &img.data.as_slice()[0..16];
	let px_f: Vec<f32> = px
		.chunks_exact(4)
		.map(|c| f32::from_ne_bytes(c.try_into().unwrap()))
		.collect();
	assert!((px_f[0] - 0.1).abs() < 1e-6, "R={}", px_f[0]);
	assert!((px_f[1] - 0.2).abs() < 1e-6, "G={}", px_f[1]);
	assert!((px_f[2] - 0.3).abs() < 1e-6, "B={}", px_f[2]);
	assert!((px_f[3] - 1.0).abs() < 1e-6, "A={}", px_f[3]);
	// The whole frame has the same color (clear covers the entire FBO).
	let all: Vec<f32> = img.data.as_slice()[..]
		.chunks_exact(4)
		.map(|c| f32::from_ne_bytes(c.try_into().unwrap()))
		.collect();
	assert!(
		all.chunks(4).all(|px| (px[0] - 0.1).abs() < 1e-6),
		"whole frame should be the clear color"
	);
}

/// U8 target: clear → GL_RGBA8 storage → read back and normalize to F32
/// (within tolerance).
#[test]
fn fbo_clear_readback_u8() {
	let Some(_g) = maybe_gl() else {
		return;
	};
	let (w, h) = (3i32, 3i32);
	let params = u8_params(w, h);
	let tex =
		create_output_texture(w, h, &params).expect("U8 output texture creation should succeed");
	let fbo = create_fbo(tex, w, h).expect("FBO should be complete");
	bind_fbo(fbo);
	set_viewport(w, h);
	gl_clear_color(0.5, 0.25, 0.0, 1.0);
	gl_clear();
	let img = read_pixels_to_image(w, h, &params).expect("U8 readback should succeed");
	delete_fbo(fbo);
	delete_gl_texture(tex);
	let px_f: Vec<f32> = img.data.as_slice()[0..16]
		.chunks_exact(4)
		.map(|c| f32::from_ne_bytes(c.try_into().unwrap()))
		.collect();
	// 0.5*255=127.5→128 (rounded), 128/255≈0.50196; 0.25→64→0.25098.
	assert!((px_f[0] - 0.502).abs() < 0.01, "R={}", px_f[0]);
	assert!((px_f[1] - 0.251).abs() < 0.01, "G={}", px_f[1]);
	assert!(px_f[2].abs() < 0.01, "B={}", px_f[2]);
	assert!((px_f[3] - 1.0).abs() < 0.01, "A={}", px_f[3]);
}

/// Input texture upload: create an RGBA32F texture + upload known pixels,
/// read the texture content back (via FBO attachment + glReadPixels) and
/// compare with the source pixels.
#[test]
fn input_texture_upload_roundtrip() {
	let Some(_g) = maybe_gl() else {
		return;
	};
	let (w, h) = (2i32, 2i32);
	let mut px = Vec::new();
	for i in 0..(w * h) as usize {
		for c in 0..4 {
			px.extend_from_slice(&((i * 4 + c) as f32 * 0.1).to_ne_bytes());
		}
	}
	let tex = create_input_texture(w, h, &px).expect("input texture creation should succeed");
	let params = f32_params(w, h);
	let fbo = create_fbo(tex, w, h).expect("FBO should be complete");
	bind_fbo(fbo);
	let img = read_pixels_to_image(w, h, &params).expect("readback should succeed");
	delete_fbo(fbo);
	delete_gl_texture(tex);
	let got: Vec<f32> = img.data.as_slice()[0..w as usize * h as usize * 16]
		.chunks_exact(4)
		.map(|c| f32::from_ne_bytes(c.try_into().unwrap()))
		.collect();
	let want: Vec<f32> = px
		.chunks_exact(4)
		.map(|c| f32::from_ne_bytes(c.try_into().unwrap()))
		.collect();
	// Source is a per-pixel distinct sequence: after read_pixels_to_image flips
	// vertically (GL bottom-left → frame top-left), image row r = source row (h-1-r).
	let stride = w as usize * 4;
	for (i, g) in got.iter().enumerate() {
		let row = i / stride;
		let inv_row = h as usize - 1 - row;
		let expected = want[inv_row * stride + i % stride];
		assert!(
			(g - expected).abs() < 1e-6,
			"pixel {i}: got {g} want {expected}"
		);
	}
}

/// Every negotiated depth gets its true sized GL storage. F32 upload and F32
/// readback exercise GL's conversion, including normalized clamping and the
/// existing vertical flip, through real offscreen FBOs.
#[test]
fn depth_storage_internal_format_and_f32_roundtrip() {
	let Some(_g) = maybe_gl() else {
		return;
	};
	let (w, h) = (2, 2);
	let source: [f32; 16] = [
		0.0, 0.25, 0.5, 1.0, -0.25, 1.25, 0.125, 0.75, 0.33333334, 0.6666667, 0.0001,
		0.0, 1.0, 0.5, 0.25, 1.0,
	];
	let pixels: Vec<u8> = source.iter().flat_map(|v| v.to_ne_bytes()).collect();
	let clear: [f32; 4] = [0.1, 0.25, 0.75, 0.5];
	let cases = [
		(BitDepth::Float, 0x8814, 1e-6, false),
		(BitDepth::Half, 0x881A, 5e-4, false),
		(BitDepth::Short, 0x805B, 2e-5, true),
		(BitDepth::Byte, 0x8058, 4e-3, true),
	];

	for (depth, internal, tolerance, normalized) in cases {
		let output = create_output_texture_depth(w, h, depth)
			.unwrap_or_else(|e| panic!("{depth:?} output creation failed: {e}"));
		assert_eq!(
			texture_internal_format(output).expect("query output internal format"),
			internal,
			"{depth:?} output storage"
		);
		let got = texture_roundtrip_f32(output, w, h, Some(clear));
		delete_gl_texture(output);
		for (i, value) in got.iter().enumerate() {
			let expected = if normalized {
				clear[i % 4].clamp(0.0, 1.0)
			} else {
				clear[i % 4]
			};
			assert!(
				(value - expected).abs() <= tolerance,
				"{depth:?} output sample {i}: got {value} want {expected}"
			);
		}

		let input = upload_input_texture_depth(w, h, &pixels, depth)
			.unwrap_or_else(|e| panic!("{depth:?} input upload failed: {e}"));
		assert_eq!(
			texture_internal_format(input).expect("query input internal format"),
			internal,
			"{depth:?} input storage"
		);
		let got = texture_roundtrip_f32(input, w, h, None);
		delete_gl_texture(input);
		let stride = w as usize * 4;
		for (i, value) in got.iter().enumerate() {
			let row = i / stride;
			let source_row = h as usize - 1 - row;
			let mut expected = source[source_row * stride + i % stride];
			if normalized {
				expected = expected.clamp(0.0, 1.0);
			}
			assert!(
				(value - expected).abs() <= tolerance,
				"{depth:?} input sample {i}: got {value} want {expected}"
			);
		}
	}
}

/// Linux real-GPU zero-copy: an `OPAQUE_FD` exported by wgpu/Vulkan is
/// imported by GL as the same GPU memory, and the Vulkan/wgpu side can
/// still use it after the plugin writes the GL texture.
///
/// This case only verifies import/render/readback; the readback is a test
/// assertion, not part of the production path.
#[cfg(target_os = "linux")]
#[test]
fn import_opaque_fd_texture_roundtrip() {
	if std::env::var_os("QUERCUS_GPU_TESTS").is_none() {
		println!("SKIP: zero-copy GL cases require QUERCUS_GPU_TESTS");
		return;
	}
	let Some(ctx) = quercus_core::backend::gpu_or_skip("GL opaque-fd import") else {
		return;
	};
	if !ctx.supports_gl_zerocopy() {
		println!("SKIP: context does not support Vulkan OPAQUE_FD export");
		return;
	}
	let _g = match acquire() {
		Ok(g) => g,
		Err(e) => {
			println!("SKIP: GL context unavailable: {e}");
			return;
		}
	};
	let w = 32;
	let h = 32;
	let token = ctx.create_texture(w, h).expect("exportable texture");
	ctx.clear_texture(token).expect("clear output");
	ctx.wait_idle();
	let export = ctx.export_gl_memory(token).expect("opaque fd export");
	let params = f32_params(w, h);
	let gl = import_memory_texture(&export, w, h, &params).expect("GL import");
	let fbo = create_fbo(gl.name, w, h).expect("FBO");
	bind_fbo(fbo);
	set_viewport(w, h);
	gl_clear_color(0.25, 0.5, 0.75, 1.0);
	gl_clear();
	gl_finish();
	let img = read_pixels_to_image(w, h, &params).expect("readback");
	let px: Vec<f32> = img.data.as_slice()[0..16]
		.chunks_exact(4)
		.map(|c| f32::from_ne_bytes(c.try_into().unwrap()))
		.collect();
	assert!((px[0] - 0.25).abs() < 1e-3, "R={}", px[0]);
	assert!((px[1] - 0.5).abs() < 1e-3, "G={}", px[1]);
	assert!((px[2] - 0.75).abs() < 1e-3, "B={}", px[2]);
	assert!((px[3] - 1.0).abs() < 1e-3, "A={}", px[3]);
	delete_fbo(fbo);
	delete_memory_texture(&gl);
	// Cross-API visibility: the plugin's GL writes must be visible to
	// wgpu/Vulkan through the same allocation.
	ctx.wait_idle();
	let frame = ctx.download(token).expect("vulkan download");
	let vk_px: Vec<f32> = frame.data[0..16]
		.chunks_exact(4)
		.map(|c| f32::from_le_bytes(c.try_into().unwrap()))
		.collect();
	assert!((vk_px[0] - 0.25).abs() < 1e-3, "Vulkan R={}", vk_px[0]);
	assert!((vk_px[1] - 0.5).abs() < 1e-3, "Vulkan G={}", vk_px[1]);
	assert!((vk_px[2] - 0.75).abs() < 1e-3, "Vulkan B={}", vk_px[2]);
	ctx.destroy_texture(token);
}

/// The reverse direction: pixels uploaded by wgpu are visible in GL
/// through the same `OPAQUE_FD`.
#[cfg(target_os = "linux")]
#[test]
fn import_opaque_fd_reads_wgpu_content() {
	if std::env::var_os("QUERCUS_GPU_TESTS").is_none() {
		println!("SKIP: zero-copy GL cases require QUERCUS_GPU_TESTS");
		return;
	}
	let Some(ctx) = quercus_core::backend::gpu_or_skip("GL opaque-fd read") else {
		return;
	};
	if !ctx.supports_gl_zerocopy() {
		println!("SKIP: context does not support Vulkan OPAQUE_FD export");
		return;
	}
	let _g = match acquire() {
		Ok(g) => g,
		Err(e) => {
			println!("SKIP: GL context unavailable: {e}");
			return;
		}
	};
	let (w, h) = (16, 16);
	let token = ctx.create_texture(w, h).expect("texture");
	let mut frame = crate::render::Frame::new();
	frame.set_video_params(f32_params(w, h));
	assert!(frame.allocate());
	for px in frame.data.chunks_exact_mut(16) {
		px[0..4].copy_from_slice(&0.2f32.to_le_bytes());
		px[4..8].copy_from_slice(&0.4f32.to_le_bytes());
		px[8..12].copy_from_slice(&0.6f32.to_le_bytes());
		px[12..16].copy_from_slice(&1.0f32.to_le_bytes());
	}
	ctx.upload(token, &frame).expect("upload");
	ctx.wait_idle();
	let export = ctx.export_gl_memory(token).expect("export");
	let params = f32_params(w, h);
	let gl = import_memory_texture(&export, w, h, &params).expect("GL import");
	let fbo = create_fbo(gl.name, w, h).expect("FBO");
	bind_fbo(fbo);
	gl_memory_barrier();
	gl_finish();
	let img = read_pixels_to_image(w, h, &params).expect("readback");
	let px: Vec<f32> = img.data.as_slice()[0..16]
		.chunks_exact(4)
		.map(|c| f32::from_ne_bytes(c.try_into().unwrap()))
		.collect();
	assert!((px[0] - 0.2).abs() < 1e-4, "R={}", px[0]);
	assert!((px[1] - 0.4).abs() < 1e-4, "G={}", px[1]);
	assert!((px[2] - 0.6).abs() < 1e-4, "B={}", px[2]);
	delete_fbo(fbo);
	delete_memory_texture(&gl);
	ctx.destroy_texture(token);
}

/// Re-entrant acquire on the same thread: acquiring again while an outer
/// guard is held does not deadlock and GL calls still work; after the
/// nested guard drops the context stays current (the outer one is still
/// valid), and after the outer drop current is cleared. Simulates the
/// interact draw "one acquire covering FBO setup → plugin drawing →
/// readback" scenario.
#[test]
fn acquire_is_reentrant_on_same_thread() {
	let Some(_outer) = maybe_gl() else {
		return;
	};
	// Nested acquire (the interact::draw internal path).
	let inner = acquire().expect("nested acquire should succeed (same-thread re-entry)");
	let v1 = gl_version_string();
	assert!(
		v1.is_some(),
		"GL should stay current while a nested guard is held"
	);
	drop(inner);
	// Outer guard still held: GL is still current.
	let v2 = gl_version_string();
	assert!(
		v2.is_some(),
		"GL should stay current after the nested guard drops"
	);
	// Nest one more level (depth 2) to check the depth counter is not confused.
	{
		let inner2 = acquire().expect("second nested acquire should succeed");
		assert!(gl_version_string().is_some());
		drop(inner2);
	}
}

#[test]
fn tight_transfers_guard_pixel_buffers_and_restore_foreign_state() {
	use std::cell::Cell;
	for pack in [true, false] {
		let base = if pack { 0x0d00 } else { 0x0cf0 };
		let old = [1, 1, 517, 5, 7, 8];
		let values = old.map(Cell::new);
		let buffer = Cell::new(87u32);
		{
			let _guard = tight_pixels(pack, |key, out| {
				*out = if key == if pack { 0x88ed } else { 0x88ef } {
					buffer.get() as i32
				} else { values[(key-base) as usize].get() };
			}, |key, v| values[(key-base) as usize].set(v), |target, id| {
				assert_eq!(target, if pack {0x88eb} else {0x88ec});
				buffer.set(id);
			});
			assert_eq!(buffer.get(), 0);
			assert_eq!(values.each_ref().map(Cell::get), [0,0,0,0,0,1]);
		}
		assert_eq!(buffer.get(), 87);
		assert_eq!(values.each_ref().map(Cell::get), old);
	}
}
