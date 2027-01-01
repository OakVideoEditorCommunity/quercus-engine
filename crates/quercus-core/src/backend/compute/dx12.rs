//! D3D12 command lists share the host direct queue. Only the built-in HLSL
//! and the application-local DXC are eligible for this native path.
use super::{Accelerator, Buffer, Usage};
use std::{mem::ManuallyDrop, sync::Arc};
use wgpu::hal::api::Dx12;
use windows::{
	core::{w, Interface, GUID, HRESULT},
	Win32::Graphics::{Direct3D::Dxc::*, Direct3D12::*, Dxgi::Common::*},
};

pub(super) struct Kernel {
	device: Arc<wgpu::Device>,
	raw: ID3D12Device,
	root: ID3D12RootSignature,
	pipeline: ID3D12PipelineState,
}
struct Allocation(ID3D12Resource, Arc<wgpu::Device>);

fn bytecode() -> Option<Vec<u8>> {
	let path = std::env::current_exe()
		.ok()?
		.parent()?
		.join("dxcompiler.dll");
	let src = include_bytes!(concat!(env!("OUT_DIR"), "/main.hlsl"));
	let main =
		windows::core::HSTRING::from(include_str!(concat!(env!("OUT_DIR"), "/main.hlsl.entry")));
	// SAFETY: use an absolute application path, keep the DLL loaded until all
	// compiler interfaces have been released, and do not allow include handlers.
	unsafe {
		let library = libloading::Library::new(path).ok()?;
		type Create = unsafe extern "system" fn(
			*const GUID,
			*const GUID,
			*mut *mut core::ffi::c_void,
		) -> HRESULT;
		let create = library.get::<Create>(b"DxcCreateInstance").ok()?;
		let mut ptr = std::ptr::null_mut();
		create(&CLSID_DxcCompiler, &IDxcCompiler3::IID, &mut ptr)
			.ok()
			.ok()?;
		let compiler = IDxcCompiler3::from_raw(ptr);
		let source = DxcBuffer {
			Ptr: src.as_ptr().cast(),
			Size: src.len(),
			Encoding: 65001,
		};
		let args = [
			w!("-E"),
			windows::core::PCWSTR(main.as_ptr()),
			w!("-T"),
			w!("cs_6_0"),
			w!("-Ges"),
		];
		let result: IDxcResult = compiler.Compile(&source, Some(&args), None).ok()?;
		result.GetStatus().ok()?.ok().ok()?;
		let code = result.GetResult().ok()?;
		Some(
			std::slice::from_raw_parts(code.GetBufferPointer().cast(), code.GetBufferSize())
				.to_vec(),
		)
	}
}
impl Kernel {
	pub(super) fn new(device: Arc<wgpu::Device>) -> Option<Self> {
		// SAFETY: descriptor pointers borrow local arrays for synchronous COM calls.
		unsafe {
			let raw = device.as_hal::<Dx12>()?.raw_device().clone();
			let code = bytecode()?;
			let parameters = [0, 1, 2, 3].map(|i| D3D12_ROOT_PARAMETER {
				ParameterType: match i {
					1 => D3D12_ROOT_PARAMETER_TYPE_UAV,
					3 => D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
					_ => D3D12_ROOT_PARAMETER_TYPE_SRV,
				},
				Anonymous: if i == 3 {
					D3D12_ROOT_PARAMETER_0 {
						Constants: D3D12_ROOT_CONSTANTS {
							Num32BitValues: 32,
							..Default::default()
						},
					}
				} else {
					D3D12_ROOT_PARAMETER_0 {
						Descriptor: D3D12_ROOT_DESCRIPTOR {
							ShaderRegister: u32::from(i == 2),
							RegisterSpace: 0,
						},
					}
				},
				ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
			});
			let desc = D3D12_ROOT_SIGNATURE_DESC {
				NumParameters: 4,
				pParameters: parameters.as_ptr(),
				..Default::default()
			};
			let mut blob = None;
			D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)
				.ok()?;
			let blob = blob?;
			let root: ID3D12RootSignature = raw
				.CreateRootSignature(
					0,
					std::slice::from_raw_parts(
						blob.GetBufferPointer().cast(),
						blob.GetBufferSize(),
					),
				)
				.ok()?;
			let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
				pRootSignature: ManuallyDrop::new(Some(root.clone())),
				CS: D3D12_SHADER_BYTECODE {
					pShaderBytecode: code.as_ptr().cast(),
					BytecodeLength: code.len(),
				},
				..Default::default()
			};
			let pipeline = raw.CreateComputePipelineState(&desc);
			ManuallyDrop::drop(&mut desc.pRootSignature);
			Some(Self {
				device,
				raw,
				root,
				pipeline: pipeline.ok()?,
			})
		}
	}
}
impl Accelerator for Kernel {
	fn api(&self) -> &'static str {
		"D3D12"
	}
	fn storage(&self, queue: &wgpu::Queue, size: u64, data: Option<&[u8]>) -> Option<Buffer> {
		if size == 0 || size % 4 != 0 || data.is_some_and(|v| v.len() as u64 != size) {
			return None;
		}
		// SAFETY: committed resources start zeroed. wgpu receives the same device,
		// initial COMMON state and compatible storage/transfer flags.
		unsafe {
			let mut resource: Option<ID3D12Resource> = None;
			self.raw
				.CreateCommittedResource(
					&D3D12_HEAP_PROPERTIES {
						Type: D3D12_HEAP_TYPE_DEFAULT,
						CreationNodeMask: 1,
						VisibleNodeMask: 1,
						..Default::default()
					},
					D3D12_HEAP_FLAG_NONE,
					&D3D12_RESOURCE_DESC {
						Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
						Width: size,
						Height: 1,
						DepthOrArraySize: 1,
						MipLevels: 1,
						SampleDesc: DXGI_SAMPLE_DESC {
							Count: 1,
							Quality: 0,
						},
						Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
						Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
						..Default::default()
					},
					D3D12_RESOURCE_STATE_COMMON,
					None,
					&mut resource,
				)
				.ok()?;
			let resource = resource?;
			let hal = wgpu::hal::dx12::Device::buffer_from_raw(resource.clone(), size);
			let wrapped = self.device.create_buffer_from_hal::<Dx12>(
				hal,
				&wgpu::BufferDescriptor {
					size,
					usage: Usage::COPY_SRC | Usage::COPY_DST | Usage::STORAGE,
					mapped_at_creation: false,
					label: Some("DX12 composition"),
				},
			);
			if let Some(bytes) = data {
				queue.write_buffer(&wrapped, 0, bytes);
			}
			Some(Buffer(
				wrapped,
				Some(Arc::new(Allocation(resource, self.device.clone()))),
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
		let refs = [a?, b?, c?];
		if refs.iter().any(|r| !Arc::ptr_eq(&r.1, &self.device)) {
			return None;
		}
		// SAFETY: one allocator per submission. The queue marker after Execute
		// retains all borrowed GPU virtual addresses and the allocator until retirement.
		unsafe {
			let alloc: ID3D12CommandAllocator = self
				.raw
				.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
				.ok()?;
			let list: ID3D12GraphicsCommandList = self
				.raw
				.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &self.pipeline)
				.ok()?;
			list.SetComputeRootSignature(&self.root);
			list.SetComputeRootShaderResourceView(0, refs[0].0.GetGPUVirtualAddress());
			list.SetComputeRootUnorderedAccessView(1, refs[1].0.GetGPUVirtualAddress());
			list.SetComputeRootShaderResourceView(2, refs[2].0.GetGPUVirtualAddress());
			list.SetComputeRoot32BitConstants(3, 32, params.as_ptr().cast(), 0);
			list.Dispatch(size[0].div_ceil(8), size[1].div_ceil(8), 1);
			list.Close().ok()?;
			let cmd = list.cast::<ID3D12CommandList>().ok()?;
			let hold = (
				alloc,
				list,
				buffers.map(|b| b.clone()),
				self.pipeline.clone(),
				self.root.clone(),
			);
			super::transition(&self.device, queue, buffers);
			queue
				.as_hal::<Dx12>()?
				.as_raw()
				.ExecuteCommandLists(&[Some(cmd)]);
			queue.submit([]);
			queue.on_submitted_work_done(move || drop(hold));
			Some(())
		}
	}
}
