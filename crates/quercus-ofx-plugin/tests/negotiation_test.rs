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

//! Negotiation semantics: the clip-preference negotiation matrix, RoD/RoI, isIdentity and
//! field passthrough. This was historically the worst debugging area; each case is matched against HostSupport behavior (line numbers noted in comments).
//!
//! The minimal test plugin always declares RGBA/F32, implements RoD (1920×1080) and RoI
//! (writing the region back), isIdentity always non-passthrough, no field — the matrix cases that need plugin variants
//! (fallback chain, identity passthrough, field) are marked `// TODO(plugin)` and
//! land with the M11 §2.4 test-plugin variants.
//!
//! After the single-lib unification the tests go through the Rust API directly (`Host::global().create_instance`) instead of
//! the removed `quercusplugin_host_init`/`quercusplugin_instance_create` C ABI.

mod common;

use std::sync::Arc;

use quercus_ofx_plugin::handle::RefBox;
use quercus_ofx_plugin::host::Host;
use quercus_ofx_plugin::instance::Instance;

const TEST_PLUGIN_ID: &str = "org.quercus.test-plugin";

/// Scan and create an instance; returns None (skip) when unavailable.
fn create_instance() -> Option<Arc<RefBox<Instance>>> {
	if common::test_plugin_scan_dir().is_none() {
		common::skip("minimal test plugin not built");
		return None;
	}
	let dir = common::test_plugin_scan_dir().unwrap();
	let host = Host::global();
	let _ = host.cache.scan();
	host.cache.scan_path(&dir).ok()?;
	host.create_instance(TEST_PLUGIN_ID, None).ok()
}

/// Negotiation order: the test plugin declares RGBA/F32 and frame rate 24 — the negotiated result must be
/// adopted verbatim (HS: ofxhImageEffect.cpp:1686-1740's write-back path).
/// The full combination matrix (RGBA/RGB/Alpha × Float/Half/Byte) needs plugin variants:
/// `// TODO(plugin)`.
#[test]
fn clip_preferences_component_depth_matrix() {
	common::with_host(|| {
		let Some(inst) = create_instance() else {
			Host::global().shutdown();
			return;
		};
		let prefs = inst
			.value
			.get_clip_preferences()
			.expect("negotiation should succeed");
		assert_eq!(prefs.output_components, "OfxImageComponentRGBA");
		assert_eq!(prefs.output_bit_depth, "OfxBitDepthFloat");
		assert_eq!(prefs.frame_rate, 24.0);
		// Write-back: the clip instance properties carry the negotiation result (read via clipGetPropertySet).
		let output = inst
			.value
			.clips
			.iter()
			.find(|c| c.name == "Output")
			.unwrap();
		assert_eq!(
			output
				.props
				.get("OfxImageEffectPropComponents", 0)
				.map(|v| format!("{v:?}")),
			Some("String(\"OfxImageComponentRGBA\")".into())
		);
		Host::global().shutdown();
	});
}

/// Bit-depth fallback chain (Half→Byte): the host prefers F32 and the plugin declares
/// F32 — passthrough.
#[test]
fn bit_depth_fallback_chain() {
	common::with_host(|| {
		let Some(inst) = create_instance() else {
			Host::global().shutdown();
			return;
		};
		let prefs = inst.value.get_clip_preferences().unwrap();
		assert_eq!(prefs.output_bit_depth, "OfxBitDepthFloat");
		Host::global().shutdown();
	});
}

/// RoD: the plugin implements getRegionOfDefinition → use the plugin value (1920×1080,
/// HS: ofxhImageEffect.cpp:1087-1130's out-args read).
/// The default semantics ("union of input RoDs when not implemented") need plugin variants: `// TODO(plugin)`.
#[test]
fn region_of_definition_default_and_override() {
	common::with_host(|| {
		let Some(inst) = create_instance() else {
			Host::global().shutdown();
			return;
		};
		let rod = inst
			.value
			.get_region_of_definition(
				0.0,
				quercus_ofx_plugin::instance::RenderScale { x: 1.0, y: 1.0 },
			)
			.expect("getRoD should succeed");
		assert_eq!((rod.x1, rod.y1, rod.x2, rod.y2), (0.0, 0.0, 1920.0, 1080.0));
		Host::global().shutdown();
	});
}

/// RoI: the plugin writes the region back verbatim into Source's per-clip property
/// ("OfxImageEffectPropRegionOfInterest_Source"); the returned value matches the
/// requested region (HS: getRegionsOfInterest's per-clip prefix).
#[test]
fn regions_of_interest_writeback() {
	common::with_host(|| {
		let Some(inst) = create_instance() else {
			Host::global().shutdown();
			return;
		};
		let region = quercus_ofx_plugin::instance::OfxRectD {
			x1: 10.0,
			y1: 20.0,
			x2: 100.0,
			y2: 200.0,
		};
		let rois = inst
			.value
			.get_regions_of_interest(
				0.0,
				quercus_ofx_plugin::instance::RenderScale { x: 1.0, y: 1.0 },
				region,
			)
			.expect("getRoI should succeed");
		assert_eq!(rois.len(), 2, "clip count matches RoI count");
		// RoI is only meaningful for input clips: Source writes back the region; Output is
		// the host-defined default (zero), and the render driver only uses input entries.
		let source = rois
			.get(
				inst.value
					.clips
					.iter()
					.position(|c| c.name == "Source")
					.unwrap(),
			)
			.unwrap();
		assert_eq!(
			(source.x1, source.y1, source.x2, source.y2),
			(10.0, 20.0, 100.0, 200.0)
		);
		Host::global().shutdown();
	});
}

/// isIdentity: the test plugin is always non-passthrough → None (render must actually run).
/// The passthrough short-circuit (Some) needs plugin variants: `// TODO(plugin)`.
#[test]
fn is_identity_shortcircuit() {
	common::with_host(|| {
		let Some(inst) = create_instance() else {
			Host::global().shutdown();
			return;
		};
		let identity = inst
			.value
			.is_identity(1.5)
			.expect("isIdentity should succeed");
		assert!(
			identity.is_none(),
			"test plugin is never passthrough: {identity:?}"
		);
		Host::global().shutdown();
	});
}

/// field passthrough: the plugin-declared field order (OfxFieldNone) is passed through verbatim into
/// the negotiated result (the host only passes it through, never processes it). The multi-value matrix is `// TODO(plugin)`.
#[test]
fn field_passthrough() {
	common::with_host(|| {
		let Some(inst) = create_instance() else {
			Host::global().shutdown();
			return;
		};
		let prefs = inst.value.get_clip_preferences().unwrap();
		assert_eq!(
			prefs.field, "OfxFieldNone",
			"plugin-declared field is passed through"
		);
		Host::global().shutdown();
	});
}

/// begin/endSequenceRender: the paired calls succeed; after begin the timeline
/// getTimeBounds returns that sequence range (the sequence_range wiring).
#[test]
fn sequence_render_brackets() {
	common::with_host(|| {
		use quercus_ofx_plugin::instance::OfxRangeD;
		let Some(inst) = create_instance() else {
			Host::global().shutdown();
			return;
		};
		let range = OfxRangeD {
			min: 10.0,
			max: 200.0,
		};
		assert!(inst.value.begin_sequence_render(range).is_ok());
		// After begin the instance records the sequence range (read by the timeline
		// context's getTimeBounds).
		let stored = *inst.value.sequence_range.lock().unwrap();
		let stored = stored.expect("begin_sequence_render must record the range");
		assert_eq!((stored.min, stored.max), (10.0, 200.0));
		assert!(inst.value.end_sequence_render(range).is_ok());
		// Cleared after end.
		assert!(inst.value.sequence_range.lock().unwrap().is_none());

		Host::global().shutdown();
	});
}

#[test]
fn native_depth_fixtures_validate_image_stride_and_quantization() {
	use quercus_core::{texture::Texture, PixelFormat, Rational};
	use quercus_ofx_plugin::render_driver::{render_frame, RenderJob};
	common::with_host(|| {
		let Some(dir) = common::test_plugin_scan_dir() else {
			common::skip("fixture unavailable");
			return;
		};
		let host = Host::global();
		host.cache.scan_path(&dir).unwrap();
		assert_eq!(
			host.props
				.dimension("OfxImageEffectPropSupportedPixelDepths"),
			4
		);
		for (name, depth, scale) in [
			("bytefx", "Byte", 255.),
			("shortfx", "Short", 65535.),
			("halffx", "Half", 0.),
			("mixedfx", "Short", 255.),
			("reversefx", "Byte", 255.),
		] {
			let inst = host
				.create_instance(&format!("org.quercus.test-plugin.{name}"), None)
				.unwrap();
			let prefs = inst.value.get_clip_preferences().unwrap();
			assert_eq!(prefs.output_bit_depth, format!("OfxBitDepth{depth}"));
			let make = |v: [f32; 4]| {
				let mut f = quercus_render::eval::generate_frame(
					Rational::new(0, 1),
					(3, 2),
					PixelFormat::F32,
				)
				.unwrap();
				for px in f.data.chunks_exact_mut(16) {
					for (c, x) in px.chunks_exact_mut(4).zip(v) {
						c.copy_from_slice(&x.to_le_bytes());
					}
				}
				Texture::wrap_frame(f)
			};
			let input = [0.125, -0.5, 1.5, 1.];
			let job = RenderJob {
				dst: make([0.; 4]),
				src: Some(make(input)),
				effect_input_id: Some("Source".into()),
				..Default::default()
			};
			let frame = render_frame(&inst.value, &job)
				.unwrap()
				.0
				.to_frame()
				.unwrap();
			for y in 0..2 {
				for x in 0..3 {
					for (ch, v) in input.into_iter().enumerate() {
						let i = y * frame.linesize_bytes() + x * 16 + ch * 4;
						let got = f32::from_le_bytes(frame.data[i..i + 4].try_into().unwrap());
						let want = if scale == 0. {
							v
						} else {
							(v.clamp(0., 1.) * scale).round() / scale
						};
						assert!(
							(got - want).abs() < 1e-6,
							"{name} {x} {y} {ch}: {got} vs {want}"
						);
					}
				}
			}
		}
	});
}

#[test]
fn field_order_extraction_and_weaving() {
	use quercus_core::{texture::Texture, PixelFormat, Rational};
	use quercus_ofx_plugin::{
		property::Value,
		render_driver::{render_frame, RenderJob},
	};
	common::with_host(|| {
		let Some(inst) = create_instance() else {
			return;
		};
		let source = inst
			.value
			.clips
			.iter()
			.find(|c| c.name == "Source")
			.unwrap();
		for (mode, height) in [
			("OfxFieldDoubled", 4.),
			("OfxFieldSingle", 2.),
			("OfxFieldBoth", 4.),
		] {
			source.props.set_one(
				"OfxImageClipPropFieldExtraction",
				Value::String(std::ffi::CString::new(mode).unwrap()),
			);
			for order in [1, 2, 0] {
				let mut frame = quercus_render::eval::generate_frame(
					Rational::new(0, 1),
					(2, 4),
					PixelFormat::F32,
				)
				.unwrap();
				frame.params.interlacing = order;
				let row = frame.linesize_bytes();
				for y in 0..4 {
					frame.data[y * row..][..4].copy_from_slice(&(y as f32 + 0.25).to_le_bytes())
				}
				let job = RenderJob {
					src: Some(Texture::wrap_frame(frame.clone())),
					dst: Texture::wrap_frame(frame),
					effect_input_id: Some("Source".into()),
					..Default::default()
				};
				let (Texture::Cpu(out), _) = render_frame(&inst.value, &job).unwrap() else {
					panic!()
				};
				assert_eq!(out.params.interlacing, order);
				for y in 0..4 {
					let px: [f32; 4] = std::array::from_fn(|i| {
						f32::from_le_bytes(out.data[y * row + i * 4..][..4].try_into().unwrap())
					});
					let parity = if y % 2 == 0 { 1 } else { 2 };
					let expected = if order == 0 {
						[0.5, 0.5, 0.5, 1.]
					} else {
						[
							y as f32 + 0.25,
							parity as f32,
							if order == parity { 0. } else { 0.5 },
							height,
						]
					};
					assert_eq!(px, expected, "{mode} order {order} row {y}");
				}
			}
		}
	});
}
