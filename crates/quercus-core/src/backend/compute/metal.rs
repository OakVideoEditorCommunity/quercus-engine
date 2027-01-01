//! Native Metal compute, sharing the host command queue and texture registry.
use super::{Accelerator, Buffer, Usage};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::*;
use std::{ptr::NonNull, sync::Arc};
use wgpu::hal::api::Metal;

type Object<T> = Retained<ProtocolObject<T>>;
pub(super) struct Kernel {
	device: Arc<wgpu::Device>,
	raw: Object<dyn MTLDevice>,
	pipeline: Object<dyn MTLComputePipelineState>,
}
struct Allocation(Object<dyn MTLBuffer>, Arc<wgpu::Device>);
// Metal device, pipeline and buffer handles permit concurrent access. Only
// the local, unshared command encoder mutates recording state.
unsafe impl Send for Kernel {}
unsafe impl Sync for Kernel {}
unsafe impl Send for Allocation {}
unsafe impl Sync for Allocation {}
impl Kernel {
	pub(super) fn new(device: Arc<wgpu::Device>) -> Option<Self> {
		let raw = unsafe { device.as_hal::<Metal>()? }.raw_device().clone();
		let source = NSString::from_str(include_str!(concat!(env!("OUT_DIR"), "/main.metal")));
		let name = NSString::from_str(include_str!(concat!(env!("OUT_DIR"), "/main.metal.entry")));
		let library = raw.newLibraryWithSource_options_error(&source, None).ok()?;
		let function = library.newFunctionWithName(&name)?;
		let pipeline = raw
			.newComputePipelineStateWithFunction_error(&function)
			.ok()?;
		Some(Self {
			raw,
			pipeline,
			device,
		})
	}
}
impl Accelerator for Kernel {
	fn api(&self) -> &'static str {
		"Metal"
	}
	fn storage(&self, _: &wgpu::Queue, size: u64, bytes: Option<&[u8]>) -> Option<Buffer> {
		if size == 0 || size > u32::MAX as u64 {
			return None;
		}
		// SAFETY: Metal copies all input bytes, and the length-only initializer
		// returns cleared storage. Both references belong to the same MTLDevice.
		unsafe {
			let options = MTLResourceOptions::StorageModeShared;
			let raw = match bytes {
				Some(data) if data.len() == size as usize => {
					self.raw.newBufferWithBytes_length_options(
						NonNull::from(data).cast(),
						data.len(),
						options,
					)?
				}
				Some(_) => return None,
				None => self
					.raw
					.newBufferWithLength_options(size as usize, options)?,
			};
			let hal = wgpu::hal::metal::Device::buffer_from_raw(raw.clone(), size);
			let buffer = self.device.create_buffer_from_hal::<Metal>(
				hal,
				&wgpu::BufferDescriptor {
					label: Some("Metal composition"),
					size,
					usage: Usage::STORAGE | Usage::COPY_SRC,
					mapped_at_creation: false,
				},
			);
			Some(Buffer(
				buffer,
				Some(Arc::new(Allocation(raw, self.device.clone()))),
			))
		}
	}
	fn dispatch(
		&self,
		queue: &wgpu::Queue,
		buffers: [&Buffer; 3],
		params: &[u8],
		size: [u32; 2],
	) -> Option<()> {
		if params.len() != 128 {
			return None;
		}
		let [a, b, c] = buffers.map(|b| b.1.as_ref()?.downcast_ref::<Allocation>());
		let storage = [a?, b?, c?];
		if storage.iter().any(|a| !Arc::ptr_eq(&a.1, &self.device)) {
			return None;
		}
		let lengths = buffers.map(|b| b.0.size() as u32);
		super::transition(&self.device, queue, buffers);
		// SAFETY: setBytes copies immediately. A retained command buffer on the
		// same serial queue owns the resources through completion.
		unsafe {
			let guard = queue.as_hal::<Metal>()?;
			let commands = guard.as_raw().commandBuffer()?;
			let pass = commands.computeCommandEncoder()?;
			pass.setComputePipelineState(&self.pipeline);
			for (index, buf) in storage.iter().enumerate() {
				pass.setBuffer_offset_atIndex(Some(&buf.0), 0, index);
			}
			pass.setBytes_length_atIndex(NonNull::from(params).cast(), params.len(), 3);
			pass.setBytes_length_atIndex(NonNull::from(&lengths).cast(), 12, 4);
			pass.dispatchThreadgroups_threadsPerThreadgroup(
				MTLSize {
					width: size[0].div_ceil(8) as usize,
					height: size[1].div_ceil(8) as usize,
					depth: 1,
				},
				MTLSize {
					width: 8,
					height: 8,
					depth: 1,
				},
			);
			pass.endEncoding();
			commands.commit();
		}
		Some(())
	}
}
