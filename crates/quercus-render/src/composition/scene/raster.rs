use super::super::playback::Media;
use super::super::playback::Target;
use super::*;
use std::collections::HashMap;
use std::sync::Arc;

fn compose(p: Matrix, m: Matrix) -> Matrix {
	p.map(|[a, b, c]| {
		[
			a * m[0][0] + b * m[1][0],
			a * m[0][1] + b * m[1][1],
			a * m[0][2] + b * m[1][2] + c,
		]
	})
}

pub(super) enum Image<'a> {
	Device(quercus_core::backend::compute::Buffer),
	Solid([u8; 4]),
	Pixels(&'a [u8]),
	Nested(Vec<u8>),
	Shared(Arc<[u8]>),
}
impl<'a> Image<'a> {
	fn output(
		self,
		gpu: Option<&gpu::Gpu>,
		size: [u32; 2],
		target: Target,
	) -> Result<Vec<u8>, &'static str> {
		match self {
			Self::Device(buf) => gpu.ok_or("missing GPU")?.deliver(&buf, size, target),
			Self::Nested(data) => Ok(data),
			_ => Err("invalid canvas"),
		}
	}
	pub(super) fn texture(
		texture: quercus_core::texture::Texture,
		gpu: Option<&gpu::Gpu>,
		size: [u32; 2],
		aces: bool,
	) -> Result<Self, &'static str> {
		use quercus_core::{colormath, texture::Texture};
		if texture.size() != (size[0] as i32, size[1] as i32) {
			return Err("unexpected footage size");
		}
		if let Some(gpu) = gpu {
			if !aces {
				return Err("composition requires ACEScg footage");
			}
			return Ok(Self::Device(gpu.pack(&texture)?));
		}
		let mut f = if let Texture::Cpu(f) = texture {
			std::sync::Arc::unwrap_or_clone(f)
		} else {
			texture.to_frame().map_err(|_| "footage readback")?
		};
		let mut data = vec![0; bytes(size)?];
		let working = if aces {
			colormath::WorkingColorSpace::AcesCg
		} else {
			colormath::WorkingColorSpace::SrgbLegacy
		};
		crate::eval::display::write_rgba8(&mut f, working, Default::default(), &mut data)?;
		Ok(Self::Nested(data))
	}

	// Interpolate in premultiplied space to prevent colored fringes.
	fn sample(&self, [w, h]: [u32; 2], u: f64, v: f64) -> [u8; 4] {
		if let Self::Solid(c) = self {
			return *c;
		}
		let x = (u - 0.5).max(0.);
		let y = (v - 0.5).max(0.);
		let i = x as u32;
		let j = y as u32;
		let at = |i: u32, j: u32| self.get(((j.min(h - 1) * w + i.min(w - 1)) * 4) as usize);
		let dx = x.fract();
		let dy = y.fract();
		if dx == 0. && dy == 0. {
			return at(i, j);
		}
		let mut rgb = [0.; 3];
		let mut alpha = 0.;
		for (p, k) in [
			(at(i, j), (1. - dx) * (1. - dy)),
			(at(i + 1, j), dx * (1. - dy)),
			(at(i, j + 1), (1. - dx) * dy),
			(at(i + 1, j + 1), dx * dy),
		] {
			let a = unit(p[3]) * k;
			alpha += a;
			for c in 0..3 {
				rgb[c] += a * unit(p[c])
			}
		}
		if alpha == 0. {
			return [0; 4];
		}
		[
			quantize(rgb[0] / alpha),
			quantize(rgb[1] / alpha),
			quantize(rgb[2] / alpha),
			quantize(alpha),
		]
	}
	pub(super) fn get(&self, i: usize) -> [u8; 4] {
		let data = match self {
			Self::Device(_) => unreachable!("GPU image must be materialized before CPU sampling"),
			Self::Solid(c) => return *c,
			Self::Pixels(d) => *d,
			Self::Nested(d) => d.as_slice(),
			Self::Shared(d) => d.as_ref(),
		};
		data[i..i + 4].try_into().unwrap()
	}
}
fn unit(v: u8) -> f64 {
	f64::from(v) / 255.
}
fn quantize(v: f64) -> u8 {
	(255. * v.clamp(0., 1.)).round() as u8
}
fn over(dst: &mut [u8], src: [u8; 4], opacity: f64, mode: Blend) {
	if src[3] == 255 && opacity == 1. && matches!(mode, Blend::Normal) {
		dst.copy_from_slice(&src);
		return;
	}
	let a = unit(src[3]) * opacity;
	if a == 0. {
		return;
	}
	let b = unit(dst[3]);
	let alpha = a + b * (1. - a);
	for i in 0..3 {
		let s = unit(src[i]);
		let d = unit(dst[i]);
		let mixed = match mode {
			Blend::Normal => s,
			Blend::Multiply => s * d,
			Blend::Screen => s + d - s * d,
			Blend::Add => (s + d).min(1.),
			_ => unreachable!("GPU blend"),
		};
		dst[i] = quantize((a * ((1. - b) * s + b * mixed) + (1. - a) * b * d) / alpha);
	}
	dst[3] = quantize(alpha);
}
fn mask(m: Matte, p: &[u8]) -> f64 {
	let a = unit(p[3]);
	let value = match m {
		Matte::Alpha | Matte::InvertedAlpha => a,
		_ => a * (0.2126 * unit(p[0]) + 0.7152 * unit(p[1]) + 0.0722 * unit(p[2])),
	};
	if matches!(m, Matte::InvertedAlpha | Matte::InvertedLuma) {
		1. - value
	} else {
		value
	}
}
struct Pass<'a> {
	// Local to one sample and device. Parent transforms and masks remain independent.
	children: HashMap<([u8; 32], i64, i64), (usize, usize, quercus_core::backend::compute::Buffer)>,
	child_bytes: usize,
	gpu: Option<&'a gpu::Gpu>,
	media: Option<&'a mut Media>,
	error: Option<String>,
	input: Option<&'a [u8]>,
	requests: Vec<serde_json::Value>,
	remaining: usize,
	divider: u32,
}
impl Pass<'_> {
	fn paint(
		&mut self,
		scene: &Composition<Content>,
		time: Rational,
	) -> Result<Image<'static>, &'static str> {
		let canvas_size = scene.size().map(|n| n.div_ceil(self.divider));
		let len = bytes(canvas_size)?;
		let render = self.input.is_some() || self.media.is_some();
		let mut canvas = if render && self.gpu.is_none() {
			vec![0; len]
		} else {
			vec![]
		};
		if time.numerator() < 0 || time >= scene.duration {
			return Ok(Image::Nested(if render { vec![0; len] } else { vec![] }));
		}
		let device_canvas = self.gpu.map(|g| g.canvas(len)).transpose()?;
		let mut device_matte = None;
		let mut matte = Vec::new();
		let samples = scene.sample(time).map_err(|_| "invalid animation")?;
		let world = world_matrices(&samples)?;
		let mut camera = None;
		let mut light = None;
		for (i, s) in samples
			.iter()
			.enumerate()
			.filter(|(_, s)| s.visible && matches!(s.source.kind, Kind::Null))
		{
			let m = world[&s.id];
			let pos = [m[0][2] as f32, m[1][2] as f32];
			for e in s.source.effects.iter().filter(|e| e.enabled) {
				if let Some((is_camera, params)) = e
					.controller(time - scene.layers[i].start)
					.map_err(|_| "invalid controller")?
				{
					if is_camera {
						camera = Some((pos, params));
					} else {
						light = Some((pos, params));
					}
				}
			}
		}
		let mut inputs: BTreeMap<u64, (quercus_core::backend::compute::Buffer, [u32; 2])> =
			BTreeMap::new();
		let mut last_use = BTreeMap::new();
		// Walk backwards from visible outputs. Planning and rendering must
		// skip the same disconnected sources, including packed frame inputs.
		let mut needed = vec![false; samples.len()];
		for (i, s) in samples.iter().enumerate().rev().filter(|(_, s)| s.visible) {
			let mask = scene
				.layers
				.get(i + 1)
				.is_some_and(|l| l.source.matte.is_some());
			if s.source.node_only
				&& !mask
				&& !last_use.contains_key(&s.id)
				&& !s
					.source
					.graph_output
					.is_some_and(|id| last_use.contains_key(&id))
			{
				continue;
			}
			needed[i] = true;
			if let Kind::Branch(id) = &s.source.kind {
				last_use.entry(*id).or_insert(i);
			}
			for effect in s.source.effects.iter().filter(|e| e.enabled) {
				for id in effect.sources.values() {
					last_use.entry(*id).or_insert(i);
				}
			}
		}
		let layer_index: HashMap<_, _> = scene
			.layers
			.iter()
			.enumerate()
			.map(|(i, l)| (l.id, i))
			.collect();
		for (i, sample) in samples.into_iter().enumerate() {
			let content = sample.source;
			let mut matrix = world[&sample.id];
			let is_mask = scene
				.layers
				.get(i + 1)
				.is_some_and(|n| n.source.matte.is_some());
			let old_matte = device_matte.take();
			if is_mask {
				device_matte = self.gpu.map(|g| g.canvas(len)).transpose()?
			}
			let previous = std::mem::take(&mut matte);
			let dst = if is_mask {
				if render && self.gpu.is_none() {
					matte.resize(len, 0)
				}
				&mut matte
			} else {
				&mut canvas
			};
			if !needed[i] {
				continue;
			}
			let mut plane = [0f32; 16];
			for e in content.effects.iter().filter(|e| e.enabled) {
				if let Some(mut p) = e
					.plane(time - scene.layers[i].start, scene.size)
					.map_err(|_| "invalid plane")?
				{
					if plane[0] != 0. {
						return Err("only one perspective plane per layer");
					}
					let center = [p[1] * 0.5, p[2] * 0.5];
					if let Some((pos, [focal, z])) = camera {
						p[7] = focal;
						p[6] -= z;
						p[8] += pos[0] - center[0];
						p[9] += pos[1] - center[1];
					}
					p[3] = p[10];
					p[10] = p[11];
					p[11] = -1e6;
					p[14] = center[0];
					p[15] = center[1];
					if let Some((pos, [power, z])) = light {
						p[3] += power;
						p[11] = z;
						p[14] = pos[0];
						p[15] = pos[1];
					}
					plane = p;
				}
			}
			let projection = |m: Matrix| {
				let mut p = plane;
				p[12] = m[0][2] as f32;
				p[13] = m[1][2] as f32;
				p
			};
			if render
				&& self.gpu.is_none()
				&& (plane[0] != 0.
					|| content.shutter.is_some()
					|| content.blend as u32 > 3
					|| matches!(content.kind, Kind::Adjustment))
			{
				return Err("layer requires GPU composition");
			}
			let t = sample.source_time;
			let (size, image) = match &content.kind {
				Kind::Audio(_) | Kind::Null => continue,
				Kind::Branch(id) => {
					if !render {
						continue;
					}
					let Some((buffer, _)) = inputs.get(id) else {
						continue;
					};
					(canvas_size, Image::Device(buffer.clone()))
				}
				Kind::Adjustment => {
					if !render {
						continue;
					}
					let input = Image::Device(
						device_canvas
							.as_ref()
							.ok_or("adjustment requires GPU")?
							.clone(),
					);
					let g = self.gpu.unwrap();
					(
						canvas_size,
						Image::Device(g.layer(&input, canvas_size, [1.; 2], None)?),
					)
				}
				Kind::Vector(v) => {
					if !render {
						continue;
					}
					let size = v.size.map(|n| n.div_ceil(self.divider));
					(
						size,
						match self.gpu {
							Some(g) => {
								Image::Device(g.vector(v, size, time - scene.layers[i].start)?)
							}
							None => Image::Nested(v.draw(time - scene.layers[i].start, size)?),
						},
					)
				}
				Kind::Art(art) => {
					if !render {
						continue;
					}
					(art.size, art.image(time - scene.layers[i].start, self.gpu)?)
				}
				Kind::Solid(size, c) => (size.map(|v| v.div_ceil(self.divider)), Image::Solid(*c)),
				Kind::Media(size, name) => {
					let count = super::media_bytes(*size)?;
					if let Some(media) = self.media.as_mut() {
						let mut scaled = size.map(|v| v.div_ceil(self.divider));
						if let Some(gpu) = self.gpu {
							scaled = gpu.media_extent(scaled)?;
						}
						let data =
							media
								.fetch(name, scaled, t, self.gpu.is_some())
								.map_err(|err| {
									self.error = Some(err);
									"media failure"
								})?;
						(
							scaled,
							Image::texture(
								data,
								self.gpu,
								scaled,
								quercus_core::color::pipeline_working_space()
									== quercus_core::colormath::WorkingColorSpace::AcesCg,
							)?,
						)
					} else if let Some(data) = self.input {
						let (head, tail) =
							data.split_at_checked(count).ok_or("short frame input")?;
						self.input = Some(tail);
						(*size, Image::Pixels(head))
					} else {
						self.requests.push(
							serde_json::json!({"name":name,"time":[t.numerator(),t.denominator()],"size":size}),
						);
						continue;
					}
				}
				Kind::Comp(child) => {
					// A trimmed precomp can outlive all of its visual children.
					// Avoid allocating, filtering and drawing a transparent canvas.
					if content.effects.is_empty()
						&& !last_use.contains_key(&sample.id)
						&& content.graph_output.is_none()
						&& (t.numerator() < 0
							|| t >= child.duration
							|| !child.layers.iter().any(|l| {
								l.enabled
									&& l.start <= t
									&& t < l.end
									&& !matches!(l.source.kind, Kind::Audio(_) | Kind::Null)
							})) {
						continue;
					}
					let cost = len * 3;
					self.remaining = self
						.remaining
						.checked_sub(cost)
						.ok_or("nested frame budget exceeded")?;
					let extent = child.size.map(|v| v.div_ceil(self.divider));
					let size = bytes(extent)? * 4;
					let key = content
						.child_key
						.as_ref()
						.filter(|k| self.gpu.is_some() && Arc::strong_count(k) > 1)
						.map(|k| (**k, t.numerator(), t.denominator()));
					let frame = if let Some(hit) = key.and_then(|k| self.children.get(&k)) {
						Image::Device(hit.2.clone())
					} else {
						let frame = self.paint(child, t)?;
						if let (Some(key), Image::Device(b)) = (key, &frame) {
							let uses = Arc::strong_count(content.child_key.as_ref().unwrap());
							// Prefer widely reused branches over incidental duplicate leaves.
							while self.child_bytes + size > 256 << 20 {
								let Some((&victim, _)) = self
									.children
									.iter()
									.filter(|(_, v)| v.0 < uses)
									.min_by_key(|(_, v)| v.0)
								else {
									break;
								};
								self.child_bytes -= self.children.remove(&victim).unwrap().1;
							}
							if self.child_bytes + size <= 256 << 20 {
								self.children.insert(key, (uses, size, b.clone()));
								self.child_bytes += size;
							}
						}
						frame
					};
					self.remaining += cost;
					(child.size.map(|v| v.div_ceil(self.divider)), frame)
				}
			};
			if !render {
				continue;
			}
			let radius = (sample.blur / self.divider as f64).round() as usize;
			let mut color = [1.; 2];
			let mut image = image;
			if radius > 0 || sample.exposure != 0. || sample.saturation != 1. {
				if let Some(g) = self.gpu {
					let adjustment = [sample.exposure.exp2() as f32, sample.saturation as f32];
					if radius == 0 && content.effects.is_empty() {
						color = adjustment;
					} else {
						image = Image::Device(g.layer(&image, size, adjustment, None)?);
						if radius > 0 {
							image = stack::blur(
								g,
								&image,
								size,
								radius as f64,
								time - scene.layers[i].start,
							)?;
						}
					}
				} else {
					image = Image::Nested(filter::apply(
						&image,
						size,
						radius,
						sample.exposure,
						sample.saturation,
					));
				}
			}
			let native = match &content.kind {
				Kind::Adjustment | Kind::Branch(_) => scene.size,
				Kind::Media(s, _) | Kind::Solid(s, _) => *s,
				Kind::Comp(c) => c.size,
				Kind::Vector(v) => v.size,
				_ => size,
			};
			// A ramp generates new alpha. Clip the generated pixels on masked solids.
			let clip_ramp = matches!(content.kind, Kind::Solid(..))
				&& matches!(content.effects.as_slice(),[fx] if fx.is_ramp());
			if !clip_ramp {
				for m in &content.masks {
					image = m.apply(image, self.gpu, size, native, time - scene.layers[i].start)?;
				}
			}
			let mut routed = BTreeMap::new();
			for id in content
				.effects
				.iter()
				.filter(|e| e.enabled)
				.flat_map(|e| e.sources.values())
			{
				if routed.contains_key(id) {
					continue;
				}
				let g = self.gpu.ok_or("routing requires GPU")?;
				let Some((buf, extent)) = inputs.get(id) else {
					routed.insert(*id, g.unpack(&g.canvas(bytes(size)?)?, size)?);
					continue;
				};
				let tex = if *extent == size {
					g.unpack(buf, size)?
				} else {
					let norm = g.canvas(bytes(size)?)?;
					let [w, h]: [u32; 2] = *extent;
					g.draw(
						&norm,
						None,
						size,
						*extent,
						&Image::Device(buf.clone()),
						[
							[size[0] as f64 / w as f64, 0., 0.],
							[0., size[1] as f64 / h as f64, 0.],
						],
						1.,
						[1.; 2],
						0,
						0.,
						None,
					)?;
					g.unpack(&norm, size)?
				};
				routed.insert(*id, tex);
			}
			let cost = super::media_bytes(size)? * 4;
			let cache = self
				.gpu
				.filter(|g| !content.effects.is_empty() && g.fits(cost))
				.and_then(|g| {
					stack::static_key(&content.effects, &image, size, native).map(|k| (g, k))
				});
			let mut image = if let Some(hit) = cache.and_then(|(g, k)| g.lookup(k)) {
				Image::Device(hit)
			} else {
				let image = stack::run(
					&content.effects,
					&routed,
					image,
					size,
					native,
					time - scene.layers[i].start,
					self.gpu,
				)
				.map_err(|e| {
					self.error = Some(e);
					"effect failed"
				})?;
				if let (Some((g, key)), Image::Device(buf)) = (cache, &image) {
					g.remember(key, cost, buf);
				}
				image
			};
			if clip_ramp {
				for m in &content.masks {
					image = m.apply(image, self.gpu, size, native, time - scene.layers[i].start)?;
				}
			}
			// Route post-effect, pre-transform layer textures without readback.
			for id in routed.keys() {
				if last_use.get(id) == Some(&i) {
					inputs.remove(id);
				}
			}
			drop(routed);
			if let Kind::Branch(id) = &content.kind {
				if last_use.get(id) == Some(&i) {
					inputs.remove(id);
				}
			}
			if last_use.contains_key(&sample.id) {
				let g = self.gpu.ok_or("multi-input effects require GPU")?;
				let buf = g.layer(&image, size, color, None)?;
				inputs.insert(sample.id, (buf, size));
			}
			// Keep parent coordinates in full-resolution scene space. Only
			// map into preview space at the point of rasterization.
			let scaled = |mut matrix: Matrix| {
				if self.divider != 1 || native != size {
					for (i, row) in matrix.iter_mut().enumerate() {
						let scale = canvas_size[i] as f64 / scene.size[i] as f64;
						for j in 0..2 {
							row[j] *= scale * (native[j] as f64 / size[j] as f64)
						}
						row[2] *= scale;
					}
				}
				matrix
			};
			matrix = scaled(matrix);
			let port = content.graph_output.filter(|id| last_use.contains_key(id));
			if content.node_only && port.is_none() && !is_mask {
				continue;
			}
			if let Some(gpu) = self.gpu {
				let canvas_target = if is_mask {
					device_matte.as_ref()
				} else {
					device_canvas.as_ref()
				}
				.ok_or("missing GPU target")?;
				let clock = time.to_f64() as f32;
				// Graph consumers see the isolated, transformed layer, including
				// shutter and matte, before its blend with the scene background.
				let isolated = port.map(|_| gpu.canvas(len)).transpose()?;
				let dst = isolated.as_ref().unwrap_or(canvas_target);
				let mode = if port.is_some() {
					0
				} else {
					content.blend as u32
				};
				let identity = [[1., 0., 0.], [0., 1., 0.]];
				if let Some(shutter) = &content.shutter {
					// Average premultiplied contributions before applying the track matte and blend.
					let accum = gpu.canvas(len)?;
					let source = Image::Device(gpu.layer(&image, size, color, None)?);
					for j in 0..shutter.samples {
						let dt =
							((j as f64 + 0.5) / shutter.samples as f64 - 0.5) * shutter.seconds;
						let at = Rational::from_double(
							(time.to_f64() + dt).max(0.).min(scene.duration.to_f64()),
						);
						let mut id = Some(sample.id);
						let mut m = identity;
						let mut opacity = 0.;
						while let Some(key) = id {
							let l = &scene.layers[layer_index[&key]];
							let sub = l
								.evaluated(scene, at)
								.map_err(|_| "invalid shutter sample")?;
							if key == sample.id && sub.visible {
								opacity = sub.opacity;
							}
							m = compose(sub.matrix, m);
							id = l.source.parent;
						}
						gpu.draw_fx(
							&accum,
							None,
							canvas_size,
							size,
							&source,
							scaled(m),
							opacity / shutter.samples as f64,
							[1.; 2],
							512,
							clock,
							None,
							projection(m),
						)?;
					}
					gpu.draw(
						dst,
						old_matte.as_ref(),
						canvas_size,
						canvas_size,
						&Image::Device(accum),
						identity,
						1.,
						[1.; 2],
						mode,
						clock,
						content.matte,
					)?;
				} else {
					let adjustment = matches!(content.kind, Kind::Adjustment);
					gpu.draw_fx(
						dst,
						old_matte.as_ref(),
						canvas_size,
						size,
						&image,
						matrix,
						sample.opacity,
						color,
						mode | if adjustment && port.is_none() { 256 } else { 0 },
						clock,
						content.matte,
						projection(world[&sample.id]),
					)?;
				}
				if let (Some(id), Some(buf)) = (port, isolated) {
					if !content.node_only || is_mask {
						gpu.draw(
							canvas_target,
							None,
							canvas_size,
							canvas_size,
							&Image::Device(buf.clone()),
							identity,
							1.,
							[1.; 2],
							content.blend as u32,
							clock,
							None,
						)?;
					}
					inputs.insert(id, (buf, canvas_size));
				}
				continue;
			}
			if port.is_some() {
				return Err("node routing requires GPU");
			}
			let [[a, b, c], [d, e, f]] = matrix;
			if matrix == [[1., 0., 0.], [0., 1., 0.]]
				&& size == canvas_size
				&& sample.opacity == 1.
				&& content.matte.is_none()
				&& matches!(content.blend, Blend::Normal)
			{
				match &image {
					Image::Solid(c) if c[3] == 255 => {
						for px in dst.chunks_exact_mut(4) {
							px.copy_from_slice(c)
						}
						continue;
					}
					Image::Shared(data) if data.chunks_exact(4).all(|p| p[3] == 255) => {
						dst.copy_from_slice(data);
						continue;
					}
					_ => {}
				}
			}
			let det = a * e - b * d;
			if !det.is_finite() {
				return Err("transform overflow");
			}
			if det == 0. {
				continue;
			}
			let width = canvas_size[0] as usize;
			// Restrict inverse sampling to the transformed source bounds.
			let bounds = |[p, q, t]: [f64; 3], limit: u32| {
				let dx = p * f64::from(size[0]);
				let dy = q * f64::from(size[1]);
				let start = (t + dx.min(0.) + dy.min(0.)).floor() as usize;
				let end = (t + dx.max(0.) + dy.max(0.)).ceil() as usize;
				start..end.min(limit as usize)
			};
			let columns = bounds(matrix[0], canvas_size[0]);
			for row in bounds(matrix[1], canvas_size[1]) {
				let y = row as f64 + 0.5 - f;
				for column in columns.clone() {
					let index = row * width + column;
					let pixel = &mut dst[index * 4..][..4];
					let x = column as f64 + 0.5 - c;
					let u = (e * x - b * y) / det;
					let v = (a * y - d * x) / det;
					if !(0.0..size[0] as f64).contains(&u) || !(0.0..size[1] as f64).contains(&v) {
						continue;
					}
					let alpha = content
						.matte
						.map_or(1., |m| mask(m, &previous[index * 4..][..4]));
					over(
						pixel,
						image.sample(size, u, v),
						sample.opacity * alpha,
						content.blend,
					);
				}
			}
		}
		Ok(device_canvas.map_or_else(|| Image::Nested(canvas), Image::Device))
	}
}
fn world_matrices(samples: &[Sample<'_, Content>]) -> Result<HashMap<u64, Matrix>, &'static str> {
	let mut world = HashMap::new();
	// Resolve parent chains independently of paint order. Compilation
	// guarantees acyclic references and unique IDs.
	let by_id: HashMap<_, _> = samples.iter().map(|s| (s.id, s)).collect();
	let mut chain = Vec::new();
	for sample in samples {
		let mut cursor = Some(sample.id);
		while let Some(id) = cursor {
			if world.contains_key(&id) {
				break;
			}
			let node = by_id[&id];
			chain.push(node);
			cursor = node.source.parent;
		}
		while let Some(node) = chain.pop() {
			let matrix = node
				.source
				.parent
				.map_or(node.matrix, |id| compose(world[&id], node.matrix));
			if matrix.iter().flatten().any(|v| !v.is_finite()) {
				return Err("parent overflow");
			}
			world.insert(node.id, matrix);
		}
	}
	Ok(world)
}

impl Project {
	/// Evaluated local properties in root paint order, before parenting.
	pub fn properties(&self, time: Time) -> Result<Vec<u8>, &'static str> {
		let time = seconds(time)?;
		let samples = self.root.sample(time).map_err(|_| "invalid animation")?;
		let values: Vec<_> = samples
			.iter()
			.enumerate().map(|(i,s)| {
				let [x, y, ax, ay, sx, sy, rotation] = s.local_transform;
				let mut values = serde_json::json!({"x":x,"y":y,"anchor_x":ax,"anchor_y":ay,"scale_x":sx,"scale_y":sy,
            "rotation":rotation,"opacity":s.opacity,"source_time":s.source_time.to_f64(),
            "exposure":s.exposure,"saturation":s.saturation,"blur":s.blur});
				let local = time - self.root.layers[i].start;
				for (index, fx) in s.source.effects.iter().enumerate() {
					for (name, value) in fx.animated_values(local) {
						values[format!("fx:{index}:{name}")] = serde_json::json!(value);
					}
				}
				values
			})
			.collect();
		serde_json::to_vec(&values).map_err(|_| "invalid samples")
	}
	/// Signed scalar rates in local units per second. Expressions are excluded.
	pub fn velocities(&self, time: Time) -> Result<Vec<u8>, &'static str> {
		let time = seconds(time)?;
		if time.numerator() < 0 || time >= self.root.duration {
			return Err("invalid time");
		}
		let mut values = Vec::with_capacity(self.root.layers.len());
		for layer in &self.root.layers {
			let t = &layer.transform;
			let at = time - layer.start;
			let tracks = [
				("x", &t.position[0]),
				("y", &t.position[1]),
				("anchor_x", &t.anchor[0]),
				("anchor_y", &t.anchor[1]),
				("scale_x", &t.scale[0]),
				("scale_y", &t.scale[1]),
				("rotation", &t.rotation),
				("opacity", &t.opacity),
				("blur", &t.blur),
				("saturation", &t.saturation),
				("exposure", &t.exposure),
				("source_time", &t.remap),
			];
			let mut velocity = BTreeMap::new();
			for (name, track) in tracks {
				if !track.is_empty() && !t.expressions.contains_key(name) {
					velocity.insert(name, track.derivative_at(at, 0).ok().flatten());
				}
			}
			values.push(velocity);
		}
		serde_json::to_vec(&values).map_err(|_| "invalid rates")
	}
	/// Parent-resolved root layer matrices for editing in canvas coordinates.
	pub fn transforms(&self, time: Time) -> Result<Vec<u8>, &'static str> {
		let samples = self
			.root
			.sample(seconds(time)?)
			.map_err(|_| "invalid animation")?;
		let world = world_matrices(&samples)?;
		let rows: Vec<_> = samples.iter().map(|s| (s.id, world[&s.id])).collect();
		serde_json::to_vec(&rows).map_err(|_| "invalid transforms")
	}

	pub(in crate::composition) fn render_media(
		&self,
		time: Rational,
		media: &mut Media,
		gpu: Option<&gpu::Gpu>,
		divider: u32,
	) -> Result<Vec<u8>, String> {
		self.render_target(time, media, gpu, divider, Target::Preview)
	}
	pub(in crate::composition) fn render_target(
		&self,
		time: Rational,
		media: &mut Media,
		gpu: Option<&gpu::Gpu>,
		divider: u32,
		target: Target,
	) -> Result<Vec<u8>, String> {
		self.paint_target(time, media, gpu, divider)?
			.output(gpu, self.root.size.map(|v| v.div_ceil(divider)), target)
			.map_err(str::to_owned)
	}
	pub(in crate::composition) fn preview_canvas(
		&self,
		time: Rational,
		media: &mut Media,
		gpu: &gpu::Gpu,
		divider: u32,
	) -> Result<quercus_core::backend::compute::Buffer, String> {
		match self.paint_target(time, media, Some(gpu), divider)? {
			Image::Device(buf) => Ok(buf),
			_ => Err("expected device canvas".into()),
		}
	}
	fn paint_target<'a>(
		&'a self,
		time: Rational,
		media: &'a mut Media,
		gpu: Option<&'a gpu::Gpu>,
		divider: u32,
	) -> Result<Image<'a>, String> {
		let mut pass = Pass {
			children: HashMap::new(),
			child_bytes: 0,
			input: None,
			gpu,
			divider,
			media: Some(media),
			error: None,
			requests: vec![],
			remaining: 768 * 1024 * 1024,
		};
		pass.paint(&self.root, time)
			.map_err(|e| pass.error.unwrap_or_else(|| e.to_owned()))
	}

	/// Number of bytes required for the tightly packed straight RGBA8 output.
	pub fn output_len(&self) -> usize {
		bytes(self.root.size()).unwrap()
	}
	fn run(&self, time: Time, frames: Option<&[u8]>) -> Result<Vec<u8>, &'static str> {
		let t = seconds(time)?;
		if t.numerator() < 0 || t >= self.root.duration {
			return Err("outside composition");
		}
		let mut pass = Pass {
			children: HashMap::new(),
			child_bytes: 0,
			input: frames,
			gpu: None,
			divider: 1,
			media: None,
			error: None,
			requests: vec![],
			remaining: 768 * 1024 * 1024,
		};
		let output = pass.paint(&self.root, t)?;
		match pass.input {
			None => serde_json::to_vec(
				&serde_json::json!({"size":self.root.size,"frames":pass.requests}),
			)
			.map_err(|_| "invalid plan"),
			Some([]) => output.output(None, self.root.size, Target::Preview),
			Some(_) => Err("excess frame data"),
		}
	}
	/// JSON list of decoded frames required at this composition time.
	pub fn plan(&self, time: Time) -> Result<Vec<u8>, &'static str> {
		self.run(time, None)
	}
	/// Composite packed straight RGBA8 frames in request order.
	pub fn render(&self, time: Time, frames: &[u8]) -> Result<Vec<u8>, &'static str> {
		self.run(time, Some(frames))
	}
}

impl Project {
	// Keep the canvas on the shared GPU. No display transform or byte packing.
	pub(in crate::composition) fn timeline_texture(
		&self,
		time: Rational,
		media: &mut Media,
		gpu: &gpu::Gpu,
	) -> Result<quercus_core::texture::Texture, String> {
		let size = self.root.size;
		let mut pass = Pass {
			children: HashMap::new(),
			child_bytes: 0,
			input: None,
			gpu: Some(gpu),
			divider: 1,
			media: Some(media),
			error: None,
			requests: vec![],
			remaining: 768 * 1024 * 1024,
		};
		let buffer = if time.numerator() < 0 || time >= self.root.duration {
			gpu.canvas(bytes(size)?)?
		} else {
			let image = pass
				.paint(&self.root, time)
				.map_err(|e| pass.error.unwrap_or_else(|| e.to_owned()))?;
			let Image::Device(buffer) = image else {
				return Err("GPU composition required".into());
			};
			buffer
		};
		Ok(gpu.unpack(&buffer, size)?)
	}
}
