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

//! GL render bridge end-to-end: a real CGL offscreen context + output
//! texture/FBO + readback.
//!
//! Flow (plan B, see the [`quercus_ofx_plugin::gl_bridge`] module docs): scan
//! the GL variant of the minimal test plugin (org.quercus.test-plugin.gl,
//! declaring OpenGLRenderSupported="true" + F32) -> build a RenderJob with the
//! GL backend renderer (a fake `GpuContextLike`, kind=Gl) -> `render_frame`'s
//! use_opengl decision hits -> the bridge creates a CGL context + output GL
//! texture + FBO -> the plugin's render takes the GL path (attach/detach,
//! clipLoadTexture gets the real texture name, glClear clears to a known
//! color) -> the host packs the frame after a glReadPixels readback.
//!
//! The assertions are the evidence of "real GL rendering":
//! 1. the output pixels equal the plugin's GL clear color (0.1, 0.2, 0.3, 1.0)
//!    (the CPU path always fills 0.5, so the two are distinguishable);
//! 2. the gl-source-index / gl-output-index that the plugin reports through
//!    message are both non-zero real GL texture names (the CPU stub is always
//!    0);
//! 3. the gl-attached / gl-detached actions occur (attach/detach pairing).
//!
//! Gates: macOS (the Linux/Windows GL bridge is a stub) + `QUERCUS_GPU_TESTS`
//! (the GL acceptance convention; CI always skips).

use quercus_core::color;
use quercus_ofx_plugin::gl_bridge;
use quercus_ofx_plugin::node_factory;
use quercus_ofx_plugin::render_driver;
use quercus_ofx_plugin::suites;
use quercus_render::error;
use quercus_render::eval;
use std::fs;
use std::ptr;
mod common;

use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::Arc;

use quercus_core::backend::{BackendKind, GpuContextLike};
use quercus_core::texture::Frame;
use quercus_core::{PixelFormat, Rational};
use quercus_ofx_plugin::host::Host;
use quercus_ofx_plugin::render::{Renderer, Texture};

const GL_PLUGIN_ID: &str = "org.quercus.test-plugin.gl";

/// GL backend renderer (a fake `GpuContextLike`; it only declares kind=Gl so the
/// use_opengl decision hits. The GL path does not use its upload/download/blit —
/// the output is a CPU frame and rendering happens in the CGL context the bridge
/// builds itself).
struct FakeGlRenderer;

impl GpuContextLike for FakeGlRenderer {
	fn kind(&self) -> BackendKind {
		BackendKind::Gl
	}
	fn destroy_texture(&self, _token: u64) {}
	fn upload(&self, _token: u64, _frame: &Frame) -> error::Result<()> {
		Ok(())
	}
	fn download(&self, _token: u64) -> error::Result<Frame> {
		Ok(Frame::new())
	}
	fn blit(
		&self,
		_src: u64,
		_dst: u64,
		_processor: Option<&color::ColorProcessor>,
	) -> error::Result<()> {
		Ok(())
	}
}

/// Capture plugin messages (the gl-test message stream).
unsafe extern "C" fn capture_msg(
	type_: *const c_char,
	message: *const c_char,
	userdata: *mut c_void,
) -> c_int {
	let v = unsafe { &mut *(userdata as *mut Vec<(String, String)>) };
	v.push((
		unsafe { CStr::from_ptr(type_) }
			.to_string_lossy()
			.into_owned(),
		unsafe { CStr::from_ptr(message) }
			.to_string_lossy()
			.into_owned(),
	));
	1
}

fn first_pixel(texture: &Texture) -> [f32; 4] {
	let Texture::Cpu(frame) = texture else {
		panic!("expected a CPU frame");
	};
	let mut out = [0f32; 4];
	for i in 0..4 {
		out[i] = f32::from_le_bytes(frame.data[i * 4..i * 4 + 4].try_into().unwrap());
	}
	out
}

/// Scan + register (idempotent; returns false when the host is unavailable =
/// skip).
fn scan_and_register() -> bool {
	let Some(dir) = common::test_plugin_scan_dir() else {
		common::skip("minimal test plugin not built");
		return false;
	};
	if Host::global().cache.scan_path(&dir).is_err() {
		common::skip("test plugin scan failed");
		return false;
	}
	node_factory::register_plugin_nodes();
	true
}

/// GL end-to-end: the plugin's GL variant really takes the GL path and outputs a
/// known color.
#[test]
fn gl_plugin_renders_through_real_gl_path() {
	common::with_host(|| {
		// The Windows WGL bridge is now a real implementation too; machines without
		// GL skip at gl_available() below.
		if !common::gpu_available() {
			common::skip(
				"GL tests require QUERCUS_GPU_TESTS (local GPU acceptance; always skipped in CI)",
			);
			return;
		}
		if !gl_bridge::gl_available() {
			common::skip("no usable GL context on this machine");
			return;
		}
		if !scan_and_register() {
			return;
		}

		let mut captured: Vec<(String, String)> = Vec::new();
		suites::message::set_handler(Some(capture_msg), &mut captured as *mut _ as *mut c_void);

		let inst = Host::global()
			.create_instance(GL_PLUGIN_ID, None)
			.expect("GL variant instance should be creatable");
		let reg = node_factory::register_instance(inst.clone());

		let dst = eval::generate_frame(Rational::new(0, 1), (4, 4), PixelFormat::F32).unwrap();
		let src = eval::generate_frame(Rational::new(0, 1), (4, 4), PixelFormat::F32).unwrap();
		let renderer: Renderer = Arc::new(FakeGlRenderer);
		let job = render_driver::RenderJob {
			project: quercus_render::eval::ProjectMetadata::default(),
			time: 0.0,
			dst: Texture::wrap_frame(dst),
			src: Some(Texture::wrap_frame(src)),
			effect_input_id: Some("Source".into()),
			inputs: Vec::new(),
			temporal_inputs: Vec::new(),

			values: Vec::new(),
			metadata: Default::default(),
			animations: Vec::new(),
			renderer: Some(renderer),
			clear_destination: false,
			interactive: false,
		};
		let (out, _rois) =
			render_driver::render_frame(&inst.value, &job).expect("GL render_frame should succeed");

		// Restrict the fixture to one GL depth at a time. Target and
		// source stay F32 outside the plugin, including on a byte-only pass.
		for (name, tolerance) in [
			("OfxBitDepthHalf", 0.0003),
			("OfxBitDepthShort", 0.00002),
			("OfxBitDepthByte", 0.002),
			("OfxBitDepthFloat", 0.00001),
		] {
			inst.value.plugin.descriptor.props.set_one(
				"OfxOpenGLPropPixelDepth",
				quercus_ofx_plugin::property::Value::String(std::ffi::CString::new(name).unwrap()),
			);
			let (frame, _) = render_driver::render_frame(&inst.value, &job).unwrap();
			assert_eq!(frame.format(), PixelFormat::F32);
			for (got, expected) in first_pixel(&frame).into_iter().zip([0.1, 0.2, 0.3, 1.0]) {
				assert!((got - expected).abs() < tolerance, "{name}: {got} vs {expected}");
			}
		}

		node_factory::unregister_instance(reg);
		suites::message::set_handler(None, ptr::null_mut());
		Host::global().shutdown();

		// 1. Output pixels = plugin GL clear colour (CPU path is always 0.5, so distinguishable).
		let px = first_pixel(&out);
		for (i, v) in [0.1, 0.2, 0.3, 1.0].iter().enumerate() {
			assert!(
				(px[i] - v).abs() < 1e-4,
				"GL read-back pixel[{i}] = {}, expected {v} (is the GL path active?)",
				px[i]
			);
		}

		// 2. Real GL texture name (non-zero) + 3. attach/detach pairing.
		let msg: Vec<&str> = captured.iter().map(|(_, m)| m.as_str()).collect();
		for need in [
			"gl-attached",
			"gl-detached",
			"gl-source-index=",
			"gl-output-index=",
		] {
			assert!(
				msg.iter().any(|m| m.contains(need)),
				"should have captured {need}, got {msg:?}"
			);
		}
		for m in msg.iter().filter(|m| m.contains("gl-source-index=")) {
			let v: i32 = m.rsplit('=').next().unwrap().parse().unwrap();
			assert!(
				v > 0,
				"input clip's OpenGLTextureIndex should be a real non-zero GL name, got {v}"
			);
		}
		for m in msg.iter().filter(|m| m.contains("gl-output-index=")) {
			let v: i32 = m.rsplit('=').next().unwrap().parse().unwrap();
			assert!(
				v > 0,
				"output clip's OpenGLTextureIndex should be a real non-zero GL name, got {v}"
			);
		}
	});
}

/// Linux/Windows real-GPU zero copy: a real wgpu/Vulkan context + GPU
/// input/output; after the plugin's GL render the output is still the same GPU
/// token, and there is no download / glReadPixels during rendering.
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[test]
fn gl_plugin_renders_zero_copy() {
	common::with_host(|| {
		if !common::gpu_available() {
			common::skip("zero-copy GL tests require QUERCUS_GPU_TESTS");
			return;
		}
		let Some(ctx) = quercus_core::backend::gpu_or_skip("OFX zero-copy") else {
			return;
		};
		if !ctx.supports_gl_zerocopy() {
			common::skip("current Vulkan context does not support OPAQUE_FD export");
			return;
		}
		if !gl_bridge::gl_available() {
			common::skip("no usable EGL/GL context on this machine");
			return;
		}
		if !scan_and_register() {
			return;
		}

		let inst = Host::global()
			.create_instance(GL_PLUGIN_ID, None)
			.expect("GL variant instance should be creatable");
		let reg = node_factory::register_instance(inst.clone());

		let (w, h) = (64, 64);
		let src_token = ctx.create_texture(w, h).expect("src texture");
		let mut src_frame = eval::generate_frame(Rational::new(0, 1), (w, h), PixelFormat::F32)
			.expect("source frame");
		for px in src_frame.data.chunks_exact_mut(16) {
			px[0..4].copy_from_slice(&0.05f32.to_le_bytes());
			px[4..8].copy_from_slice(&0.10f32.to_le_bytes());
			px[8..12].copy_from_slice(&0.15f32.to_le_bytes());
			px[12..16].copy_from_slice(&1.0f32.to_le_bytes());
		}
		ctx.upload(src_token, &src_frame).expect("src upload");
		let dst_token = ctx.create_texture(w, h).expect("dst texture");
		let src = Texture::gpu(ctx.clone(), src_token, w, h, PixelFormat::F32);
		let dst = Texture::gpu(ctx.clone(), dst_token, w, h, PixelFormat::F32);
		let renderer: Renderer = Arc::new(quercus_ofx_plugin::render::GlKindMarker);
		let job = render_driver::RenderJob {
			project: quercus_render::eval::ProjectMetadata::default(),
			time: 0.0,
			dst: dst.clone(),
			src: Some(src),
			effect_input_id: Some("Source".into()),
			inputs: Vec::new(),
			temporal_inputs: Vec::new(),

			values: Vec::new(),
			metadata: Default::default(),
			animations: Vec::new(),
			renderer: Some(renderer),
			clear_destination: false,
			interactive: false,
		};

		let mut captured: Vec<(String, String)> = Vec::new();
		suites::message::set_handler(Some(capture_msg), &mut captured as *mut _ as *mut c_void);
		// The first EGL/Vulkan import opens persistent device descriptors.
		// Include it in the transfer assertions, then measure steady-state ownership.
		let before = quercus_core::backend::gpu_transfer_counters();
		let readbacks_before = gl_bridge::gl_readback_count();
		drop(render_driver::render_frame(&inst.value, &job).expect("first zero-copy frame"));
		#[cfg(target_os = "linux")]
		let fds_before = fs::read_dir("/proc/self/fd")
			.map(|d| d.count())
			.unwrap_or(0);
		let mut out = None;
		for _ in 0..25 {
			let (rendered, _rois) =
				render_driver::render_frame(&inst.value, &job).expect("zero-copy render_frame");
			out = Some(rendered);
		}
		let out = out.expect("at least one frame");
		#[cfg(target_os = "linux")]
		{
			let fds_after = fs::read_dir("/proc/self/fd")
				.map(|d| d.count())
				.unwrap_or(0);
			assert!(
				fds_after <= fds_before + 4,
				"zero-copy leaked file descriptors: {fds_before} -> {fds_after}"
			);
		}
		suites::message::set_handler(None, ptr::null_mut());
		let after = quercus_core::backend::gpu_transfer_counters();
		assert_eq!(
			gl_bridge::gl_readback_count(),
			readbacks_before,
			"zero-copy must not call glReadPixels"
		);
		assert_eq!(after.0, before.0, "zero-copy must not upload a CPU frame");
		assert_eq!(after.1, before.1, "zero-copy must not download a CPU frame");
		let Texture::Gpu { token, .. } = &out else {
			panic!("zero-copy output must stay a GPU texture");
		};
		assert_eq!(*token, dst_token, "output must be the destination token");

		// The output must be sampleable by the next wgpu graph node (not
		// just copyable). A GPU blit exercises the RESOURCE transition and
		// catches the UNINITIALIZED-discard bug.
		let sampled = ctx.create_texture(w, h).expect("sampled texture");
		ctx.blit(dst_token, sampled, None)
			.expect("downstream GPU sample/blit");
		ctx.wait_idle();
		let sampled_frame = ctx.download(sampled).expect("download sampled output");
		let sampled_px: Vec<f32> = sampled_frame.data[0..16]
			.chunks_exact(4)
			.map(|c| f32::from_le_bytes(c.try_into().unwrap()))
			.collect();
		for (i, v) in [0.1, 0.2, 0.3, 1.0].iter().enumerate() {
			assert!(
				(sampled_px[i] - v).abs() < 1e-4,
				"downstream sample pixel[{i}] = {} expected {v}",
				sampled_px[i]
			);
		}
		ctx.destroy_texture(sampled);

		// Test-only readback to verify the plugin's GL clear color.
		let frame = ctx.download(dst_token).expect("download zero-copy output");
		let px: Vec<f32> = frame.data[0..16]
			.chunks_exact(4)
			.map(|c| f32::from_le_bytes(c.try_into().unwrap()))
			.collect();
		for (i, v) in [0.1, 0.2, 0.3, 1.0].iter().enumerate() {
			assert!(
				(px[i] - v).abs() < 1e-4,
				"zero-copy pixel[{i}] = {} expected {v}",
				px[i]
			);
		}

		node_factory::unregister_instance(reg);
		Host::global().shutdown();
		ctx.destroy_texture(src_token);
		ctx.destroy_texture(dst_token);
	});
}

/// CPU fallback control: with no GL renderer (renderer=None) the GL-variant
/// plugin takes the CPU path (actionRenderGL's !gl_enabled fallback to
/// actionRender) and the output is always 0.5 — distinguishable from the
/// 0.1,0.2,0.3 of [`gl_plugin_renders_through_real_gl_path`], proving the GL
/// branch is only enabled when the renderer is GL.
#[test]
fn gl_plugin_falls_back_to_cpu_without_gl_renderer() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}
		let mut captured: Vec<(String, String)> = Vec::new();
		suites::message::set_handler(Some(capture_msg), &mut captured as *mut _ as *mut c_void);

		let inst = Host::global()
			.create_instance(GL_PLUGIN_ID, None)
			.expect("GL variant instance should be creatable");
		let reg = node_factory::register_instance(inst.clone());

		let dst = eval::generate_frame(Rational::new(0, 1), (4, 4), PixelFormat::F32).unwrap();
		let src = eval::generate_frame(Rational::new(0, 1), (4, 4), PixelFormat::F32).unwrap();
		let job = render_driver::RenderJob {
			project: quercus_render::eval::ProjectMetadata::default(),
			time: 0.0,
			dst: Texture::wrap_frame(dst),
			src: Some(Texture::wrap_frame(src)),
			effect_input_id: Some("Source".into()),
			inputs: Vec::new(),
			temporal_inputs: Vec::new(),

			values: Vec::new(),
			metadata: Default::default(),
			animations: Vec::new(),
			renderer: None,
			clear_destination: false,
			interactive: false,
		};
		let (out, _rois) = render_driver::render_frame(&inst.value, &job)
			.expect("CPU fallback render_frame should succeed");

		node_factory::unregister_instance(reg);
		suites::message::set_handler(None, ptr::null_mut());
		Host::global().shutdown();

		let px = first_pixel(&out);
		assert_eq!(
			px,
			[0.5, 0.5, 0.5, 1.0],
			"without a GL renderer the CPU path should output a constant 0.5"
		);
		// Did not go through GL: no gl-* message stream expected.
		assert!(
			!captured.iter().any(|(_, m)| m.contains("gl-output-index")),
			"CPU fallback should not emit GL suite messages"
		);
	});
}
