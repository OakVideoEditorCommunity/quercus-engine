//! Vulkan implementation of the composition kernel. The host owns submission
//! and tracks buffer hazards so texture bridges can consume these same allocations.
use super::{Accelerator, Buffer, Usage};
use ash::{vk, Device};
use std::sync::Arc;
use wgpu::hal::api::Vulkan;
pub(super) struct Native {
	raw: Device,
	owner: Arc<wgpu::Device>,
	memory: vk::PhysicalDeviceMemoryProperties,
	set: vk::DescriptorSetLayout,
	layout: vk::PipelineLayout,
	pipeline: vk::Pipeline,
}
impl Drop for Native {
	fn drop(&mut self) {
		// All in-flight descriptor pools retain the pipeline and its owning device.
		unsafe {
			self.raw.destroy_pipeline(self.pipeline, None);
			self.raw.destroy_pipeline_layout(self.layout, None);
			self.raw.destroy_descriptor_set_layout(self.set, None);
		}
	}
}
struct Pool(Arc<Native>, vk::DescriptorPool);
impl Drop for Pool {
	fn drop(&mut self) {
		unsafe { self.0.raw.destroy_descriptor_pool(self.1, None) }
	}
}
const STORAGE: vk::DescriptorType = vk::DescriptorType::STORAGE_BUFFER;
const UNIFORM: vk::DescriptorType = vk::DescriptorType::UNIFORM_BUFFER;
impl Native {
	pub fn new(owner: Arc<wgpu::Device>) -> Option<Arc<Self>> {
		// SAFETY: borrow the actual device; no second logical device or queue.
		unsafe {
			let guard = owner.as_hal::<Vulkan>()?;
			let memory = guard
				.shared_instance()
				.raw_instance()
				.get_physical_device_memory_properties(guard.raw_physical_device());
			let raw = guard.raw_device().clone();
			drop(guard);
			let bindings = [0, 1, 2, 3].map(|i| {
				vk::DescriptorSetLayoutBinding::default()
					.binding(i)
					.descriptor_count(1)
					.descriptor_type(if i == 3 { UNIFORM } else { STORAGE })
					.stage_flags(vk::ShaderStageFlags::COMPUTE)
			});
			let set = raw
				.create_descriptor_set_layout(
					&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
					None,
				)
				.ok()?;
			let mut kernel = Self {
				raw,
				owner,
				memory,
				set,
				layout: Default::default(),
				pipeline: Default::default(),
			};
			let raw = &kernel.raw;
			kernel.layout = raw
				.create_pipeline_layout(
					&vk::PipelineLayoutCreateInfo::default().set_layouts(&[set]),
					None,
				)
				.ok()?;
			let words: Vec<_> = include_bytes!(concat!(env!("OUT_DIR"), "/main.spv"))
				.chunks_exact(4)
				.map(|b| u32::from_le_bytes(b.try_into().unwrap()))
				.collect();
			let shader = raw
				.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)
				.ok()?;
			let stage = vk::PipelineShaderStageCreateInfo::default()
				.stage(vk::ShaderStageFlags::COMPUTE)
				.name(c"main")
				.module(shader);
			let result = raw.create_compute_pipelines(
				vk::PipelineCache::null(),
				&[vk::ComputePipelineCreateInfo::default()
					.layout(kernel.layout)
					.stage(stage)],
				None,
			);
			raw.destroy_shader_module(shader, None);
			kernel.pipeline = match result {
				Ok(v) => v[0],
				Err((partial, _)) => {
					for p in partial {
						raw.destroy_pipeline(p, None);
					}
					return None;
				}
			};
			Some(Arc::new(kernel))
		}
	}
	pub fn buffer(
		self: &Arc<Self>,
		queue: &wgpu::Queue,
		size: u64,
		data: Option<&[u8]>,
		uniform: bool,
	) -> Option<Buffer> {
		if size == 0 || size % 4 != 0 || data.is_some_and(|v| v.len() as u64 != size) {
			return None;
		}
		let raw = &self.raw;
		let usage = vk::BufferUsageFlags::TRANSFER_DST
			| if uniform {
				vk::BufferUsageFlags::UNIFORM_BUFFER
			} else {
				vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC
			};
		// SAFETY: exclusive ownership transfers to wgpu after binding and recording
		// initialization. Keep the raw handle solely for descriptors on this device.
		unsafe {
			let buf = raw
				.create_buffer(
					&vk::BufferCreateInfo::default().size(size).usage(usage),
					None,
				)
				.ok()?;
			let req = raw.get_buffer_memory_requirements(buf);
			let Some(index) =
				super::super::external::local_types(&self.memory, req.memory_type_bits).find(
					|&i| {
						data.is_none()
							|| self.memory.memory_types[i as usize]
								.property_flags
								.contains(
									vk::MemoryPropertyFlags::HOST_VISIBLE
										| vk::MemoryPropertyFlags::HOST_COHERENT,
								)
					},
				)
			else {
				raw.destroy_buffer(buf, None);
				return None;
			};
			let alloc = vk::MemoryAllocateInfo::default()
				.allocation_size(req.size)
				.memory_type_index(index);
			let Ok(memory) = raw.allocate_memory(&alloc, None) else {
				raw.destroy_buffer(buf, None);
				return None;
			};
			if raw.bind_buffer_memory(buf, memory, 0).is_err() {
				raw.destroy_buffer(buf, None);
				raw.free_memory(memory, None);
				return None;
			}
			// Upload straight to coherent device-local memory when available.
			if let Some(bytes) = data {
				let Ok(ptr) = raw.map_memory(memory, 0, size, vk::MemoryMapFlags::empty()) else {
					raw.destroy_buffer(buf, None);
					raw.free_memory(memory, None);
					return None;
				};
				std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
				raw.unmap_memory(memory);
			} else {
				// Initialize canvases on the same queue before importing. The barrier
				// covers both the native kernel and portable texture bridge.
				let mut enc = self.owner.create_command_encoder(&Default::default());
				let recorded = enc.as_hal_mut::<Vulkan, _, _>(|cmd| {
					let cmd = cmd?.raw_handle();
					raw.cmd_fill_buffer(cmd, buf, 0, size, 0);
					let barrier = vk::MemoryBarrier::default()
						.src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
						.dst_access_mask(
							vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE,
						);
					raw.cmd_pipeline_barrier(
						cmd,
						vk::PipelineStageFlags::TRANSFER,
						vk::PipelineStageFlags::ALL_COMMANDS,
						vk::DependencyFlags::empty(),
						&[barrier],
						&[],
						&[],
					);
					Some(())
				});
				if recorded.is_none() {
					raw.destroy_buffer(buf, None);
					raw.free_memory(memory, None);
					return None;
				}
				queue.submit([enc.finish()]);
			}
			let hal = wgpu::hal::vulkan::Buffer::from_raw_managed(buf, memory, 0, req.size);
			let wrapped = self.owner.create_buffer_from_hal::<Vulkan>(
				hal,
				&wgpu::BufferDescriptor {
					label: Some("native composition"),
					size,
					usage: Usage::COPY_DST
						| if uniform {
							Usage::UNIFORM
						} else {
							Usage::STORAGE | Usage::COPY_SRC
						},
					mapped_at_creation: false,
				},
			);
			if data.is_none() {
				let hold = wrapped.clone();
				queue.on_submitted_work_done(move || drop(hold));
			}
			Some(Buffer(wrapped, Some(Arc::new((self.clone(), buf)))))
		}
	}
}
impl Accelerator for Arc<Native> {
	fn api(&self) -> &'static str {
		"Vulkan"
	}
	fn storage(&self, queue: &wgpu::Queue, size: u64, data: Option<&[u8]>) -> Option<Buffer> {
		self.buffer(queue, size, data, false)
	}
	fn dispatch(
		&self,
		queue: &wgpu::Queue,
		buffers: [&Buffer; 3],
		bytes: &[u8],
		size: [u32; 2],
	) -> Option<()> {
		if bytes.len() != 128 {
			return None;
		}
		let params = self.buffer(queue, 128, Some(bytes), true)?;
		let refs = [buffers[0], buffers[1], buffers[2], &params];
		let mut infos = [vk::DescriptorBufferInfo::default(); 4];
		for (slot, b) in refs.iter().enumerate() {
			let (owner, raw) = b.1.as_ref()?.downcast_ref::<(Arc<Native>, vk::Buffer)>()?;
			if !Arc::ptr_eq(owner, self) || b.0.size() < 16 {
				return None;
			}
			infos[slot] = vk::DescriptorBufferInfo::default()
				.buffer(*raw)
				.range(b.0.size());
		}
		let raw = &self.raw;
		// SAFETY: a fresh set per submission. Buffer uses are registered before
		// recording; wgpu retains them. The completion closure holds all native state.
		unsafe {
			let counts = [
				vk::DescriptorPoolSize {
					ty: STORAGE,
					descriptor_count: 3,
				},
				vk::DescriptorPoolSize {
					ty: UNIFORM,
					descriptor_count: 1,
				},
			];
			let pool = Pool(
				self.clone(),
				raw.create_descriptor_pool(
					&vk::DescriptorPoolCreateInfo::default()
						.max_sets(1)
						.pool_sizes(&counts),
					None,
				)
				.ok()?,
			);
			let set = raw
				.allocate_descriptor_sets(
					&vk::DescriptorSetAllocateInfo::default()
						.descriptor_pool(pool.1)
						.set_layouts(&[self.set]),
				)
				.ok()?[0];
			let writes = [0, 1, 2, 3].map(|i| {
				vk::WriteDescriptorSet::default()
					.dst_set(set)
					.dst_binding(i as u32)
					.descriptor_type(if i == 3 { UNIFORM } else { STORAGE })
					.buffer_info(std::slice::from_ref(&infos[i]))
			});
			raw.update_descriptor_sets(&writes, &[]);
			let mut enc = self.owner.create_command_encoder(&Default::default());
			use wgpu_types::{BufferTransition, BufferUses as U};
			enc.transition_resources(
				refs.iter()
					.zip([
						U::STORAGE_READ_ONLY,
						U::STORAGE_READ_WRITE,
						U::STORAGE_READ_ONLY,
						U::UNIFORM,
					])
					.map(|(b, state)| BufferTransition {
						buffer: &b.0,
						state,
					}),
				std::iter::empty(),
			);
			let transitions = enc.finish();
			let mut enc = self.owner.create_command_encoder(&Default::default());
			enc.as_hal_mut::<Vulkan, _, _>(|cmd| {
				let cmd = cmd?.raw_handle();
				raw.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
				raw.cmd_bind_descriptor_sets(
					cmd,
					vk::PipelineBindPoint::COMPUTE,
					self.layout,
					0,
					&[set],
					&[],
				);
				raw.cmd_dispatch(cmd, size[0].div_ceil(8), size[1].div_ceil(8), 1);
				Some(())
			})?;
			let held = refs.map(|b| b.0.clone());
			queue.submit([transitions, enc.finish()]);
			queue.on_submitted_work_done(move || drop((pool, held)));
			Some(())
		}
	}
}
