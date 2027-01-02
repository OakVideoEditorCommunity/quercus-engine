//! Device-local composition resources. Bindings never escape this backend.
#[cfg(target_os = "linux")]
mod cache;
#[cfg(windows)]
mod dx12;
#[cfg(target_os = "macos")]
mod metal;
#[cfg(any(target_os = "linux", target_os = "windows"))]
mod vulkan;
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn transition(device: &wgpu::Device, queue: &wgpu::Queue, buffers: [&Buffer; 3]) {
	use wgpu_types::{BufferTransition, BufferUses as U};
	let mut encoder = device.create_command_encoder(&Default::default());
	encoder.transition_resources(
		buffers
			.into_iter()
			.zip([
				U::STORAGE_READ_ONLY,
				U::STORAGE_READ_WRITE,
				U::STORAGE_READ_ONLY,
			])
			.map(|(b, state)| BufferTransition {
				buffer: &b.0,
				state,
			}),
		std::iter::empty(),
	);
	queue.submit([encoder.finish()]);
}
use super::GpuContext;
use crate::{texture::Texture, PixelFormat};
use std::sync::Arc;
use wgpu::{util::DeviceExt, BufferUsages as Usage};
/// An accelerator can borrow the host queue and attach backend-specific
/// metadata to shared buffers. Decline before submission to use the portable
/// kernel. Ownership and texture exchange always stay on the same device.
trait Accelerator: Send + Sync {
	fn api(&self) -> &'static str;
	fn storage(&self, queue: &wgpu::Queue, size: u64, data: Option<&[u8]>) -> Option<Buffer>;
	fn dispatch(
		&self,
		queue: &wgpu::Queue,
		buffers: [&Buffer; 3],
		params: &[u8],
		canvas: [u32; 2],
	) -> Option<()>;
}
fn accelerator(device: &Arc<wgpu::Device>) -> Option<Arc<dyn Accelerator>> {
	if std::env::var_os("QUERCUS_WGSL_ONLY").is_some() {
		return None;
	}
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	if super::device::native_enabled("QUERCUS_NATIVE_VULKAN") {
		if let Some(kernel) = vulkan::Native::new(device.clone()) {
			return Some(Arc::new(kernel));
		}
	}
	#[cfg(target_os = "macos")]
	if super::device::native_enabled("QUERCUS_NATIVE_METAL") {
		return Some(Arc::new(metal::Kernel::new(device.clone())?));
	}
	#[cfg(windows)]
	if super::device::native_enabled("QUERCUS_NATIVE_DX12") {
		return Some(Arc::new(dx12::Kernel::new(device.clone())?));
	}
	let _ = device;
	None
}
/// Opaque device-local allocation, cloned by reference.
#[derive(Clone)]
pub struct Buffer(wgpu::Buffer, Option<Arc<dyn std::any::Any + Send + Sync>>);
impl std::fmt::Debug for Buffer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		self.0.fmt(f)
	}
}
fn portable(buffer: wgpu::Buffer) -> Buffer {
	Buffer(buffer, None)
}

#[derive(Clone)]
pub(super) struct Kernels {
	native: Option<Arc<dyn Accelerator>>,
	sizes_binding: bool,
	pipeline: wgpu::ComputePipeline,
	pack: wgpu::ComputePipeline,
	unpack: wgpu::ComputePipeline,
}
/// The scene renderer depends only on this device contract and opaque
/// buffers. The allocator, native shader targets and queue remain private.
pub trait CompositionDevice: Send + Sync {
	/// Display name used by playback diagnostics.
	fn name(&self) -> String;
	/// Maximum number of workgroups along either axis.
	fn max_workgroups(&self) -> u32;
	/// Validate channel count and return storage bytes.
	fn check_size(&self, channels: usize) -> Result<u64, &'static str>;
	/// Allocate a cleared, scene-linear canvas.
	fn canvas(&self, channels: usize) -> Result<Buffer, &'static str>;
	/// Upload packed scene-linear RGBA floats.
	fn upload(&self, contents: &[u8]) -> Buffer;
	/// Composite a single paint operation in queue order.
	fn dispatch(
		&self,
		src: &Buffer,
		dst: &Buffer,
		previous: Option<&Buffer>,
		bytes: &[u8],
		canvas: [u32; 2],
	) -> Result<(), &'static str>;
	/// Import from the engine texture registry on this device.
	fn pack(&self, buf: &Buffer, token: u64) -> Result<(), &'static str>;
	/// Export to a device texture for the next effect.
	fn unpack(&self, buf: &Buffer, size: [u32; 2]) -> Result<Texture, &'static str>;
	/// Apply the engine display transform at an explicit CPU output boundary.
	fn output(
		&self,
		token: u64,
		size: [u32; 2],
		depth: u8,
		params: &super::PackParams,
	) -> Result<super::Frame, &'static str>;
}
/// Use the same device as video decoding and display.
pub fn shared() -> Option<Box<dyn CompositionDevice>> {
	Some(Box::new(Compute::new(GpuContext::shared()?)?))
}

struct Compute {
	allocated: std::sync::atomic::AtomicU64,
	// Track successful layer submissions for this player, excluding texture bridges.
	paths: std::sync::atomic::AtomicU8,
	ctx: Arc<GpuContext>,
	device: Arc<wgpu::Device>,
	queue: Arc<wgpu::Queue>,

	native: Option<Arc<dyn Accelerator>>,
	sizes_binding: bool,
	pipeline: wgpu::ComputePipeline,
	dummy: Buffer,
	pack: wgpu::ComputePipeline,
	unpack: wgpu::ComputePipeline,
}
impl Compute {
	fn new(ctx: Arc<GpuContext>) -> Option<Self> {
		let composite = include_str!("../../../quercus-gpu/shaders/composite.wgsl");
		let bridge = include_str!("../../../quercus-gpu/shaders/bridge.wgsl");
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
		let dummy = portable(
			device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
				label: None,
				contents: &[0; 16],
				usage: Usage::STORAGE,
			}),
		);
		let kernels = {
			let mut cache = ctx.composition_kernels.lock().ok()?;
			if let Some(hit) = cache.as_ref() {
				super::backend_diagnostic(format_args!("composition pipeline cache hit"));
				hit.clone()
			} else {
				#[cfg(target_os = "linux")]
				let driver = cache::DriverCache::open(&ctx);
				#[cfg(target_os = "linux")]
				let pipeline_cache = driver.as_ref().map(|c| &c.pipeline);
				#[cfg(not(target_os = "linux"))]
				let pipeline_cache = None;
				let target = ctx
					._adapter
					.as_ref()
					.map(|a| a.get_info().backend)
					.filter(|b| {
						matches!(
							b,
							wgpu::Backend::Vulkan | wgpu::Backend::Metal | wgpu::Backend::Dx12
						) && device
							.features()
							.contains(wgpu::Features::PASSTHROUGH_SHADERS)
					});
				let sizes_binding = target == Some(wgpu::Backend::Metal);
				let pipeline = if let Some(target) = target {
					super::backend_diagnostic(format_args!(
						"composition pipeline: embedded {target:?}"
					));
					embedded(&device, pipeline_cache, target)
				} else {
					super::backend_diagnostic(format_args!("composition pipeline: WGSL"));
					let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
						label: Some("composite"),
						source: wgpu::ShaderSource::Wgsl(composite.into()),
					});
					device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
						label: Some("Quercus composition"),
						layout: None,
						module: &shader,
						entry_point: Some("main"),
						compilation_options: Default::default(),
						cache: pipeline_cache,
					})
				};
				let bridge_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
					label: Some("bridge"),
					source: wgpu::ShaderSource::Wgsl(bridge.into()),
				});
				let compile = |entry| {
					device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
						label: Some("Composition texture conversion"),
						layout: None,
						module: &bridge_module,
						entry_point: Some(entry),
						compilation_options: Default::default(),
						cache: pipeline_cache,
					})
				};
				let kernels = Kernels {
					sizes_binding,
					native: accelerator(&device),
					pipeline,
					pack: compile("pack"),
					unpack: compile("unpack"),
				};
				#[cfg(target_os = "linux")]
				if let Some(driver) = driver {
					driver.save();
				}
				*cache = Some(kernels.clone());
				kernels
			}
		};

		let dummy = kernels
			.native
			.as_ref()
			.and_then(|n| n.storage(&queue, 16, Some(&[0; 16])))
			.unwrap_or(dummy);
		Some(Self {
			allocated: Default::default(),
			paths: Default::default(),
			native: kernels.native,
			sizes_binding: kernels.sizes_binding,
			pack: kernels.pack,
			unpack: kernels.unpack,
			pipeline: kernels.pipeline,
			ctx,
			device,
			queue,
			dummy,
		})
	}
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
					resource: buf.0.as_entire_binding(),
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
}
impl CompositionDevice for Compute {
	fn name(&self) -> String {
		let adapter = self.ctx.adapter_name().unwrap_or_else(|| "host GPU".into());
		let native = self.native.as_ref().map(|n| n.api()).unwrap_or("GPU");
		match self.paths.load(std::sync::atomic::Ordering::Relaxed) {
			1 => format!("{native} · {adapter}"),
			2 => format!("wgpu · {adapter}"),
			3 => format!("{native} + wgpu · {adapter}"),
			_ => adapter,
		}
	}
	fn pack(&self, buf: &Buffer, token: u64) -> Result<(), &'static str> {
		self.convert(buf, token, true)
	}
	fn output(
		&self,
		token: u64,
		[w, h]: [u32; 2],
		depth: u8,
		params: &super::PackParams,
	) -> Result<super::Frame, &'static str> {
		self.ctx
			.pack_output_cpu(token, w as i32, h as i32, depth, params)
			.map_err(|_| "composition output transform failed")
	}
	fn max_workgroups(&self) -> u32 {
		self.device.limits().max_compute_workgroups_per_dimension
	}
	// The public RGBA8 byte count is also the number of float channels.
	fn canvas(&self, channels: usize) -> Result<Buffer, &'static str> {
		let size = self.check_size(channels)?;
		// Submitted dispatches retain their buffers until completion. Bound the
		// allocation burst even when a deep scene never needs a CPU readback.
		use std::sync::atomic::Ordering;
		if self.allocated.fetch_add(size, Ordering::Relaxed) + size > 768 << 20 {
			self.allocated.store(size, Ordering::Relaxed);
			if !self.ctx.wait_idle_for(std::time::Duration::from_secs(5)) {
				return Err("composition queue timeout");
			}
		}

		if let Some(b) = self
			.native
			.as_ref()
			.and_then(|n| n.storage(&self.queue, size, None))
		{
			return Ok(b);
		}
		Ok(portable(self.device.create_buffer(
			&wgpu::BufferDescriptor {
				label: Some("composition ACEScg canvas"),
				size,
				usage: Usage::STORAGE | Usage::COPY_SRC,
				mapped_at_creation: false,
			},
		)))
	}
	fn check_size(&self, channels: usize) -> Result<u64, &'static str> {
		let bytes = (channels as u64)
			.checked_mul(4)
			.ok_or("canvas size overflow")?;
		let limits = self.device.limits();
		if bytes > limits.max_storage_buffer_binding_size as u64 || bytes > limits.max_buffer_size {
			return Err("composition exceeds float storage binding limit");
		}
		Ok(bytes)
	}

	fn upload(&self, contents: &[u8]) -> Buffer {
		if let Some(b) = self
			.native
			.as_ref()
			.and_then(|n| n.storage(&self.queue, contents.len() as u64, Some(contents)))
		{
			return b;
		}
		portable(
			self.device
				.create_buffer_init(&wgpu::util::BufferInitDescriptor {
					label: Some("composition source"),
					contents,
					usage: Usage::STORAGE,
				}),
		)
	}
	fn dispatch(
		&self,
		src: &Buffer,
		dst: &Buffer,
		previous: Option<&Buffer>,
		bytes: &[u8],
		canvas: [u32; 2],
	) -> Result<(), &'static str> {
		let buffers = [src, dst, previous.unwrap_or(&self.dummy)];
		validate_dispatch(bytes, canvas, buffers.map(|b| b.0.size()))?;
		if canvas.iter().any(|n| n.div_ceil(8) > self.max_workgroups()) {
			return Err("composition dispatch exceeds device limits");
		}

		if let Some(n) = &self.native {
			if n.dispatch(
				&self.queue,
				[src, dst, previous.unwrap_or(&self.dummy)],
				bytes,
				canvas,
			)
			.is_some()
			{
				self.paths.fetch_or(1, std::sync::atomic::Ordering::Relaxed);
				super::backend_diagnostic(format_args!("native composition dispatch"));
				return Ok(());
			}
		}
		let upload = |contents: &[u8], usage| {
			self.device
				.create_buffer_init(&wgpu::util::BufferInitDescriptor {
					label: None,
					contents,
					usage,
				})
		};
		let params = upload(bytes, Usage::UNIFORM);
		let mut entries: Vec<_> = [&src.0, &dst.0, &previous.unwrap_or(&self.dummy).0, &params]
			.into_iter()
			.enumerate()
			.map(|(i, b)| wgpu::BindGroupEntry {
				binding: i as u32,
				resource: b.as_entire_binding(),
			})
			.collect();
		let sizes;
		if self.sizes_binding {
			let lengths: Vec<u8> = [src, dst, previous.unwrap_or(&self.dummy)]
				.into_iter()
				.flat_map(|b| (b.0.size() as u32).to_le_bytes())
				.collect();
			sizes = upload(&lengths, Usage::UNIFORM);
			entries.push(wgpu::BindGroupEntry {
				binding: 4,
				resource: sizes.as_entire_binding(),
			});
		}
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
		self.paths.fetch_or(2, std::sync::atomic::Ordering::Relaxed);
		Ok(())
	}
	fn unpack(&self, buf: &Buffer, [w, h]: [u32; 2]) -> Result<Texture, &'static str> {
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
}

// Only this immutable, build-validated kernel bypasses the WGSL frontend.
// Texture bridges retain wgpu's texture format and layout validation.
fn embedded(
	device: &wgpu::Device,
	pipeline_cache: Option<&wgpu::PipelineCache>,
	target: wgpu::Backend,
) -> wgpu::ComputePipeline {
	use wgpu::*;
	let entries: Vec<_> = (0..if target == Backend::Metal { 5 } else { 4 })
		.map(|binding| BindGroupLayoutEntry {
			binding,
			visibility: ShaderStages::COMPUTE,
			ty: BindingType::Buffer {
				ty: if binding >= 3 {
					BufferBindingType::Uniform
				} else {
					BufferBindingType::Storage {
						read_only: binding != 1,
					}
				},
				has_dynamic_offset: false,
				min_binding_size: BufferSize::new(match binding {
					3 => 128,
					4 => 12,
					_ => 16,
				}),
			},
			count: None,
		})
		.collect();
	let group = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
		label: Some("Composition buffers"),
		entries: &entries,
	});
	let layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
		label: None,
		bind_group_layouts: &[Some(&group)],
		immediate_size: 0,
	});
	let mut desc = ShaderModuleDescriptorPassthrough {
		label: Some("Composition"),
		num_workgroups: (8, 8, 1),
		..Default::default()
	};
	let entry = match target {
		Backend::Vulkan => {
			let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/main.spv"));
			desc.spirv = Some(
				bytes
					.chunks_exact(4)
					.map(|c| u32::from_le_bytes(c.try_into().unwrap()))
					.collect::<Vec<_>>()
					.into(),
			);
			"main"
		}
		Backend::Metal => {
			desc.msl = Some(include_str!(concat!(env!("OUT_DIR"), "/main.metal")).into());
			include_str!(concat!(env!("OUT_DIR"), "/main.metal.entry"))
		}
		Backend::Dx12 => {
			desc.hlsl = Some(include_str!(concat!(env!("OUT_DIR"), "/main.hlsl")).into());
			include_str!(concat!(env!("OUT_DIR"), "/main.hlsl.entry"))
		}
		_ => unreachable!(),
	};
	// SAFETY: only immutable modules generated from the build-checked WGSL
	// ABI reach this call. Never select a target from unverified host hints.
	let module = unsafe { device.create_shader_module_passthrough(desc) };
	device.create_compute_pipeline(&ComputePipelineDescriptor {
		label: Some("Embedded composition"),
		layout: Some(&layout),
		module: &module,
		entry_point: Some(entry),
		compilation_options: Default::default(),
		cache: pipeline_cache,
	})
}

// Native root descriptors have no implicit lengths. Check the common WGSL
// uniform ABI before any backend records a command, including passthrough.
fn validate_dispatch(
	params: &[u8],
	canvas: [u32; 2],
	lengths: [u64; 3],
) -> Result<(), &'static str> {
	if params.len() != 128 {
		return Err("invalid composition uniform block");
	}
	let word = |i: usize| u32::from_le_bytes(params[4 * i..4 * i + 4].try_into().unwrap());
	if [word(0), word(1)] != canvas || canvas.contains(&0) || word(2) == 0 || word(3) == 0 {
		return Err("invalid composition extent");
	}
	let pixels = |x: u32, y: u32| u64::from(x) * u64::from(y);
	let dst = pixels(canvas[0], canvas[1]);
	let src = if word(12) & 1 != 0 {
		1
	} else {
		pixels(word(2), word(3))
	};
	let matte = match word(14) {
		0 => 1,
		5 | 6 => dst.div_ceil(16),
		_ => dst,
	};
	if [src, dst, matte]
		.into_iter()
		.zip(lengths)
		.any(|(n, len)| n > len / 16)
	{
		return Err("short composition storage");
	}
	Ok(())
}
#[test]
fn native_descriptor_limits() {
	let mut p = [0u8; 128];
	p[0] = 2;
	p[4] = 3;
	p[8] = 4;
	p[12] = 5;
	assert!(validate_dispatch(&p, [2, 3], [320, 96, 16]).is_ok());
	assert!(validate_dispatch(&p, [2, 3], [319, 96, 16]).is_err());
	assert!(validate_dispatch(&p, [2, 3], [320, 95, 16]).is_err());
	p[48] = 1;
	assert!(validate_dispatch(&p, [2, 3], [16, 96, 16]).is_ok());
	p[56] = 1;
	assert!(validate_dispatch(&p, [2, 3], [16, 96, 16]).is_err());
	assert!(validate_dispatch(&p, [2, 3], [16, 96, 96]).is_ok());
	assert!(validate_dispatch(&p, [3, 2], [16, 96, 96]).is_err());
}
