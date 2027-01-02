//! Animated layer-space cubic paths. Controls are relative to each vertex.
use super::*;
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Stroke};
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mask {
	keys: Vec<Key>,
	#[serde(default)]
	stroke: f32,
	#[serde(default)]
	feather: f32,
	#[serde(default)]
	invert: bool,
	#[serde(default = "visible")]
	closed: bool,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Key {
	time: Time,
	vertices: Vec<[f32; 6]>,
}
impl Mask {
	pub fn validate(&self) -> Result<(), &'static str> {
		if self.keys.is_empty()
			|| !(0.0..=128.).contains(&self.feather)
			|| !(0.0..=4096.).contains(&self.stroke)
			|| (!self.closed && self.stroke == 0.)
		{
			return Err("invalid mask");
		}
		validate(&self.keys)
	}
	pub fn apply<'a>(
		&self,
		image: raster::Image<'a>,
		gpu: Option<&gpu::Gpu>,
		size: [u32; 2],
		native: [u32; 2],
		time: Rational,
	) -> Result<raster::Image<'a>, &'static str> {
		let key = if let Some(g) = gpu.filter(|_| self.keys.len() == 1) {
			use sha2::{Digest, Sha256};
			let mut hash = Sha256::new();
			hash.update(b"coverage-v1");
			for n in size.into_iter().chain(native) {
				hash.update(n.to_le_bytes());
			}
			hash.update(serde_json::to_vec(self).map_err(|_| "invalid mask")?);
			let key = hash.finalize().into();
			if let Some(buf) = g.lookup(key) {
				return Ok(raster::Image::Device(g.layer(
					&image,
					size,
					[1.; 2],
					Some((&buf, self.invert)),
				)?));
			}
			Some(key)
		} else {
			None
		};
		let mut pb = PathBuilder::new();
		append(&mut pb, &self.keys, self.closed, time);
		let [w, h] = size;
		let mut pix = Pixmap::new(w, h).ok_or("path size")?;
		let sx = w as f32 / native[0] as f32;
		let tr = tiny_skia::Transform::from_scale(sx, h as f32 / native[1] as f32);
		if let Some(path) = pb.finish() {
			let paint = Paint::default();
			if self.stroke > 0. {
				pix.stroke_path(
					&path,
					&paint,
					&Stroke {
						width: self.stroke,
						..Default::default()
					},
					tr,
					None,
				)
			} else {
				pix.fill_path(&path, &paint, FillRule::EvenOdd, tr, None)
			}
		}
		let mut mask = pix.take();
		let r = (self.feather * sx).round() as usize;
		if r > 0 {
			mask = filter::apply(&raster::Image::Pixels(&mask), size, r, 0., 1.)
		}
		if let Some(g) = gpu {
			return Ok(raster::Image::Device(g.layer(
				&image,
				size,
				[1.; 2],
				Some((&g.coverage(&mask, key), self.invert)),
			)?));
		}
		for (j, d) in mask.chunks_exact_mut(4).enumerate() {
			let a = if self.invert { 255 - d[3] } else { d[3] };
			d.copy_from_slice(&image.get(j * 4));
			d[3] = ((u16::from(d[3]) * u16::from(a) + 127) / 255) as u8;
		}
		Ok(raster::Image::Nested(mask))
	}
}
pub(super) fn validate(keys: &[Key]) -> Result<(), &'static str> {
	let mut prev = None;
	if keys.is_empty() {
		return Err("empty path");
	}
	for k in keys {
		let t = seconds(k.time)?;
		if prev.is_some_and(|p| p >= t)
			|| !(2..=4096).contains(&k.vertices.len())
			|| k.vertices.len() != keys[0].vertices.len()
			|| k.vertices.iter().flatten().any(|n| n.abs() > 1e6)
		{
			return Err("invalid path key");
		}
		prev = Some(t)
	}
	Ok(())
}

pub(super) fn append(pb: &mut PathBuilder, keys: &[Key], closed: bool, time: Rational) {
	let i = keys.partition_point(|k| seconds(k.time).unwrap() <= time);
	let a = &keys[i.saturating_sub(1)];
	let b = &keys[i.min(keys.len() - 1)];
	let t = seconds(a.time).expect("validated key");
	let f = if a.time == b.time {
		0.
	} else {
		((time - t).to_f64() / (seconds(b.time).expect("validated key") - t).to_f64()) as f32
	};
	let at = |j: usize| -> [f32; 6] {
		std::array::from_fn(|k| a.vertices[j][k] * (1. - f) + b.vertices[j][k] * f)
	};
	let mut p = at(0);
	pb.move_to(p[0], p[1]);
	let n = a.vertices.len();
	for j in 1..n + usize::from(closed) {
		let q = at(j % n);
		pb.cubic_to(
			p[0] + p[4],
			p[1] + p[5],
			q[0] + q[2],
			q[1] + q[3],
			q[0],
			q[1],
		);
		p = q;
	}
	if closed {
		pb.close()
	}
}
