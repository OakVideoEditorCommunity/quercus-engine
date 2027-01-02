//! Compute compositor on the engine's shared device.
use super::super::playback::Target;
use super::{raster::Image, Blend, Matrix, Matte};
use quercus_core::backend::compute::{self, Buffer, CompositionDevice};
use std::collections::VecDeque;
use std::sync::Mutex;
#[derive(Default)]
struct Nodes {
	limit: usize,
	used: usize,
	entries: VecDeque<([u8; 32], usize, Buffer, bool)>,
}
pub(in crate::composition) struct Gpu {
	nodes: Mutex<Nodes>,
	compute: Box<dyn CompositionDevice>,
	#[cfg(test)]
	pub(in crate::composition) reads: std::sync::atomic::AtomicUsize,
}
impl Gpu {
	pub(in crate::composition) fn new() -> Option<Self> {
		Some(Self {
			compute: compute::shared()?,
			nodes: Default::default(),
			#[cfg(test)]
			reads: Default::default(),
		})
	}
	#[cfg(test)]
	pub(in crate::composition) fn node_count(&self) -> usize {
		self.nodes.lock().unwrap().entries.len()
	}
	pub(in crate::composition) fn reserve_nodes(&self, budget: usize) -> usize {
		let mut cache = self.nodes.lock().unwrap();
		// Seven packed UHD masks fit in 64 MiB. Keep the total budget
		// unchanged and leave at least half for decoded frames.
		let limit = (budget / 2).min(128 << 20);
		if cache.limit != limit {
			*cache = Nodes {
				limit,
				..Default::default()
			};
		}
		limit
	}
	// Cache immutable node results only. Downstream masks, transforms and effects
	// always draw to separate buffers and never modify these entries.
	pub(super) fn vector(
		&self,
		vector: &super::vector::Vector,
		size: [u32; 2],
		time: quercus_core::Rational,
	) -> Result<Buffer, &'static str> {
		use sha2::{Digest, Sha256};
		self.cached(
			size,
			|| {
				let mut hash = Sha256::new();
				hash.update(b"vector");
				hash.update(serde_json::to_vec(vector).map_err(|_| "invalid vector")?);
				for n in size {
					hash.update(n.to_le_bytes());
				}
				if vector.animated() {
					hash.update(time.numerator().to_le_bytes());
					hash.update(time.denominator().to_le_bytes());
				}
				Ok(hash.finalize().into())
			},
			|| Ok(self.upload_encoded(&vector.draw(time, size)?)),
		)
	}
	fn cached(
		&self,
		size: [u32; 2],
		fingerprint: impl FnOnce() -> Result<[u8; 32], &'static str>,
		make: impl FnOnce() -> Result<Buffer, &'static str>,
	) -> Result<Buffer, &'static str> {
		let cost = super::bytes(size)? * 4;
		self.compute.check_size(cost / 4)?;
		if cost > self.nodes.lock().unwrap().limit {
			return make();
		}
		let key = fingerprint()?;
		if let Some(hit) = self.lookup(key) {
			return Ok(hit);
		}
		let out = make()?;
		self.remember(key, cost, &out);
		Ok(out)
	}
	pub(super) fn coverage(&self, mask: &[u8], key: Option<[u8; 32]>) -> Buffer {
		let mut alpha: Vec<u8> = mask.chunks_exact(4).map(|p| p[3]).collect();
		alpha.resize(alpha.len().next_multiple_of(16), 0);
		let buffer = self.compute.upload(&alpha);
		if let Some(key) = key {
			self.store(key, alpha.len(), &buffer, true);
		}
		buffer
	}
	pub(super) fn fits(&self, cost: usize) -> bool {
		cost <= self.nodes.lock().unwrap().limit
	}
	pub(super) fn lookup(&self, key: [u8; 32]) -> Option<Buffer> {
		let mut cache = self.nodes.lock().unwrap();
		let i = cache.entries.iter().position(|e| e.0 == key)?;
		let entry = cache.entries.remove(i)?;
		let hit = entry.2.clone();
		cache.entries.push_front(entry);
		Some(hit)
	}
	pub(super) fn remember(&self, key: [u8; 32], cost: usize, out: &Buffer) {
		self.store(key, cost, out, false)
	}
	fn store(&self, key: [u8; 32], cost: usize, out: &Buffer, coverage: bool) {
		let mut cache = self.nodes.lock().unwrap();
		if cost > cache.limit {
			return;
		}
		while cache.used + cost > cache.limit || cache.entries.len() >= 128 {
			// Avoid evicting expensive feathered masks on every large artwork upload.
			let victim = cache.entries.iter().rposition(|e| !e.3);
			if !coverage && victim.is_none() {
				return;
			}
			let Some(old) = victim
				.and_then(|i| cache.entries.remove(i))
				.or_else(|| cache.entries.pop_back())
			else {
				return;
			};
			cache.used -= old.1;
		}
		cache.entries.push_front((key, cost, out.clone(), coverage));
		cache.used += cost;
	}
	pub(in crate::composition) fn name(&self) -> String {
		self.compute.name()
	}
	// Apply layer-space color and path coverage with the same compositing
	// pass used for a track matte. Only the coverage map crosses the bus.
	pub(super) fn layer(
		&self,
		image: &Image,
		size: [u32; 2],
		color: [f32; 2],
		mask: Option<(&Buffer, bool)>,
	) -> Result<Buffer, &'static str> {
		let dst = self.canvas(super::bytes(size)?)?;
		// Path rasterizers supply coverage, not encoded color.
		let coverage = mask.map(|(pixels, _)| pixels);
		self.draw_impl(
			&dst,
			coverage,
			size,
			size,
			image,
			[[1., 0., 0.], [0., 1., 0.]],
			1.,
			color,
			Blend::Normal as u32,
			0.,
			mask.map(|(_, invert)| {
				if invert {
					Matte::InvertedAlpha
				} else {
					Matte::Alpha
				}
			}),
			[0.; 16],
			mask.is_some(),
		)?;
		Ok(dst)
	}
	// The public RGBA8 byte count is also the number of float channels.
	// Fit a decoded source to one RGBAF32 binding. Keep the original
	// layer geometry for anchors, masks and transforms.
	pub(super) fn media_extent(&self, size: [u32; 2]) -> Result<[u32; 2], &'static str> {
		let fits = |s: [u32; 2]| self.compute.check_size(super::media_bytes(s)?);
		if fits(size).is_ok() {
			return Ok(size);
		}
		let longest = size[0].max(size[1]);
		let scaled = |n: u32| size.map(|v| ((v as u64 * n as u64) / longest as u64).max(1) as u32);
		let (mut lo, mut hi) = (1, longest);
		while hi - lo > 1 {
			let mid = lo + (hi - lo) / 2;
			if fits(scaled(mid)).is_ok() {
				lo = mid;
			} else {
				hi = mid;
			}
		}
		fits(scaled(lo))?;
		Ok(scaled(lo))
	}

	pub(super) fn canvas(&self, channels: usize) -> Result<Buffer, &'static str> {
		self.compute.canvas(channels)
	}
	// Encoded host artwork enters the working space once, before sampling.
	// Decode host inputs using the engine's existing color math.
	fn upload_encoded(&self, pixels: &[u8]) -> Buffer {
		let mut dst = vec![0u8; pixels.len() * 4];
		{
			for (v, out) in pixels.iter().zip(dst.chunks_exact_mut(4)) {
				out.copy_from_slice(&(*v as f32 / 255.).to_le_bytes());
			}
			{
				use quercus_core::colormath::*;
				decode_to_acescg_bytes(
					&mut dst,
					pixels.len() / 4,
					SourcePrimaries::Bt709,
					SourceTransfer::SdrGamma,
				);
			}
		}
		self.compute.upload(&dst)
	}
	#[allow(clippy::too_many_arguments)]
	pub(super) fn draw(
		&self,
		dst: &Buffer,
		previous: Option<&Buffer>,
		canvas: [u32; 2],
		size: [u32; 2],
		image: &Image<'_>,
		matrix: Matrix,
		opacity: f64,
		color: [f32; 2],
		blend: u32,
		clock: f32,
		matte: Option<Matte>,
	) -> Result<(), &'static str> {
		self.draw_fx(
			dst, previous, canvas, size, image, matrix, opacity, color, blend, clock, matte,
			[0.; 16],
		)
	}
	pub(super) fn draw_fx(
		&self,
		dst: &Buffer,
		previous: Option<&Buffer>,
		canvas: [u32; 2],
		size: [u32; 2],
		image: &Image<'_>,
		matrix: Matrix,
		opacity: f64,
		color: [f32; 2],
		blend: u32,
		clock: f32,
		matte: Option<Matte>,
		fx: [f32; 16],
	) -> Result<(), &'static str> {
		self.draw_impl(
			dst, previous, canvas, size, image, matrix, opacity, color, blend, clock, matte, fx,
			false,
		)
	}
	fn draw_impl(
		&self,
		dst: &Buffer,
		previous: Option<&Buffer>,
		canvas: [u32; 2],
		size: [u32; 2],
		image: &Image<'_>,
		matrix: Matrix,
		opacity: f64,
		color: [f32; 2],
		blend: u32,
		clock: f32,
		matte: Option<Matte>,
		fx: [f32; 16],
		packed: bool,
	) -> Result<(), &'static str> {
		let [[a, b, c], [d, e, f]] = matrix;
		let det = a * e - b * d;
		if det == 0. {
			return Ok(());
		}
		let inv = [
			e / det,
			-b / det,
			(b * f - e * c) / det,
			opacity,
			-d / det,
			a / det,
			(d * c - a * f) / det,
			color[0] as f64,
		];
		if !det.is_finite()
			|| inv.iter().any(|v| !(*v as f32).is_finite())
			|| canvas
				.iter()
				.any(|n| n.div_ceil(8) > self.compute.max_workgroups())
		{
			return Err("unsupported GPU transform or extent");
		}
		let matte = match matte {
			None => 0,
			Some(Matte::Alpha) if packed => 5,
			Some(Matte::InvertedAlpha) if packed => 6,
			Some(Matte::Alpha) => 1,
			Some(Matte::InvertedAlpha) => 2,
			Some(Matte::Luma) => 3,
			Some(Matte::InvertedLuma) => 4,
		};
		let pixels: &[u8] = match image {
			Image::Device(_) => &[],
			Image::Solid(c) => c,
			Image::Pixels(p) => p,
			Image::Nested(p) => p,
			Image::Shared(p) => p,
		};
		let bytes: Vec<u8> = canvas
			.into_iter()
			.chain(size)
			.chain(inv.map(|v| (v as f32).to_bits()))
			.chain([
				u32::from(matches!(image, Image::Solid(_))) | (clock.to_bits() << 1),
				blend,
				matte,
				color[1].to_bits(),
			])
			.chain(fx.map(f32::to_bits))
			.flat_map(u32::to_le_bytes)
			.collect();
		let uploaded;
		let src = if let Image::Device(b) = image {
			b
		} else {
			self.compute.check_size(pixels.len())?;
			uploaded = if matches!(image, Image::Shared(_)) {
				use sha2::{Digest, Sha256};
				self.cached(
					size,
					|| {
						Ok(Sha256::new()
							.chain_update(b"art")
							.chain_update(pixels)
							.finalize()
							.into())
					},
					|| Ok(self.upload_encoded(pixels)),
				)?
			} else {
				self.upload_encoded(pixels)
			};
			&uploaded
		};
		self.compute.dispatch(src, dst, previous, &bytes, canvas)
	}
}

use quercus_core::{texture::Texture, PixelFormat};
impl Gpu {
	pub(super) fn unpack(&self, buf: &Buffer, size: [u32; 2]) -> Result<Texture, &'static str> {
		self.compute.unpack(buf, size)
	}
	// Media and node outputs already carry scene-linear working values.
	pub(super) fn pack(&self, tex: &Texture) -> Result<Buffer, &'static str> {
		let (w, h) = tex.size();
		let channels = super::media_bytes([w as u32, h as u32])?;
		if tex.format() != PixelFormat::F32 {
			return Err("expected working F32 texture");
		}
		match tex {
			Texture::Planar(_) => Err("unresolved planar source"),
			Texture::Gpu { token, .. } => {
				let buf = self.canvas(channels)?;
				self.compute.pack(&buf, *token)?;
				Ok(buf)
			}
			Texture::Cpu(f) => {
				self.compute.check_size(channels)?;
				let width = w as usize * 16;
				let stride = f.linesize_bytes();
				if f.format != PixelFormat::F32
					|| f.channels != 4
					|| stride < width
					|| f.data.len() / stride < h as usize
				{
					return Err("expected RGBA F32 frame");
				}
				let tight: Vec<u8>;
				let data = if stride == width {
					&f.data[..width * h as usize]
				} else {
					tight = f
						.data
						.chunks_exact(stride)
						.take(h as usize)
						.flat_map(|r| r[..width].iter().copied())
						.collect();
					&tight[..]
				};
				Ok(self.compute.upload(data))
			}
		}
	}

	// Only the root reaches an output transform. Preview is straight RGBA8.
	// Opaque video composites on black in linear light before encoding.
	pub(in crate::composition) fn pixel(
		&self,
		buf: &Buffer,
		size: [u32; 2],
		x: u32,
		y: u32,
	) -> Result<[u8; 4], &'static str> {
		let dst = self.canvas(4)?;
		self.draw(
			&dst,
			None,
			[1, 1],
			size,
			&Image::Device(buf.clone()),
			[[1., 0., -(x as f64)], [0., 1., -(y as f64)]],
			1.,
			[1.; 2],
			0,
			0.,
			None,
		)?;
		self.deliver(&dst, [1, 1], Target::Preview)?
			.try_into()
			.map_err(|_| "invalid sample")
	}
	pub(in crate::composition) fn deliver(
		&self,
		buf: &Buffer,
		size: [u32; 2],
		target: Target,
	) -> Result<Vec<u8>, &'static str> {
		let tex = self.unpack(buf, size)?;
		let float = target != Target::Preview;
		let tex = if float {
			super::stack::alpha(tex, true).map_err(|_| "video alpha conversion failed")?
		} else {
			tex
		};
		let Texture::Gpu { token, .. } = &tex else {
			return Err("expected device canvas");
		};
		let spec = match target {
			Target::Video => quercus_core::color::pipeline_output_spec(),
			Target::PqFloat => {
				quercus_core::colormath::OutputColorSpec::from_settings("bt2020", "pq")
			}
			_ => Default::default(),
		};
		let params = crate::eval::display::pack_params(spec);
		let [w, h] = size;
		#[cfg(test)]
		self.reads
			.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		let frame = self
			.compute
			.output(*token, size, if float { 16 } else { 8 }, &params)?;
		let row = w as usize * if float { 16 } else { 4 };
		let stride = frame.linesize_bytes();
		if stride < row || frame.data.len() / stride < h as usize {
			return Err("short output frame");
		}
		if stride == row && frame.data.len() == row * h as usize {
			return Ok(frame.data);
		}
		Ok(frame
			.data
			.chunks_exact(stride)
			.take(h as usize)
			.flat_map(|r| r[..row].iter().copied())
			.collect())
	}
}
