// Quercus Video Editor - Non-Linear Video Editor
// Copyright (C) 2026 Quercus Team
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! M5: importing platform hardware surfaces as wgpu textures.
//!
//! The video decoder produces hardware surfaces (VAAPI/NVDEC/D3D11VA/
//! VideoToolbox). Instead of downloading each frame to system memory and
//! re-uploading it, the surface's platform handle is wrapped into a
//! `wgpu::Texture` on the engine's own device:
//!
//! - **Linux**: the VAAPI surface's DMA-BUF plane (fd/offset/pitch/
//!   modifier) is imported into a raw Vulkan image
//!   (`VK_EXT_external_memory_dma_buf` + `VK_EXT_image_drm_format_modifier`)
//!   and wrapped through `wgpu_hal::vulkan::Device::texture_from_raw`.
//! - **Windows**: the D3D11VA texture's shared NT handle is wrapped via
//!   `wgpu_hal::vulkan::Device::texture_from_d3d11_shared_handle`.
//! - **macOS**: the VideoToolbox CVPixelBuffer's IOSurface is wrapped in a
//!   Metal texture (`newTextureWithDescriptor:iosurface:plane:`) and
//!   handed to `wgpu_hal::metal::Device::texture_from_raw`.
//!
//! Everything here is `unsafe` platform glue; the *only* consumer is the
//! decode import in `quercus-codec::gpuinterop`, and any failure must be
//! treated as "fall back to the staging path for this frame" — never as a
//! hard error that poisons later frames.

use std::sync::Arc;

#[cfg(target_os = "windows")]
use std::ffi::c_void;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::sync::OnceLock;

use super::*;

// The first compatible type can be system RAM even on a discrete GPU.
// Keep graph images local or let create_texture_format use wgpu's allocator.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn local_types(
	props: &ash::vk::PhysicalDeviceMemoryProperties,
	mask: u32,
) -> impl Iterator<Item = u32> + '_ {
	(0..props.memory_type_count).filter(move |&i| {
		mask & (1 << i) != 0
			&& props.memory_types[i as usize]
				.property_flags
				.contains(ash::vk::MemoryPropertyFlags::DEVICE_LOCAL)
	})
}

/// A DMA-BUF plane of a hardware frame (Linux/Vulkan import).
///
/// The `fd` is borrowed: the import duplicates it before handing it to
/// Vulkan, so the caller keeps ownership of the original.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
pub struct DmaBufPlane {
	/// DMA-BUF file descriptor.
	pub fd: i32,
	/// Byte offset of the plane inside the buffer object.
	pub offset: u64,
	/// Row pitch in bytes.
	pub pitch: u64,
	/// DRM format modifier (`DRM_FORMAT_MOD_*`).
	pub modifier: u64,
}

/// Platform external memory backing one wgpu texture (OpenFX GL
/// zero-copy): a Linux `OPAQUE_FD` or a Windows `OPAQUE_WIN32` NT handle.
///
/// The texture itself owns the `VkImage`/`VkDeviceMemory` through the
/// wgpu-hal drop callback. This struct only keeps the exported handle
/// (closed on drop) and the metadata GL needs for the matching
/// `glImportMemory*` / `glTexStorageMem2DEXT` call.
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) struct ExternalTexture {
	#[cfg(target_os = "linux")]
	memory_type: u32,
	#[cfg(target_os = "linux")]
	fd: OwnedFd,
	#[cfg(target_os = "windows")]
	handle: isize,
	size: u64,
	width: u32,
	height: u32,
	format: wgpu::TextureFormat,
}

#[cfg(target_os = "windows")]
impl Drop for ExternalTexture {
	fn drop(&mut self) {
		unsafe {
			CloseHandle(self.handle as *mut c_void);
		}
	}
}

/// A borrowed handle to a wgpu texture whose Vulkan memory is exportable
/// (Linux `OPAQUE_FD` / Windows `OPAQUE_WIN32`).
///
/// It keeps the wgpu texture alive and exposes a duplicate handle. The
/// caller imports the duplicate into GL; GL takes ownership of that
/// duplicate and closes it when the memory object is deleted.
#[cfg(any(target_os = "linux", target_os = "windows"))]
#[derive(Clone)]
pub struct GlMemoryExport {
	external: Arc<ExternalTexture>,
	/// Keeps the wgpu/hal texture (and its drop callback) alive while the
	/// plugin renders into the imported GL texture.
	_texture: Arc<wgpu::Texture>,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl GlMemoryExport {
	/// Width in pixels of the exported texture.
	///
	/// This is the extent the GL memory object is created with (via the
	/// `glImportMemory*` call), so it must match the image the plugin renders
	/// into.
	pub fn width(&self) -> u32 {
		self.external.width
	}
	/// Height in pixels of the exported texture.
	///
	/// This is the extent the GL memory object is created with (via the
	/// `glImportMemory*` call), so it must match the image the plugin renders
	/// into.
	pub fn height(&self) -> u32 {
		self.external.height
	}
	/// The `wgpu::TextureFormat` of the exported texture.
	///
	/// The GL bridge maps it to the matching internal format when creating the
	/// imported GL texture; it is the format requested at creation.
	pub fn format(&self) -> wgpu::TextureFormat {
		self.external.format
	}
	/// Allocation size in bytes (the `size` argument of
	/// `glImportMemoryFdEXT` / `glImportMemoryWin32HandleEXT`).
	pub fn size(&self) -> u64 {
		self.external.size
	}

	/// Linux: duplicate the exported opaque fd. The caller owns the
	/// returned fd and must hand it to exactly one GL memory object (or
	/// close it).
	#[cfg(target_os = "linux")]
	pub fn try_clone_fd(&self) -> Result<OwnedFd> {
		let fd = unsafe { libc::dup(self.external.fd.as_raw_fd()) };
		if fd < 0 {
			return Err(Error::Failed("dup(opaque fd) failed".into()));
		}
		Ok(unsafe { OwnedFd::from_raw_fd(fd) })
	}

	/// Windows: duplicate the exported NT handle. The caller owns the
	/// duplicate and must hand it to exactly one GL memory object (or
	/// close it).
	#[cfg(target_os = "windows")]
	pub fn try_clone_handle(&self) -> Result<isize> {
		let mut duplicate = 0isize;
		let ok = unsafe {
			DuplicateHandle(
				GetCurrentProcess(),
				self.external.handle,
				GetCurrentProcess(),
				&mut duplicate,
				0,
				0,
				DUPLICATE_SAME_ACCESS,
			)
		};
		if ok == 0 {
			return Err(Error::Failed("DuplicateHandle(opaque win32) failed".into()));
		}
		Ok(duplicate)
	}
}

#[cfg(target_os = "windows")]
const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
unsafe extern "system" {
	fn GetCurrentProcess() -> *mut c_void;
	fn DuplicateHandle(
		h_source_process: *mut c_void,
		h_source_handle: isize,
		h_target_process: *mut c_void,
		lp_target_handle: *mut isize,
		dw_desired_access: u32,
		b_inherit_handle: i32,
		dw_options: u32,
	) -> i32;
	fn CloseHandle(h_object: *mut c_void) -> i32;
}

#[cfg(target_os = "windows")]
#[link(name = "opengl32")]
unsafe extern "system" {
	fn wglGetProcAddress(name: *const u8) -> *mut c_void;
	fn glDeleteTextures(count: i32, names: *const u32);
}

#[cfg(target_os = "windows")]
unsafe fn wgl_function<T: Copy>(name: &[u8]) -> Option<T> {
	let address = unsafe { wglGetProcAddress(name.as_ptr()) };
	if address.is_null() {
		None
	} else {
		Some(unsafe { std::mem::transmute_copy(&address) })
	}
}

/// Release one registered D3D11/GL object while its WGL context is current.
#[cfg(target_os = "windows")]
unsafe fn destroy_wgl_d3d11_texture(device: usize, object: usize, name: u32) {
	if object != 0 {
		if let Some(unlock) = wgl_function::<
			unsafe extern "system" fn(usize, i32, *const usize) -> i32,
		>(b"wglDXUnlockObjectsNV\0")
		{
			unsafe { unlock(device, 1, &object) };
		}
		if let Some(unregister) = wgl_function::<unsafe extern "system" fn(usize, usize) -> i32>(
			b"wglDXUnregisterObjectNV\0",
		) {
			unsafe { unregister(device, object) };
		}
	}
	if name != 0 {
		unsafe { glDeleteTextures(1, &name) };
	}
	if device != 0 {
		if let Some(close) =
			wgl_function::<unsafe extern "system" fn(usize) -> i32>(b"wglDXCloseDeviceNV\0")
		{
			unsafe { close(device) };
		}
	}
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
struct AshDispatch {
	_entry: ash::Entry,
	_instance: ash::Instance,
	get_device_proc_addr: ash::vk::PFN_vkGetDeviceProcAddr,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl AshDispatch {
	#[cfg(target_os = "linux")]
	fn get_memory_fd(&self, device: ash::vk::Device) -> Option<ash::vk::PFN_vkGetMemoryFdKHR> {
		let name = std::ffi::CStr::from_bytes_with_nul(b"vkGetMemoryFdKHR\0").ok()?;
		let raw = unsafe { (self.get_device_proc_addr)(device, name.as_ptr()) }?;
		Some(unsafe { std::mem::transmute(raw) })
	}

	#[cfg(target_os = "windows")]
	fn get_memory_win32_handle(
		&self,
		device: ash::vk::Device,
	) -> Option<ash::vk::PFN_vkGetMemoryWin32HandleKHR> {
		let name = std::ffi::CStr::from_bytes_with_nul(b"vkGetMemoryWin32HandleKHR\0").ok()?;
		let raw = unsafe { (self.get_device_proc_addr)(device, name.as_ptr()) }?;
		Some(unsafe { std::mem::transmute(raw) })
	}
}

// SAFETY: the dispatch table is immutable after construction; Vulkan
// function pointers and the instance handle are process-level, and the
// context method calling this is already Send+Sync.
#[cfg(any(target_os = "linux", target_os = "windows"))]
unsafe impl Send for AshDispatch {}
#[cfg(any(target_os = "linux", target_os = "windows"))]
unsafe impl Sync for AshDispatch {}

#[cfg(any(target_os = "linux", target_os = "windows"))]
/// Lazily creates the process-wide Vulkan instance used for external-memory
/// handle queries.
///
/// The instance is created once (guarded by a `OnceLock`) with API version 1.1
/// and kept for the process lifetime; later calls return the same dispatch
/// table. Returns `None` when the Vulkan loader cannot be loaded or instance
/// creation fails, in which case callers import the memory without the
/// handle-extension query and fail cleanly instead of panicking.
fn ash_dispatch() -> Option<&'static AshDispatch> {
	static DISPATCH: OnceLock<Option<AshDispatch>> = OnceLock::new();
	DISPATCH
		.get_or_init(|| unsafe {
			let entry = ash::Entry::load().ok()?;
			let app = ash::vk::ApplicationInfo::default().api_version(ash::vk::API_VERSION_1_1);
			let create = ash::vk::InstanceCreateInfo::default().application_info(&app);
			let instance = entry.create_instance(&create, None).ok()?;
			let get_device_proc_addr = instance.fp_v1_0().get_device_proc_addr;
			Some(AshDispatch {
				_entry: entry,
				_instance: instance,
				get_device_proc_addr,
			})
		})
		.as_ref()
}

/// The Metal pixel format for an IOSurface plane (macOS)./// The Metal pixel format for an IOSurface plane (macOS).
#[cfg(target_os = "macos")]
fn iosurface_pixel_format(format: wgpu::TextureFormat) -> Option<objc2_metal::MTLPixelFormat> {
	use objc2_metal::MTLPixelFormat;
	Some(match format {
		wgpu::TextureFormat::R8Unorm => MTLPixelFormat::R8Unorm,
		wgpu::TextureFormat::Rg8Unorm => MTLPixelFormat::RG8Unorm,
		wgpu::TextureFormat::R16Unorm => MTLPixelFormat::R16Unorm,
		wgpu::TextureFormat::Rg16Unorm => MTLPixelFormat::RG16Unorm,
		_ => return None,
	})
}

/// Registration parameters for one imported texture alias: dimensions,
/// array size, layout, plane aspect and the selected array slice (M5).
#[derive(Clone, Copy)]
struct ImportedTextureDesc {
	width: u32,
	height: u32,
	array_layers: u32,
	format: wgpu::TextureFormat,
	aspect: wgpu::TextureAspect,
	layer: Option<(u32, u32)>,
}

/// Caller-owned resource tied to an imported texture's lifetime (M5):
/// the decoder's hardware `AVFrame` stays alive until the GPU texture is
/// destroyed, so the decoder's surface pool cannot recycle the memory
/// while the GPU still samples it. The closure runs exactly once, right
/// before the platform resources are released.
pub type ImportGuard = Box<dyn FnOnce() + Send + Sync>;

/// The plane formats the import accepts. Kept small on purpose: luma and
/// interleaved chroma for 8-bit NV12 and 16-bit-container P010.
#[cfg(target_os = "linux")]
fn import_vk_format(format: wgpu::TextureFormat) -> Option<ash::vk::Format> {
	use ash::vk::Format;
	Some(match format {
		wgpu::TextureFormat::R8Unorm => Format::R8_UNORM,
		wgpu::TextureFormat::Rg8Unorm => Format::R8G8_UNORM,
		wgpu::TextureFormat::R16Unorm => Format::R16_UNORM,
		wgpu::TextureFormat::Rg16Unorm => Format::R16G16_UNORM,
		_ => return None,
	})
}

impl GpuContext {
	/// Import one DMA-BUF plane as a GPU texture (Linux/Vulkan).
	///
	/// Returns the registry token. `keep_alive` (the decoder's mapped
	/// `AVFrame`) runs when the GPU texture is destroyed, after the GPU is
	/// done with it.
	#[cfg(target_os = "linux")]
	pub fn import_dmabuf_plane(
		&self,
		width: u32,
		height: u32,
		format: wgpu::TextureFormat,
		plane: DmaBufPlane,
		keep_alive: Option<ImportGuard>,
	) -> Result<u64> {
		use ash::vk;
		use wgpu::hal;

		if self.kind != BackendKind::Vulkan || width == 0 || height == 0 {
			return Err(Error::State);
		}
		let Some(vk_format) = import_vk_format(format) else {
			return Err(Error::Invalid);
		};
		let guard = unsafe { self.device.as_hal::<hal::api::Vulkan>() }.ok_or(Error::State)?;
		let hal_device: &hal::vulkan::Device = &guard;
		let raw = hal_device.raw_device().clone();
		let _ = hal_device.raw_physical_device();

		let layouts = [vk::SubresourceLayout {
			offset: plane.offset,
			size: 0,
			row_pitch: plane.pitch,
			array_pitch: 0,
			depth_pitch: 0,
		}];
		let external = vk::ExternalMemoryImageCreateInfo::default()
			.handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
		let mut modifier = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
			.drm_format_modifier(plane.modifier)
			.plane_layouts(&layouts);
		modifier.p_next = (&external as *const vk::ExternalMemoryImageCreateInfo).cast();

		let info = vk::ImageCreateInfo::default()
			.image_type(vk::ImageType::TYPE_2D)
			.format(vk_format)
			.extent(vk::Extent3D {
				width,
				height,
				depth: 1,
			})
			.mip_levels(1)
			.array_layers(1)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
			.usage(vk::ImageUsageFlags::SAMPLED)
			.sharing_mode(vk::SharingMode::EXCLUSIVE)
			.initial_layout(vk::ImageLayout::UNDEFINED)
			.push_next(&mut modifier);
		let image = unsafe { raw.create_image(&info, None) }
			.map_err(|e| Error::Failed(format!("vkCreateImage(dmabuf): {e:?}")))?;

		let req = unsafe { raw.get_image_memory_requirements(image) };

		// Duplicate the fd: Vulkan takes ownership of the imported fd on a
		// successful `vkAllocateMemory` and closes it when the memory is
		// freed; the decoder keeps its own.
		let dup_fd = unsafe { libc::dup(plane.fd) };
		if dup_fd < 0 {
			unsafe { raw.destroy_image(image, None) };
			return Err(Error::Failed("dup(dmabuf fd) failed".into()));
		}
		// Pick the memory type by trying the compatible ones in order —
		// `vkGetPhysicalDeviceMemoryProperties` is instance-level and
		// wgpu-hal keeps its raw instance private. The compatible set is
		// usually tiny (often one DEVICE_LOCAL type on discrete GPUs).
		let mut import = vk::ImportMemoryFdInfoKHR::default()
			.handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
			.fd(dup_fd);
		let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
		let mut last_err = None;
		let mut memory = None;
		for type_index in 0..32u32 {
			if req.memory_type_bits & (1 << type_index) == 0 {
				continue;
			}
			let alloc = vk::MemoryAllocateInfo::default()
				.allocation_size(req.size)
				.memory_type_index(type_index)
				.push_next(&mut dedicated)
				.push_next(&mut import);
			match unsafe { raw.allocate_memory(&alloc, None) } {
				Ok(m) => {
					memory = Some(m);
					break;
				}
				Err(e) => last_err = Some((type_index, e)),
			}
		}
		let Some(memory) = memory else {
			unsafe {
				libc::close(dup_fd);
				raw.destroy_image(image, None);
			}
			return Err(Error::Failed(format!(
				"vkAllocateMemory(import) failed for every compatible type: {last_err:?}"
			)));
		};
		if let Err(e) = unsafe { raw.bind_image_memory(image, memory, 0) } {
			unsafe {
				raw.free_memory(memory, None);
				raw.destroy_image(image, None);
			}
			return Err(Error::Failed(format!("vkBindImageMemory: {e:?}")));
		}

		let hal_desc = hal::TextureDescriptor {
			label: Some("quercusrender-imported-dmabuf"),
			size: wgpu::Extent3d {
				width,
				height,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format,
			usage: wgpu_types::TextureUses::RESOURCE,
			memory_flags: hal::MemoryFlags::empty(),
			view_formats: Vec::new(),
		};
		// wgpu-hal does not destroy external images (it cannot know how);
		// the drop guard owns both the image and the imported memory, and
		// carries the decoder's frame-keep-alive with it.
		let raw_guard = raw.clone();
		let drop_guard: hal::DropCallback = Box::new(move || unsafe {
			if let Some(keep) = keep_alive {
				keep();
			}
			raw_guard.destroy_image(image, None);
			raw_guard.free_memory(memory, None);
		});
		let hal_texture = unsafe {
			hal_device.texture_from_raw(
				image,
				&hal_desc,
				Some(drop_guard),
				hal::vulkan::TextureMemory::External,
			)
		};
		self.register_imported_texture::<hal::api::Vulkan>(
			hal_texture,
			ImportedTextureDesc {
				width,
				height,
				array_layers: 1,
				format,
				aspect: wgpu::TextureAspect::All,
				layer: None,
			},
		)
	}

	/// Import one plane of an opaque Linux FD (CUDA VMM / driver-private
	/// handle) as a linear Vulkan image.
	///
	/// The FD is duplicated and owned by Vulkan after a successful allocation;
	/// the image is registered like the DMA-BUF path and addressed by the linear
	/// image extents.
	///
	/// # Arguments
	///
	/// * `width` / `height` - plane size in pixels; must be non-zero.
	/// * `format` - plane format; 16-bit normalized formats additionally require
	///   the device's 16-bit-normalized feature.
	/// * `fd` - opaque Linux file descriptor; duplicated internally, so the
	///   caller keeps ownership of `fd`.
	/// * `offset` - byte offset into the exported allocation.
	/// * `_pitch` - retained for layout diagnostics only; linear image addressing
	///   is driven by the image extents.
	/// * `keep_alive` - optional guard dropped when the imported texture is
	///   released, keeping the producer's memory alive while GL reads it.
	///
	/// # Errors
	///
	/// `Error::State` for a non-Vulkan context, a zero size, or a 16-bit
	/// normalized format the device does not support; `Error::Invalid` for a
	/// format with no Vulkan equivalent; `Error::Failed` when the fd duplication
	/// or image/memory creation fails.
	#[cfg(target_os = "linux")]
	pub fn import_opaque_fd_plane(
		&self,
		width: u32,
		height: u32,
		format: wgpu::TextureFormat,
		fd: i32,
		offset: u64,
		_pitch: u64,
		keep_alive: Option<ImportGuard>,
	) -> Result<u64> {
		use ash::vk;
		use wgpu::hal;

		if self.kind != BackendKind::Vulkan || width == 0 || height == 0 {
			return Err(Error::State);
		}
		// A host-adopted device may not have enabled the 16-bit normalized
		// texture feature. Creating such an external texture anyway produces
		// an invalid bind group at draw time; report a capability gap so the
		// decoder falls back to staging instead.
		if matches!(
			format,
			wgpu::TextureFormat::R16Unorm
				| wgpu::TextureFormat::Rg16Unorm
				| wgpu::TextureFormat::Rgba16Unorm
		) && !self.supports_16bit_norm_planes()
		{
			return Err(Error::State);
		}
		let Some(vk_format) = import_vk_format(format) else {
			return Err(Error::Invalid);
		};
		let guard = unsafe { self.device.as_hal::<hal::api::Vulkan>() }.ok_or(Error::State)?;
		let hal_device: &hal::vulkan::Device = &guard;
		let raw = hal_device.raw_device().clone();
		let _ = hal_device.raw_physical_device();

		let mut external = vk::ExternalMemoryImageCreateInfo::default()
			.handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
		let info = vk::ImageCreateInfo::default()
			.image_type(vk::ImageType::TYPE_2D)
			.format(vk_format)
			.extent(vk::Extent3D {
				width,
				height,
				depth: 1,
			})
			.mip_levels(1)
			.array_layers(1)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(vk::ImageTiling::LINEAR)
			.usage(vk::ImageUsageFlags::SAMPLED)
			.sharing_mode(vk::SharingMode::EXCLUSIVE)
			.initial_layout(vk::ImageLayout::UNDEFINED)
			.push_next(&mut external);
		let image = unsafe { raw.create_image(&info, None) }
			.map_err(|e| Error::Failed(format!("vkCreateImage(dmabuf): {e:?}")))?;

		let req = unsafe { raw.get_image_memory_requirements(image) };

		// Duplicate the fd: Vulkan takes ownership of the imported fd on a
		// successful `vkAllocateMemory` and closes it when the memory is
		// freed; the decoder keeps its own.
		let dup_fd = unsafe { libc::dup(fd) };
		if dup_fd < 0 {
			unsafe { raw.destroy_image(image, None) };
			return Err(Error::Failed("dup(dmabuf fd) failed".into()));
		}
		// Pick the memory type by trying the compatible ones in order —
		// `vkGetPhysicalDeviceMemoryProperties` is instance-level and
		// wgpu-hal keeps its raw instance private. The compatible set is
		// usually tiny (often one DEVICE_LOCAL type on discrete GPUs).
		let mut import = vk::ImportMemoryFdInfoKHR::default()
			.handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD)
			.fd(dup_fd);
		let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
		let mut last_err = None;
		let mut memory = None;
		for type_index in 0..32u32 {
			if req.memory_type_bits & (1 << type_index) == 0 {
				continue;
			}
			let alloc = vk::MemoryAllocateInfo::default()
				.allocation_size(req.size)
				.memory_type_index(type_index)
				.push_next(&mut dedicated)
				.push_next(&mut import);
			match unsafe { raw.allocate_memory(&alloc, None) } {
				Ok(m) => {
					memory = Some(m);
					break;
				}
				Err(e) => last_err = Some((type_index, e)),
			}
		}
		let Some(memory) = memory else {
			unsafe {
				libc::close(dup_fd);
				raw.destroy_image(image, None);
			}
			return Err(Error::Failed(format!(
				"vkAllocateMemory(import) failed for every compatible type: {last_err:?}"
			)));
		};
		if let Err(e) = unsafe { raw.bind_image_memory(image, memory, offset) } {
			unsafe {
				raw.free_memory(memory, None);
				raw.destroy_image(image, None);
			}
			return Err(Error::Failed(format!("vkBindImageMemory: {e:?}")));
		}

		let hal_desc = hal::TextureDescriptor {
			label: Some("quercusrender-imported-dmabuf"),
			size: wgpu::Extent3d {
				width,
				height,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format,
			usage: wgpu_types::TextureUses::RESOURCE,
			memory_flags: hal::MemoryFlags::empty(),
			view_formats: Vec::new(),
		};
		// wgpu-hal does not destroy external images (it cannot know how);
		// the drop guard owns both the image and the imported memory, and
		// carries the decoder's frame-keep-alive with it.
		let raw_guard = raw.clone();
		let drop_guard: hal::DropCallback = Box::new(move || unsafe {
			if let Some(keep) = keep_alive {
				keep();
			}
			raw_guard.destroy_image(image, None);
			raw_guard.free_memory(memory, None);
		});
		let hal_texture = unsafe {
			hal_device.texture_from_raw(
				image,
				&hal_desc,
				Some(drop_guard),
				hal::vulkan::TextureMemory::External,
			)
		};
		self.register_imported_texture::<hal::api::Vulkan>(
			hal_texture,
			ImportedTextureDesc {
				width,
				height,
				array_layers: 1,
				format,
				aspect: wgpu::TextureAspect::All,
				layer: None,
			},
		)
	}

	/// Run `f` with the engine-owned WGL context current and exclusively locked.
	///
	/// Adopted GL devices do not expose their owning instance/adapter through
	/// wgpu, so they return [`Error::State`] and use CPU staging instead.
	#[cfg(target_os = "windows")]
	pub fn with_wgl_context<R>(&self, f: impl FnOnce() -> R) -> Result<R> {
		use wgpu::hal;

		if self.kind != BackendKind::Gl {
			return Err(Error::State);
		}
		let adapter = self._adapter.as_ref().ok_or(Error::State)?;
		let hal_adapter = unsafe { adapter.as_hal::<hal::api::Gles>() }.ok_or(Error::State)?;
		let _context = hal_adapter.adapter_context().lock();
		Ok(f())
	}

	/// Wrap an RGBA8 D3D11 texture registered through `WGL_NV_DX_interop`.
	///
	/// The caller creates and locks the registration with
	/// [`GpuContext::with_wgl_context`]. Ownership of the WGL device/object,
	/// GL texture name and `keep_alive` passes here for both success and error.
	/// They are released with the same WGL context when the token is destroyed.
	#[cfg(target_os = "windows")]
	pub fn import_d3d11_gl_texture(
		self: &Arc<Self>,
		wgl_device: usize,
		wgl_object: usize,
		texture_name: u32,
		width: u32,
		height: u32,
		keep_alive: ImportGuard,
	) -> Result<u64> {
		use std::num::NonZeroU32;
		use wgpu::hal;

		let mut keep_alive = Some(keep_alive);
		let result = (|| {
			if self.kind != BackendKind::Gl || width == 0 || height == 0 {
				return Err(Error::State);
			}
			let Some(name) = NonZeroU32::new(texture_name) else {
				return Err(Error::Invalid);
			};
			let guard = unsafe { self.device.as_hal::<hal::api::Gles>() }.ok_or(Error::State)?;
			let hal_device: &hal::gles::Device = &guard;
			let hal_desc = hal::TextureDescriptor {
				label: Some("quercusrender-imported-d3d11-gl"),
				size: wgpu::Extent3d {
					width,
					height,
					depth_or_array_layers: 1,
				},
				mip_level_count: 1,
				sample_count: 1,
				dimension: wgpu::TextureDimension::D2,
				format: wgpu::TextureFormat::Rgba8Unorm,
				usage: wgpu_types::TextureUses::RESOURCE,
				memory_flags: hal::MemoryFlags::empty(),
				view_formats: Vec::new(),
			};
			let weak = Arc::downgrade(self);
			let drop_keep = keep_alive.take();
			let drop_guard: hal::DropCallback = Box::new(move || {
				if let Some(ctx) = weak.upgrade() {
					let _ = ctx.with_wgl_context(|| unsafe {
						destroy_wgl_d3d11_texture(wgl_device, wgl_object, texture_name)
					});
				}
				if let Some(keep) = drop_keep {
					keep();
				}
			});
			let hal_texture =
				unsafe { hal_device.texture_from_raw(name, &hal_desc, Some(drop_guard)) };
			self.register_imported_texture::<hal::api::Gles>(
				hal_texture,
				ImportedTextureDesc {
					width,
					height,
					array_layers: 1,
					format: wgpu::TextureFormat::Rgba8Unorm,
					aspect: wgpu::TextureAspect::All,
					layer: None,
				},
			)
		})();
		if result.is_err() {
			let _ = self.with_wgl_context(|| unsafe {
				destroy_wgl_d3d11_texture(wgl_device, wgl_object, texture_name)
			});
			if let Some(keep) = keep_alive.take() {
				keep();
			}
		}
		result
	}

	/// Import one slice of a D3D11VA texture array shared as an NT handle
	/// (Windows/Vulkan): one multi-planar image (`NV12`/`P010`) with
	/// `array_size` layers, registered twice (planes 0/1) for `slice`.
	///
	/// D3D11VA frames cycle through the decoder's surface array
	/// (`AVFrame::data[1]` is the slice index), so the imported VkImage
	/// must carry the whole array and the tokens must select their slice —
	/// otherwise only every N-th frame would be importable (M5 audit).
	///
	/// `keep_alive` runs when the image is destroyed; the handle itself is
	/// owned by the caller (Vulkan takes a resource reference, not the
	/// handle).
	#[cfg(target_os = "windows")]
	pub fn import_d3d11_shared_texture(
		&self,
		shared_handle: isize,
		width: u32,
		height: u32,
		format: wgpu::TextureFormat,
		array_size: u32,
		slice: u32,
		keep_alive: Option<ImportGuard>,
	) -> Result<(u64, u64)> {
		use ash::vk;
		use wgpu::hal;

		if self.kind != BackendKind::Vulkan || width == 0 || height == 0 {
			return Err(Error::State);
		}
		let array_size = array_size.max(1);
		if slice >= array_size {
			return Err(Error::Invalid);
		}
		let (vk_format, required_feature) = match format {
			wgpu::TextureFormat::NV12 => (
				vk::Format::G8_B8R8_2PLANE_420_UNORM,
				wgpu::Features::TEXTURE_FORMAT_NV12,
			),
			wgpu::TextureFormat::P010 => (
				vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
				wgpu::Features::TEXTURE_FORMAT_P010,
			),
			_ => return Err(Error::Invalid),
		};
		// Multi-planar formats need their device feature; without it the
		// hal texture would be created but every view invalid.
		if !self.device.features().contains(required_feature) {
			return Err(Error::State);
		}
		let guard = unsafe { self.device.as_hal::<hal::api::Vulkan>() }.ok_or(Error::State)?;
		let hal_device: &hal::vulkan::Device = &guard;
		let raw = hal_device.raw_device().clone();

		let mut external = vk::ExternalMemoryImageCreateInfo::default()
			.handle_types(vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE);
		let info = vk::ImageCreateInfo::default()
			.image_type(vk::ImageType::TYPE_2D)
			.format(vk_format)
			.extent(vk::Extent3D {
				width,
				height,
				depth: 1,
			})
			.mip_levels(1)
			.array_layers(array_size)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(vk::ImageTiling::OPTIMAL)
			.usage(vk::ImageUsageFlags::SAMPLED)
			.sharing_mode(vk::SharingMode::EXCLUSIVE)
			.initial_layout(vk::ImageLayout::UNDEFINED)
			.push_next(&mut external);
		let image = unsafe { raw.create_image(&info, None) }
			.map_err(|e| Error::Failed(format!("vkCreateImage(d3d11): {e:?}")))?;

		let req = unsafe { raw.get_image_memory_requirements(image) };
		// Dedicated allocation is required for imported D3D11 textures.
		let mut import = vk::ImportMemoryWin32HandleInfoKHR::default()
			.handle_type(vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE)
			.handle(shared_handle);
		let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
		let mut last_err = None;
		let mut memory = None;
		for type_index in 0..32u32 {
			if req.memory_type_bits & (1 << type_index) == 0 {
				continue;
			}
			let alloc = vk::MemoryAllocateInfo::default()
				.allocation_size(req.size)
				.memory_type_index(type_index)
				.push_next(&mut dedicated)
				.push_next(&mut import);
			match unsafe { raw.allocate_memory(&alloc, None) } {
				Ok(m) => {
					memory = Some(m);
					break;
				}
				Err(e) => last_err = Some((type_index, e)),
			}
		}
		let Some(memory) = memory else {
			unsafe { raw.destroy_image(image, None) };
			return Err(Error::Failed(format!(
				"vkAllocateMemory(import d3d11) failed: {last_err:?}"
			)));
		};
		if let Err(e) = unsafe { raw.bind_image_memory(image, memory, 0) } {
			unsafe {
				raw.free_memory(memory, None);
				raw.destroy_image(image, None);
			}
			return Err(Error::Failed(format!("vkBindImageMemory: {e:?}")));
		}

		let hal_desc = hal::TextureDescriptor {
			label: Some("quercusrender-imported-d3d11"),
			size: wgpu::Extent3d {
				width,
				height,
				depth_or_array_layers: array_size,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format,
			usage: wgpu_types::TextureUses::RESOURCE,
			memory_flags: hal::MemoryFlags::empty(),
			view_formats: Vec::new(),
		};
		let raw_guard = raw.clone();
		let drop_guard: hal::DropCallback = Box::new(move || unsafe {
			if let Some(keep) = keep_alive {
				keep();
			}
			raw_guard.destroy_image(image, None);
			raw_guard.free_memory(memory, None);
		});
		let hal_texture = unsafe {
			hal_device.texture_from_raw(
				image,
				&hal_desc,
				Some(drop_guard),
				hal::vulkan::TextureMemory::External,
			)
		};
		// Two plane views of the chosen slice of the multi-planar array:
		// Y at plane 0, interleaved chroma at plane 1.
		let desc = ImportedTextureDesc {
			width,
			height,
			array_layers: array_size,
			format,
			aspect: wgpu::TextureAspect::Plane0,
			layer: Some((slice, 1)),
		};
		let (y, texture) =
			self.register_imported_texture_shared::<hal::api::Vulkan>(hal_texture, desc)?;
		let uv = self.register_texture_entry(
			texture,
			ImportedTextureDesc {
				// The chroma plane's view is half-size; the planar pass
				// derives the sampling scale from the registered sizes.
				width: width.div_ceil(2),
				height: height.div_ceil(2),
				aspect: wgpu::TextureAspect::Plane1,
				..desc
			},
		);
		Ok((y, uv))
	}

	/// Import one IOSurface plane as a Metal-backed texture (macOS): the
	/// VideoToolbox pixel buffer's surface stays owned by the decoder; the
	/// caller keeps it alive via the planar texture's guard.
	///
	/// # Safety
	///
	/// `iosurface` must be a live `IOSurfaceRef` that stays valid until
	/// the imported texture is destroyed (the decoder's frame reference is
	/// held by the planar texture's keep-alive guard).
	#[cfg(target_os = "macos")]
	pub unsafe fn import_iosurface_plane(
		&self,
		iosurface: *mut std::ffi::c_void,
		plane: u32,
		width: u32,
		height: u32,
		format: wgpu::TextureFormat,
	) -> Result<u64> {
		use objc2::rc::Retained;
		use objc2::runtime::ProtocolObject;
		use objc2_io_surface::IOSurfaceRef;
		use objc2_metal::{
			MTLDevice as _, MTLStorageMode, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
		};
		use wgpu::hal;

		if self.kind != BackendKind::Metal || width == 0 || height == 0 || iosurface.is_null() {
			return Err(Error::State);
		}
		let Some(pixel_format) = iosurface_pixel_format(format) else {
			return Err(Error::Invalid);
		};
		let guard = unsafe { self.device.as_hal::<hal::api::Metal>() }.ok_or(Error::State)?;
		let hal_device: &hal::metal::Device = &guard;
		let device: &Retained<ProtocolObject<dyn objc2_metal::MTLDevice>> = hal_device.raw_device();

		let descriptor = MTLTextureDescriptor::new();
		descriptor.setTextureType(MTLTextureType::Type2D);
		descriptor.setPixelFormat(pixel_format);
		descriptor.setStorageMode(MTLStorageMode::Shared);
		descriptor.setUsage(MTLTextureUsage::ShaderRead);
		// SAFETY: plain descriptor field setters.
		unsafe {
			descriptor.setWidth(width as usize);
			descriptor.setHeight(height as usize);
			descriptor.setMipmapLevelCount(1);
		}
		// SAFETY: the caller guarantees a live IOSurface for the texture's
		// lifetime (the planar texture holds its keep-alive guard).
		let surface: &IOSurfaceRef = unsafe { &*(iosurface as *const IOSurfaceRef) };
		// SAFETY: `surface` is a live IOSurface for the texture's lifetime
		// (the caller's planar keep-alive holds the pixel buffer).
		let texture = device
			.newTextureWithDescriptor_iosurface_plane(&descriptor, surface, plane as usize)
			.ok_or_else(|| {
				Error::Failed("newTextureWithDescriptor:iosurface: returned nil".into())
			})?;

		let raw_type = MTLTextureType::Type2D;
		let hal_texture = unsafe {
			hal::metal::Device::texture_from_raw(
				texture,
				format,
				raw_type,
				1,
				1,
				hal::CopyExtent {
					width,
					height,
					depth: 1,
				},
			)
		};
		self.register_imported_texture::<hal::api::Metal>(
			hal_texture,
			ImportedTextureDesc {
				width,
				height,
				array_layers: 1,
				format,
				aspect: wgpu::TextureAspect::All,
				layer: None,
			},
		)
	}

	/// Registers a texture created through `create_texture_from_hal` and returns
	/// its registry token.
	///
	/// Shared tail of every platform import path (Linux dma-buf/opaque FD,
	/// Windows OPAQUE_WIN32, macOS IOSurface); the token is what later calls such
	/// as `texture_view` use to find the texture.
	///
	/// # Arguments
	///
	/// * `hal_texture` - hal texture produced by the platform importer.
	/// * `desc` - size/format/aspect/layer metadata for the registry entry.
	fn register_imported_texture<A: wgpu::hal::Api>(
		&self,
		hal_texture: A::Texture,
		desc: ImportedTextureDesc,
	) -> Result<u64> {
		self.register_imported_texture_shared::<A>(hal_texture, desc)
			.map(|(token, _)| token)
	}

	/// Creates the wgpu texture from `hal_texture`, registers it, and returns
	/// `(token, texture)`.
	///
	/// The returned `Arc` lets multi-plane/array importers register aliases for a
	/// single GPU texture (different plane aspects or layer ranges) without
	/// recreating it. Marks the context as used.
	///
	/// # Arguments
	///
	/// * `hal_texture` - hal texture produced by the platform importer.
	/// * `desc` - size/format/aspect/layer metadata for the registry entry.
	///
	/// The `Result` is part of the shared call shape used by every platform
	/// importer; this implementation currently never returns `Err`.
	fn register_imported_texture_shared<A: wgpu::hal::Api>(
		&self,
		hal_texture: A::Texture,
		desc: ImportedTextureDesc,
	) -> Result<(u64, Arc<wgpu::Texture>)> {
		let texture_desc = wgpu::TextureDescriptor {
			label: Some("quercusrender-imported"),
			size: wgpu::Extent3d {
				width: desc.width,
				height: desc.height,
				depth_or_array_layers: desc.array_layers.max(1),
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format: desc.format,
			usage: wgpu::TextureUsages::TEXTURE_BINDING,
			view_formats: &[],
		};
		let texture = unsafe {
			self.device
				.create_texture_from_hal::<A>(hal_texture, &texture_desc)
		};
		self.used.store(true, Ordering::Release);
		let texture = Arc::new(texture);
		let token = self.register_texture_entry(texture.clone(), desc);
		Ok((token, texture))
	}

	/// Inserts one registry entry for `texture` and returns its new token.
	///
	/// The token is a monotonically increasing `u64` (relaxed atomic) and is the
	/// handle later texture-API calls use to look the texture up. The entry takes
	/// one `Arc<wgpu::Texture>` reference and stores the caller-reported
	/// dimensions, format, aspect and array-layer range.
	///
	/// # Arguments
	///
	/// * `texture` - wgpu texture to register (shared ownership).
	/// * `desc` - metadata copied into the entry (size, format, plane aspect,
	///   optional array layer range).
	fn register_texture_entry(
		&self,
		texture: Arc<wgpu::Texture>,
		desc: ImportedTextureDesc,
	) -> u64 {
		let token = self.next_token.fetch_add(1, Ordering::Relaxed);
		lock(&self.textures).insert(
			token,
			GpuTexture {
				texture,
				width: desc.width,
				height: desc.height,
				format: desc.format,
				aspect: desc.aspect,
				layer: desc.layer,
				#[cfg(any(target_os = "linux", target_os = "windows"))]
				external: None,
				keep_alive: None,
			},
		);
		token
	}

	/// The view for `token`, honoring plane aspects and array slices
	/// (M5 imports).
	pub(crate) fn texture_view(&self, token: u64) -> Result<wgpu::TextureView> {
		let entry = lock(&self.textures)
			.get(&token)
			.cloned()
			.ok_or(Error::NotFound)?;
		let (base_array_layer, array_layer_count) = match entry.layer {
			Some((base, count)) => (base, Some(count)),
			None => (0, None),
		};
		Ok(entry.texture.create_view(&wgpu::TextureViewDescriptor {
			aspect: entry.aspect,
			base_array_layer,
			array_layer_count,
			// wgpu-core derives `D2Array` from the TEXTURE's layer count,
			// not from the view range: an array-imported slice must ask
			// for `D2` explicitly or the planar pass's `D2` layout
			// validation rejects the bind group (M5 desktop review).
			dimension: (array_layer_count == Some(1)).then_some(wgpu::TextureViewDimension::D2),
			..Default::default()
		}))
	}
}

#[cfg(target_os = "linux")]
impl GpuContext {
	/// True when this context was configured for OpenFX GL zero-copy.
	pub fn ofx_zerocopy_enabled(&self) -> bool {
		self.ofx_zerocopy
	}

	/// True when the context is a Vulkan device that can export
	/// `OPAQUE_FD` memory (the Linux/OpenFX zero-copy prerequisite).
	pub fn supports_gl_zerocopy(&self) -> bool {
		self.ofx_zerocopy && unsafe { self.device.as_hal::<wgpu::hal::api::Vulkan>() }.is_some()
	}

	/// Creates an `Rgba32Float` texture backed by exportable Vulkan memory
	/// (`OPAQUE_FD`).
	///
	/// The returned token is registered exactly like
	/// `GpuContext::create_texture`, but carries an `ExternalTexture` that
	/// `GpuContext::export_gl_memory` can hand to the GL bridge. Any failure
	/// leaves no partial Vulkan objects and is reported to the caller, which
	/// falls back to a normal texture.
	///
	/// # Arguments
	///
	/// * `width` / `height` - texture size in pixels; must be positive.
	/// * `format` - must be `wgpu::TextureFormat::Rgba32Float`.
	/// * `usage` - must include `TextureUsages::TEXTURE_BINDING`.
	///
	/// # Errors
	///
	/// `Error::Invalid` for a non-positive size, a format other than RGBA32F, or
	/// a `usage` without texture binding; `Error::State` when the device is not
	/// Vulkan or the hal device cannot be acquired; `Error::Failed` when
	/// image/memory allocation or exporting the fd fails.
	pub fn create_exportable_texture(
		&self,
		width: i32,
		height: i32,
		format: wgpu::TextureFormat,
		usage: wgpu::TextureUsages,
	) -> Result<u64> {
		use ash::vk;
		use wgpu::hal;

		if width <= 0
			|| height <= 0
			|| format != wgpu::TextureFormat::Rgba32Float
			|| !usage.contains(wgpu::TextureUsages::TEXTURE_BINDING)
		{
			return Err(Error::Invalid);
		}
		let guard = unsafe { self.device.as_hal::<hal::api::Vulkan>() }.ok_or(Error::State)?;
		let hal_device: &hal::vulkan::Device = &guard;
		let raw = hal_device.raw_device().clone();

		let mut external = vk::ExternalMemoryImageCreateInfo::default()
			.handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
		let info = vk::ImageCreateInfo::default()
			.image_type(vk::ImageType::TYPE_2D)
			.format(vk::Format::R32G32B32A32_SFLOAT)
			.extent(vk::Extent3D {
				width: width as u32,
				height: height as u32,
				depth: 1,
			})
			.mip_levels(1)
			.array_layers(1)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(vk::ImageTiling::OPTIMAL)
			.usage(
				vk::ImageUsageFlags::SAMPLED
					| vk::ImageUsageFlags::COLOR_ATTACHMENT
					| vk::ImageUsageFlags::TRANSFER_SRC
					| vk::ImageUsageFlags::TRANSFER_DST,
			)
			.sharing_mode(vk::SharingMode::EXCLUSIVE)
			.initial_layout(vk::ImageLayout::UNDEFINED)
			.push_next(&mut external);
		let image = unsafe { raw.create_image(&info, None) }
			.map_err(|e| Error::Failed(format!("vkCreateImage(opaque-fd): {e:?}")))?;
		let req = unsafe { raw.get_image_memory_requirements(image) };

		// SAFETY: both handles come from the same live HAL device guard.
		let props = unsafe {
			hal_device
				.shared_instance()
				.raw_instance()
				.get_physical_device_memory_properties(hal_device.raw_physical_device())
		};
		let mut memory = None;
		let mut last_err = None;
		for type_index in local_types(&props, req.memory_type_bits) {
			// Rebuild the pNext chain on each allocation attempt.
			let mut export = vk::ExportMemoryAllocateInfo::default()
				.handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
			let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
			let alloc = vk::MemoryAllocateInfo::default()
				.allocation_size(req.size)
				.memory_type_index(type_index)
				.push_next(&mut dedicated)
				.push_next(&mut export);
			match unsafe { raw.allocate_memory(&alloc, None) } {
				Ok(m) => {
					memory = Some((m, type_index));
					break;
				}
				Err(e) => last_err = Some((type_index, e)),
			}
		}
		let Some((memory, memory_type)) = memory else {
			unsafe { raw.destroy_image(image, None) };
			return Err(Error::Failed(format!(
				"vkAllocateMemory(opaque-fd) failed for every compatible type: {last_err:?}"
			)));
		};
		if let Err(e) = unsafe { raw.bind_image_memory(image, memory, 0) } {
			unsafe {
				raw.free_memory(memory, None);
				raw.destroy_image(image, None);
			}
			return Err(Error::Failed(format!("vkBindImageMemory: {e:?}")));
		}

		let fd = match ash_dispatch().and_then(|d| d.get_memory_fd(raw.handle())) {
			Some(get_fd) => {
				let info = vk::MemoryGetFdInfoKHR::default()
					.memory(memory)
					.handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
				let mut fd = -1;
				let res = unsafe { get_fd(raw.handle(), &info, &mut fd) };
				if res != vk::Result::SUCCESS || fd < 0 {
					None
				} else {
					Some(fd)
				}
			}
			None => None,
		};
		let Some(fd) = fd else {
			unsafe {
				raw.free_memory(memory, None);
				raw.destroy_image(image, None);
			}
			return Err(Error::Failed(
				"vkGetMemoryFdKHR(OPAQUE_FD) unavailable".into(),
			));
		};
		let fd = unsafe { OwnedFd::from_raw_fd(fd) };

		let hal_desc = hal::TextureDescriptor {
			label: Some("quercusrender-exportable-gl"),
			size: wgpu::Extent3d {
				width: width as u32,
				height: height as u32,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format,
			usage: wgpu_types::TextureUses::RESOURCE
				| wgpu_types::TextureUses::COLOR_TARGET
				| wgpu_types::TextureUses::COPY_SRC
				| wgpu_types::TextureUses::COPY_DST,
			memory_flags: hal::MemoryFlags::empty(),
			view_formats: Vec::new(),
		};
		let raw_guard = raw.clone();
		let drop_guard: hal::DropCallback = Box::new(move || unsafe {
			raw_guard.destroy_image(image, None);
			raw_guard.free_memory(memory, None);
		});
		let hal_texture = unsafe {
			hal_device.texture_from_raw(
				image,
				&hal_desc,
				Some(drop_guard),
				hal::vulkan::TextureMemory::External,
			)
		};
		let texture_desc = wgpu::TextureDescriptor {
			label: Some("quercusrender-exportable-gl"),
			size: wgpu::Extent3d {
				width: width as u32,
				height: height as u32,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format,
			usage,
			view_formats: &[],
		};
		let texture = unsafe {
			self.device
				.create_texture_from_hal::<hal::api::Vulkan>(hal_texture, &texture_desc)
		};
		self.used.store(true, Ordering::Release);
		let token = self.next_token.fetch_add(1, Ordering::Relaxed);
		lock(&self.textures).insert(
			token,
			GpuTexture {
				texture: Arc::new(texture),
				width: width as u32,
				height: height as u32,
				format,
				aspect: wgpu::TextureAspect::All,
				layer: None,
				external: Some(Arc::new(ExternalTexture {
					fd,
					memory_type,
					size: req.size,
					width: width as u32,
					height: height as u32,
					format,
				})),
				keep_alive: None,
			},
		);
		Ok(token)
	}

	/// Export a texture token as an `OPAQUE_FD` GL memory object source.
	///
	/// Returns [`Error::State`] for a token that was not created through
	/// [`GpuContext::create_exportable_texture`] (the caller then uses the
	/// CPU/GL-readback path).
	pub fn export_gl_memory(&self, token: u64) -> Result<GlMemoryExport> {
		let entry = lock(&self.textures)
			.get(&token)
			.cloned()
			.ok_or(Error::NotFound)?;
		let external = entry.external.clone().ok_or(Error::State)?;
		Ok(GlMemoryExport {
			external,
			_texture: entry.texture,
		})
	}
}

#[cfg(target_os = "windows")]
impl GpuContext {
	/// True when this context was configured for OpenFX GL zero-copy.
	pub fn ofx_zerocopy_enabled(&self) -> bool {
		self.ofx_zerocopy
	}

	/// True when the context is a Vulkan device with
	/// `VK_KHR_external_memory_win32` enabled (the Windows prerequisites).
	pub fn supports_gl_zerocopy(&self) -> bool {
		self.ofx_zerocopy
			&& self
				.device
				.features()
				.contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_WIN32)
			&& unsafe { self.device.as_hal::<wgpu::hal::api::Vulkan>() }.is_some()
	}

	/// Creates an `Rgba32Float` texture backed by exportable Vulkan memory
	/// (`OPAQUE_WIN32`), the Windows counterpart of the Linux `OPAQUE_FD` path.
	///
	/// The returned token is registered like `GpuContext::create_texture` but
	/// carries an `ExternalTexture` that `GpuContext::export_gl_memory` can hand
	/// to the GL bridge. Any failure leaves no partial Vulkan objects behind.
	///
	/// # Arguments
	///
	/// * `width` / `height` - texture size in pixels; must be positive.
	/// * `format` - must be `wgpu::TextureFormat::Rgba32Float`.
	/// * `usage` - must include `TextureUsages::TEXTURE_BINDING`.
	///
	/// # Errors
	///
	/// `Error::Invalid` for a non-positive size, a format other than RGBA32F, or
	/// a `usage` without texture binding; `Error::State` when the device is not
	/// Vulkan or lacks `VULKAN_EXTERNAL_MEMORY_WIN32`; `Error::Failed` when
	/// image/memory allocation fails. The caller then falls back to a regular
	/// texture.
	pub fn create_exportable_texture(
		&self,
		width: i32,
		height: i32,
		format: wgpu::TextureFormat,
		usage: wgpu::TextureUsages,
	) -> Result<u64> {
		use ash::vk;
		use wgpu::hal;

		if width <= 0
			|| height <= 0
			|| format != wgpu::TextureFormat::Rgba32Float
			|| !usage.contains(wgpu::TextureUsages::TEXTURE_BINDING)
		{
			return Err(Error::Invalid);
		}
		if !self
			.device
			.features()
			.contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_WIN32)
		{
			return Err(Error::State);
		}
		let guard = unsafe { self.device.as_hal::<hal::api::Vulkan>() }.ok_or(Error::State)?;
		let hal_device: &hal::vulkan::Device = &guard;
		let raw = hal_device.raw_device().clone();

		let mut external = vk::ExternalMemoryImageCreateInfo::default()
			.handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_WIN32);
		let info = vk::ImageCreateInfo::default()
			.image_type(vk::ImageType::TYPE_2D)
			.format(vk::Format::R32G32B32A32_SFLOAT)
			.extent(vk::Extent3D {
				width: width as u32,
				height: height as u32,
				depth: 1,
			})
			.mip_levels(1)
			.array_layers(1)
			.samples(vk::SampleCountFlags::TYPE_1)
			.tiling(vk::ImageTiling::OPTIMAL)
			.usage(
				vk::ImageUsageFlags::SAMPLED
					| vk::ImageUsageFlags::COLOR_ATTACHMENT
					| vk::ImageUsageFlags::TRANSFER_SRC
					| vk::ImageUsageFlags::TRANSFER_DST,
			)
			.sharing_mode(vk::SharingMode::EXCLUSIVE)
			.initial_layout(vk::ImageLayout::UNDEFINED)
			.push_next(&mut external);
		let image = unsafe { raw.create_image(&info, None) }
			.map_err(|e| Error::Failed(format!("vkCreateImage(opaque-win32): {e:?}")))?;
		let req = unsafe { raw.get_image_memory_requirements(image) };

		// SAFETY: both handles come from the same live HAL device guard.
		let props = unsafe {
			hal_device
				.shared_instance()
				.raw_instance()
				.get_physical_device_memory_properties(hal_device.raw_physical_device())
		};
		let mut memory = None;
		let mut last_err = None;
		for type_index in local_types(&props, req.memory_type_bits) {
			// Rebuild the pNext chain on each allocation attempt.
			let mut export = vk::ExportMemoryAllocateInfo::default()
				.handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_WIN32);
			let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
			let alloc = vk::MemoryAllocateInfo::default()
				.allocation_size(req.size)
				.memory_type_index(type_index)
				.push_next(&mut dedicated)
				.push_next(&mut export);
			match unsafe { raw.allocate_memory(&alloc, None) } {
				Ok(m) => {
					memory = Some(m);
					break;
				}
				Err(e) => last_err = Some((type_index, e)),
			}
		}
		let Some(memory) = memory else {
			unsafe { raw.destroy_image(image, None) };
			return Err(Error::Failed(format!(
				"vkAllocateMemory(opaque-win32) failed for every compatible type: {last_err:?}"
			)));
		};
		if let Err(e) = unsafe { raw.bind_image_memory(image, memory, 0) } {
			unsafe {
				raw.free_memory(memory, None);
				raw.destroy_image(image, None);
			}
			return Err(Error::Failed(format!("vkBindImageMemory: {e:?}")));
		}

		let handle = match ash_dispatch().and_then(|d| d.get_memory_win32_handle(raw.handle())) {
			Some(get_handle) => {
				let info = vk::MemoryGetWin32HandleInfoKHR::default()
					.memory(memory)
					.handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_WIN32);
				let mut handle: vk::HANDLE = 0;
				let res = unsafe { get_handle(raw.handle(), &info, &mut handle) };
				(res == vk::Result::SUCCESS && handle != 0).then_some(handle)
			}
			None => None,
		};
		let Some(handle) = handle else {
			unsafe {
				raw.free_memory(memory, None);
				raw.destroy_image(image, None);
			}
			return Err(Error::Failed(
				"vkGetMemoryWin32HandleKHR(OPAQUE_WIN32) unavailable".into(),
			));
		};

		let hal_desc = hal::TextureDescriptor {
			label: Some("quercusrender-exportable-gl"),
			size: wgpu::Extent3d {
				width: width as u32,
				height: height as u32,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format,
			usage: wgpu_types::TextureUses::RESOURCE
				| wgpu_types::TextureUses::COLOR_TARGET
				| wgpu_types::TextureUses::COPY_SRC
				| wgpu_types::TextureUses::COPY_DST,
			memory_flags: hal::MemoryFlags::empty(),
			view_formats: Vec::new(),
		};
		let raw_guard = raw.clone();
		let drop_guard: hal::DropCallback = Box::new(move || unsafe {
			raw_guard.destroy_image(image, None);
			raw_guard.free_memory(memory, None);
		});
		let hal_texture = unsafe {
			hal_device.texture_from_raw(
				image,
				&hal_desc,
				Some(drop_guard),
				hal::vulkan::TextureMemory::External,
			)
		};
		let texture_desc = wgpu::TextureDescriptor {
			label: Some("quercusrender-exportable-gl"),
			size: wgpu::Extent3d {
				width: width as u32,
				height: height as u32,
				depth_or_array_layers: 1,
			},
			mip_level_count: 1,
			sample_count: 1,
			dimension: wgpu::TextureDimension::D2,
			format,
			usage,
			view_formats: &[],
		};
		let texture = unsafe {
			self.device
				.create_texture_from_hal::<hal::api::Vulkan>(hal_texture, &texture_desc)
		};
		self.used.store(true, Ordering::Release);
		let token = self.next_token.fetch_add(1, Ordering::Relaxed);
		lock(&self.textures).insert(
			token,
			GpuTexture {
				texture: Arc::new(texture),
				width: width as u32,
				height: height as u32,
				format,
				aspect: wgpu::TextureAspect::All,
				layer: None,
				external: Some(Arc::new(ExternalTexture {
					handle,
					size: req.size,
					width: width as u32,
					height: height as u32,
					format,
				})),
				keep_alive: None,
			},
		);
		Ok(token)
	}

	/// Export a texture token as an `OPAQUE_WIN32` GL memory object source.
	pub fn export_gl_memory(&self, token: u64) -> Result<GlMemoryExport> {
		let entry = lock(&self.textures)
			.get(&token)
			.cloned()
			.ok_or(Error::NotFound)?;
		let external = entry.external.clone().ok_or(Error::State)?;
		Ok(GlMemoryExport {
			external,
			_texture: entry.texture,
		})
	}
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
impl GpuContext {
	/// Other backends do not have the OpenFX GL zero-copy path yet.
	pub fn supports_gl_zerocopy(&self) -> bool {
		false
	}

	/// Other backends never request exportable textures.
	pub fn ofx_zerocopy_enabled(&self) -> bool {
		false
	}
}

#[cfg(test)]
mod tests;

#[cfg(target_os = "linux")]
impl GpuContext {
	/// Make a one-use, dedicated RGBA32F image available to a matching Vulkan
	/// device. The first 32 bytes identify device and driver, followed by
	/// allocation size and memory type. The consumer acquires GENERAL from EXTERNAL.
	///
	/// # Safety
	/// Only for a newly rendered final display image. No other user may access
	/// the token during or after this call, even on failure. Drop it afterwards.
	pub unsafe fn release_display_fd(&self, token: u64) -> Result<(OwnedFd, [u64; 6])> {
		use ash::vk;
		use wgpu::hal::api::Vulkan;
		let export = self.export_gl_memory(token)?;
		let fd = export
			.external
			.fd
			.try_clone()
			.map_err(|e| Error::Failed(e.to_string()))?;
		let mut metadata = [0u64; 6];
		let (device, family, image) = {
			let guard = unsafe { self.device.as_hal::<Vulkan>() }.ok_or(Error::State)?;
			let mut ids = vk::PhysicalDeviceIDProperties::default();
			let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut ids);
			unsafe {
				guard
					.shared_instance()
					.raw_instance()
					.get_physical_device_properties2(guard.raw_physical_device(), &mut props)
			};
			for (dst, src) in metadata[..4].iter_mut().zip(
				ids.device_uuid
					.chunks_exact(8)
					.chain(ids.driver_uuid.chunks_exact(8)),
			) {
				*dst = u64::from_ne_bytes(src.try_into().unwrap());
			}
			metadata[4] = export.size();
			metadata[5] = export.external.memory_type as u64;
			let tex = unsafe { export._texture.as_hal::<Vulkan>() }.ok_or(Error::State)?;
			(
				guard.raw_device().clone(),
				guard.queue_family_index(),
				unsafe { tex.raw_handle() },
			)
		};
		let mut encoder = self
			.device
			.create_command_encoder(&wgpu::CommandEncoderDescriptor {
				label: Some("display handoff"),
			});
		encoder.transition_resources(
			std::iter::empty(),
			std::iter::once(wgpu::TextureTransition {
				texture: export._texture.as_ref(),
				selector: None,
				state: wgpu::TextureUses::COPY_SRC,
			}),
		);
		let transition = encoder.finish();
		// A raw encoder may not contain any wgpu API commands.
		let mut encoder = self.device.create_command_encoder(&Default::default());
		// Let wgpu establish a known layout first. There is deliberately no
		// subsequent wgpu use: the registry lease only keeps the allocation alive.
		unsafe {
			encoder.as_hal_mut::<Vulkan, _, _>(|cmd| {
				let cmd = cmd.ok_or(Error::State)?.raw_handle();
				let barrier = vk::ImageMemoryBarrier::default()
					.image(image)
					.subresource_range(
						vk::ImageSubresourceRange::default()
							.aspect_mask(vk::ImageAspectFlags::COLOR)
							.level_count(1)
							.layer_count(1),
					)
					.src_access_mask(vk::AccessFlags::MEMORY_WRITE)
					.dst_access_mask(vk::AccessFlags::MEMORY_READ)
					.old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
					.new_layout(vk::ImageLayout::GENERAL)
					.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
					.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
				let all = vk::PipelineStageFlags::ALL_COMMANDS;
				device.cmd_pipeline_barrier(
					cmd,
					all,
					all,
					vk::DependencyFlags::empty(),
					&[],
					&[],
					&[barrier],
				);
				let release = barrier
					.old_layout(vk::ImageLayout::GENERAL)
					.src_queue_family_index(family)
					.dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
					.dst_access_mask(vk::AccessFlags::empty());
				device.cmd_pipeline_barrier(
					cmd,
					all,
					all,
					vk::DependencyFlags::empty(),
					&[],
					&[],
					&[release],
				);
				Ok::<(), Error>(())
			})
		}?;
		let index = self.queue.submit([transition, encoder.finish()]);
		// Synchronous one-way delivery. Never expose a pending allocation.
		self.device
			.poll(PollType::Wait {
				submission_index: Some(index),
				timeout: Some(time::Duration::from_secs(3)),
			})
			.map_err(|e| Error::Failed(format!("display handoff: {e:?}")))?;
		Ok((fd, metadata))
	}
}

#[cfg(target_os = "linux")]
impl GpuContext {
	/// Give a synchronous external producer a fresh, device-local transfer buffer.
	/// The producer must finish and release its mapping before returning. Only a
	/// fully initialized buffer is handed to wgpu, which owns it through submission.
	///
	/// # Safety
	/// On success the callback must initialize all requested bytes and leave no
	/// outstanding external access. On failure no pending writes may remain.
	pub unsafe fn stage_external_rgba(
		&self,
		token: u64,
		write: impl FnOnce(OwnedFd, u64, [u8; 16], usize) -> bool,
	) -> Option<()> {
		unsafe { self.external_rgba(token, false, write) }
	}

	/// Read a packed working raster on another GPU API without staging in RAM.
	/// The external user must complete the read and unmap before returning.
	///
	/// # Safety
	/// The callback may only read the declared pixel bytes. No access or
	/// imported handle may survive the call, including on error.
	pub unsafe fn read_external_rgba(
		&self,
		token: u64,
		read: impl FnOnce(OwnedFd, u64, [u8; 16], usize) -> bool,
	) -> Option<()> {
		unsafe { self.external_rgba(token, true, read) }
	}

	unsafe fn external_rgba(
		&self,
		token: u64,
		read: bool,
		transfer: impl FnOnce(OwnedFd, u64, [u8; 16], usize) -> bool,
	) -> Option<()> {
		use ash::vk;
		use wgpu::hal::api::Vulkan;

		let entry = lock(&self.textures).get(&token).cloned()?;
		let row = entry.width.checked_mul(16)?;
		let size = u64::from(row) * u64::from(entry.height);
		if !self.ofx_zerocopy
			|| self.device_lost()
			|| entry.format != wgpu::TextureFormat::Rgba32Float
			|| entry.texture.depth_or_array_layers() != 1
			|| !entry.texture.usage().contains(if read {
				wgpu::TextureUsages::COPY_SRC
			} else {
				wgpu::TextureUsages::COPY_DST
			})
			|| row % wgpu::COPY_BYTES_PER_ROW_ALIGNMENT != 0
			|| size > self.device.limits().max_buffer_size
			|| read
				&& (size > self.device.limits().max_storage_buffer_binding_size as u64
					|| size.div_ceil(4096)
						> self.device.limits().max_compute_workgroups_per_dimension as u64
					|| self.device.limits().max_compute_invocations_per_workgroup < 256
					|| self.device.limits().max_compute_workgroup_size_x < 256)
		{
			return None;
		}
		let _external = self.external_lock.lock().unwrap_or_else(|e| e.into_inner());
		let guard = unsafe { self.device.as_hal::<Vulkan>() }?;
		let raw = guard.raw_device().clone();
		let family = guard.queue_family_index();
		let instance = guard.shared_instance().raw_instance();
		let physical = guard.raw_physical_device();
		let mut ids = vk::PhysicalDeviceIDProperties::default();
		let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut ids);
		unsafe { instance.get_physical_device_properties2(physical, &mut props) };
		let types = unsafe { instance.get_physical_device_memory_properties(physical) };
		let kind = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
		let usage = if read {
			vk::BufferUsageFlags::TRANSFER_DST | vk::BufferUsageFlags::STORAGE_BUFFER
		} else {
			vk::BufferUsageFlags::TRANSFER_SRC
		};
		let query = vk::PhysicalDeviceExternalBufferInfo::default()
			.usage(usage)
			.handle_type(kind);
		let mut caps = vk::ExternalBufferProperties::default();
		unsafe {
			instance.get_physical_device_external_buffer_properties(physical, &query, &mut caps)
		};
		if !caps
			.external_memory_properties
			.external_memory_features
			.contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
		{
			return None;
		}
		let get_fd = ash_dispatch()?.get_memory_fd(raw.handle())?;
		drop(guard);
		struct Pending(ash::Device, vk::Buffer, vk::DeviceMemory);
		impl Drop for Pending {
			fn drop(&mut self) {
				unsafe {
					self.0.destroy_buffer(self.1, None);
					self.0.free_memory(self.2, None);
				}
			}
		}
		let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(kind);
		let desc = vk::BufferCreateInfo::default()
			.size(size)
			.usage(usage)
			.push_next(&mut external);
		let buffer = unsafe { raw.create_buffer(&desc, None) }.ok()?;
		let mut pending = Pending(raw.clone(), buffer, vk::DeviceMemory::null());
		let req = unsafe { raw.get_buffer_memory_requirements(buffer) };
		let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(kind);
		let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
		let alloc = vk::MemoryAllocateInfo::default()
			.allocation_size(req.size)
			.memory_type_index(local_types(&types, req.memory_type_bits).next()?)
			.push_next(&mut dedicated)
			.push_next(&mut export);
		pending.2 = unsafe { raw.allocate_memory(&alloc, None) }.ok()?;
		unsafe { raw.bind_buffer_memory(buffer, pending.2, 0) }.ok()?;
		let info = vk::MemoryGetFdInfoKHR::default()
			.memory(pending.2)
			.handle_type(kind);
		let mut fd = -1;
		if unsafe { get_fd(raw.handle(), &info, &mut fd) } != vk::Result::SUCCESS || fd < 0 {
			return None;
		}
		let fd = unsafe { OwnedFd::from_raw_fd(fd) };
		let handoff = || transfer(fd, req.size, ids.device_uuid, size as usize);
		// The producer must initialize the complete raster before wgpu adopts it.
		// For input, record the full texture copy before letting the consumer read.
		let mut handoff = Some(handoff);
		if !read && !(handoff.take()?)() {
			return None;
		}
		let hal =
			unsafe { wgpu::hal::vulkan::Buffer::from_raw_managed(buffer, pending.2, 0, req.size) };
		pending.1 = vk::Buffer::null();
		pending.2 = vk::DeviceMemory::null();
		let source = unsafe {
			self.device.create_buffer_from_hal::<Vulkan>(
				hal,
				&wgpu::BufferDescriptor {
					label: Some("OFX device raster"),
					size,
					usage: if read {
						wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::STORAGE
					} else {
						wgpu::BufferUsages::COPY_SRC
					},
					mapped_at_creation: false,
				},
			)
		};

		if read {
			let mut encoder = self.device.create_command_encoder(&Default::default());
			encoder.copy_texture_to_buffer(
				entry.texture.as_image_copy(),
				wgpu::TexelCopyBufferInfo {
					buffer: &source,
					layout: wgpu::TexelCopyBufferLayout {
						offset: 0,
						bytes_per_row: Some(row),
						rows_per_image: None,
					},
				},
				entry.texture.size(),
			);
			// Match the CPU scrub bit-for-bit. Integer masks preserve signed
			// zeros, subnormals, negative values and highlights in ACEScg.
			let pipeline = self.input_scrub.get_or_init(|| {
				let module = self
					.device
					.create_shader_module(wgpu::ShaderModuleDescriptor {
						label: Some("OFX scrub input"),
						source: wgpu::ShaderSource::Wgsl(
							r#"
@group(0) @binding(0) var<storage,read_write> pixels: array<vec4<u32>>;
@compute @workgroup_size(256)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
	if id.x >= arrayLength(&pixels) { return; }
	let v = pixels[id.x];
	let mask = vec4<u32>(0x7f800000u);
	pixels[id.x] = select(v, vec4<u32>(0u), (v & mask) == mask);
}
"#
							.into(),
						),
					});
				self.device
					.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
						label: Some("OFX scrub input"),
						layout: None,
						module: &module,
						entry_point: Some("main"),
						compilation_options: Default::default(),
						cache: None,
					})
			});
			let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
				label: None,
				layout: &pipeline.get_bind_group_layout(0),
				entries: &[wgpu::BindGroupEntry {
					binding: 0,
					resource: source.as_entire_binding(),
				}],
			});
			{
				let mut pass = encoder.begin_compute_pass(&Default::default());
				pass.set_pipeline(pipeline);
				pass.set_bind_group(0, &bind, &[]);
				pass.dispatch_workgroups(size.div_ceil(4096) as u32, 1, 1);
			}
			let mut release = self.device.create_command_encoder(&Default::default());
			unsafe {
				release.as_hal_mut::<Vulkan, _, _>(|cmd| {
					let barrier = vk::BufferMemoryBarrier::default()
						.buffer(buffer)
						.size(size)
						.src_queue_family_index(family)
						.dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
						.src_access_mask(vk::AccessFlags::SHADER_WRITE);
					raw.cmd_pipeline_barrier(
						cmd?.raw_handle(),
						vk::PipelineStageFlags::COMPUTE_SHADER,
						vk::PipelineStageFlags::BOTTOM_OF_PIPE,
						vk::DependencyFlags::empty(),
						&[],
						&[barrier],
						&[],
					);
					Some(())
				})?;
			}
			let index = self.queue.submit([encoder.finish(), release.finish()]);
			self.device
				.poll(wgpu::PollType::Wait {
					submission_index: Some(index),
					timeout: Some(std::time::Duration::from_secs(5)),
				})
				.ok()?;
			return (handoff.take()?)().then_some(());
		}
		// CUDA has finished the write. Acquire ownership before reading the
		// buffer in a separate wgpu command encoder on this queue.
		let mut acquire = self.device.create_command_encoder(&Default::default());
		unsafe {
			acquire.as_hal_mut::<Vulkan, _, _>(|cmd| {
				let barrier = vk::BufferMemoryBarrier::default()
					.buffer(buffer)
					.size(size)
					.src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
					.dst_queue_family_index(family)
					.dst_access_mask(vk::AccessFlags::TRANSFER_READ);
				raw.cmd_pipeline_barrier(
					cmd?.raw_handle(),
					vk::PipelineStageFlags::TOP_OF_PIPE,
					vk::PipelineStageFlags::TRANSFER,
					vk::DependencyFlags::empty(),
					&[],
					&[barrier],
					&[],
				);
				Some(())
			})?;
		}
		let mut copy = self.device.create_command_encoder(&Default::default());
		copy.copy_buffer_to_texture(
			wgpu::TexelCopyBufferInfo {
				buffer: &source,
				layout: wgpu::TexelCopyBufferLayout {
					offset: 0,
					bytes_per_row: Some(row),
					rows_per_image: None,
				},
			},
			entry.texture.as_image_copy(),
			entry.texture.size(),
		);
		self.queue.submit([acquire.finish(), copy.finish()]);
		Some(())
	}
}
