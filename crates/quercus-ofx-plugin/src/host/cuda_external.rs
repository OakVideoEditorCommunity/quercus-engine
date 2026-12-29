//! Linux CUDA Driver API interop. The FD is consumed only on successful import.
//! The output is a packed F32 RGBA buffer, never a tiled Vulkan image.
use super::dlsym_fn;
use std::ffi::{c_int, c_void};
use std::os::fd::{AsRawFd, OwnedFd};

#[repr(C)]
struct Handle {
	kind: c_int,
	_align: u32,
	// CUDA_EXTERNAL_MEMORY_HANDLE_DESC.handle is a union whose widest
	// member consists of two pointers. Linux uses just the leading int.
	fd: c_int,
	padding: [u32; 3],
	size: u64,
	flags: u32,
	reserved: [u32; 16],
}

#[repr(C)]
struct Region {
	offset: u64,
	size: u64,
	flags: u32,
	reserved: [u32; 16],
}

pub(super) struct ExternalApi {
	uuid: unsafe extern "C" fn(*mut [u8; 16], c_int) -> c_int,
	import: unsafe extern "C" fn(*mut *mut c_void, *const Handle) -> c_int,
	map: unsafe extern "C" fn(*mut u64, *mut c_void, *const Region) -> c_int,
	copy: unsafe extern "C" fn(u64, u64, usize) -> c_int,
	destroy: unsafe extern "C" fn(*mut c_void) -> c_int,
}

impl ExternalApi {
	pub(super) unsafe fn load(handle: *mut c_void) -> Option<Self> {
		unsafe {
			Some(Self {
				uuid: dlsym_fn(handle, "cuDeviceGetUuid_v2")?,
				import: dlsym_fn(handle, "cuImportExternalMemory")?,
				map: dlsym_fn(handle, "cuExternalMemoryGetMappedBuffer")?,
				copy: dlsym_fn(handle, "cuMemcpyDtoD_v2")?,
				destroy: dlsym_fn(handle, "cuDestroyExternalMemory")?,
			})
		}
	}

	pub(super) fn transfer(
		&self,
		driver: &super::CudaApi,
		device: i32,
		local: u64,
		read: bool,
		fd: OwnedFd,
		size: u64,
		uuid: [u8; 16],
		bytes: usize,
	) -> bool {
		let Some(sync) = driver.stream_synchronize else {
			return false;
		};
		let mut actual = [0; 16];
		if bytes as u64 > size || unsafe { (self.uuid)(&mut actual, device) } != 0 || uuid != actual
		{
			return false;
		}
		let handle = Handle {
			kind: 1, // CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD
			_align: 0,
			fd: fd.as_raw_fd(),
			padding: [0; 3],
			size,
			flags: 1, // CUDA_EXTERNAL_MEMORY_DEDICATED
			reserved: [0; 16],
		};
		let region = Region {
			offset: 0,
			size: bytes as u64,
			flags: 0,
			reserved: [0; 16],
		};
		let mut memory = std::ptr::null_mut();
		let mut dst = 0;
		// SAFETY: the caller holds the matching primary context and source.
		// After import all paths must release the mapped pointer before the handle.
		unsafe {
			if (self.import)(&mut memory, &handle) != 0 {
				return false;
			}
			std::mem::forget(fd);
			let mut ok = (self.map)(&mut dst, memory, &region) == 0;
			if ok {
				let (to, from) = if read { (local, dst) } else { (dst, local) };
				ok = (self.copy)(to, from, bytes) == 0;
				// Device-to-device copies may return before the GPU completes.
				ok &= sync(std::ptr::null_mut()) == 0;
				ok &= (driver.mem_free)(dst) == 0;
			}
			ok & ((self.destroy)(memory) == 0)
		}
	}
}

// CUDA Driver ABI on 64-bit Linux. The handle union starts after 4 bytes of padding.
const _: () = {
	assert!(std::mem::offset_of!(Handle, fd) == 8);
	assert!(std::mem::offset_of!(Handle, size) == 24);
	assert!(std::mem::size_of::<Handle>() == 104);
	assert!(std::mem::size_of::<Region>() == 88);
};

#[test]
fn cuda_vulkan_preserves_working_raster() {
	if std::env::var_os("QUERCUS_CUDA_VULKAN_TESTS").is_none() {
		return;
	}
	let gpu = quercus_core::backend::gpu_or_skip("CUDA/Vulkan interop").unwrap();
	let token = gpu.create_texture(128, 64).unwrap();
	let odd = gpu.create_texture(127, 64).unwrap();
	for i in 0..4 {
		let data = (0..128 * 64 * 4)
			.flat_map(|n| ((n as f32 - 16384.) / 256. + i as f32).to_le_bytes())
			.collect::<Vec<_>>();
		let src = super::CudaBuffer::from_bytes(&data, None).unwrap();
		assert!(!src.stage_device(&gpu, odd));
		assert!(src.stage_device(&gpu, token));
		drop(src);
		assert!(gpu.download(token).unwrap().data == data);
		let input = super::CudaBuffer::from_gpu(&gpu, token, data.len()).unwrap();
		assert!(input.download(None).unwrap() == data);
	}
	let raw = [f32::INFINITY, -0., f32::NEG_INFINITY, f32::NAN]
		.map(f32::to_le_bytes)
		.concat()
		.repeat(128 * 64);
	assert!(gpu.stage_working_pixels(token, |mut bytes| {
		bytes.copy_from_slice(&raw);
		true
	}));
	let expected = [0f32, -0., 0., 0.]
		.map(f32::to_le_bytes)
		.concat()
		.repeat(128 * 64);
	let input = super::CudaBuffer::from_gpu(&gpu, token, raw.len()).unwrap();
	assert!(input.download(None).unwrap() == expected);
	assert!(gpu.download(token).unwrap().data == raw);
	gpu.destroy_texture(odd);
	gpu.destroy_texture(token);

	// Exercise the complete 4K allocation and row pitch with distinct rows.
	let token = gpu.create_texture(3840, 2160).unwrap();
	let data = (0..3840 * 2160 * 4)
		.flat_map(|n| ((n % 65521) as f32 / 1024. - 1.).to_le_bytes())
		.collect::<Vec<_>>();
	let src = super::CudaBuffer::from_bytes(&data, None).unwrap();
	assert!(src.stage_device(&gpu, token));
	drop(src);
	assert!(gpu.download(token).unwrap().data == data);
	let input = super::CudaBuffer::from_gpu(&gpu, token, data.len()).unwrap();
	assert!(input.download(None).unwrap() == data);
	gpu.destroy_texture(token);
}
