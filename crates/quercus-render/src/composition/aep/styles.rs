//! Only explicit matches are translated. Never resolve file-provided plugin IDs.
use super::*;
fn scalar(group: &Chunk, key: &str, i: usize) -> Option<f64> {
	number(group.named(key)?.get(b"cdat")?, i * 8)
}
pub(super) fn shape(layer: &Chunk, canvas: [u16; 2]) -> Option<Value> {
	let root = layer.child(b"tdgp")?.named("ADBE Root Vectors Group")?;
	let mut shapes = vec![];
	let center = [1., 0., 0., 1., canvas[0] as f64 / 2., canvas[1] as f64 / 2.];
	collect(root, center, &mut shapes, 0);
	(!shapes.is_empty()).then(|| json!({"vector":{"size":canvas,"shapes":shapes}}))
}

// AE stores groups front to back. Compose their static transforms before
// handing contours to the normal vector rasterizer.
fn collect(content: &Chunk, parent: [f64; 6], out: &mut Vec<Value>, depth: usize) {
	if depth > 12 || out.len() >= 64 {
		return;
	}
	let [a, b, c, d, x, y] = parent;
	for pair in content.children.windows(2).rev() {
		if pair[0].tag != b"tdmn" || string(pair[0].data) != "ADBE Vector Group" {
			continue;
		}
		let g = &pair[1];
		let Some(children) = g.named("ADBE Vectors Group") else {
			continue;
		};
		let read = |key: &str, i, default| {
			g.named("ADBE Vector Transform Group")
				.and_then(|tr| scalar(tr, key, i))
				.unwrap_or(default)
		};
		let (s, r) = read("ADBE Vector Rotation", 0, 0.).to_radians().sin_cos();
		let sx = read("ADBE Vector Scale", 0, 1.);
		let sy = read("ADBE Vector Scale", 1, 1.);
		let ax = read("ADBE Vector Anchor", 0, 0.);
		let ay = read("ADBE Vector Anchor", 1, 0.);
		let px = read("ADBE Vector Position", 0, 0.) - ax * r * sx + ay * s * sy;
		let py = read("ADBE Vector Position", 1, 0.) - ax * s * sx - ay * r * sy;
		let mat = [
			(a * r + c * s) * sx,
			(b * r + d * s) * sx,
			(c * r - a * s) * sy,
			(d * r - b * s) * sy,
			x + a * px + c * py,
			y + b * px + d * py,
		];
		if mat.iter().all(|v| v.is_finite() && v.abs() < 1e7) {
			collect(children, mat, out, depth + 1)
		}
	}
	if out.len() < 64 {
		if let Some(shape) = vector(content, parent) {
			out.push(shape)
		}
	}
}

fn primitive(props: &Chunk, kind: &str) -> Option<Vec<[f64; 6]>> {
	let read = |key: &str, i, default| {
		scalar(props, &format!("ADBE Vector {kind} {key}"), i).unwrap_or(default)
	};
	let x = read("Position", 0, 0.);
	let y = read("Position", 1, 0.);
	if kind == "Star" {
		let polygon = read("Type", 0, 1.) == 2.;
		let count = read("Points", 0, 5.).floor() as usize;
		if !(3..=256).contains(&count) {
			return None;
		}
		let n = if polygon { count } else { count * 2 };
		let start = read("Rotation", 0, 0.).to_radians();
		return Some(
			(0..n)
				.map(|i| {
					let (sin, cos) =
						(start + std::f64::consts::TAU * i as f64 / n as f64).sin_cos();
					let outer = polygon || i % 2 == 0;
					let radius = if outer {
						read("Outer Radius", 0, 100.)
					} else {
						read("Inner Radius", 0, 50.)
					};
					let round = read(
						if outer {
							"Outer Roundess"
						} else {
							"Inner Roundess"
						},
						0,
						0.,
					) / 100.;
					let h = round * radius * if polygon { 0.25 } else { 0.47829 };
					[
						x + sin * radius,
						y - cos * radius,
						-cos * h,
						-sin * h,
						cos * h,
						sin * h,
					]
				})
				.collect(),
		);
	}
	let w = read("Size", 0, 100.).abs() / 2.;
	let h = read("Size", 1, 100.).abs() / 2.;
	let k = 0.5522847498307936;
	if kind == "Ellipse" {
		return Some(vec![
			[x, y - h, -w * k, 0., w * k, 0.],
			[x + w, y, 0., -h * k, 0., h * k],
			[x, y + h, w * k, 0., -w * k, 0.],
			[x - w, y, 0., h * k, 0., -h * k],
		]);
	}
	if kind != "Rect" {
		return None;
	}
	let r = read("Roundness", 0, 0.).clamp(0., w.min(h));
	let t = r * k;
	Some(vec![
		[x - w + r, y - h, -t, 0., 0., 0.],
		[x + w - r, y - h, 0., 0., t, 0.],
		[x + w, y - h + r, 0., -t, 0., 0.],
		[x + w, y + h - r, 0., 0., 0., t],
		[x + w - r, y + h, t, 0., 0., 0.],
		[x - w + r, y + h, 0., 0., -t, 0.],
		[x - w, y + h - r, 0., t, 0., 0.],
		[x - w, y - h + r, 0., 0., 0., -t],
	])
}
pub(super) fn style(layer: &Chunk) -> Option<(f64, [u8; 4], u8, u16)> {
	let b = layer
		.child(b"tdgp")?
		.named("ADBE Text Properties")?
		.named("ADBE Text Document")?
		.get(b"btdk")?;
	let cos = String::from_utf8_lossy(b);
	let style = cos
		.rsplit_once("/1 [ << /0 << /0 (")?
		.1
		.split_once("/6 << /0 [ <<")?
		.1
		.split_once("/6 << /0 ")?
		.1;
	let points = style
		.split_once("/1 ")?
		.1
		.split_whitespace()
		.next()?
		.parse::<f64>()
		.ok()?;
	if !(0.1..=2048.).contains(&points) {
		return None;
	}
	let mut rgba = [255; 4];
	if let Some((_, paint)) = style.split_once("/53 << /99 /SimplePaint /0 << /0 1 /1 [ ") {
		for (k, v) in [3, 0, 1, 2].into_iter().zip(paint.split_whitespace()) {
			rgba[k] = (v.parse::<f64>().ok()? * 255.).round() as u8
		}
	}
	let paragraph = cos
		.rsplit_once("/1 [ << /0 << /0 (")?
		.1
		.split_once("/5 << /0 [ << /0 << /0 << /0 (")
		.and_then(|(_, s)| s.split_once("/5 << /0 "))
		.map(|p| p.1)
		.unwrap_or("");
	let align = match paragraph.split_whitespace().next() {
		Some("1") => 2,
		Some("2") => 1,
		_ => 0,
	};
	// PostScript font names in the story font table are UTF-16BE.
	let bold = b.windows(10).any(|w| w == b"\0-\0B\0o\0l\0d") || style.contains("/2 true ");
	Some((points, rgba, align, if bold { 700 } else { 400 }))
}
fn path(group: &Chunk, size: [f64; 2], invert: bool) -> Option<Value> {
	let shapes = group.named("ADBE Mask Shape")?.child(b"omks")?;
	let (vertices, closed) = geometry(shapes, size)?;
	if !closed {
		return None;
	}
	let feather = scalar(group, "ADBE Mask Feather", 0)
		.unwrap_or(0.)
		.clamp(0., 128.);
	Some(json!({"keys":[{"time":[0,1],"vertices":vertices}],"invert":invert,"feather":feather}))
}
fn geometry(shapes: &Chunk, size: [f64; 2]) -> Option<(Vec<[f64; 6]>, bool)> {
	let shape = shapes.child(b"shap")?;
	let h = shape.get(b"shph")?;
	let closed = h.get(3)? & 8 == 0;
	let data = shape.child(b"list")?.get(b"ldat")?;
	if data.len() % 24 != 0 || !(2..=4096).contains(&(data.len() / 24)) {
		return None;
	}
	let float = |b: &[u8], i| Some(f32::from_bits(word(b, i)?) as f64);
	let coord = |i: usize, k: usize| {
		let min = float(h, 4 + k * 4)?;
		let max = float(h, 12 + k * 4)?;
		let v = size[k] * (min + (max - min) * float(data, i % data.len() + k * 4)?);
		(v.abs() < 500000.).then_some(v)
	};
	let mut vertices = vec![];
	for i in (0..data.len()).step_by(24) {
		let x = coord(i, 0)?;
		let y = coord(i, 1)?;
		let prev = i + data.len() - 8;
		vertices.push([
			x,
			y,
			coord(prev, 0)? - x,
			coord(prev, 1)? - y,
			coord(i + 8, 0)? - x,
			coord(i + 8, 1)? - y,
		]);
	}
	Some((vertices, closed))
}
fn paint(content: &Chunk, kind: &str) -> Option<[u8; 4]> {
	let paint = content.named(&format!("ADBE Vector Graphic - {kind}"))?;
	let mut rgba = [255; 4];
	if let Some(data) = paint
		.named(&format!("ADBE Vector {kind} Color"))
		.and_then(|v| v.get(b"cdat"))
	{
		for (i, k) in [1, 2, 3, 0].into_iter().enumerate() {
			rgba[i] = (number(data, k * 8)? * 255.).round() as u8;
		}
	}
	rgba[3] = (rgba[3] as f64
		* scalar(paint, &format!("ADBE Vector {kind} Opacity"), 0).unwrap_or(1.))
	.round() as u8;
	Some(rgba)
}
fn vector(content: &Chunk, transform: [f64; 6]) -> Option<Value> {
	let mut contours = vec![];
	for pair in content
		.children
		.windows(2)
		.filter(|p| p[0].tag == b"tdmn")
		.take(256)
	{
		let label = string(pair[0].data);
		let Some(kind) = label.strip_prefix("ADBE Vector Shape - ") else {
			continue;
		};
		let (vertices, closed) = if kind == "Group" {
			geometry(pair[1].named("ADBE Vector Shape")?.child(b"omks")?, [1.; 2])?
		} else if let Some(points) = primitive(&pair[1], kind) {
			(points, true)
		} else {
			continue;
		};
		if vertices
			.iter()
			.flatten()
			.all(|v| v.is_finite() && v.abs() < 1e7)
		{
			contours.push(json!({"closed":closed,"keys":[{"time":[0,1],"vertices":vertices}]}));
		}
		if contours.len() >= 64 {
			break;
		}
	}
	if contours.is_empty() {
		return None;
	}
	let mut shape = json!({"contours":contours,"transform":transform});
	if let Some(c) = paint(content, "Fill") {
		shape["fill"] = json!({"solid":c});
	}
	if let Some(c) = paint(content, "Stroke") {
		let stroke = content.named("ADBE Vector Graphic - Stroke")?;
		let width = scalar(stroke, "ADBE Vector Stroke Width", 0).unwrap_or(2.);
		let cap = match scalar(stroke, "ADBE Vector Stroke Line Cap", 0).unwrap_or(1.) as u8 {
			2 => "round",
			3 => "square",
			_ => "butt",
		};
		let join = match scalar(stroke, "ADBE Vector Stroke Line Join", 0).unwrap_or(1.) as u8 {
			2 => "round",
			3 => "bevel",
			_ => "miter",
		};
		let miter = scalar(stroke, "ADBE Vector Stroke Miter Limit", 0)
			.unwrap_or(4.)
			.clamp(1., 1000.);
		if width > 0. {
			shape["stroke"] = json!({"width":width.clamp(0.01,4096.),"cap":cap,"join":join,"miter_limit":miter,"brush":{"solid":c}});
		}
	}
	if shape["fill"].is_null() && shape["stroke"].is_null() {
		return None;
	}
	Some(shape)
}
pub(super) fn apply(
	layer: &Chunk,
	result: &mut Value,
	size: [f64; 2],
	notes: &mut Vec<String>,
	start: f64,
	stretch: f64,
	budget: &mut usize,
) {
	let Some(group) = layer.child(b"tdgp") else {
		return;
	};
	if let Some(masks) = group.named("ADBE Mask Parade") {
		let mut out = vec![];
		for pair in masks.children.windows(2).filter(|p| p[0].tag == b"mkif") {
			let mode = short(pair[0].data, 6);
			if mode == Some(0) {
				continue;
			}
			if out.len() < 64 && (matches!(mode, Some(2 | 3)) || mode == Some(1) && out.is_empty())
			{
				if let Some(m) = path(
					&pair[1],
					size,
					(pair[0].data.first() == Some(&1)) ^ (mode == Some(2)),
				) {
					out.push(m);
					continue;
				}
			}
			notes.push("Unsupported mask geometry or operation omitted".into());
		}
		if !out.is_empty() {
			result["masks"] = json!(out);
			notes.push("Mask uses first shape and uniform feather".into())
		}
	}
	if let Some(fx) = group.named("ADBE Effect Parade") {
		let mut out = vec![];
		for pair in fx
			.children
			.windows(2)
			.filter(|p| p[0].tag == b"tdmn" && p[1].tag == b"sspc")
		{
			let id = string(pair[0].data);
			let value = |i| scalar(pair[1].child(b"tdgp")?, &format!("{id}-{i:04}"), 0);
			// Effect colours are stored as A,R,G,B doubles in byte units.
			let color = |slot, default: [f64; 4]| {
				let read = |i| {
					scalar(pair[1].child(b"tdgp")?, &format!("{id}-{slot:04}"), i)
						.map(|v| (v / 255.).clamp(0., 1.))
				};
				let mut rgba = default;
				for (c, i) in rgba.iter_mut().zip([1, 2, 3, 0]) {
					*c = read(i).unwrap_or(*c);
				}
				rgba
			};
			let ramp_color = |slot, default| {
				let rgba = color(slot, default);

				use quercus_core::colormath::{SourcePrimaries, SourceTransfer, decode_to_acescg};
				let mut samples = rgba.map(|v| v as f32);
				decode_to_acescg(
					&mut samples,
					SourcePrimaries::Bt709,
					SourceTransfer::SdrGamma,
				);
				samples.map(f64::from)
			};
			let point = |slot, y| {
				let coord = |i| {
					pair[1]
						.child(b"tdgp")
						.and_then(|g| scalar(g, &format!("{id}-{slot:04}"), i))
				};
				[
					(coord(0).unwrap_or(0.5) - 0.5) * size[0],
					(coord(1).unwrap_or(y) - 0.5) * size[1],
				]
			};
			let animated_slot = |slot| {
				pair[1]
					.child(b"tdgp")?
					.named(&format!("{id}-{slot:04}"))?
					.child(b"list")
			};
			if result["source"].get("solid").is_some() {
				if id == "VIDEOCOPILOT OpticalFlares" {
					result["enabled"] = json!(false);
					notes.push("Optical Flares unavailable, solid carrier disabled".into());
					continue;
				}
				if id == "ADBE Numbers2" && value(4).unwrap_or(0.) == 0. {
					let mut keys = json!({});
					if let Some(prop) = pair[1]
						.child(b"tdgp")
						.and_then(|g| g.named("ADBE Numbers2-0003"))
					{
						if let Some(list) = prop.child(b"list") {
							let _ = animated(
								prop,
								list,
								&["number"],
								8,
								start,
								stretch,
								|_| 1.,
								budget,
								&mut keys,
							);
						}
					}
					let initial = value(3).or_else(|| keys["number"][0]["value"].as_f64());
					if let Some(n) = initial {
						let px = value(6).unwrap_or(48.).clamp(1., 2048.);
						let mut text = json!({"size":size.map(|s|s as u32),"points":px*0.75,"text":format!("{n:.0}"),"weight":700,"align":1,"valign":1,"rgba":[255,255,255,255]});
						if keys["number"].is_array() {
							text["numbers"] = keys["number"].take();
						}
						result["source"] = json!({"text":text});
						notes.push("Numbers approximated with centered integer text".into());
						continue;
					}
				}
			}
			let mapped = match id.as_str() {
				"ADBE Tint" => Some(
					json!({"type_id":"org.olivevideoeditor.Olive.tint","params":{"amount":value(3).unwrap_or(100.)},"vectors":{"color0_in":color(1,[0.,0.,0.,1.]),"color1_in":color(2,[1.;4])}}),
				),
				"ADBE Ramp" => Some(json!({"type_id":"org.olivevideoeditor.Olive.ramp",
 "params":{"ramp_mode_in":if value(5)==Some(2.) {1}else{0}},
 "vectors":{"point0_in":point(1,0.),"point1_in":point(3,1.),"color0_in":ramp_color(2,[0.,0.,0.,1.]),"color1_in":ramp_color(4,[1.;4])}})),
				"ADBE Drop Shadow" if value(6).unwrap_or(0.) == 0. => {
					Some(json!({"type_id":"org.olivevideoeditor.Olive.dropshadow",
 "params":{"opacity_in":(value(2).unwrap_or(127.5)/255.).clamp(0.,1.),"angle_in":value(3).unwrap_or(135.),"distance_in":value(4).unwrap_or(5.),"radius_in":value(5).unwrap_or(0.)},
 "vectors":{"color_in":color(1,[0.,0.,0.,1.])}}))
				}
				"ADBE Invert" => Some(json!({"type_id":"invert"})),
				"ADBE Gaussian Blur 2" | "ADBE Fast Blur" => value(1)
					.or_else(|| animated_slot(1).map(|_| 0.))
					.map(|v| json!({"type_id":"blur","params":{"radius":v.clamp(0.,128.)}})),
				"ADBE Exposure2" => value(2)
					.or_else(|| animated_slot(2).map(|_| 0.))
					.map(|v| json!({"type_id":"exposure","params":{"stops":v}})),
				_ => None,
			};
			if let Some(mut effect) = mapped.filter(|_| out.len() < 64) {
				let mut lanes = json!({});
				for slot in 1..=8 {
					let Some(list) = animated_slot(slot) else {
						continue;
					};
					let Some(prop) = pair[1]
						.child(b"tdgp")
						.and_then(|g| g.named(&format!("{id}-{slot:04}")))
					else {
						continue;
					};
					let (axes, offset, factor): (&[&str], usize, [f64; 4]) =
						match (id.as_str(), slot) {
							("ADBE Tint", 3) => (&["amount"], 8, [1.; 4]),
							("ADBE Ramp", 1) => (
								&["point0_in[0]", "point0_in[1]"],
								56,
								[size[0], size[1], 1., 1.],
							),
							("ADBE Ramp", 3) => (
								&["point1_in[0]", "point1_in[1]"],
								56,
								[size[0], size[1], 1., 1.],
							),
							("ADBE Tint", 1) | ("ADBE Ramp", 2) => (
								&[
									"color0_in[3]",
									"color0_in[0]",
									"color0_in[1]",
									"color0_in[2]",
								],
								8,
								[1. / 255.; 4],
							),
							("ADBE Tint", 2) | ("ADBE Ramp", 4) => (
								&[
									"color1_in[3]",
									"color1_in[0]",
									"color1_in[1]",
									"color1_in[2]",
								],
								8,
								[1. / 255.; 4],
							),
							("ADBE Drop Shadow", 1) => (
								&["color_in[3]", "color_in[0]", "color_in[1]", "color_in[2]"],
								8,
								[1. / 255.; 4],
							),
							("ADBE Drop Shadow", 2) => (&["opacity_in"], 8, [1. / 255.; 4]),
							("ADBE Drop Shadow", 3) => (&["angle_in"], 8, [1.; 4]),
							("ADBE Drop Shadow", 4) => (&["distance_in"], 8, [1.; 4]),
							("ADBE Drop Shadow", 5) => (&["radius_in"], 8, [1.; 4]),
							("ADBE Exposure2", 2) => (&["stops"], 8, [1.; 4]),
							("ADBE Gaussian Blur 2" | "ADBE Fast Blur", 1) => {
								(&["radius"], 8, [1.; 4])
							}
							_ => {
								notes.push(format!("{id}: unsupported animated slot {slot}"));
								continue;
							}
						};
					let mut temp = json!({});
					if animated(
						prop,
						list,
						axes,
						offset,
						start,
						stretch,
						|i| factor[i],
						budget,
						&mut temp,
					)
					.is_none()
					{
						notes.push(format!("{id}: skipped invalid animation in slot {slot}"));
						continue;
					}
					for (i, &axis) in axes.iter().enumerate() {
						if offset == 56 {
							for key in temp[axis].as_array_mut().into_iter().flatten() {
								key["value"] =
									json!(key["value"].as_f64().unwrap_or_default() - size[i] / 2.);
							}
						}
						lanes[axis] = temp[axis].take();
					}
				}
				if lanes.as_object().is_some_and(|o| !o.is_empty()) {
					effect["curves"] = lanes;
				}
				out.push(effect);
				notes.push(format!("Approximate effect: {id}"))
			} else {
				notes.push(format!("Effect omitted: {id}"))
			}
		}
		if !out.is_empty() {
			result["effects"] = json!(out)
		}
	}
}
