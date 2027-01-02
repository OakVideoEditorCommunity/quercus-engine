use super::*;
use crate::{eval, ticket::MontageEffect};
use quercus_core::{PixelFormat, texture::Texture};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Effect {
	#[serde(default = "visible")]
	pub enabled: bool,
	type_id: String,
	#[serde(default)]
	params: BTreeMap<String, f64>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	param_types: BTreeMap<String, String>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	vectors: BTreeMap<String, Vec<f64>>,
	#[serde(default)]
	input: Option<String>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub sources: BTreeMap<String, u64>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	curves: BTreeMap<String, Vec<Point>>,
	#[serde(skip)]
	tracks: BTreeMap<String, KeyframeTrack>,
}
// Vector lanes share the scalar track representation. A literal scalar ID
// always wins (including plug-in parameters with brackets in their names).
fn component(name: &str) -> Option<(&str, usize)> {
	let (key, axis) = name.strip_suffix(']')?.rsplit_once('[')?;
	Some((key, axis.parse().ok()?))
}

impl Effect {
	pub(super) fn is_ramp(&self) -> bool {
		self.enabled && self.type_id == "org.olivevideoeditor.Olive.ramp"
	}
	fn motion_params(&self, native: [u32; 2], time: Rational) -> Option<[f32; 16]> {
		let mut data = [0.; 16];
		let get = |key: &str, default: f64| {
			self.params
				.get(key)
				.copied()
				.unwrap_or(default)
				.clamp(-1e6, 1e6) as f32
		};
		let color = |key: &str, def: [f32; 4]| {
			let Some(v) = self.vectors.get(key).filter(|v| v.len() == 4) else {
				return def;
			};
			std::array::from_fn(|i| v[i].clamp(-1e4, 1e4) as f32)
		};
		data[1] = native[0] as f32;
		data[2] = native[1] as f32;
		data[3] = time.to_f64() as f32;
		match self.type_id.strip_prefix("org.olivevideoeditor.Olive.")? {
			"tint" => {
				data[0] = 1.;
				data[4] = get("amount", 100.);
				data[8..12].copy_from_slice(&color("color0_in", [0., 0., 0., 1.]));
				data[12..].copy_from_slice(&color("color1_in", [1.; 4]));
			}
			"posterize" => {
				data[0] = 2.;
				data[4] = get("levels", 6.);
			}
			"vignette" => {
				data[0] = 3.;
				data[4] = get("amount", 65.);
				data[5] = get("radius", 45.);
			}
			"perspective" => {
				data[0] = 4.;
				data[4..12].copy_from_slice(&[
					get("rotate_x", 0.).to_radians(),
					get("rotate_y", 0.).to_radians(),
					get("depth", 0.),
					get("focal", 1200.).max(1.),
					get("camera_x", 0.),
					get("camera_y", 0.),
					get("light", 0.),
					get("ambient", 100.),
				]);
			}
			"particles" => {
				data[0] = 5.;
				data[4..12].copy_from_slice(&[
					get("spacing", 90.),
					get("radius", 4.),
					get("speed_x", 10.),
					get("speed_y", 60.),
					get("life", 4.),
					get("seed", 1.),
					get("gravity", 0.),
					get("mix", 0.),
				]);
				data[12..].copy_from_slice(&color("color_in", [1.; 4]));
			}
			_ => return None,
		}
		Some(data)
	}
	pub(super) fn controller(&self, time: Rational) -> Result<Option<(bool, [f32; 2])>, String> {
		let camera = match self.type_id.as_str() {
			"org.olivevideoeditor.Olive.camera" => true,
			"org.olivevideoeditor.Olive.light" => false,
			_ => return Ok(None),
		};
		let sample = self.sampled(time)?;
		let params = &sample.as_ref().unwrap_or(self).params;
		let read =
			|key: &str, d: f64| params.get(key).copied().unwrap_or(d).clamp(-1e6, 1e6) as f32;
		Ok(Some((
			camera,
			if camera {
				[read("focal", 1200.).max(1.), read("depth", 0.)]
			} else {
				[read("light", 100.), read("depth", -800.)]
			},
		)))
	}
	pub(super) fn plane(
		&self,
		time: Rational,
		size: [u32; 2],
	) -> Result<Option<[f32; 16]>, String> {
		if self.type_id != "org.olivevideoeditor.Olive.perspective" {
			return Ok(None);
		}
		let sampled = self.sampled(time)?;
		Ok(sampled.as_ref().unwrap_or(self).motion_params(size, time))
	}
	pub(super) fn animated_values(&self, time: Rational) -> impl Iterator<Item = (&str, f64)> {
		self.tracks
			.iter()
			.filter_map(move |(name, track)| match track.value_at(time) {
				Some(NodeValue::Float(v)) if v.is_finite() => Some((name.as_str(), v)),
				_ => None,
			})
	}

	pub fn validate(&mut self, earlier: &HashSet<u64>) -> Result<(), &'static str> {
		for (name, keys) in std::mem::take(&mut self.curves) {
			if !self.params.contains_key(&name)
				&& component(&name)
					.and_then(|(key, i)| self.vectors.get(key)?.get(i))
					.is_none()
			{
				return Err("effect key requires a numeric parameter");
			}
			compile_keys(self.tracks.entry(name).or_default(), keys)?;
		}
		let ports = inputs(&self.type_id);
		if self.sources.iter().any(|(name, id)| {
			!earlier.contains(id) || !ports.contains(&name.as_str())
		}) {
			return Err("invalid effect input or forward reference");
		}
		if self.enabled && ports.contains(&"blend_in") && !self.sources.contains_key("blend_in") {
			return Err("missing blend layer");
		}
		Ok(())
	}
	// The same evaluated values feed built-ins, short forms and plugin jobs.
	fn sampled(&self, time: Rational) -> Result<Option<Self>, String> {
		if self.tracks.is_empty() {
			return Ok(None);
		}
		let mut params = self.params.clone();
		let mut vectors = self.vectors.clone();
		for (name, track) in &self.tracks {
			if track.is_empty() {
				continue;
			}
			let Some(NodeValue::Float(v)) = track
				.value_at(time)
				.filter(|n| matches!(n,NodeValue::Float(v) if v.is_finite()))
			else {
				return Err("invalid effect curve".into());
			};
			if let Some(scalar) = params.get_mut(name) {
				*scalar = v;
			} else {
				let (key, i) = component(name).ok_or("invalid vector track")?;
				*vectors
					.get_mut(key)
					.and_then(|a| a.get_mut(i))
					.ok_or("invalid vector component")? = v;
			}
		}
		Ok(Some(Self {
			params,
			type_id: self.type_id.clone(),
			enabled: self.enabled,
			param_types: self.param_types.clone(),
			vectors,
			input: self.input.clone(),
			sources: self.sources.clone(),
			curves: BTreeMap::new(),
			tracks: BTreeMap::new(),
		}))
	}
	fn host(
		&self,
		image: &raster::Image,
		size: [u32; 2],
		time: Rational,
	) -> Result<Vec<u8>, String> {
		let [w, h] = size;
		let value = |key: &str, d| self.params.get(key).copied().unwrap_or(d);
		match self.type_id.as_str() {
			"blur" | "exposure" | "saturation" => {
				return Ok(filter::apply(
					image,
					size,
					value("radius", 0.).clamp(0., 128.) as usize,
					value("stops", 0.).clamp(-16., 16.),
					value("factor", 1.).clamp(0., 8.),
				));
			}
			"invert" => {
				return Ok((0..bytes(size)?)
					.step_by(4)
					.flat_map(|i| {
						let [r, g, b, a] = image.get(i);
						[255 - r, 255 - g, 255 - b, a]
					})
					.collect());
			}
			_ => {}
		}
		let src = upload(image, size, time, true)?;
		let out = self
			.plugin(src, time)?
			.to_frame()
			.map_err(|e| e.to_string())?;
		let stride = out.linesize_bytes();
		if out.format != PixelFormat::F32
			|| out.channels != 4
			|| out.width != w as i32
			|| out.height != h as i32
			|| stride < w as usize * 16
			|| out.data.len() / stride < h as usize
		{
			return Err("invalid effect output".into());
		}
		let mut result = Vec::with_capacity(bytes(size)?);
		for row in out.data.chunks_exact(stride).take(h as usize) {
			for p in row.chunks_exact(16).take(w as usize) {
				let read = |i: usize| f32::from_le_bytes(p[i..i + 4].try_into().unwrap());
				let a = read(12);
				let byte = |v: f32| (v * 255.).round() as u8;
				result.extend([0, 4, 8].map(|i| if a > 0. { byte(read(i) / a) } else { 0 }));
				result.push(byte(a));
			}
		}
		Ok(result)
	}

	fn plugin(&self, src: Texture, time: Rational) -> Result<Texture, String> {
		let fx = MontageEffect {
			type_id: self.type_id.clone(),
			enabled: true,
			params: self
				.params
				.iter()
				.map(|(k, v)| {
					let value = match self.param_types.get(k).map(String::as_str) {
						Some("int") => NodeValue::Int(v.round() as i64),
						Some("bool") => NodeValue::Boolean(*v != 0.),
						Some("choice") => NodeValue::Combo(v.round() as i64),
						_ => NodeValue::Float(*v),
					};
					(k.clone(), value)
				})
				.collect(),
			metadata: Default::default(),
			project: Default::default(),
			effect_input_id: Some(self.input.clone().unwrap_or_else(|| "Source".into())),
		};
		eval::checked_plugins(false, || Ok(eval::apply_montage_effect(src, &fx, time)))
			.map_err(|e| e.to_string())
	}
}

fn upload(
	image: &raster::Image,
	size: [u32; 2],
	time: Rational,
	premult: bool,
) -> Result<Texture, String> {
	let [w, h] = size;
	let mut frame = eval::generate_frame(time, (w as i32, h as i32), PixelFormat::F32)
		.map_err(|e| e.to_string())?;
	let stride = frame.linesize_bytes();
	for (y, row) in frame
		.data
		.chunks_exact_mut(stride)
		.take(h as usize)
		.enumerate()
	{
		for (x, p) in row.chunks_exact_mut(16).take(w as usize).enumerate() {
			let rgba = image.get((y * w as usize + x) * 4);
			let a = rgba[3] as f32 / 255.;
			for (i, c) in p.chunks_exact_mut(4).enumerate() {
				c.copy_from_slice(
					&if i == 3 {
						a
					} else {
						let v = rgba[i] as f32 / 255.;
						if premult { a * v } else { v }
					}
					.to_le_bytes(),
				)
			}
		}
	}
	Ok(Texture::Cpu(frame.into()))
}

use quercus_node::{
	factory::Factory,
	handle, jobs,
	value::{NodeValueRow, NodeValueTable, ValueType},
};
use raster::Image;

impl Effect {
	fn native(&self) -> Option<&str> {
		let id = match self.type_id.as_str() {
			"invert" => "org.olivevideoeditor.Olive.invert",
			"saturation" => "org.olivevideoeditor.Olive.saturation",
			other => other,
		};
		match id.strip_prefix("org.olivevideoeditor.Olive.")? {
			"opacity" | "clamp" | "gamma" | "invert" | "saturation" | "edgedetect" | "sharpen"
			| "mirror" | "flip" | "mosaicfilter" | "dilate" | "erode" | "swirl"
			| "whitebalance" | "wave" | "ripple" | "dirblur" | "blur" | "chromakey" | "despill"
			| "stroke" | "merge" | "keymix" | "grade" | "dropshadow" | "threewaycolor"
			| "colordifferencekey" | "colormatrix" | "colorcorrect" | "tile" | "crop"
			| "cornerpin" | "ramp" | "noise" | "checkerboard" => Some(id),
			_ => None,
		}
	}

	fn shade(
		&self,
		id: &str,
		source: Texture,
		time: Rational,
		native: [u32; 2],
		inputs: &BTreeMap<u64, Texture>,
	) -> Result<Texture, String> {
		let meta = Factory::global()
			.find(id)
			.ok_or_else(|| format!("Unregistered node {id}"))?;
		let (core, behavior) = (meta.create)();
		let mut row = NodeValueRow::new();
		for input in &core.inputs {
			if input.value_type != ValueType::Texture {
				row.insert(input.id.clone(), core.value_at_time(&input.id, -1, time));
			}
		}
		if self.type_id == "invert" {
			row.insert("invert_a_in".into(), NodeValue::Boolean(false));
		}
		for (k, v) in &self.params {
			let name = if self.type_id == "saturation" && k == "factor" {
				"saturation_in"
			} else {
				k
			};
			let input = core
				.get_input(name)
				.ok_or_else(|| format!("Unknown {id} parameter {k}"))?;
			if !matches!(
				input.value_type,
				ValueType::Boolean | ValueType::Int | ValueType::Float | ValueType::Combo
			) {
				return Err(format!("Expected a scalar input for {k}"));
			}
			row.insert(name.into(), input.default.with_scalar(input.value_type, *v));
		}
		for (k, v) in &self.vectors {
			let ty = core.input_data_type(k);
			let value = match (ty, v.as_slice()) {
				(Some(ValueType::Vec2), [x, y]) => NodeValue::Vec2([*x, *y]),
				(Some(ValueType::Vec3), [x, y, z]) => NodeValue::Vec3([*x, *y, *z]),
				(Some(ValueType::Vec4), [x, y, z, w]) => NodeValue::Vec4([*x, *y, *z, *w]),
				(Some(ValueType::Color), [r, g, b, a]) => NodeValue::Color([*r, *g, *b, *a]),
				_ => return Err(format!("Invalid vector input {k} for {id}")),
			};
			row.insert(k.clone(), value);
		}
		let mut hooks = eval::RenderEvalHooks::new();
		hooks.frame_size = Some(source.size());
		hooks.sequence_size = Some((native[0] as i32, native[1] as i32));
		for (slot, id) in &self.sources {
			let tex = inputs
				.get(id)
				.ok_or("effect input layer is inactive")?
				.clone();
			row.insert(
				slot.clone(),
				NodeValue::Texture(handle::make_owned(alpha(tex, true)?)),
			);
		}
		let main = match id {
			"org.olivevideoeditor.Olive.merge" => "base_in".into(),
			"org.olivevideoeditor.Olive.keymix" => "tex_in".into(),
			_ => core.effect_input.clone(),
		};
		row.insert(main, NodeValue::Texture(handle::make_owned(source)));
		let mut table = NodeValueTable::default();
		behavior.value(&core, &row, time, &mut table);
		let Some(NodeValue::Texture(h)) = table.get(ValueType::Texture) else {
			return Err(format!("{id} has no texture output"));
		};
		// The selected built-in returns an owned job or the input texture on bypass.
		if let Some(job) = unsafe { jobs::shader_job(h) } {
			hooks
				.process_shader_job(job)
				.ok_or_else(|| format!("Could not render native node {id}"))
		} else {
			unsafe { handle::get_checked::<Texture>(h) }
				.cloned()
				.ok_or_else(|| format!("Invalid output from {id}"))
		}
	}
}

// Only reuse deterministic native stacks whose complete input is known.
// Never infer plugin purity, or key on a GPU handle that can be recycled.
pub(super) fn static_key(
	effects: &[Effect], image: &Image<'_>, size: [u32;2], native: [u32;2],
) -> Option<[u8;32]> {
	use sha2::{Digest,Sha256};
	let mut active = false;
	for effect in effects.iter().filter(|e| e.enabled) {
		if !effect.tracks.is_empty() || !effect.sources.is_empty() { return None; }
		let kind = effect.type_id.strip_prefix("org.olivevideoeditor.Olive.");
		match kind {
			Some("gamma" | "blur" | "saturation" | "invert" | "opacity" | "clamp" |
				"sharpen" | "ramp" | "tint" | "posterize" | "vignette" | "transform" |
				"crop" | "flip" | "mirror" | "grade" | "colormatrix") => (),
			None if matches!(effect.type_id.as_str(), "invert" | "exposure" | "blur" | "saturation") => (),
			_ => return None,
		}
		active = true;
	}
	if !active { return None; }
	let mut hash = Sha256::new();
	hash.update(b"static-stack");
	for n in size.into_iter().chain(native) { hash.update(n.to_le_bytes()); }
	match image {
		Image::Solid(rgba) => { hash.update([0]); hash.update(rgba); }
		Image::Shared(data) => { hash.update([1]); hash.update(data); }
		_ => return None,
	}
	hash.update(serde_json::to_vec(effects).ok()?);
	Some(hash.finalize().into())
}

pub(super) fn run<'a>(
	effects: &[Effect],
	inputs: &BTreeMap<u64, Texture>,
	mut image: Image<'a>,
	size: [u32; 2],
	native: [u32; 2],
	time: Rational,
	gpu: Option<&gpu::Gpu>,
) -> Result<Image<'a>, String> {
	let mut pending = None;
	if gpu.is_none()
		&& effects.iter().any(|e| {
			e.enabled
				&& e.native().is_some()
				&& e.type_id.starts_with("org.")
				&& !matches!(
					e.type_id.as_str(),
					"org.olivevideoeditor.Olive.opacity" | "org.olivevideoeditor.Olive.clamp"
				)
		}) {
		return Err("Native shader effects require a supported graphics device".into());
	}
	for e in effects.iter().filter(|e| e.enabled) {
		if e.type_id == "org.olivevideoeditor.Olive.perspective" {
			continue;
		}
		let sampled = e.sampled(time)?;
		let e = sampled.as_ref().unwrap_or(e);
		if let Some(g) = gpu {
			if let Some(fx) = e.motion_params(native, time) {
				if let Some(t) = pending.take() {
					image = finish(t, gpu, size)?;
				}
				let dst = g.canvas(bytes(size)?)?;
				g.draw_fx(
					&dst,
					None,
					size,
					size,
					&image,
					[[1., 0., 0.], [0., 1., 0.]],
					1.,
					[1.; 2],
					0,
					0.,
					None,
					fx,
				)?;
				image = Image::Device(dst);
				continue;
			}
			if matches!(
				e.type_id.as_str(),
				"exposure" | "blur" | "saturation" | "org.olivevideoeditor.Olive.transform"
			) {
				if let Some(t) = pending.take() {
					image = finish(t, gpu, size)?;
				}
				let param = |key: &str, d| e.params.get(key).copied().unwrap_or(d);
				image = match e.type_id.as_str() {
					"org.olivevideoeditor.Olive.transform" => {
						// Independent stack transform, in full-resolution source pixels.
						let x = native[0] as f64 / 2. + param("anchor_x", 0.);
						let y = native[1] as f64 / 2. + param("anchor_y", 0.);
						let mut matrix = affine([
							x + param("x", 0.),
							y + param("y", 0.),
							x,
							y,
							param("scale_x", 100.) / 100.,
							param("scale_y", 100.) / 100.,
							param("rotation", 0.),
						]);
						let ratio = [
							size[0] as f64 / native[0] as f64,
							size[1] as f64 / native[1] as f64,
						];
						for i in 0..2 {
							matrix[i][2] *= ratio[i];
							matrix[i][1 - i] *= ratio[i] / ratio[1 - i];
						}
						let dst = g.canvas(bytes(size)?)?;
						g.draw(
							&dst,
							None,
							size,
							size,
							&image,
							matrix,
							(param("opacity", 100.) / 100.).clamp(0., 1.),
							[1.; 2],
							0,
							time.to_f64() as f32,
							None,
						)?;
						Image::Device(dst)
					}
					"blur" => blur(g, &image, size, param("radius", 0.).clamp(0., 128.), time)?,
					"exposure" => Image::Device(g.layer(
						&image,
						size,
						[param("stops", 0.).clamp(-16., 16.).exp2() as f32, 1.],
						None,
					)?),
					_ => Image::Device(g.layer(
						&image,
						size,
						[1., param("factor", 1.).clamp(0., 8.) as f32],
						None,
					)?),
				};
				continue;
			}
			let src = match pending.take() {
				Some(t) => t,
				None => match &image {
					Image::Device(buf) => g.unpack(buf, size)?,
					_ => g.unpack(&g.layer(&image, size, [1.; 2], None)?, size)?,
				},
			};
			let Some(id) = e.native() else {
				let result = e.plugin(alpha(src, true)?, time)?;
				pending = Some(alpha(result, false)?);
				continue;
			};
			let associated = matches!(
				id,
				"org.olivevideoeditor.Olive.opacity"
					| "org.olivevideoeditor.Olive.ramp"
					| "org.olivevideoeditor.Olive.clamp"
					| "org.olivevideoeditor.Olive.blur"
					| "org.olivevideoeditor.Olive.dirblur"
					| "org.olivevideoeditor.Olive.keymix"
					| "org.olivevideoeditor.Olive.merge"
			);
			let src = if associated { alpha(src, true)? } else { src };
			let result = e.shade(id, src, time, native, inputs)?;
			pending = Some(if associated {
				alpha(result, false)?
			} else {
				result
			});
		} else {
			if let Some(t) = pending.take() {
				image = finish(t, gpu, size)?;
			}

			image = Image::Nested(e.host(&image, size, time)?);
		}
	}
	if let Some(t) = pending {
		image = finish(t, gpu, size)?
	}
	Ok(image)
}
fn finish(tex: Texture, gpu: Option<&gpu::Gpu>, size: [u32; 2]) -> Result<Image<'static>, String> {
	if tex.size() != (size[0] as i32, size[1] as i32) {
		return Err("unexpected effect size".into());
	}
	Ok(Image::Device(gpu.ok_or("missing GPU")?.pack(&tex)?))
}

pub(super) fn blur(
	g: &gpu::Gpu,
	image: &Image,
	size: [u32; 2],
	radius: f64,
	time: Rational,
) -> Result<Image<'static>, &'static str> {
	let id = "org.olivevideoeditor.Olive.blur";
	let fx = Effect {
		enabled: true,
		type_id: id.into(),
		params: BTreeMap::from([("method_in".into(), 0.), ("radius_in".into(), radius)]),
		param_types: BTreeMap::new(),
		vectors: BTreeMap::new(),
		input: None,
		sources: BTreeMap::new(),
		curves: BTreeMap::new(),
		tracks: BTreeMap::new(),
	};
	let src = match image {
		Image::Device(buf) => g.unpack(buf, size)?,
		_ => g.unpack(&g.layer(image, size, [1.; 2], None)?, size)?,
	};
	let src = alpha(src, true).map_err(|_| "blur association failed")?;
	let out = fx
		.shade(id, src, time, size, &BTreeMap::new())
		.map_err(|_| "native blur failed")?;
	let straight = alpha(out, false).map_err(|_| "blur unassociation failed")?;
	Ok(Image::Device(g.pack(&straight)?))
}

/// Adapt straight canvas color to the existing premultiplied node contract.
pub(super) fn alpha(texture: Texture, multiply: bool) -> Result<Texture, &'static str> {
	let (id, channel) = if multiply {
		("premult", "premult_channel_in")
	} else {
		("unpremult", "unpremult_channel_in")
	};
	eval::RenderEvalHooks::new()
		.process_shader_job(&jobs::ShaderJobPayload {
			type_id: format!("org.olivevideoeditor.Olive.{id}"),
			effect_input: "tex_in".into(),
			params: NodeValueRow::from([
				(
					"tex_in".into(),
					NodeValue::Texture(handle::make_owned(texture)),
				),
				(channel.into(), NodeValue::Combo(4)),
			]),
			..Default::default()
		})
		.ok_or("alpha conversion failed")
}

pub(in crate::composition) fn inputs(id: &str) -> &'static [&'static str] {
	match id {
		"org.olivevideoeditor.Olive.merge" => &["blend_in"],
		"org.olivevideoeditor.Olive.keymix" => &["blend_in", "mask_in"],
		"org.olivevideoeditor.Olive.chromakey" | "org.olivevideoeditor.Olive.colordifferencekey" => &["core_in", "garbage_in"],
		_ => &[],
	}
}
