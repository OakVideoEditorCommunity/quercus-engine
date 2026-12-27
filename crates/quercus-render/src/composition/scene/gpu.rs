//! Compute compositor on the engine's shared device.
use super::super::playback::Target;
use super::{raster::Image, Blend, Matrix, Matte};
use quercus_core::backend::GpuContext;
use std::sync::Arc;
use wgpu::{util::DeviceExt, Buffer, BufferUsages as Usage};

pub(in crate::composition) struct Gpu {
	ctx: Arc<GpuContext>,
	device: Arc<wgpu::Device>,
	queue: Arc<wgpu::Queue>,
	pipeline: wgpu::ComputePipeline,
	dummy: Buffer,
	pack: wgpu::ComputePipeline,
	unpack: wgpu::ComputePipeline,
	#[cfg(test)]
	pub(in crate::composition) reads: std::sync::atomic::AtomicUsize,
}
impl Gpu {
	pub(in crate::composition) fn new() -> Option<Self> {
		let ctx = GpuContext::shared()?;
		if ctx.device_lost() || !ctx.is_gpu() || ctx.is_software_adapter() {
			return None;
		}
		let (device, queue) = ctx.device_queue();
		let limits = device.limits();
		if limits.max_storage_textures_per_shader_stage < 1
			|| limits.max_storage_buffers_per_shader_stage < 3
			|| limits.max_compute_invocations_per_workgroup < 64
			|| limits.max_storage_buffer_binding_size < 64 * 1024 * 1024
		{
			return None;
		}
		let shader = device.create_shader_module(wgpu::include_wgsl!("composite.wgsl"));
		let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
			label: Some("Quercus composition"),
			layout: None,
			module: &shader,
			entry_point: Some("main"),
			compilation_options: Default::default(),
			cache: None,
		});
		let dummy = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
			label: None,
			contents: &[0; 16],
			usage: Usage::STORAGE,
		});
		let bridge = device.create_shader_module(wgpu::include_wgsl!("bridge.wgsl"));
		let compile = |entry| {
			device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
				label: Some("Composition texture conversion"),
				layout: None,
				module: &bridge,
				entry_point: Some(entry),
				compilation_options: Default::default(),
				cache: None,
			})
		};
		Some(Self {
			pack: compile("pack"),
			unpack: compile("unpack"),
			#[cfg(test)]
			reads: Default::default(),
			ctx,
			device,
			queue,
			pipeline,
			dummy,
		})
	}
	pub(in crate::composition) fn name(&self) -> String {
		self.ctx.adapter_name().unwrap_or_else(|| "host GPU".into())
	}
	// Apply layer-space color and path coverage with the same compositing
	// pass used for a track matte. Only the coverage map crosses the bus.
	pub(super) fn layer(
		&self,
		image: &Image,
		size: [u32; 2],
		color: [f32; 2],
		mask: Option<(&[u8], bool)>,
	) -> Result<Buffer, &'static str> {
		let dst = self.canvas(super::bytes(size)?)?;
		// Path rasterizers supply coverage, not encoded color.
		let coverage = mask.map(|(pixels, _)| self.upload_encoded(pixels, true));
		self.draw(
			&dst,
			coverage.as_ref(),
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
		)?;
		Ok(dst)
	}
	// The public RGBA8 byte count is also the number of float channels.
	pub(super) fn canvas(&self, channels: usize) -> Result<Buffer, &'static str> {
		let size = self.check_size(channels)?;
		Ok(self.device.create_buffer(&wgpu::BufferDescriptor {
			label: Some("composition ACEScg canvas"),
			size,
			usage: Usage::STORAGE | Usage::COPY_SRC,
			mapped_at_creation: false,
		}))
	}
	fn check_size(&self, channels: usize) -> Result<u64, &'static str> {
		let bytes = channels as u64 * 4;
		let limits = self.device.limits();
		if bytes > limits.max_storage_buffer_binding_size as u64 || bytes > limits.max_buffer_size {
			return Err("composition exceeds float storage binding limit");
		}
		Ok(bytes)
	}
	// Encoded host artwork enters the working space once, before sampling.
	// Decode host inputs using the engine's existing color math.
	fn upload_encoded(&self, pixels: &[u8], mask: bool) -> Buffer {
		let mut dst = vec![0u8; pixels.len() * 4];
		{
			for (v, out) in pixels.iter().zip(dst.chunks_exact_mut(4)) {
				out.copy_from_slice(&(*v as f32 / 255.).to_le_bytes());
			}
			if !mask {
				use quercus_core::colormath::*;
				decode_to_acescg_bytes(
					&mut dst,
					pixels.len() / 4,
					SourcePrimaries::Bt709,
					SourceTransfer::SdrGamma,
				);
			}
		}
		self.device
			.create_buffer_init(&wgpu::util::BufferInitDescriptor {
				label: Some("composition source"),
				contents: &dst,
				usage: Usage::STORAGE,
			})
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
				.any(|n| n.div_ceil(8) > self.device.limits().max_compute_workgroups_per_dimension)
		{
			return Err("unsupported GPU transform or extent");
		}
		let matte = match matte {
			None => 0,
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
			.flat_map(u32::to_le_bytes)
			.collect();
		let upload = |contents: &[u8], usage| {
			self.device
				.create_buffer_init(&wgpu::util::BufferInitDescriptor {
					label: None,
					contents,
					usage,
				})
		};
		let uploaded;
		let src = if let Image::Device(b) = image {
			b
		} else {
			self.check_size(pixels.len())?;
			uploaded = self.upload_encoded(pixels, false);
			&uploaded
		};
		let params = upload(&bytes, Usage::UNIFORM);
		let entries: Vec<_> = [src, dst, previous.unwrap_or(&self.dummy), &params]
			.into_iter()
			.enumerate()
			.map(|(i, b)| wgpu::BindGroupEntry {
				binding: i as u32,
				resource: b.as_entire_binding(),
			})
			.collect();
		let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
			label: None,
			layout: &self.pipeline.get_bind_group_layout(0),
			entries: &entries,
		});
		let mut encoder = self.device.create_command_encoder(&Default::default());
		{
			let mut pass = encoder.begin_compute_pass(&Default::default());
			pass.set_pipeline(&self.pipeline);
			pass.set_bind_group(0, &group, &[]);
			pass.dispatch_workgroups(canvas[0].div_ceil(8), canvas[1].div_ceil(8), 1);
		}
		self.queue.submit([encoder.finish()]);
		Ok(())
	}
}

use quercus_core::{texture::Texture, PixelFormat};
impl Gpu {
	fn convert(&self, buf: &Buffer, token: u64, pack: bool) -> Result<(), &'static str> {
		let tex = self
			.ctx
			.texture_handle(token)
			.ok_or("missing GPU texture")?;
		let view = tex.create_view(&Default::default());
		let pipeline = if pack { &self.pack } else { &self.unpack };
		let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
			label: None,
			layout: &pipeline.get_bind_group_layout(0),
			entries: &[
				wgpu::BindGroupEntry {
					binding: 0,
					resource: buf.as_entire_binding(),
				},
				wgpu::BindGroupEntry {
					binding: if pack { 1 } else { 2 },
					resource: wgpu::BindingResource::TextureView(&view),
				},
			],
		});
		let mut encoder = self.device.create_command_encoder(&Default::default());
		{
			let mut pass = encoder.begin_compute_pass(&Default::default());
			pass.set_pipeline(pipeline);
			pass.set_bind_group(0, &group, &[]);
			pass.dispatch_workgroups(tex.width().div_ceil(8), tex.height().div_ceil(8), 1);
		}
		self.queue.submit([encoder.finish()]);
		Ok(())
	}
	pub(super) fn unpack(&self, buf: &Buffer, [w, h]: [u32; 2]) -> Result<Texture, &'static str> {
		use wgpu::TextureUsages as U;
		if w.max(h) > self.device.limits().max_texture_dimension_2d {
			return Err("GPU texture too large");
		}
		let id = self
			.ctx
			.create_texture_format(
				w as i32,
				h as i32,
				1,
				wgpu::TextureFormat::Rgba32Float,
				U::STORAGE_BINDING | U::TEXTURE_BINDING | U::COPY_SRC,
			)
			.map_err(|_| "GPU unpack allocation")?;
		let out = Texture::gpu(self.ctx.clone(), id, w as i32, h as i32, PixelFormat::F32);
		self.convert(buf, id, false)?;
		Ok(out)
	}
	// Media and node outputs already carry scene-linear working values.
	pub(super) fn pack(&self, tex: &Texture) -> Result<Buffer, &'static str> {
		let (w, h) = tex.size();
		let channels = super::bytes([w as u32, h as u32])?;
		if tex.format() != PixelFormat::F32 {
			return Err("expected working F32 texture");
		}
		match tex {
			Texture::Planar(_) => Err("unresolved planar source"),
			Texture::Gpu { token, .. } => {
				let buf = self.canvas(channels)?;
				self.convert(&buf, *token, true)?;
				Ok(buf)
			}
			Texture::Cpu(f) => {
				self.check_size(channels)?;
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
				Ok(self
					.device
					.create_buffer_init(&wgpu::util::BufferInitDescriptor {
						label: Some("float media"),
						contents: data,
						usage: Usage::STORAGE,
					}))
			}
		}
	}

	// Only the root reaches an output transform. Preview is straight RGBA8.
	// Opaque video composites on black in linear light before encoding.
	pub(super) fn deliver(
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
			.ctx
			.pack_output_cpu(
				*token,
				w as i32,
				h as i32,
				if float { 16 } else { 8 },
				&params,
			)
			.map_err(|_| "composition output transform failed")?;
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
