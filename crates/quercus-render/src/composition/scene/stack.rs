use super::*;
use crate::{eval, ticket::MontageEffect};
use quercus_core::{texture::Texture, PixelFormat};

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
impl Effect {
	pub fn validate(&mut self, earlier: &HashSet<u64>) -> Result<(), &'static str> {
		for (name, keys) in std::mem::take(&mut self.curves) {
			if !self.params.contains_key(&name) {
				return Err("effect key requires a numeric parameter");
			}
			compile_keys(self.tracks.entry(name).or_default(), keys)?;
		}
		let keyer = matches!(
			self.type_id.as_str(),
			"org.olivevideoeditor.Olive.chromakey"
				| "org.olivevideoeditor.Olive.colordifferencekey"
		);
		let keymix = self.type_id == "org.olivevideoeditor.Olive.keymix";
		let merge = self.type_id == "org.olivevideoeditor.Olive.merge";
		if self.sources.iter().any(|(name, id)| {
			!earlier.contains(id)
				|| !((keymix || merge) && name == "blend_in"
					|| keymix && name == "mask_in"
					|| keyer && matches!(name.as_str(), "garbage_in" | "core_in"))
		}) {
			return Err("invalid effect input or forward reference");
		}
		if self.enabled && (keymix || merge) && !self.sources.contains_key("blend_in") {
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
			params.insert(name.clone(), v);
		}
		Ok(Some(Self {
			params,
			type_id: self.type_id.clone(),
			enabled: self.enabled,
			param_types: self.param_types.clone(),
			vectors: self.vectors.clone(),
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
				))
			}
			"invert" => {
				return Ok((0..bytes(size)?)
					.step_by(4)
					.flat_map(|i| {
						let [r, g, b, a] = image.get(i);
						[255 - r, 255 - g, 255 - b, a]
					})
					.collect())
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
						if premult {
							a * v
						} else {
							v
						}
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
		let sampled = e.sampled(time)?;
		let e = sampled.as_ref().unwrap_or(e);
		if let Some(g) = gpu {
			if matches!(e.type_id.as_str(), "exposure" | "blur" | "saturation") {
				if let Some(t) = pending.take() {
					image = finish(t, gpu, size)?;
				}
				let param = |key: &str, d| e.params.get(key).copied().unwrap_or(d);
				image = match e.type_id.as_str() {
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
