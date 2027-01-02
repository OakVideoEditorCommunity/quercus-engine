use super::Project;
use serde_json::{Value, json};

fn project(layers: Value) -> Result<Project, &'static str> {
	let doc = json!({"version":1,"root":{"size":[2,1],"duration":[4,1],"layers":layers}});
	Project::load(&serde_json::to_vec(&doc).unwrap())
}
fn solid(id: u64, rgba: [u8; 4]) -> Value {
	json!({"id":id,"source":{"solid":{"size":[1,1],"rgba":rgba}}})
}
#[test]
fn parent_motion_and_nested_source_time_survive_save() {
	let doc=project(json!([
 {"id":1,"source":"null","enabled":false,"curves":{"x":[{"time":[0,1],"value":0},{"time":[2,1],"value":2}]}},
 {"id":2,"parent":1,"start":[1,2],"source_in":[1,1],"source":{"comp":{"size":[1,1],"duration":[2,1],"layers":[
 {"id":1,"source":{"media":{"name":"logo","size":[1,1]}},"source_in":[3,1]}]}}}
 ])).unwrap();
	let loaded = Project::load(doc.save()).unwrap();
	assert_eq!(loaded.save(), doc.save());
	let props: Value = serde_json::from_slice(&loaded.properties([1, 1]).unwrap()).unwrap();
	assert_eq!(props[0]["x"], 1.0);
	assert_eq!(props[1]["x"], 0.0);
	assert_eq!(props[1]["source_time"], 1.5);
	let plan: Value = serde_json::from_slice(&loaded.plan([1, 1]).unwrap()).unwrap();
	assert_eq!(
		plan,
		json!({"size":[2,1],"frames":[{"name":"logo","size":[1,1],"time":[9,2]}]})
	);
	assert_eq!(
		loaded.render([1, 1], &[17, 23, 32, 128]).unwrap(),
		[0, 0, 0, 0, 17, 23, 32, 128]
	);
	assert_eq!(loaded.render([3, 2], &[]).unwrap(), [0; 8]);
	assert!(loaded.render([1, 1], &[0; 3]).is_err());
	assert!(loaded.render([1, 1], &[0; 5]).is_err());
}
#[test]
fn matte_is_consumed_in_canvas_space() {
	for (mode, expected) in [
		("alpha", 128),
		("inverted_alpha", 127),
		("luma", 27),
		("inverted_luma", 228),
	] {
		let mut layer = solid(2, [0, 255, 0, 255]);
		layer["matte"] = json!(mode);
		let doc = project(json!([solid(1, [255, 0, 0, 128]), layer])).unwrap();
		assert_eq!(
			doc.render([0, 1], &[]).unwrap(),
			[0, 255, 0, expected, 0, 0, 0, 0]
		);
	}
}
#[test]
fn blend_modes_and_straight_alpha() {
	for (mode, red) in [
		("normal", 128),
		("multiply", 32),
		("screen", 160),
		("add", 192),
	] {
		let mut layer = solid(2, [128, 0, 0, 255]);
		layer["blend"] = json!(mode);
		let doc = project(json!([solid(1, [64, 0, 0, 255]), layer])).unwrap();
		assert_eq!(&doc.render([0, 1], &[]).unwrap()[..4], &[red, 0, 0, 255]);
	}
	let doc = project(json!([
		solid(1, [255, 0, 0, 255]),
		solid(2, [0, 0, 255, 128])
	]))
	.unwrap();
	assert_eq!(&doc.render([0, 1], &[]).unwrap()[..4], &[127, 0, 128, 255]);
}
#[test]
fn animated_opacity_uses_node_interpolation() {
	for (mode, alpha) in [("hold", 0), ("linear", 128), ("bezier", 128)] {
		let mut layer = solid(1, [255; 4]);
		layer["curves"] = json!({"opacity":[{"time":[0,1],"value":0,"mode":mode,"outgoing":[0.3,0]},{"time":[1,1],"value":1,"mode":mode,"incoming":[-0.3,0]}]});
		let doc = project(json!([layer])).unwrap();
		assert!(doc.render([1, 2], &[]).unwrap()[3].abs_diff(alpha) <= 1);
	}
}
#[test]
fn invalid_documents_and_times_are_rejected() {
	for layer in [
		json!({"id":1,"source":"null","parent":1}),
		json!({"id":1,"source":"null","matte":"alpha"}),
		json!({"id":1,"source":"null","start":[1,0]}),
		json!({"id":1,"source":"null","curves":{"oops":[]}}),
	] {
		assert!(project(json!([layer])).is_err());
	}
	let doc = project(json!([])).unwrap();
	for time in [[0, 0], [-1, 1], [4, 1]] {
		assert!(doc.plan(time).is_err());
		assert!(doc.render(time, &[]).is_err())
	}
}

#[test]
fn forward_parent_and_cycle_detection() {
	let child =
		json!({"id":1,"parent":2,"source":{"solid":{"size":[1,1],"rgba":[255,255,255,255]}}});
	let mut parent = json!({"id":2,"source":"null","curves":{"x":[{"time":[0,1],"value":1}]}});
	let p = project(json!([child, parent])).unwrap();
	assert_eq!(
		p.render([0, 1], &[]).unwrap(),
		[0, 0, 0, 0, 255, 255, 255, 255]
	);
	let matrices: Value = serde_json::from_slice(&p.transforms([0, 1]).unwrap()).unwrap();
	assert_eq!(matrices[0], json!([1, [[1.0, 0.0, 1.0], [0.0, 1.0, 0.0]]]));
	assert!(p.transforms([4, 1]).is_err());
	parent["parent"] = json!(1);
	assert!(project(json!([child, parent])).is_err());
}

#[test]
fn animated_effects_and_remap() {
	let p = project(
		json!([{"id":1,"source":{"media":{"name":"video","size":[2,1]}},
 "curves":{"source_time":[{"time":[0,1],"value":2},{"time":[1,1],"value":0}],
 "blur":[{"time":[0,1],"value":1}],"exposure":[{"time":[0,1],"value":1}]}}]),
	)
	.unwrap();
	let plan: Value = serde_json::from_slice(&p.plan([1, 4]).unwrap()).unwrap();
	assert_eq!(plan["frames"][0]["time"], json!([3, 2]));
	let frame = p.render([1, 4], &[0, 0, 255, 0, 100, 0, 0, 255]).unwrap();
	assert_eq!(frame, [200, 0, 0, 128, 200, 0, 0, 128]);
}

#[test]
fn subpixel_sampling_ignores_hidden_rgb() {
	let p = project(json!([{"id":1,"source":{"media":{"name":"a","size":[2,1]}},
 "curves":{"x":[{"time":[0,1],"value":0.5}]}}]))
	.unwrap();
	let out = p.render([0, 1], &[255, 0, 0, 255, 0, 255, 0, 0]).unwrap();
	assert_eq!(&out[4..], &[255, 0, 0, 128]);
}

fn linear_rgb(rgb: [u8; 3]) -> [f32; 3] {
	use quercus_core::colormath::*;
	let [r, g, b] = rgb.map(|c| c as f32 / 255.);
	let mut px = [r, g, b, 1.];
	decode_to_acescg(&mut px, SourcePrimaries::Bt709, SourceTransfer::SdrGamma);
	[px[0], px[1], px[2]]
}
fn srgb(rgb: [f32; 3], a: f32) -> [u8; 4] {
	let mut px = [rgb[0], rgb[1], rgb[2], a];
	quercus_core::colormath::acescg_to_output(&mut px, Default::default());
	px.map(|v| (255. * v).round() as u8)
}

// Independent reference for the rotated rectangle and elliptical matte below.
// The legacy byte renderer is intentionally not a linear-light reference.
fn linear_reference(blend: &str, matte: &str) -> Vec<u8> {
	let y = |c: [f32; 3]| 0.27222872 * c[0] + 0.67408177 * c[1] + 0.05368952 * c[2];
	let d = linear_rgb([10, 55, 220]);
	let m = linear_rgb([194, 55, 221]);
	let raw = linear_rgb([208, 110, 128]);
	let s = raw.map(|c| (y(raw) * 0.3 + c * 0.7) * 0.25f32.exp2());
	let (sin, cos) = 17.3f32.to_radians().sin_cos();
	let mut result = Vec::new();
	for row in 0..31 {
		for col in 0..45 {
			let x = col as f32 + 0.5;
			let v = row as f32 + 0.5;
			let u = (x - 8.2) * cos + v * sin;
			let t = v * cos - (x - 8.2) * sin;
			if !(0.0..35.).contains(&u) || !(0.0..19.).contains(&t) {
				result.extend([10, 55, 220, 235]);
				continue;
			}
			let dist = (x / 15. - 1.).hypot(v / 14.5 - 1.);
			let mut coverage = if col < 30 && row < 29 {
				((1. - dist) * 14.5 + 1.).clamp(0., 1.) * 170. / 255.
			} else {
				0.
			};
			if matte.ends_with("luma") {
				coverage *= y(m);
			}
			if matte.starts_with("inverted") {
				coverage = 1. - coverage;
			}
			let sa = 192. / 255. * 0.73 * coverage;
			let da = 235. / 255.;
			let a = sa + da * (1. - sa);
			let rgb = std::array::from_fn(|i| {
				let (x, b) = (s[i], d[i]);
				let mix = match blend {
					"multiply" => x * b,
					"add" => x + b,
					"screen" => x + b - x * b,
					_ => x,
				};
				(sa * (1. - da) * x + sa * da * mix + (1. - sa) * da * b) / a
			});
			result.extend(srgb(rgb, a));
		}
	}
	result
}
#[test]
fn gpu_linear_light_and_output_boundaries() {
	use super::{Playback, Rational, playback::Media, scene::gpu::Gpu};
	let Some(gpu) = Gpu::new() else {
		quercus_core::backend::skip_or_fail_gpu("linear composition");
		return;
	};
	let p = project(json!([
		solid(1, [0, 0, 0, 255]),
		solid(2, [255, 255, 255, 128])
	]))
	.unwrap();
	let time = Rational::new(0, 1);
	let render = |p: &Project| {
		p.render_media(time, &mut Media::default(), Some(&gpu), 1)
			.unwrap()
	};
	assert_eq!(&render(&p)[..4], &[188, 188, 188, 255]);
	let p = std::sync::Arc::new(p);
	let mut player = Playback::new(p.clone(), b"{}", 1).unwrap();
	let sdr = player.preview(time, 0x101).unwrap();
	let pq = player.preview(time, 0x201).unwrap();
	assert_eq!(sdr.len(), 32);
	assert_ne!(sdr, pq);
	let red = |p: &[u8]| f32::from_le_bytes(p[..4].try_into().unwrap());
	assert!((red(&sdr) - quercus_core::colormath::srgb_oetf(128. / 255.)).abs() < 0.0001);
	assert_eq!(player.frame(time).unwrap()[0], 188);
	let video = p
		.render_target(
			time,
			&mut Media::default(),
			Some(&gpu),
			1,
			super::playback::Target::Video,
		)
		.unwrap();
	assert!((red(&video) - red(&sdr)).abs() < 0.0001);
	let mut bright = solid(1, [191, 135, 97, 255]);
	bright["curves"] = json!({"exposure":[{"time":[0,1],"value":5}]});
	let child = json!({"size":[1,1],"duration":[1,1],"layers":[bright]});
	let p = project(
		json!([{"id":2,"source":{"comp":child},"curves":{"exposure":[{"time":[0,1],"value":-5}]}}]),
	)
	.unwrap();
	assert_eq!(&render(&p)[..4], &[191, 135, 97, 255]);
	let child = json!({"size":[1,1],"duration":[1,1],"layers":[solid(1,[255,255,255,255]),{"id":2,"source":{"solid":{"size":[1,1],"rgba":[255,255,255,255]}},"blend":"add"}]});
	let p = project(
		json!([{"id":3,"source":{"comp":child},"curves":{"exposure":[{"time":[0,1],"value":-1}]}}]),
	)
	.unwrap();
	let mut layer = solid(1, [128, 128, 128, 255]);
	layer["effects"] = json!([{"type_id":"exposure","params":{"stops":5}},{"type_id":"exposure","params":{"stops":-5}}]);
	assert_eq!(
		&render(&project(json!([layer])).unwrap())[..4],
		&[128, 128, 128, 255]
	);
	assert_eq!(render(&p)[0], 255);
}
#[test]
fn gpu_composition_matches_linear_reference() {
	use super::{Rational, playback::Media, scene::gpu::Gpu};
	let Some(gpu) = Gpu::new() else {
		quercus_core::backend::skip_or_fail_gpu("composition");
		return;
	};
	eprintln!("Composition GPU {}", gpu.name());
	for blend in ["normal", "multiply", "screen", "add"] {
		for matte in ["alpha", "inverted_alpha", "luma", "inverted_luma"] {
			let doc = json!({"version":1,"root":{"size":[45,31],"duration":[2,1],"layers":[
			{"id":1,"source":{"solid":{"size":[45,31],"rgba":[10,55,220,235]}}},
			{"id":2,"source":{"ellipse":{"size":[30,29],"rgba":[194,55,221,170]}}},
			{"id":3,"source":{"solid":{"size":[35,19],"rgba":[208,110,128,192]}},"blend":blend,"matte":matte,"curves":{"exposure":[{"time":[0,1],"value":0.25}],"saturation":[{"time":[0,1],"value":0.7}],"rotation":[{"time":[0,1],"value":17.3}],"x":[{"time":[0,1],"value":8.2}],"opacity":[{"time":[0,1],"value":0.73}]}}
			]}});
			let p = Project::load(doc.to_string().as_bytes()).unwrap();
			let cpu = linear_reference(blend, matte);
			let actual = p
				.render_media(Rational::new(0, 1), &mut Media::default(), Some(&gpu), 1)
				.unwrap();
			assert!(
				cpu.iter().zip(&actual).all(|(x, y)| x.abs_diff(*y) <= 1),
				"{blend} {matte} {:?}",
				cpu.iter()
					.zip(&actual)
					.enumerate()
					.find(|(_, (a, b))| a.abs_diff(**b) > 1)
			);
		}
	}
}
#[test]
fn ordered_effects() {
	let mut l = solid(1, [100, 0, 10, 128]);
	l["effects"] = json!([{"type_id":"invert"},{"type_id":"missing","enabled":false},{"type_id":"org.olivevideoeditor.Olive.opacity","params":{"opacity_in":0.5}}]);
	assert_eq!(
		&project(json!([l])).unwrap().render([0, 1], &[]).unwrap()[..4],
		&[155, 255, 245, 64]
	);
}
#[test]
fn animated_mask() {
	let keys=[0,2].map(|x|json!({"time":[x,1],"vertices":[[x,0,0,0,0,0],[x+1,0,0,0,0,0],[x+1,1,0,0,0,0],[x,1,0,0,0,0]]}));
	let p = project(
		json!([{"id":1,"source":{"solid":{"size":[2,1],"rgba":[255,0,0,255]}},"masks":[{"keys":keys}]}]),
	)
	.unwrap();
	assert_eq!(p.render([1, 1], &[]).unwrap(), [0, 0, 0, 0, 255, 0, 0, 255]);
}
#[test]
fn packed_mask_gpu() {
	use super::{Rational, playback::Media, scene::gpu::Gpu};
	let Some(gpu) = Gpu::new() else {
		quercus_core::backend::skip_or_fail_gpu("packed coverage");
		return;
	};
	gpu.reserve_nodes(1024 * 1024);
	for invert in [false, true] {
		let root = json!({"size":[19,3],"duration":[1,1],"layers":[{"id":1,"source":{"solid":{"size":[19,3],"rgba":[255,0,0,255]}},"masks":[{"invert":invert,"feather":2,"keys":[{"time":[0,1],"vertices":[[1,0,0,0,0,0],[16,0,0,0,0,0],[16,3,0,0,0,0],[1,3,0,0,0,0]]}]}]}]});
		let p = Project::load(json!({"version":1,"root":root}).to_string().as_bytes()).unwrap();
		let expected = p.render([0, 1], &[]).unwrap();
		for n in 0..2 {
			let actual = p
				.render_media(Rational::new(n, 2), &mut Media::default(), Some(&gpu), 1)
				.unwrap();
			for (a, b) in actual.chunks_exact(4).zip(expected.chunks_exact(4)) {
				assert!(a[3].abs_diff(b[3]) <= 1);
			}
		}
	}
}
#[test]
fn linked_and_looped() {
	let p=project(json!([{"id":2,"source":"null","curves":{"x":[{"time":[0,1],"value":1}]}},{"id":1,"source":{"solid":{"size":[1,1],"rgba":[255,0,0,255]}},"curves":{"opacity":[{"time":[0,1],"value":0},{"time":[1,1],"value":1}]},"expressions":{"x":{"add":[{"property":[2,"x"]},{"sin":{"constant":0}}]},"opacity":{"loop":1}}}])).unwrap();
	assert_eq!(p.render([3, 2], &[]).unwrap(), [0, 0, 0, 0, 255, 0, 0, 128]);
}

#[test]
fn nested_native_stack_stays_on_device() {
	use super::{Rational, playback::Media, scene::gpu::Gpu};
	let Some(gpu) = Gpu::new() else {
		quercus_core::backend::skip_or_fail_gpu("composition node stack");
		return;
	};
	let mut effects = vec![
		json!({"type_id":"invert"}),
		json!({"type_id":"org.olivevideoeditor.Olive.gamma","params":{"gamma_in":1.0}}),
	];
	let child = json!({"size":[4,4],"duration":[1,1],"layers":[{"id":2,"source":{"solid":{"size":[4,4],"rgba":[10,20,30,255]}}}]});
	let mut failed = vec![];
	let ocio = quercus_core::color::set_up_default_config().is_ok();
	for name in [
		"",
		"opacity",
		"clamp",
		"saturation",
		"edgedetect",
		"sharpen",
		"mirror",
		"flip",
		"mosaicfilter",
		"dilate",
		"erode",
		"swirl",
		"whitebalance",
		"wave",
		"ripple",
		"dirblur",
		"blur",
		"chromakey",
		"despill",
		"stroke",
		"grade",
		"dropshadow",
		"threewaycolor",
		"colordifferencekey",
		"colormatrix",
		"colorcorrect",
		"tile",
		"crop",
		"cornerpin",
		"ramp",
		"noise",
		"checkerboard",
		"particles",
		"tint",
		"posterize",
		"vignette",
		"perspective",
	] {
		effects.truncate(2);
		if !name.is_empty() {
			let mut fx = json!({"type_id":format!("org.olivevideoeditor.Olive.{name}")});
			if matches!(name, "blur" | "dilate" | "erode") {
				fx["params"] = json!({"radius_in":1.});
			}
			if name == "opacity" {
				fx["params"] = json!({"opacity_in":0.5});
			}
			if name == "dirblur" {
				fx["params"] = json!({"amount_in":1.});
			}
			if name == "chromakey" {
				if !ocio {
					continue;
				}
				fx["vectors"] = json!({"color_key":[0.,1.,0.,1.]});
			}
			effects.push(fx);
		}
		let p = project(json!([{"id":1,"source":{"comp":child},"effects":effects,"masks":[{"keys":[{"time":[0,1],"vertices":[[0,0,0,0,0,0],[4,0,0,0,0,0],[4,4,0,0,0,0],[0,4,0,0,0,0]]}]}]}])).unwrap();
		let reads = gpu.reads.load(std::sync::atomic::Ordering::Relaxed);
		match p.render_media(Rational::new(0, 1), &mut Media::default(), Some(&gpu), 1) {
			Ok(frame) => {
				assert_eq!(
					gpu.reads.load(std::sync::atomic::Ordering::Relaxed),
					reads + 1,
					"{name}"
				);
				if name == "opacity" || name.is_empty() {
					let expected = srgb(
						linear_rgb([10, 20, 30]).map(|x| 1. - x),
						if name == "opacity" { 0.5 } else { 1. },
					);
					// Shader arithmetic can land on either side of a UNORM half step.
					assert!(
						frame[..4]
							.iter()
							.zip(expected)
							.all(|(x, y)| x.abs_diff(y) <= 1),
						"{name}: {:?}",
						&frame[..4]
					);
				}
			}
			Err(e) => failed.push((name, e)),
		}
	}
	assert!(failed.is_empty(), "{failed:?}");
}

#[test]
fn compound_paths_fill_stroke_and_animate() {
	let rect = |a: i32, b: i32| json!({"time":[0,1],"vertices":[[a,a,0,0,0,0],[b,a,0,0,0,0],[b,b,0,0,0,0],[a,b,0,0,0,0]]});
	let mut end = rect(7, 9);
	end["time"] = json!([1, 1]);
	let stops = json!([[0, [255, 0, 0, 255]], [1, [0, 0, 255, 255]]]);
	let mut doc = json!({"version":1,"root":{"size":[16,16],"duration":[2,1],"layers":[{"id":1,"source":{"vector":{"size":[16,16],"shapes":[{
	"contours":[{"keys":[rect(1,15)]},{"keys":[rect(4,12),end]}],"even_odd":true,
	"fill":{"linear":{"from":[0,0],"to":[16,0],"stops":stops}},
	"stroke":{"brush":{"radial":{"center":[8,8],"radius":8,"stops":stops}},"width":1,"cap":"round","join":"bevel","dash":[2,1]}
	}]}}}]}});
	let p = Project::load(doc.to_string().as_bytes()).unwrap();
	let f = p.render([0, 1], &[]).unwrap();
	let at = |x: usize, y: usize| (y * 16 + x) * 4;
	assert_eq!(f[at(8, 8) + 3], 0);
	assert!(f[at(2, 8)] > f[at(13, 8)]);
	assert_eq!(f[at(5, 5) + 3], 0);
	assert_eq!(p.render([1, 1], &[]).unwrap()[at(5, 5) + 3], 255);
	doc["root"]["layers"][0]["source"]["vector"]["shapes"][0]["stroke"]["dash"] = json!([0, 0]);
	assert!(Project::load(doc.to_string().as_bytes()).is_err());
}

#[test]
fn motion_stack_and_routed_layers() {
	use super::{Rational, playback::Media, scene::gpu::Gpu};
	let Some(gpu) = Gpu::new() else {
		quercus_core::backend::skip_or_fail_gpu("motion graphics");
		return;
	};
	let render = |layers| {
		project(layers)
			.unwrap()
			.render_media(Rational::new(1, 1), &mut Media::default(), Some(&gpu), 1)
			.unwrap()
	};
	let white = solid(1, [255; 4]);
	let mut plane = white.clone();
	plane["effects"] = json!([{"type_id":"org.olivevideoeditor.Olive.perspective"}]);
	let camera = json!({"id":2,"source":"null","effects":[{"type_id":"org.olivevideoeditor.Olive.camera"}],"curves":{"y":[{"time":[0,1],"value":0.5}]}});
	assert_eq!(render(json!([plane])), render(json!([white])));
	assert_eq!(
		render(json!([plane, camera])),
		[0, 0, 0, 0, 255, 255, 255, 255]
	);
	plane["effects"][0]["params"] = json!({"ambient":0});
	let light =
		json!({"id":3,"source":"null","effects":[{"type_id":"org.olivevideoeditor.Olive.light"}]});
	assert!(render(json!([plane, light]))[0] > 245);
	assert_eq!(render(json!([plane]))[0], 0);
	let mut upper = solid(2, [0, 0, 0, 255]);
	for mode in [
		"normal",
		"multiply",
		"screen",
		"add",
		"darken",
		"color_burn",
		"linear_burn",
		"darker_color",
		"lighten",
		"color_dodge",
		"linear_dodge",
		"lighter_color",
		"overlay",
		"soft_light",
		"hard_light",
		"linear_light",
		"vivid_light",
		"pin_light",
		"hard_mix",
		"difference",
		"exclusion",
		"subtract",
		"divide",
		"hue",
		"saturation",
		"color",
		"luminosity",
		"dissolve",
		"dancing_dissolve",
		"classic_color_burn",
		"classic_color_dodge",
		"classic_difference",
		"stencil_alpha",
		"stencil_luma",
		"silhouette_alpha",
		"silhouette_luma",
		"alpha_add",
		"luminescent_premul",
	] {
		upper["blend"] = json!(mode);
		let frame = render(json!([white, upper]));
		assert_eq!(frame.len(), 8);
		if mode == "difference" {
			assert_eq!(frame[0], 255);
		}
	}
	let mid = solid(1, [100, 100, 100, 128]);
	let adj = render(
		json!([mid,{"id":2,"source":"adjustment","curves":{"exposure":[{"time":[0,1],"value":1}]}}]),
	);
	assert!(adj[0] > 130);
	assert_eq!(adj[3], 128);
	let mut moving = white.clone();
	moving["curves"] = json!({"x":[{"value":0,"time":[0,1]},{"value":1,"time":[1,1]}]});
	moving["shutter"] = json!({"seconds":1,"samples":8});
	moving["curves"]["x"][0]["value"] = json!(-0.5);
	moving["curves"]["x"][1]["time"] = json!([2, 1]);
	moving["curves"]["x"][1]["value"] = json!(1.5);
	let m = render(json!([moving]));
	assert!(
		(120..=135).contains(&m[3]) && (120..=135).contains(&m[7]),
		"{m:?}"
	);
	for name in ["keymix", "merge"] {
		let mut layer = solid(2, [0, 0, 0, 255]);
		layer["effects"] = json!([{"type_id":format!("org.olivevideoeditor.Olive.{name}"),"sources":{"blend_in":1}}]);
		if name == "keymix" {
			layer["effects"][0]["sources"]["mask_in"] = json!(1);
		}
		assert!(project(json!([layer, white])).is_err());
		let m = render(json!([white, layer]));
		assert_eq!(m[0], 255, "{name} {m:?}");
	}
}
#[test]
fn typography_and_shape_operators() {
	let scene = |src| {
		Project::load(
			&serde_json::to_vec(
				&json!({"version":1,"root":{"size":[96,64],"duration":[2,1],"layers":[{"id":1,"source":src}]}}),
			)
			.unwrap(),
		)
		.unwrap()
	};
	let p = scene(
		json!({"text":{"size":[96,64],"text":"Test","points":18,"rgba":[255,255,255,255],"animator":{"motion":"Reveal","unit":"Grapheme","duration":1000}}}),
	);
	assert_ne!(
		p.render([0, 1], &[]).unwrap(),
		p.render([1, 1], &[]).unwrap()
	);
	let selector = json!({"unit":"Grapheme","first":0,"last":4,"reverse":false,"smooth":true,"duration":500,"delay":0,"stagger":60,"x":0,"y":5,"rotation":15,"scale":85,"opacity":0,"tint":50,"color":[255,0,0,255]});
	let animated = scene(
		json!({"text":{"size":[96,64],"text":"Test","points":18,"rgba":[255,255,255,255],"selectors":[selector,selector]}}),
	);
	assert!(
		animated
			.render([0, 1], &[])
			.unwrap()
			.iter()
			.all(|v| *v == 0)
	);
	let mid = animated.render([1, 4], &[]).unwrap();
	assert!(mid.iter().any(|v| *v != 0));
	assert_ne!(mid, animated.render([1, 1], &[]).unwrap());
	let mut shaped = selector.clone();
	shaped["path"] = json!([2, 32, 32, 8, 64, 56, 94, 32]);
	shaped["rotate_x"] = json!(25);
	shaped["rotate_y"] = json!(30);
	shaped["depth"] = json!(15);
	shaped["blur"] = json!(4);
	shaped["expression"] = json!({"mul":["selector_value",{"constant":0.5}]});
	let path = scene(
		json!({"text":{"size":[96,64],"text":"Test","points":18,"rgba":[255,255,255,255],"selectors":[shaped]}}),
	);
	let f = path.render([0, 1], &[]).unwrap();
	assert!(f.iter().any(|v| *v != 0));
	assert_ne!(f, path.render([1, 1], &[]).unwrap());
	let contour = |x| json!({"keys":[{"time":[0,1],"vertices":[[x,5,0,0,0,0],[x+30,5,0,0,0,0],[x+30,35,0,0,0,0],[x,35,0,0,0,0]]}]});
	for kind in [
		"union",
		"subtract",
		"intersect",
		"xor",
		"round",
		"repeat",
		"offset",
		"zig_zag",
		"twist",
		"pucker",
		"wiggle",
		"trim",
	] {
		let p = scene(
			json!({"vector":{"size":[96,64],"shapes":[{"contours":[contour(5),contour(25)],"fill":{"solid":[255,255,255,255]},"operators":[{"kind":kind,"count":2,"amount":if kind=="trim"{75}else{3},"x":10}]}]}}),
		);
		assert!(
			p.render([0, 1], &[]).unwrap().iter().any(|c| *c != 0),
			"{kind}"
		);
	}
}

#[test]
fn branch_ports_are_unique_and_topological() {
	let mut source = solid(1, [255, 0, 0, 255]);
	source["graph_output"] = json!(101);
	source["node_only"] = json!(true);
	let mut branch = json!({"id":2,"source":{"branch":{"layer":101}},"graph_position":[42.0,10.0]});
	let doc = project(json!([source, branch])).unwrap();
	assert_eq!(Project::load(doc.save()).unwrap().save(), doc.save());
	assert!(project(json!([branch, source])).is_err());
	branch["graph_output"] = json!(101);
	assert!(project(json!([source, branch])).is_err());
	branch["graph_output"] = json!(1);
	assert!(project(json!([source, branch])).is_err());
	branch["graph_output"] = json!(102);
	branch["source"]["branch"]["layer"] = json!(0);
	assert!(project(json!([source, branch])).is_ok());
}

#[test]
fn disconnected_branch_skips_media_until_a_consumer_is_visible() {
	let doc = project(json!([
		{"id":1,"node_only":true,"graph_output":10,"source":{"media":{"name":"clip","size":[1,1]}}},
		{"id":2,"node_only":true,"graph_output":20,"source":{"branch":{"layer":10}}},
		{"id":3,"start":[1,1],"source":{"branch":{"layer":20}}}
	]))
	.unwrap();
	let plan = |t| serde_json::from_slice::<Value>(&doc.plan([t, 1]).unwrap()).unwrap();
	assert_eq!(plan(0)["frames"], json!([]));
	assert_eq!(plan(1)["frames"][0]["name"], "clip");
}

#[test]
fn effect_lanes_use_layer_time_and_survive_reload() {
	let keys = json!([{"time":[0,1],"value":0},{"time":[2,1],"value":1}]);
	let mut layers = json!([{"id":1,"start":[1,1],"source":{"solid":{"size":[2,1],"rgba":[0,0,0,255]}},
		"effects":[{"type_id":"org.olivevideoeditor.Olive.ramp","params":{"stop0_pos_in":0.3},
			"vectors":{"point0_in":[0,0],"color0_in":[1,0,0,1]},
			"curves":{"point0_in[0]":keys,"color0_in[2]":keys,"stop0_pos_in":keys}}]}]);
	let doc = project(layers.clone()).unwrap();
	let loaded = Project::load(doc.save()).unwrap();
	let props: Value = serde_json::from_slice(&loaded.properties([2, 1]).unwrap()).unwrap();
	for lane in ["point0_in[0]", "color0_in[2]", "stop0_pos_in"] {
		assert_eq!(props[0][format!("fx:0:{lane}")], 0.5);
	}
	layers[0]["effects"][0]["curves"]["point0_in[2]"] = keys;
	assert!(project(layers).is_err());
}

#[test]
fn expression_loops_and_sampling() {
	for (expr, expected) in [
		(json!({"loop_out":"cycle"}), 32),
		(json!({"loop_out":"pingpong"}), 96),
		(json!({"loop_out":"offset"}), 159),
		(json!({"value_at_time":{"constant":0.5}}), 64),
		(json!({"wiggle":[3,0]}), 128),
	] {
		let p=project(json!([{"id":1,"source":{"solid":{"size":[1,1],"rgba":[255,0,0,255]}},"curves":{"opacity":[{"time":[0,1],"value":0},{"time":[1,1],"value":0.5}]},"expressions":{"opacity":expr}}])).unwrap();
		assert_eq!(p.render([5, 4], &[]).unwrap()[3], expected);
	}
}

#[test]
fn seeded_random_and_selector_math() {
	let p=project(json!([{"id":1,"source":{"solid":{"size":[1,1],"rgba":[255,255,255,255]}},"expressions":{"opacity":{"seeded":[42,true,{"random":[0.1,0.9]}]}}}])).unwrap();
	let first = p.render([0, 1], &[]).unwrap();
	assert_eq!(first, p.render([3, 1], &[]).unwrap());
	assert!((25..=230).contains(&first[3]));
	let e: super::expression::Expr = serde_json::from_value(
		json!({"mul":["selector_value",{"div":["text_index","text_total"]}]}),
	)
	.unwrap();
	assert_eq!(e.selector(0., 1, 4, 0.8), Some(40.));
}

#[test]
fn particle_field_is_seekable() {
	use super::{Rational, playback::Media, scene::gpu::Gpu};
	let Some(gpu) = Gpu::new() else {
		quercus_core::backend::skip_or_fail_gpu("particle field");
		return;
	};
	let doc = json!({"version":1,"root":{"size":[128,128],"duration":[3,1],"layers":[{"id":1,"source":{"solid":{"size":[128,128],"rgba":[0,0,0,255]}},"effects":[{"type_id":"org.olivevideoeditor.Olive.particles","params":{"spacing":16,"radius":4}}]}]}});
	let p = Project::load(&serde_json::to_vec(&doc).unwrap()).unwrap();
	let render = |t| {
		p.render_media(Rational::new(t, 1), &mut Media::default(), Some(&gpu), 1)
			.unwrap()
	};
	let a = render(0);
	assert!(a.chunks_exact(4).any(|v| v[3] > 0));
	assert_ne!(a, render(1));
	assert_eq!(a, render(0));
}

#[test]
fn counter_text_survives_save_and_backward_seek() {
	let doc = json!({"version":1,"root":{"size":[160,80],"duration":[3,1],"layers":[
		{"id":1,"source":{"text":{"size":[160,80],"text":"0","points":36,
			"align":1,"valign":1,"rgba":[255,255,255,255],
			"numbers":[{"time":[0,1],"value":0},{"time":[1,1],"value":88}]}}}
	]}});
	let original = Project::load(doc.to_string().as_bytes()).unwrap();
	let p = Project::load(original.save()).unwrap();
	let end = p.render([2,1], &[]).unwrap();
	let start = p.render([0,1], &[]).unwrap();
	assert_ne!(start, end);
	assert_eq!(end, p.render([1,1], &[]).unwrap());
	assert_eq!(start, p.render([0,1], &[]).unwrap());
}

#[test]
fn empty_child_does_not_obscure_active_siblings() {
	let p = project(json!([solid(1,[12,34,56,255]),
		{"id":2,"source":{"comp":{"size":[2,1],"duration":[4,1],"layers":[
			{"id":3,"end":[1,1],"source":{"solid":{"size":[2,1],"rgba":[255,255,255,255]}}}
		]}}}
	])).unwrap();
	assert_eq!(&p.render([0,1],&[]).unwrap()[..4], &[255;4]);
	assert_eq!(&p.render([1,1],&[]).unwrap()[..4], &[12,34,56,255]);
}
