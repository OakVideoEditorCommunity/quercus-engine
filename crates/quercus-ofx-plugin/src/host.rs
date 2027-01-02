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

//! Host singleton and plugin cache.
//!
//! Corresponds to C++ `OliveHost` + HostSupport's `PluginCache`. Responsibilities:
//! bundle scanning, `dlopen`-ing plugins, calling `setHost`/`load`/`describe`,
//! building [`Plugin`] records, and creating instances by identifier. References:
//! HS: ofxhPluginCache.cpp (scan dedupe and index semantics),
//! HS: ofxhImageEffectAPI.cpp:150-238 (the load/describe/
//! describeInContext action sequence).
//!
//! ## Scan semantics (cf. olivehost.cpp:118-191 + the official OFX spec)
//!
//! The default path set is organized per platform:
//! user level (when `$HOME` is set)—`$HOME/.OFX/Plugins`,
//! `$HOME/.local/share/OFX/Plugins`, `$HOME/.local/share/olive/ofx/Plugins`
//! (macOS also has `$HOME/Library/OFX/Plugins`);
//! system level—macOS `/Library/OFX/Plugins`, Linux `/usr/OFX/Plugins`,
//! `/usr/local/OFX/Plugins`, Windows `%ProgramFiles%\Common Files\OFX\Plugins`
//! (falls back to `C:\Program Files\...` when `%ProgramFiles%` is unset);
//! Olive app-relative—`../OFX/Plugins`, `../share/olive/ofx/Plugins`,
//! `../lib/olive/ofx/Plugins` (olivehost.cpp:104-107);
//! plus the three environment variables `OFX_PLUGIN_PATH` (official OFX) and
//! `OLIVE_OFX_PLUGIN_PATH`/`OLIVE_PLUGIN_PATH` (Olive extensions; platform path
//! separator: Unix ':' / Windows ';'). Directories that do not exist are skipped;
//! repeated scans dedupe by canonicalized path.
//! `// [P2]`: Info.plist parsing (CFBundleExecutable) is not done—the binary inside
//! a bundle is located by probing (`Contents/MacOS/*`, `Contents/Linux-*/*`,
//! `*.so`/`*.dylib` at the root).
//!
//! ## dlopen (zero dependencies)
//!
//! `dlopen`/`dlsym`/`dlclose` are declared directly (built into macOS libSystem /
//! Linux libc; RTLD constants take platform-specific values). The load order
//! follows ofxCore.h:574: `OfxGetNumberOfPlugins` → `OfxGetPlugin`, then
//! `OfxPlugin::setHost` (mandatory, ofxCore.h:124-132) → `load` → `describe`
//! (HS: ofxhImageEffectAPI.cpp:158-190).

use crate::clip;
use crate::error;
use crate::param;
use std::collections::HashMap;
use std::env;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::fs;
use std::mem;
use std::panic;
use std::path::{Path, PathBuf};
use std::ptr;
use std::ptr::null_mut;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};

use crate::descriptor::EffectDescriptor;
use crate::handle::RefBox;
use crate::instance::Instance;
use crate::property::{PropertySet, Value};
use crate::suites::status;

// ---- dlopen FFI (zero dependencies; RTLD constants per platform) ----

#[cfg(target_os = "macos")]
const RTLD_NOW: c_int = 0x2;
#[cfg(target_os = "linux")]
const RTLD_NOW: c_int = 0x2;
#[cfg(target_os = "macos")]
const RTLD_LOCAL: c_int = 0x4;
#[cfg(target_os = "linux")]
const RTLD_LOCAL: c_int = 0x0;

// Windows has no dlopen/dlsym/dlclose: the POSIX FFI below is compiled
// out and replaced by LoadLibraryExW/GetProcAddress/FreeLibrary (see the
// `win32` module further down), keeping the same function signatures.
#[cfg(not(target_os = "windows"))]
extern "C" {
	fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
	fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
	fn dlclose(handle: *mut c_void) -> c_int;
}

#[cfg(not(target_os = "windows"))]
/// Dynamically loads a shared library and returns an opaque handle (POSIX
/// `dlopen(RTLD_NOW | RTLD_LOCAL)`).
///
/// `path` is first converted to a `CString`: returns `None` when the path is not
/// valid UTF-8 or contains an embedded NUL. Also returns `None` when the library
/// file is missing, the architecture does not match, or dependency resolution
/// fails (`dlopen` returns a null pointer); the specific cause stays in the
/// system's `dlerror`, which this function does not read. The caller is
/// responsible for releasing the handle with `dlclose`.
fn dl_open(path: &Path) -> Option<*mut c_void> {
	let c = CString::new(path.to_str()?).ok()?;
	let h = unsafe { dlopen(c.as_ptr(), RTLD_NOW | RTLD_LOCAL) };
	if h.is_null() {
		None
	} else {
		Some(h)
	}
}

#[cfg(not(target_os = "windows"))]
/// Looks up the address of an exported symbol in an already-loaded library.
///
/// `handle` is the handle returned by [`dl_open`], and `name` is the C symbol name
/// (converted to a `CString` internally). Returns `None` when the symbol does not
/// exist or the name contains an embedded NUL; the result is a `*mut c_void` and
/// must be converted with [`dlsym_fn`] to be used as a function pointer.
fn dl_sym(handle: *mut c_void, name: &str) -> Option<*mut c_void> {
	let c = CString::new(name).ok()?;
	let p = unsafe { dlsym(handle, c.as_ptr()) };
	if p.is_null() {
		None
	} else {
		Some(p)
	}
}

#[cfg(not(target_os = "windows"))]
/// Looks up a symbol in an already-loaded library and converts it to a function
/// pointer (the same conversion libloading uses).
///
/// Returns `None` when the symbol does not exist, the name contains an embedded
/// NUL, or it cannot be converted to a `CString`. `handle` is the handle returned
/// by [`dl_open`], and `name` is the exported symbol name (a C symbol such as
/// `OfxGetNumberOfPlugins`/`OfxGetPlugin`). The conversion is done with
/// `transmute_copy`, so `T` must be exactly the symbol's real signature.
///
/// # Safety
///
/// The symbol must really be the function type `T`, and `handle` must still be
/// valid.
unsafe fn dlsym_fn<T>(handle: *mut c_void, name: &str) -> Option<T> {
	let p = dl_sym(handle, name)?;
	Some(unsafe { mem::transmute_copy(&p) })
}

// ---- Windows dynamic loading (kernel32) ----
//
// LoadLibraryExW / GetProcAddress / FreeLibrary in place of the POSIX
// dlopen family. The Windows handle is an HMODULE, which is pointer-sized
// and stored in the same `*mut c_void` slot, so the public signatures
// (`dl_open` / `dl_sym` / `dlsym_fn` / `dlclose`) are unchanged.

/// Windows dynamic loading (`LoadLibraryExW` / `GetProcAddress` /
/// `FreeLibrary`, kernel32). The handle is an `HMODULE` kept as
/// `*mut c_void` for signature parity with the POSIX path.
#[cfg(target_os = "windows")]
mod win32 {
	use super::*;
	use std::os::windows::ffi::OsStrExt;

	/// `LOAD_WITH_ALTERED_SEARCH_PATH` (winbase.h): resolve the loaded
	/// module's dependent DLLs from the module's own directory first, so a
	/// plugin bundle's sibling DLLs are found next to the binary.
	const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;
	const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

	#[link(name = "kernel32")]
	unsafe extern "C" {
		fn LoadLibraryExW(
			lp_file_name: *const u16,
			h_file: *mut c_void,
			dw_flags: u32,
		) -> *mut c_void;
		fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
		fn FreeLibrary(h_module: *mut c_void) -> c_int;
	}

	/// Dynamically load a shared library from an arbitrary (possibly
	/// non-UTF-8) path; `None` on failure. The path is converted to a
	/// NUL-terminated UTF-16 string for `LoadLibraryExW`.
	pub(super) fn dl_open(path: &Path) -> Option<*mut c_void> {
		let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
		let h = unsafe {
			LoadLibraryExW(
				wide.as_ptr(),
				std::ptr::null_mut(),
				LOAD_WITH_ALTERED_SEARCH_PATH,
			)
		};
		if h.is_null() {
			None
		} else {
			Some(h)
		}
	}

	/// Loads a Windows system DLL without searching the application or current
	/// directory. Unlike `LOAD_WITH_ALTERED_SEARCH_PATH`, this flag is defined
	/// for a bare system-library filename such as `nvcuda.dll`.
	pub(super) fn dl_open_system(path: &Path) -> Option<*mut c_void> {
		let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
		let h = unsafe {
			LoadLibraryExW(
				wide.as_ptr(),
				std::ptr::null_mut(),
				LOAD_LIBRARY_SEARCH_SYSTEM32,
			)
		};
		(!h.is_null()).then_some(h)
	}

	/// Look up an exported symbol by name; `None` on failure. The symbol
	/// name is a narrow (ANSI) string — `OfxGetNumberOfPlugins` /
	/// `OfxGetPlugin`, both plain ASCII.
	pub(super) fn dl_sym(handle: *mut c_void, name: &str) -> Option<*mut c_void> {
		let c = CString::new(name).ok()?;
		let p = unsafe { GetProcAddress(handle, c.as_ptr()) };
		if p.is_null() {
			None
		} else {
			Some(p)
		}
	}

	/// Function pointer from a `GetProcAddress` result (same transmute as
	/// the POSIX `dlsym_fn`; the caller guarantees the symbol type).
	///
	/// # Safety
	/// The symbol must actually be that function type.
	pub(super) unsafe fn dlsym_fn<T>(handle: *mut c_void, name: &str) -> Option<T> {
		let p = dl_sym(handle, name)?;
		Some(unsafe { std::mem::transmute_copy(&p) })
	}

	/// Unload a library (`FreeLibrary`; reference-counted like POSIX
	/// `dlclose`).
	///
	/// Only the Win32 build uses this wrapper; the POSIX path calls the
	/// `dlclose` symbol directly from `Drop for LoadedBinary`.
	///
	/// # Safety
	///
	/// `handle` must be a live `HMODULE` returned by [`dl_open`] and not
	/// already released; calling it twice, or while plugin entry points from
	/// the module may still run, is undefined behaviour.
	pub(super) unsafe fn dlclose(handle: *mut c_void) -> c_int {
		unsafe { FreeLibrary(handle) }
	}
}

#[cfg(target_os = "windows")]
use win32::{dl_open, dl_sym, dlclose, dlsym_fn};

pub(crate) mod cuda;
pub use cuda::with_readback_storage;
#[cfg(all(
	target_os = "linux",
	target_pointer_width = "64",
	target_endian = "little"
))]
mod cuda_external;
#[cfg(test)]
pub(crate) use cuda::test_factory;
pub(crate) use cuda::{CudaActionContext, CudaBuffer, CudaMemory, CudaStream};
#[cfg(test)]
pub(crate) use cuda::{CudaTestFactory, CudaTestFactoryGuard};

/// Result of probing the host's CUDA Driver API capabilities.
///
/// `render` maps to `kOfxImageEffectPropCudaRenderSupported`: device,
/// context, allocation and host/device copies must all work. `stream` maps
/// to `kOfxImageEffectPropCudaStreamSupported` and is probed independently,
/// but is only meaningful when `render` is also available.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CudaCapabilities {
	/// Whether the host can provide CUDA image buffers.
	pub render: bool,
	/// Whether the host can provide a CUDA stream for render actions.
	pub stream: bool,
}

/// Owns a dynamically loaded library handle.
///
/// Function pointers obtained from the library must not be called after this
/// guard is dropped. Construction through [`CudaApi::from_handle`] also
/// ensures that a missing required symbol cannot leak the library handle.
struct DynamicLibrary(*mut c_void);

impl Drop for DynamicLibrary {
	fn drop(&mut self) {
		unsafe {
			dlclose(self.0);
		}
	}
}

// CUDA Driver API signatures used by the capability probe.
//
// These declarations deliberately avoid a build-time dependency on the CUDA
// Toolkit. `CUresult` and `CUdevice` are C ints; `CUdeviceptr` is 64-bit on
// the 64-bit Linux and Windows targets supported by this host.
type CuInit = unsafe extern "C" fn(c_uint) -> c_int;
type CuDeviceGetCount = unsafe extern "C" fn(*mut c_int) -> c_int;
type CuDeviceGet = unsafe extern "C" fn(*mut c_int, c_int) -> c_int;
type CuCtxGetCurrent = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type CuDevicePrimaryCtxRetain = unsafe extern "C" fn(*mut *mut c_void, c_int) -> c_int;
type CuDevicePrimaryCtxRelease = unsafe extern "C" fn(c_int) -> c_int;
type CuCtxSetCurrent = unsafe extern "C" fn(*mut c_void) -> c_int;
type CuCtxSynchronize = unsafe extern "C" fn() -> c_int;
type CuMemAlloc = unsafe extern "C" fn(*mut u64, usize) -> c_int;
type CuMemFree = unsafe extern "C" fn(u64) -> c_int;
type CuMemsetD32Async = unsafe extern "C" fn(u64, c_uint, usize, *mut c_void) -> c_int;
type CuMemcpyHtoD = unsafe extern "C" fn(u64, *const c_void, usize) -> c_int;
type CuMemcpyDtoH = unsafe extern "C" fn(*mut c_void, u64, usize) -> c_int;
type CuMemcpyHtoDAsync = unsafe extern "C" fn(u64, *const c_void, usize, *mut c_void) -> c_int;
type CuMemcpyDtoHAsync = unsafe extern "C" fn(*mut c_void, u64, usize, *mut c_void) -> c_int;
type CuStreamCreate = unsafe extern "C" fn(*mut *mut c_void, c_uint) -> c_int;
type CuStreamSynchronize = unsafe extern "C" fn(*mut c_void) -> c_int;
type CuStreamDestroy = unsafe extern "C" fn(*mut c_void) -> c_int;

/// CUDA symbols required for OFX CUDA buffer rendering, plus optional streams.
///
/// The library guard keeps every function pointer valid for the lifetime of
/// this object. Failure to resolve any required render symbol rejects the
/// whole driver; stream symbols are optional and negotiated separately.
struct CudaApi {
	#[cfg(all(
		target_os = "linux",
		target_pointer_width = "64",
		target_endian = "little"
	))]
	external: Option<cuda_external::ExternalApi>,
	_library: DynamicLibrary,
	init: CuInit,
	device_get_count: CuDeviceGetCount,
	device_get: CuDeviceGet,
	ctx_get_current: CuCtxGetCurrent,
	device_primary_ctx_retain: CuDevicePrimaryCtxRetain,
	device_primary_ctx_release: CuDevicePrimaryCtxRelease,
	ctx_set_current: CuCtxSetCurrent,
	ctx_synchronize: CuCtxSynchronize,
	mem_alloc: CuMemAlloc,
	mem_free: CuMemFree,
	mem_set_d32_async: CuMemsetD32Async,
	memcpy_htod: CuMemcpyHtoD,
	memcpy_dtoh: CuMemcpyDtoH,
	memcpy_htod_async: Option<CuMemcpyHtoDAsync>,
	memcpy_dtoh_async: Option<CuMemcpyDtoHAsync>,
	stream_create: Option<CuStreamCreate>,
	stream_synchronize: Option<CuStreamSynchronize>,
	stream_destroy: Option<CuStreamDestroy>,
}

#[cfg(target_os = "linux")]
const CUDA_DRIVER_LIBRARIES: &[&str] = &["libcuda.so.1", "libcuda.so"];
#[cfg(target_os = "windows")]
const CUDA_DRIVER_LIBRARIES: &[&str] = &["nvcuda.dll"];
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
const CUDA_DRIVER_LIBRARIES: &[&str] = &[];

impl CudaApi {
	/// Loads the platform's CUDA driver and resolves the required symbols.
	///
	/// Linux tries the versioned soname before the unversioned fallback.
	/// Unsupported platforms have an empty candidate list and therefore
	/// report no CUDA capability without attempting a dynamic load.
	fn load() -> Option<Self> {
		for name in CUDA_DRIVER_LIBRARIES {
			#[cfg(target_os = "windows")]
			let handle = win32::dl_open_system(Path::new(name));
			#[cfg(not(target_os = "windows"))]
			let handle = dl_open(Path::new(name));
			let Some(handle) = handle else {
				continue;
			};
			if let Some(api) = Self::from_handle(handle) {
				return Some(api);
			}
		}
		None
	}

	/// Resolves one candidate library.
	///
	/// The guard is created before symbol lookup, so every early return caused
	/// by a missing required symbol closes the library automatically.
	fn from_handle(handle: *mut c_void) -> Option<Self> {
		let library = DynamicLibrary(handle);
		unsafe {
			Some(Self {
				_library: library,
				#[cfg(all(
					target_os = "linux",
					target_pointer_width = "64",
					target_endian = "little"
				))]
				external: cuda_external::ExternalApi::load(handle),
				init: dlsym_fn(handle, "cuInit")?,
				device_get_count: dlsym_fn(handle, "cuDeviceGetCount")?,
				device_get: dlsym_fn(handle, "cuDeviceGet")?,
				ctx_get_current: dlsym_fn(handle, "cuCtxGetCurrent")?,
				device_primary_ctx_retain: dlsym_fn(handle, "cuDevicePrimaryCtxRetain")?,
				device_primary_ctx_release: dlsym_fn(handle, "cuDevicePrimaryCtxRelease")?,
				ctx_set_current: dlsym_fn(handle, "cuCtxSetCurrent")?,
				ctx_synchronize: dlsym_fn(handle, "cuCtxSynchronize")?,
				mem_alloc: dlsym_fn(handle, "cuMemAlloc_v2")?,
				mem_free: dlsym_fn(handle, "cuMemFree_v2")?,
				mem_set_d32_async: dlsym_fn(handle, "cuMemsetD32Async")?,
				memcpy_htod: dlsym_fn(handle, "cuMemcpyHtoD_v2")?,
				memcpy_dtoh: dlsym_fn(handle, "cuMemcpyDtoH_v2")?,
				memcpy_htod_async: dlsym_fn(handle, "cuMemcpyHtoDAsync_v2"),
				memcpy_dtoh_async: dlsym_fn(handle, "cuMemcpyDtoHAsync_v2"),
				stream_create: dlsym_fn(handle, "cuStreamCreate"),
				stream_synchronize: dlsym_fn(handle, "cuStreamSynchronize"),
				stream_destroy: dlsym_fn(handle, "cuStreamDestroy_v2"),
			})
		}
	}

	/// Probes actual render and stream functionality rather than merely
	/// checking that the CUDA driver library exists.
	///
	/// Probes on the device handle returned by `cuDeviceGet` and retains its
	/// primary context once. A successful probe transfers that retained
	/// reference to the runtime; every failure path releases it.
	fn probe(&self) -> Option<CudaProbe> {
		unsafe {
			// Initialization and device discovery are mandatory. A machine
			// without a usable driver or device gets the all-false result.
			if (self.init)(0) != 0 {
				return None;
			}
			let mut count = 0;
			if (self.device_get_count)(&mut count) != 0 || count <= 0 {
				return None;
			}
			let mut actual_device = 0;
			if (self.device_get)(&mut actual_device, 0) != 0 {
				return None;
			}
			// Preserve the caller's CUDA state before replacing its current
			// context. Host initialization must not silently change the
			// surrounding application's CUDA context.
			let mut previous_context = ptr::null_mut();
			if (self.ctx_get_current)(&mut previous_context) != 0 {
				return None;
			}
			let mut context = ptr::null_mut();
			if (self.device_primary_ctx_retain)(&mut context, actual_device) != 0 {
				return None;
			}
			// Buffer access is the base render capability. Stream support is
			// queried only after that base path has succeeded, so the result
			// cannot be `render=false, stream=true`.
			let mut capabilities = CudaCapabilities::default();
			if (self.ctx_set_current)(context) == 0 {
				capabilities.render = self.probe_buffer();
				if capabilities.render {
					capabilities.stream = self.probe_stream();
				}
			}
			// A usable probe transfers the retained reference to CudaRuntime.
			// Failed probes restore the caller and balance the retain here.
			let restored = (self.ctx_set_current)(previous_context) == 0;
			if !restored || !capabilities.render {
				(self.device_primary_ctx_release)(actual_device);
				return None;
			}
			Some(CudaProbe {
				device: actual_device,
				context,
				capabilities,
			})
		}
	}

	/// Verifies a deterministic host→device→host allocation round trip.
	///
	/// These are synchronous Driver API copies, so no stream is needed for
	/// this check. Once allocation succeeds, the allocation is released on
	/// every path and a failed free also makes the probe fail.
	fn probe_buffer(&self) -> bool {
		unsafe {
			let mut device_ptr = 0_u64;
			if (self.mem_alloc)(&mut device_ptr, mem::size_of::<u32>()) != 0 {
				return false;
			}
			let source = 0x1234_5678_u32;
			let mut roundtrip = 0_u32;
			let uploaded = (self.memcpy_htod)(
				device_ptr,
				&source as *const u32 as *const c_void,
				mem::size_of::<u32>(),
			) == 0;
			let downloaded = (self.memcpy_dtoh)(
				&mut roundtrip as *mut u32 as *mut c_void,
				device_ptr,
				mem::size_of::<u32>(),
			) == 0;
			let copied = uploaded && downloaded;
			let freed = (self.mem_free)(device_ptr) == 0;
			copied && roundtrip == source && freed
		}
	}

	/// Verifies stream creation, synchronization and destruction.
	///
	/// All three optional symbols must exist. Failure here disables only
	/// `CudaStreamSupported`; the caller may still advertise CUDA rendering
	/// with `CudaEnabled=1` and no `CudaStream` property.
	fn probe_stream(&self) -> bool {
		let (Some(create), Some(synchronize), Some(destroy), Some(_), Some(_)) = (
			self.stream_create,
			self.stream_synchronize,
			self.stream_destroy,
			self.memcpy_htod_async,
			self.memcpy_dtoh_async,
		) else {
			return false;
		};
		unsafe {
			let mut stream = ptr::null_mut();
			if create(&mut stream, 1) != 0 {
				return false;
			}
			let synchronized = synchronize(stream) == 0;
			let destroyed = destroy(stream) == 0;
			synchronized && destroyed
		}
	}
}

struct CudaProbe {
	device: c_int,
	context: *mut c_void,
	capabilities: CudaCapabilities,
}

/// Probes the capabilities published by [`init_host_props`].
///
/// Any loading, symbol-resolution, device, context, allocation, copy or
/// cleanup failure degrades conservatively to "unsupported" rather than
/// advertising an OFX path that the host cannot actually provide.
fn detect_cuda_capabilities() -> CudaCapabilities {
	cuda::detect()
}

// ---- OFX host-side structs (ofxCore.h; field order verbatim per the SDK) ----

/// `OfxHost` (ofxCore.h:44).
#[repr(C)]
struct OfxHost {
	/// Host property-set handle (the raw pointer to `Host::props`, tag 0).
	host: *mut c_void,
	/// fetchSuite.
	fetch_suite: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> *const c_void,
}

/// `OfxPlugin` (ofxCore.h:96).
#[repr(C)]
struct OfxPlugin {
	plugin_api: *const c_char,
	api_version: c_int,
	plugin_identifier: *const c_char,
	plugin_version_major: c_uint,
	plugin_version_minor: c_uint,
	set_host: Option<unsafe extern "C" fn(*mut OfxHost)>,
	main_entry: Option<
		unsafe extern "C" fn(*const c_char, *const c_void, *mut c_void, *mut c_void) -> c_int,
	>,
}

/// The host-side exit for `OfxHost::fetchSuite`: forwards the plugin's suite request
/// to the [`crate::suites::fetch_suite`] dispatch table.
///
/// `host` is the host property-set handle (unused by this implementation, kept only
/// for ABI shape); `name` is the NUL-terminated suite name; `version` is the
/// requested suite version. Returns the suite function-table pointer on a hit and a
/// null pointer on a miss. Every failure path—null pointers, a non-UTF-8 name, the
/// host lacking that suite, and a panic wrapped around the whole operation—returns
/// `std::ptr::null()` and never unwinds into C. When `QUERCUS_OFX_TRACE` is set,
/// hits/misses are printed to stderr (vendor suite probing is normal plugin
/// behaviour, so nothing is logged by default).
///
/// # Safety
///
/// Called directly by plugins per the OFX ABI: `name` must point to a readable
/// NUL-terminated string, and `host` must be the pointer returned by
/// [`global_ofx_host`] or a null pointer.
unsafe extern "C" fn host_fetch_suite(
	host: *mut c_void,
	name: *const c_char,
	version: c_int,
) -> *const c_void {
	let result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
		if host.is_null() || name.is_null() {
			return None;
		}
		let name = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
		crate::suites::fetch_suite(name, version)
	}));
	match result {
		Ok(Some(p)) => {
			if env::var_os("QUERCUS_OFX_TRACE").is_some() && !name.is_null() {
				if let Ok(n) = unsafe { CStr::from_ptr(name) }.to_str() {
					eprintln!("[ofx] fetchSuite hit: {n} v{version}");
				}
			}
			p
		}
		Ok(None) => {
			// Diagnostics: the plugin asked for a suite the host lacks. Vendor
			// suite (Nuke/Vegas/Foundry) probing is normal plugin behaviour, so
			// nothing is logged formally — enable QUERCUS_OFX_TRACE to debug.
			if env::var_os("QUERCUS_OFX_TRACE").is_some() && !name.is_null() {
				if let Ok(n) = unsafe { CStr::from_ptr(name) }.to_str() {
					eprintln!("[ofx] fetchSuite miss: {n} v{version}");
				}
			}
			ptr::null()
		}
		_ => ptr::null(),
	}
}

/// Process-level `OfxHost` (the ofxs support library's setHost only stores the
/// **pointer** and does not copy the struct—a stack temporary would dangle after
/// setHost returns, and the fetchSuite callback during describe/render would then be
/// a wild pointer). Leaked on the heap once, valid forever.
fn global_ofx_host() -> *mut OfxHost {
	static PTR: OnceLock<usize> = OnceLock::new();
	*PTR.get_or_init(|| {
		let host = Host::global();
		Box::into_raw(Box::new(OfxHost {
			host: &host.props as *const PropertySet as *mut c_void,
			fetch_suite: host_fetch_suite,
		})) as usize
	}) as *mut OfxHost
}

// These openfx-misc and CImg builds parse *every* advertised context
// with the ofxs closed enum during Load. An unknown extension throws
// before Describe, leaving the bundle with a partially initialized host.
// Give them a stable independent view without changing the capabilities
// advertised to plugins supporting Quercus's tracker context.
fn props_for_plugin(identifier: &str) -> &'static PropertySet {
	if !identifier.starts_with("net.sf.openfx.") && !identifier.starts_with("net.sf.cimg.") {
		return &Host::global().props;
	}
	static PROPS: OnceLock<PropertySet> = OnceLock::new();
	PROPS.get_or_init(|| {
		let props = Host::global().props.clone();
		let contexts = read_contexts(&props)
			.into_iter()
			.filter(|name| name != TRACKER)
			.map(|name| Value::String(cs(&name)))
			.collect();
		props.define(PROP_SUPPORTED_CONTEXTS, contexts);
		props
	})
}

fn host_for_plugin(identifier: &str) -> *mut OfxHost {
	let props = props_for_plugin(identifier);
	if std::ptr::eq(props, &Host::global().props) {
		return global_ofx_host();
	}
	static PTR: OnceLock<usize> = OnceLock::new();
	*PTR.get_or_init(|| {
		Box::into_raw(Box::new(OfxHost {
			host: props as *const PropertySet as *mut c_void,
			fetch_suite: host_fetch_suite,
		})) as usize
	}) as *mut OfxHost
}

// ---- Action and property constants (ofxCore.h / ofxImageEffect.h) ----

/// kOfxActionLoad.
pub(crate) const ACTION_LOAD: &str = "OfxActionLoad";
/// kOfxActionUnload.
pub(crate) const ACTION_UNLOAD: &str = "OfxActionUnload";
/// kOfxActionPurgeCaches.
pub(crate) const ACTION_PURGE_CACHES: &str = "OfxActionPurgeCaches";
/// kOfxActionSyncPrivateData.
pub(crate) const ACTION_SYNC_PRIVATE_DATA: &str = "OfxActionSyncPrivateData";
/// kOfxActionDescribe.
pub(crate) const ACTION_DESCRIBE: &str = "OfxActionDescribe";
/// kOfxActionCreateInstance.
pub(crate) const ACTION_CREATE_INSTANCE: &str = "OfxActionCreateInstance";
/// kOfxActionDestroyInstance.
pub(crate) const ACTION_DESTROY_INSTANCE: &str = "OfxActionDestroyInstance";
/// kOfxImageEffectActionDescribeInContext.
pub(crate) const ACTION_DESCRIBE_IN_CONTEXT: &str = "OfxImageEffectActionDescribeInContext";
/// kOfxImageEffectActionGetClipPreferences.
pub(crate) const ACTION_GET_CLIP_PREFERENCES: &str = "OfxImageEffectActionGetClipPreferences";
/// kOfxImageEffectActionGetFramesNeeded.
pub(crate) const ACTION_GET_FRAMES_NEEDED: &str = "OfxImageEffectActionGetFramesNeeded";
/// kOfxImageEffectActionGetTimeDomain.
pub(crate) const ACTION_GET_TIME_DOMAIN: &str = "OfxImageEffectActionGetTimeDomain";
/// kOfxImageEffectActionGetRegionOfDefinition.
pub(crate) const ACTION_GET_ROD: &str = "OfxImageEffectActionGetRegionOfDefinition";
/// kOfxImageEffectActionGetRegionsOfInterest.
pub(crate) const ACTION_GET_ROI: &str = "OfxImageEffectActionGetRegionsOfInterest";
/// kOfxImageEffectActionIsIdentity.
pub(crate) const ACTION_IS_IDENTITY: &str = "OfxImageEffectActionIsIdentity";
/// kOfxImageEffectActionRender.
pub(crate) const ACTION_RENDER: &str = "OfxImageEffectActionRender";
/// kOfxImageEffectActionBeginSequenceRender.
pub(crate) const ACTION_BEGIN_SEQUENCE: &str = "OfxImageEffectActionBeginSequenceRender";
/// kOfxImageEffectActionEndSequenceRender.
pub(crate) const ACTION_END_SEQUENCE: &str = "OfxImageEffectActionEndSequenceRender";
/// kOfxActionOpenGLContextAttached (ofxGPURender.h:345).
pub(crate) const ACTION_GL_CONTEXT_ATTACHED: &str = "OfxActionOpenGLContextAttached";
/// kOfxActionOpenGLContextDetached (ofxGPURender.h:371; the macro value already
/// carries the "kOfx" prefix in the spec as written).
pub(crate) const ACTION_GL_CONTEXT_DETACHED: &str = "kOfxActionOpenGLContextDetached";
/// kOfxImageEffectActionGetOutputColourspace (ofxColour.h:283).
pub(crate) const ACTION_GET_OUTPUT_COLOURSPACE: &str = "OfxImageEffectActionGetOutputColourspace";
/// kOfxActionInstanceChanged (ofxCore.h:449): host-side parameter/time change
/// notification. After a push button is pressed, the host must call it with the
/// kOfxChangeUserEdited reason (the inArgs contract in ofxCore.h:405-435).
pub(crate) const ACTION_INSTANCE_CHANGED: &str = "OfxActionInstanceChanged";
/// kOfxActionBeginInstanceChanged (ofxCore.h:492).
pub(crate) const ACTION_BEGIN_INSTANCE_CHANGED: &str = "OfxActionBeginInstanceChanged";
/// kOfxActionEndInstanceChanged (ofxCore.h:495).
pub(crate) const ACTION_END_INSTANCE_CHANGED: &str = "OfxActionEndInstanceChanged";
/// kOfxActionBeginInstanceEdit (ofxCore.h:524).
pub(crate) const ACTION_BEGIN_INSTANCE_EDIT: &str = "OfxActionBeginInstanceEdit";
/// kOfxActionEndInstanceEdit (ofxCore.h:551).
pub(crate) const ACTION_END_INSTANCE_EDIT: &str = "OfxActionEndInstanceEdit";
// ---- Interact (OFX custom interaction; ofxInteract.h / ofxDrawSuite.h / ofxKeySyms.h) ----

/// kOfxInteractActionIdle: the host's idle pump (task contract; not included in the
/// vendored ofxInteract.h—the official OFX spec has no Idle action, so this is a
/// host extension, with the value "OfxInteractActionIdle"). Plugins implement it
/// voluntarily; if unhandled they return kOfxStatReplyDefault.
pub(crate) const ACTION_INTERACT_IDLE: &str = "OfxInteractActionIdle";
/// kOfxInteractActionDraw (ofxInteract.h:265).
pub(crate) const ACTION_INTERACT_DRAW: &str = "OfxInteractActionDraw";
/// kOfxInteractActionPenMotion (ofxInteract.h:302).
pub(crate) const ACTION_INTERACT_PEN_MOTION: &str = "OfxInteractActionPenMotion";
/// kOfxInteractActionPenDown (ofxInteract.h:340).
pub(crate) const ACTION_INTERACT_PEN_DOWN: &str = "OfxInteractActionPenDown";
/// kOfxInteractActionPenUp (ofxInteract.h:376).
pub(crate) const ACTION_INTERACT_PEN_UP: &str = "OfxInteractActionPenUp";
/// kOfxInteractActionKeyDown (ofxInteract.h:410).
pub(crate) const ACTION_INTERACT_KEY_DOWN: &str = "OfxInteractActionKeyDown";
pub(crate) const ACTION_INTERACT_KEY_REPEAT: &str = "OfxInteractActionKeyRepeat";
/// kOfxInteractActionKeyUp (ofxInteract.h:443).
pub(crate) const ACTION_INTERACT_KEY_UP: &str = "OfxInteractActionKeyUp";
/// kOfxInteractActionGainFocus (ofxInteract.h:501).
pub(crate) const ACTION_INTERACT_GAIN_FOCUS: &str = "OfxInteractActionGainFocus";
/// kOfxInteractActionLoseFocus (ofxInteract.h:526).
pub(crate) const ACTION_INTERACT_LOSE_FOCUS: &str = "OfxInteractActionLoseFocus";

/// kOfxInteractPropPixelScale (ofxInteract.h:58): canonical→screen-pixel conversion
/// scale (Double×2).
pub(crate) const PROP_INTERACT_PIXEL_SCALE: &str = "OfxInteractPropPixelScale";
/// Quercus extension carrying the viewport size in interact draw inArgs.
/// OFX 1.4 removed the old OfxInteractPropViewport property, so the extension
/// uses an explicit vendor prefix instead of presenting it as an OFX property.
pub(crate) const PROP_INTERACT_VIEWPORT_SIZE: &str = "QuercusOfxInteractPropViewportSize";
/// kOfxInteractPropBackgroundImage: the draw inArgs background-image handle from the
/// task contract (Pointer; null when there is no background—this host has no
/// composite background in Phase 1, so it is always null). A non-official OFX
/// property (the official set only has BackgroundColour), so this is a host
/// extension.
pub(crate) const PROP_INTERACT_BACKGROUND_IMAGE: &str = "OfxInteractPropBackgroundImage";
/// kOfxInteractPropBackgroundColour (ofxInteract.h:71): the host viewport background
/// colour (Double×3).
pub(crate) const PROP_INTERACT_BACKGROUND_COLOUR: &str = "OfxInteractPropBackgroundColour";
/// kOfxInteractPropSuggestedColour (ofxInteract.h:86): the overlay colour suggested
/// by the host (Double×3; returns ReplyDefault when the host does not support colour
/// selection).
pub(crate) const PROP_INTERACT_SUGGESTED_COLOUR: &str = "OfxInteractPropSuggestedColour";
/// kOfxInteractPropSlaveToParam (ofxInteract.h:50): parameter names whose value
/// changes trigger an interact redraw (String×N).
pub(crate) const PROP_INTERACT_SLAVE_TO_PARAM: &str = "OfxInteractPropSlaveToParam";
/// kOfxInteractPropPenPosition (ofxInteract.h:95): the pen's canonical position
/// (Double×2, read-only inArgs).
pub(crate) const PROP_INTERACT_PEN_POSITION: &str = "OfxInteractPropPenPosition";
/// kOfxInteractPropPenViewportPosition (ofxInteract.h:104): the pen's viewport pixel
/// position (Int×2, read-only inArgs).
pub(crate) const PROP_INTERACT_PEN_VIEWPORT_POSITION: &str = "OfxInteractPropPenViewportPosition";
/// kOfxInteractPropPenPressure (ofxInteract.h:114): pen pressure (Double×1, 0..1;
/// two-state pens map to 0/1).
pub(crate) const PROP_INTERACT_PEN_PRESSURE: &str = "OfxInteractPropPenPressure";
/// kOfxInteractPropBitDepth (ofxInteract.h:122): interact framebuffer bit depth
/// (Int×1, read-only).
pub(crate) const PROP_INTERACT_BIT_DEPTH: &str = "OfxInteractPropBitDepth";
/// kOfxInteractPropHasAlpha (ofxInteract.h:132): whether the interact framebuffer has
/// alpha (Int×1, read-only).
pub(crate) const PROP_INTERACT_HAS_ALPHA: &str = "OfxInteractPropHasAlpha";
/// kOfxInteractPropDrawContext (ofxDrawSuite.h:34): the Draw suite context handle
/// (Pointer; carried in the draw inArgs and fetched by the plugin to pass to Draw
/// suite functions).
pub(crate) const PROP_INTERACT_DRAW_CONTEXT: &str = "OfxInteractPropDrawContext";
/// kOfxPropKeySym (ofxKeySyms.h:30): the key code of a keyboard event (Int×1).
pub(crate) const PROP_KEY_SYM: &str = "kOfxPropKeySym";
/// kOfxPropKeyString (ofxKeySyms.h:49): the UTF-8 character of a keyboard event
/// (String×1).
pub(crate) const PROP_KEY_STRING: &str = "kOfxPropKeyString";
/// kOfxImageEffectPluginPropOverlayInteractV2 (ofxImageEffect.h:825): the overlay
/// interact entry declared by the plugin (Pointer→OfxPluginEntryPoint; V2 requires
/// drawing through the Draw suite).
pub(crate) const PROP_OVERLAY_INTERACT_V2: &str = "OfxImageEffectPluginPropOverlayInteractV2";
/// kOfxImageEffectPluginPropOverlayInteractV1 (ofxImageEffect.h:812).
pub(crate) const PROP_OVERLAY_INTERACT_V1: &str = "OfxImageEffectPluginPropOverlayInteractV1";
/// kOfxImageEffectPropSupportsOverlays (ofxImageEffect.h:801): whether the host
/// allows plugins to draw overlays on the output image (capability declaration).
pub(crate) const PROP_SUPPORTS_OVERLAYS: &str = "OfxImageEffectPropSupportsOverlays";

// ---- OFX key codes (ofxKeySyms.h; X11 keysym values, the subset commonly
// used by tests/host) ----
//
// Shared: the app side (WG3b) passes keycodes via
// [`crate::suites::interact::Interact::key_down`]/`key_up`.

/// kOfxKey_Unknown (ofxKeySyms.h:121).
pub const KEY_UNKNOWN: i32 = 0x0;
/// kOfxKey_BackSpace (ofxKeySyms.h:128).
pub const KEY_BACKSPACE: i32 = 0xFF08;
/// kOfxKey_Tab (ofxKeySyms.h:129).
pub const KEY_TAB: i32 = 0xFF09;
/// kOfxKey_Return (ofxKeySyms.h:132).
pub const KEY_RETURN: i32 = 0xFF0D;
/// kOfxKey_Escape (ofxKeySyms.h:136).
pub const KEY_ESCAPE: i32 = 0xFF1B;
/// kOfxKey_Delete (ofxKeySyms.h:137).
pub const KEY_DELETE: i32 = 0xFFFF;
/// kOfxKey_Home (ofxKeySyms.h:172).
pub const KEY_HOME: i32 = 0xFF50;
/// kOfxKey_Left (ofxKeySyms.h:173).
pub const KEY_LEFT: i32 = 0xFF51;
/// kOfxKey_Up (ofxKeySyms.h:174).
pub const KEY_UP: i32 = 0xFF52;
/// kOfxKey_Right (ofxKeySyms.h:175).
pub const KEY_RIGHT: i32 = 0xFF53;
/// kOfxKey_Down (ofxKeySyms.h:176).
pub const KEY_DOWN: i32 = 0xFF54;
/// kOfxKey_Page_Up (ofxKeySyms.h:178).
pub const KEY_PAGE_UP: i32 = 0xFF55;
/// kOfxKey_Page_Down (ofxKeySyms.h:180).
pub const KEY_PAGE_DOWN: i32 = 0xFF56;
/// kOfxKey_End (ofxKeySyms.h:181).
pub const KEY_END: i32 = 0xFF57;
/// kOfxKey_F1 (ofxKeySyms.h:252).
pub const KEY_F1: i32 = 0xFFBE;
/// kOfxKey_Shift_L (ofxKeySyms.h:315).
pub const KEY_SHIFT_L: i32 = 0xFFE1;
/// kOfxKey_Control_L (ofxKeySyms.h:317).
pub const KEY_CONTROL_L: i32 = 0xFFE3;
/// kOfxKey_Alt_L (ofxKeySyms.h:323).
pub const KEY_ALT_L: i32 = 0xFFE9;
/// kOfxKey_space (ofxKeySyms.h:331).
pub const KEY_SPACE: i32 = 0x020;
/// kOfxKey_a (ofxKeySyms.h:398).
pub const KEY_A: i32 = 0x061;
/// kOfxKey_z (ofxKeySyms.h:423).
pub const KEY_Z: i32 = 0x07a;

/// kOfxPropChangeReason (ofxCore.h:763): states the change source in the
/// instanceChanged inArgs (UserEdited / PluginEdited / Time).
pub(crate) const PROP_CHANGE_REASON: &str = "OfxPropChangeReason";
/// kOfxChangeUserEdited (ofxCore.h:792).
pub(crate) const CHANGE_USER_EDITED: &str = "OfxChangeUserEdited";
/// kOfxChangePluginEdited (ofxCore.h:795).
pub(crate) const CHANGE_PLUGIN_EDITED: &str = "OfxChangePluginEdited";
/// kOfxChangeTime (ofxCore.h:798).
pub(crate) const CHANGE_TIME: &str = "OfxChangeTime";

/// kOfxPropTime (ofxCore.h:613).
pub(crate) const PROP_TIME: &str = "OfxPropTime";
/// kOfxPropEffectInstance (ofxCore.h:776): the pointer property in the
/// interact/render inArgs that points to the effect instance handle.
pub(crate) const PROP_EFFECT_INSTANCE: &str = "OfxPropEffectInstance";
/// kOfxImageEffectPropRenderScale.
pub(crate) const PROP_RENDER_SCALE: &str = "OfxImageEffectPropRenderScale";
/// kOfxImageEffectPropRenderWindow.
pub(crate) const PROP_RENDER_WINDOW: &str = "OfxImageEffectPropRenderWindow";
/// kOfxImageEffectPropRegionOfInterest.
pub(crate) const PROP_ROI: &str = "OfxImageEffectPropRegionOfInterest";
/// kOfxImageEffectPropRegionOfDefinition.
pub(crate) const PROP_ROD: &str = "OfxImageEffectPropRegionOfDefinition";
/// kOfxImageEffectPropFieldToRender.
pub(crate) const PROP_FIELD_TO_RENDER: &str = "OfxImageEffectPropFieldToRender";
/// kOfxImageEffectPropSequentialRenderStatus.
pub(crate) const PROP_SEQUENTIAL_RENDER: &str = "OfxImageEffectPropSequentialRenderStatus";
/// kOfxImageEffectPropInteractiveRenderStatus.
pub(crate) const PROP_INTERACTIVE_RENDER: &str = "OfxImageEffectPropInteractiveRenderStatus";
/// kOfxImageEffectPropRenderQualityDraft.
pub(crate) const PROP_RENDER_QUALITY_DRAFT: &str = "OfxImageEffectPropRenderQualityDraft";
/// kOfxImageEffectPropNoSpatialAwareness.
pub(crate) const PROP_NO_SPATIAL_AWARENESS: &str = "OfxImageEffectPropNoSpatialAwareness";
/// kOfxImageEffectPropFrameRange.
pub(crate) const PROP_FRAME_RANGE: &str = "OfxImageEffectPropFrameRange";
/// kOfxImageEffectPropFrameStep.
pub(crate) const PROP_FRAME_STEP: &str = "OfxImageEffectPropFrameStep";
/// kOfxImageEffectPropFrameRate.
pub(crate) const PROP_FRAME_RATE: &str = "OfxImageEffectPropFrameRate";
/// kOfxImageEffectPropPreMultiplication.
pub(crate) const PROP_PREMULT: &str = "OfxImageEffectPropPreMultiplication";
/// kOfxImagePreMultiplied.
pub(crate) const VALUE_PREMULTIPLIED: &str = "OfxImageAlphaPremultiplied";
/// kOfxImageClipPropFieldOrder.
pub(crate) const PROP_FIELD_ORDER: &str = "OfxImageClipPropFieldOrder";
/// kOfxImageClipPropContinuousSamples.
pub(crate) const PROP_CONTINUOUS_SAMPLES: &str = "OfxImageClipPropContinuousSamples";
/// kOfxImageEffectFrameVarying.
pub(crate) const PROP_FRAME_VARYING: &str = "OfxImageEffectFrameVarying";
/// kOfxImageClipPropConnected.
pub(crate) const PROP_CLIP_CONNECTED: &str = "OfxImageClipPropConnected";
/// kOfxImageEffectPropContext.
pub(crate) const PROP_CONTEXT: &str = "OfxImageEffectPropContext";
/// kOfxImageEffectPropSupportedContexts.
pub(crate) const PROP_SUPPORTED_CONTEXTS: &str = "OfxImageEffectPropSupportedContexts";
/// kOfxImageEffectPropProjectSize.
pub(crate) const PROP_PROJECT_SIZE: &str = "OfxImageEffectPropProjectSize";
/// kOfxImageEffectPropProjectOffset.
pub(crate) const PROP_PROJECT_OFFSET: &str = "OfxImageEffectPropProjectOffset";
/// kOfxImageEffectPropProjectExtent.
pub(crate) const PROP_PROJECT_EXTENT: &str = "OfxImageEffectPropProjectExtent";
/// kOfxImageEffectPropProjectPixelAspectRatio (the macro value is PixelAspectRatio).
pub(crate) const PROP_PROJECT_PAR: &str = "OfxImageEffectPropPixelAspectRatio";
/// kOfxImageEffectInstancePropEffectDuration.
pub(crate) const PROP_EFFECT_DURATION: &str = "OfxImageEffectInstancePropEffectDuration";
/// kOfxImageEffectInstancePropSequentialRender.
pub(crate) const PROP_SEQUENTIAL: &str = "OfxImageEffectInstancePropSequentialRender";
/// kOfxImageEffectPropPluginHandle.
pub(crate) const PROP_PLUGIN_HANDLE: &str = "OfxImageEffectPropPluginHandle";
/// kOfxPluginPropFilePath.
pub(crate) const PROP_PLUGIN_FILE_PATH: &str = "OfxPluginPropFilePath";
/// kOfxImageEffectPropSupportsTiles.
pub(crate) const PROP_SUPPORTS_TILES: &str = "OfxImageEffectPropSupportsTiles";
/// kOfxPropType.
pub(crate) const PROP_TYPE: &str = "OfxPropType";
/// kOfxPropLabel.
pub(crate) const PROP_LABEL: &str = "OfxPropLabel";

/// kOfxImageEffectPropCPURenderSupported
pub(crate) const PROP_CPU_RENDER_SUPPORTED: &str = "OfxImageEffectPropCPURenderSupported";
pub(crate) const PROP_RENDER_THREAD_SAFETY: &str = "OfxImageEffectPluginRenderThreadSafety";
pub(crate) const RENDER_UNSAFE: &str = "OfxImageEffectRenderUnsafe";
/// kOfxImageEffectPropCudaRenderSupported (ofxGPURender.h:539).
pub(crate) const PROP_CUDA_RENDER_SUPPORTED: &str = "OfxImageEffectPropCudaRenderSupported";
/// kOfxImageEffectPropCudaStreamSupported (ofxGPURender.h:572).
pub(crate) const PROP_CUDA_STREAM_SUPPORTED: &str = "OfxImageEffectPropCudaStreamSupported";
/// kOfxImageEffectPropCudaEnabled
pub(crate) const PROP_CUDA_RENDER_ENABLED: &str = "OfxImageEffectPropCudaEnabled";
/// kOfxImageEffectPropCudaStream (ofxGPURender.h:601).
pub(crate) const PROP_CUDA_STREAM: &str = "OfxImageEffectPropCudaStream";

// ---- GL capability and negotiation properties (ofxGPURender.h, M11 phase 2) ----

/// kOfxImageEffectPropOpenGLRenderSupported (ofxGPURender.h:62): the host descriptor
/// ("true") and the plugin descriptor ("false"/"true"/"needed").
pub(crate) const PROP_GL_RENDER_SUPPORTED: &str = "OfxImageEffectPropOpenGLRenderSupported";
/// kOfxImageEffectPropOpenGLEnabled (ofxGPURender.h:117): in args of
/// Render/Begin/EndSequenceRender.
pub(crate) const PROP_GL_ENABLED: &str = "OfxImageEffectPropOpenGLEnabled";
/// kOfxOpenGLPropPixelDepth (ofxGPURender.h:89): the GL render-supported bit depth
/// in the plugin descriptor (optional; a host-side input to format negotiation).
pub(crate) const PROP_GL_PIXEL_DEPTH: &str = "OfxOpenGLPropPixelDepth";

// ---- ofxColour properties (ofxColour.h, M11 phase 2) ----

/// kOfxImageEffectPropColourManagementStyle (ofxColour.h:60).
pub(crate) const PROP_COLOUR_STYLE: &str = "OfxImageEffectPropColourManagementStyle";
/// kOfxImageEffectColourManagementOCIO (ofxColour.h:73): the colour management mode
/// declared by the host (task requirement).
pub(crate) const COLOUR_STYLE_OCIO: &str = "OfxImageEffectColourManagementOCIO";
/// kOfxImageEffectPropColourManagementAvailableConfigs (ofxColour.h:85).
pub(crate) const PROP_COLOUR_AVAILABLE_CONFIGS: &str =
	"OfxImageEffectPropColourManagementAvailableConfigs";
/// kOfxImageEffectPropColourManagementConfig (ofxColour.h:98): the native config
/// negotiated at instance time.
pub(crate) const PROP_COLOUR_CONFIG: &str = "OfxImageEffectPropColourManagementConfig";
/// kOfxImageEffectPropOCIOConfig (ofxColour.h:110): the OCIO config path/URI for the
/// instance.
pub(crate) const PROP_OCIO_CONFIG: &str = "OfxImageEffectPropOCIOConfig";
/// kOfxImageClipPropColourspace (ofxColour.h:142): the clip's actual colour space.
pub(crate) const PROP_CLIP_COLOURSPACE: &str = "OfxImageClipPropColourspace";
/// kOfxImageClipPropPreferredColourspaces (ofxColour.h:201): the clip's preferred
/// colour spaces (writable in the GetClipPreferences out args).
pub(crate) const PROP_CLIP_PREFERRED_COLOURSPACES: &str = "OfxImageClipPropPreferredColourspaces";
/// The native colour config identifier supported by the host (the only current value
/// in ofxColour.h:78).
pub(crate) const NATIVE_CONFIG_ID: &str = "ofx-native-v1.5_aces-v1.3_ocio-v2.3";
/// The host OCIO config URI (ofxColour.h:110 allows ocio:// built-in configs; this
/// host has no config file of its own, so it uses the OCIO built-in default config
/// and conveys the ACEScg working space through the clip colour-space property).
pub(crate) const OCIO_CONFIG_URI: &str = "ocio://default";

/// Per-clip convention names used during negotiation (HS:
/// "OfxImageClipPropComponents_<clip>" etc., ofxhImageEffect.cpp:1725-1727).
pub(crate) fn clip_pref_prop(prefix: &str, clip: &str) -> String {
	format!("{prefix}_{clip}")
}

/// Components name prefix.
pub(crate) const CLIP_PREF_COMPONENTS: &str = "OfxImageClipPropComponents";
/// Bit-depth name prefix.
pub(crate) const CLIP_PREF_DEPTH: &str = "OfxImageClipPropDepth";
/// Pixel-aspect-ratio name prefix.
pub(crate) const CLIP_PREF_PAR: &str = "OfxImageClipPropPAR";

fn cs(s: &str) -> CString {
	CString::new(s).unwrap()
}

fn ofx_enum_bool(value: bool) -> Value {
	Value::String(cs(if value { "true" } else { "false" }))
}

fn string_prop_is(props: &PropertySet, name: &str, expected: &str) -> bool {
	matches!(
		props.get(name, 0),
		Some(Value::String(value)) if value.to_bytes() == expected.as_bytes()
	)
}

fn write_cuda_capability_props(props: &PropertySet, capabilities: CudaCapabilities) {
	props.set_one(
		PROP_CUDA_RENDER_SUPPORTED,
		ofx_enum_bool(capabilities.render),
	);
	props.set_one(
		PROP_CUDA_STREAM_SUPPORTED,
		ofx_enum_bool(capabilities.stream),
	);
}

// ---- Plugin --------------------------------------------------------------

/// A loaded plugin (one effect entry inside a bundle).
pub struct Plugin {
	/// Plugin identifier (OfxPlugin::pluginIdentifier, e.g. "net.sf.cimg.CImgInvert").
	pub identifier: String,
	/// Version number (major/minor).
	pub version: (u32, u32),
	/// Bundle path.
	pub bundle_path: PathBuf,
	/// Supported contexts from describe (filter/generator/transition).
	pub contexts: Vec<String>,
	/// The describe output (root descriptor).
	pub descriptor: EffectDescriptor,
	/// The dlopen handle (public so tests can build fake plugins).
	pub lib: *mut c_void,
	/// The plugin entry function `OfxPluginEntryPoint` (public so tests can build fake
	/// plugins; the signature matches SDK ofxCore.h:84 verbatim—handle is
	/// `const void*`).
	pub entry: unsafe extern "C" fn(
		action: *const c_char,
		handle: *const c_void,
		in_args: *mut c_void,
		out_args: *mut c_void,
	) -> i32,
	/// The OfxPlugin struct pointer (used for the kOfxImageEffectPropPluginHandle
	/// property; public because tests need it to build fake plugins).
	pub ofx_plugin: *mut c_void,
	/// The binary has been unloaded (host shutdown / unload_all). Once set, any
	/// call_action/call_entry fails immediately without touching the entry—the plugin
	/// entry points into dlclose'd code, so calling it would SIGSEGV (tests that shut
	/// down/rescan serially produce cross-generation instances that hold exactly the
	/// old-generation plugin records).
	pub unloaded: std::sync::atomic::AtomicBool,
}

// The dlopen handle and the OfxPlugin pointer are **opaque tokens** (accessed
// only through dlsym/plugin struct fields, never dereferenced directly);
// moving handles across threads is part of the host dispatch semantics.
// Same rationale as Value::Pointer in property.rs.
unsafe impl Send for Plugin {}
unsafe impl Sync for Plugin {}

/// Plugin entry-function type (`OfxPluginEntryPoint`, ofxCore.h:84).
pub(crate) type EntryPoint = unsafe extern "C" fn(
	action: *const c_char,
	handle: *const c_void,
	in_args: *mut c_void,
	out_args: *mut c_void,
) -> i32;

/// The overlay interact entry declared by the plugin (ofxImageEffect.h:825/812): V2
/// takes precedence, then V1; returns None when neither is declared. The property
/// value is `Pointer→OfxPluginEntryPoint` (predefined by the host and written by the
/// plugin during describe).
pub(crate) fn overlay_interact_entry(props: &PropertySet) -> Option<EntryPoint> {
	for name in [PROP_OVERLAY_INTERACT_V2, PROP_OVERLAY_INTERACT_V1] {
		if let Some(Value::Pointer(p)) = props.get(name, 0) {
			if !p.is_null() {
				// The property value is a function pointer (stored as void*);
				// converted the same way as dlsym_fn (the caller guarantees
				// the type is correct).
				return Some(unsafe { mem::transmute_copy(&p) });
			}
		}
	}
	None
}

impl Plugin {
	/// Returns the per-effect lock required by `OfxImageEffectRenderUnsafe`.
	/// The weak registry avoids retaining effect identifiers after unloading.
	pub(crate) fn render_unsafe_lock(&self) -> Option<Arc<Mutex<()>>> {
		let is_unsafe = matches!(
			self.descriptor.props.get(PROP_RENDER_THREAD_SAFETY, 0),
			Some(Value::String(value)) if value.to_bytes() == RENDER_UNSAFE.as_bytes()
		);
		if !is_unsafe {
			return None;
		}
		static LOCKS: LazyLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> =
			LazyLock::new(|| Mutex::new(HashMap::new()));
		let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(lock) = locks.get(&self.identifier).and_then(Weak::upgrade) {
			return Some(lock);
		}
		let lock = Arc::new(Mutex::new(()));
		locks.insert(self.identifier.clone(), Arc::downgrade(&lock));
		Some(lock)
	}

	/// Calls a plugin action. `handle` depends on the action (the descriptor for
	/// describe, the instance for render). `in_args`/`out_args` are property sets
	/// assembled per the OFX spec.
	///
	/// Returns the OFX status code (kOfxStatOK == 0). Any plugin-side exception or crash
	/// signal cannot be caught—the FFI discipline only covers Rust-side panics.
	///
	/// # Safety
	/// `handle`/the argument sets must match the action (spec convention).
	pub(crate) unsafe fn call_action(
		&self,
		action: &str,
		handle: *mut c_void,
		in_args: Option<&PropertySet>,
		out_args: Option<&PropertySet>,
	) -> i32 {
		if self.unloaded.load(std::sync::atomic::Ordering::Acquire) {
			return status::ERR_FATAL;
		}
		// Property sets are passed to the plugin via raw pointers (tag 0),
		// which the property suite accepts.
		let in_ptr = match in_args {
			Some(in_args) => in_args as *const PropertySet as *mut c_void,
			None => null_mut(),
		};
		let out_ptr = match out_args {
			Some(out_args) => out_args as *const PropertySet as *mut c_void,
			None => null_mut(),
		};
		let action = cs(action);
		crate::suites::dialog::during_action(handle, || unsafe {
			(self.entry)(action.as_ptr(), handle as *const c_void, in_ptr, out_ptr)
		})
	}

	/// Calls through a given entry function (an interact's overlay entry can differ from
	/// the main entry—the plugin declares it via
	/// kOfxImageEffectPluginPropOverlayInteractV2). Semantics match
	/// [`Plugin::call_action`].
	///
	/// # Safety
	/// `entry` must be a valid OfxPluginEntryPoint exported by the plugin;
	/// `handle`/the argument sets must match the action.
	pub(crate) unsafe fn call_entry(
		&self,
		entry: EntryPoint,
		action: &str,
		handle: *mut c_void,
		in_args: &PropertySet,
		out_args: &PropertySet,
	) -> i32 {
		if self.unloaded.load(std::sync::atomic::Ordering::Acquire) {
			return status::ERR_FATAL;
		}
		let in_ptr = in_args as *const PropertySet as *mut c_void;
		let out_ptr = out_args as *const PropertySet as *mut c_void;
		let action = cs(action);
		unsafe { (entry)(action.as_ptr(), handle as *const c_void, in_ptr, out_ptr) }
	}
}

// ---- PluginCache ---------------------------------------------------------

/// A loaded binary (dlopen handle; several Plugins may share one binary).
struct LoadedBinary {
	handle: *mut c_void,
	bundle_path: PathBuf,
	/// Every effect whose Load action succeeded in this binary, including
	/// effects later rejected by Describe or deduplicated by identifier.
	loaded: Vec<Arc<Plugin>>,
}

impl Drop for LoadedBinary {
	fn drop(&mut self) {
		unsafe { dlclose(self.handle) };
	}
}

// Same as Plugin: the dlopen handle is an opaque token.
unsafe impl Send for LoadedBinary {}
unsafe impl Sync for LoadedBinary {}

/// Sends the binary-scoped Unload action before any entry is invalidated.
/// Exactly one representative effect is used because OFX binary resources are
/// shared by every effect in the same dlopen handle. All entries are then
/// marked unloaded, including effects rejected after a successful Load.
fn notify_binary_unload(plugins: &[Arc<Plugin>]) {
	if let Some(plugin) = plugins.first() {
		let stat = unsafe { plugin.call_action(ACTION_UNLOAD, ptr::null_mut(), None, None) };
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			eprintln!("[ofx] {}: unload action returned {stat}", plugin.identifier);
		}
	}
	for plugin in plugins {
		plugin
			.unloaded
			.store(true, std::sync::atomic::Ordering::Release);
	}
}

/// Plugin cache (a process singleton; see [`Host::global`]).
pub struct PluginCache {
	/// Loaded plugins (unique by identifier).
	plugins: Mutex<Vec<Arc<Plugin>>>,
	/// Search paths already scanned (prevents rescanning).
	scanned_paths: Mutex<Vec<PathBuf>>,
	/// Loaded binaries (owning dlclose; released on shutdown).
	binaries: Mutex<Vec<LoadedBinary>>,
}

const SINGLE: &str = "OfxImageEffectPluginPropSingleInstance";
const OBSOLETE: &str = "OfxImageEffectPluginPropObsolete";
fn visible(p: &&Arc<Plugin>) -> bool {
	!matches!(p.descriptor.props.get(OBSOLETE, 0), Some(Value::Int(1)))
}
static SINGLES: Mutex<Vec<String>> = Mutex::new(Vec::new());
pub(crate) struct SingleLease(String);
impl SingleLease {
	fn acquire(id: &str) -> error::Result<Self> {
		let mut ids = SINGLES.lock().unwrap_or_else(|e| e.into_inner());
		if ids.iter().any(|s| s == id) {
			return Err(error::Error::OfxAction {
				action: ACTION_CREATE_INSTANCE,
				status: status::ERR_EXISTS,
			});
		}
		ids.push(id.to_owned());
		Ok(Self(id.to_owned()))
	}
}
impl Drop for SingleLease {
	fn drop(&mut self) {
		SINGLES
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.retain(|id| id != &self.0)
	}
}
/// Process-wide serialization of dlopen + `OfxGetNumberOfPlugins`: an OFX binary runs
/// its own global initialization on the first query, and that initialization is not
/// thread-safe (two threads entering CImg's static map at once corrupts memory; see
/// the SIGSEGV/SIGABRT during concurrent loading in tests). Loading is a startup
/// operation, so the lock's cost is negligible while making concurrent scans safe
/// for any caller (multiple `PluginCache` instances, background scan threads).
static LOAD_LOCK: Mutex<()> = Mutex::new(());

/// Whether a directory name ends in `.bundle` or `.plugin`.
///
/// macOS OFX bundles use `.bundle`, while Linux/Windows OFX directories use
/// `.plugin`. Only the last path component is inspected—neither existence nor the
/// directory-ness of the path is checked (the caller guarantees it); returns `false`
/// when the file name is not valid UTF-8.
fn is_bundle_dir(path: &Path) -> bool {
	let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
		return false;
	};
	name.ends_with(".bundle") || name.ends_with(".plugin")
}

/// Locates the binary inside a bundle directory (probing; reading Info.plist's
/// CFBundleExecutable is deferred to `// [P2]`).
fn find_binary_in_bundle(bundle: &Path) -> Option<PathBuf> {
	let contents = bundle.join("Contents");
	for platform_dir in [
		contents.join("MacOS"),
		contents.join("Linux-x86-64"),
		contents.join("Linux-aarch64"),
		// The 64-bit Windows platform directory from the OFX spec.
		contents.join("Win64"),
	] {
		if let Ok(entries) = fs::read_dir(&platform_dir) {
			for e in entries.flatten() {
				let p = e.path();
				if p.is_file() && !p.extension().is_some_and(|x| x == "plist") {
					return Some(p);
				}
			}
		}
	}
	// Fallback: .so/.dylib/.ofx at the bundle root.
	if let Ok(entries) = fs::read_dir(bundle) {
		for e in entries.flatten() {
			let p = e.path();
			let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("");
			if p.is_file() && (ext == "so" || ext == "dylib" || ext == "ofx") {
				return Some(p);
			}
		}
	}
	None
}

/// Default plugin search paths (scan order): the OFX-spec user/system locations
/// (organized by platform cfg) and the Olive app-relative locations (C++ parity,
/// olivehost.cpp:104-107).
///
/// Official OFX standard locations (see the OFX "plug-in discovery" spec):
///
/// * macOS: user `~/Library/OFX/Plugins`, system `/Library/OFX/Plugins`
/// * Windows: `%ProgramFiles%\Common Files\OFX\Plugins` (falls back to the literal
///   `C:\Program Files\...` when `%ProgramFiles%` is unset)
/// * Linux: `/usr/OFX/Plugins`, `/usr/local/OFX/Plugins`
///
/// Plus Olive's legacy locations: `$HOME/.OFX/Plugins`,
/// `$HOME/.local/share/OFX/Plugins`, `$HOME/.local/share/olive/ofx/Plugins`,
/// `../OFX/Plugins`, `../share/olive/ofx/Plugins`, `../lib/olive/ofx/Plugins`.
/// Environment variables (`OFX_PLUGIN_PATH`/`OLIVE_OFX_PLUGIN_PATH`/
/// `OLIVE_PLUGIN_PATH`) are appended by [`PluginCache::scan`]. `home` is `$HOME`;
/// when `None`, all home-based paths are skipped.
fn default_plugin_paths(home: Option<&Path>) -> Vec<PathBuf> {
	let mut paths = Vec::new();
	if let Some(home) = home {
		paths.push(home.join(".OFX/Plugins"));
		paths.push(home.join(".local/share/OFX/Plugins"));
		paths.push(home.join(".local/share/olive/ofx/Plugins"));
		// OFX spec: macOS user-level location.
		#[cfg(target_os = "macos")]
		paths.push(home.join("Library/OFX/Plugins"));
	}
	// OFX spec: macOS system-level location.
	#[cfg(target_os = "macos")]
	paths.push(PathBuf::from("/Library/OFX/Plugins"));
	// OFX spec: Windows system-level location (prefers the real install root
	// `%ProgramFiles%`).
	#[cfg(target_os = "windows")]
	{
		match env::var("ProgramFiles")
			.or_else(|_| env::var("ProgramW6432"))
			.map(PathBuf::from)
		{
			Ok(root) => paths.push(root.join("Common Files").join("OFX").join("Plugins")),
			Err(_) => paths.push(PathBuf::from(r"C:\Program Files\Common Files\OFX\Plugins")),
		}
	}
	// OFX spec: Linux system-level locations.
	#[cfg(target_os = "linux")]
	{
		paths.push(PathBuf::from("/usr/OFX/Plugins"));
		paths.push(PathBuf::from("/usr/local/OFX/Plugins"));
	}
	// Olive app-relative locations (olivehost.cpp:104-107).
	paths.push(PathBuf::from("../OFX/Plugins"));
	paths.push(PathBuf::from("../share/olive/ofx/Plugins"));
	paths.push(PathBuf::from("../lib/olive/ofx/Plugins"));
	paths
}

/// Records `canonical` in the scanned-path table; a `false` return means it was
/// already present (the caller skips scanning it again). First-seen order is
/// preserved; the dedupe key is the canonicalized path (HS: addFileToPath's
/// weakly_canonical semantics).
fn record_scanned_path(seen: &mut Vec<PathBuf>, canonical: PathBuf) -> bool {
	if seen.iter().any(|p| p == &canonical) {
		return false;
	}
	seen.push(canonical);
	true
}

impl PluginCache {
	/// Scans the standard directories (OFX spec + C++ parity): user-level `$HOME` paths,
	/// platform system-level paths (macOS/Linux/Windows), Olive app-relative paths, and
	/// the three environment variables
	/// `OFX_PLUGIN_PATH`/`OLIVE_OFX_PLUGIN_PATH`/`OLIVE_PLUGIN_PATH`. Repeated calls are
	/// a no-op (dedupe by canonicalized path); nonexistent directories are skipped (see
	/// [`Self::scan_path`]).
	pub fn scan(&self) -> error::Result<()> {
		let home = env::var("HOME").ok().filter(|h| !h.is_empty());
		let mut paths = default_plugin_paths(home.as_deref().map(Path::new));
		for var in [
			"OLIVE_OFX_PLUGIN_PATH",
			"OLIVE_PLUGIN_PATH",
			"OFX_PLUGIN_PATH",
		] {
			if let Ok(raw) = env::var(var) {
				// Platform path separator (Unix ':' / Windows ';'), matching C++'s
				// `QDir::listSeparator`.
				paths.extend(env::split_paths(&raw));
			}
		}
		for p in paths {
			self.scan_path(&p)?;
		}
		Ok(())
	}

	/// Appends a custom search directory and scans the plugin bundles inside it.
	///
	/// The path is `canonicalize`d first (used as-is on failure) and then deduped by
	/// canonical path; a repeated call returns `Ok(())` immediately, and a non-directory
	/// likewise returns silently. The scan depth is capped at 3 (`walk_dirs`), and each
	/// matching bundle is handed to `PluginCache::load_bundle`.
	///
	/// # Errors
	///
	/// Failures for a single bundle are only logged and not propagated, so today this
	/// always returns `Ok(())`; the `Result` is kept for a future scan implementation
	/// that can genuinely fail.
	pub fn scan_path(&self, path: &std::path::Path) -> error::Result<()> {
		// Canonicalize and dedupe (HS: addFileToPath's weakly_canonical).
		let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
		{
			let mut seen = self.scanned_paths.lock().unwrap_or_else(|e| e.into_inner());
			if !record_scanned_path(&mut seen, canonical.clone()) {
				return Ok(());
			}
		}
		if !canonical.is_dir() {
			return Ok(());
		}
		let mut bundles = Vec::new();
		walk_dirs(&canonical, 0, 3, &mut bundles);
		// Disposable host diagnostics can narrow the normal search, never add
		// an arbitrary binary. Hex framing keeps newlines in filenames harmless.
		let probe = env::var_os("QUERCUS_OFX_PROBE").is_some();
		let only = env::var_os("QUERCUS_OFX_PROBE_ONLY");
		for bundle in bundles {
			if !probe {
				self.load_bundle(&bundle);
				continue;
			}
			if only.as_ref().is_some_and(|path| path != bundle.as_os_str()) {
				continue;
			}
			let name: String = bundle
				.to_string_lossy()
				.bytes()
				.map(|b| format!("{b:02x}"))
				.collect();
			let before = self.count();
			eprintln!("OAK_OFX_BEGIN {name}");
			self.load_bundle(&bundle);
			eprintln!("OAK_OFX_END {} {name}", self.count().saturating_sub(before));
		}
		Ok(())
	}

	/// Loads the plugins in one bundle and registers them in the cache (idempotent:
	/// deduped by bundle path).
	///
	/// Flow: locate the binary inside the bundle (`find_binary_in_bundle`) → `dl_open` →
	/// run setHost/load/describe under [`LOAD_LOCK`] (`collect_plugins`) → dedupe by
	/// identifier and insert; the handle is handed to `LoadedBinary` and only `dlclose`d
	/// when the cache unloads. A missing binary, a dlopen failure, no usable plugins, or
	/// a bundle already loaded all return early and release the handle; every
	/// early-return branch logs a diagnostic—silent failures leave the effect library
	/// missing plugins with no clue.
	fn load_bundle(&self, bundle: &Path) {
		// Serialize the first query of a plugin binary (see [`LOAD_LOCK`]).
		let _load = LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
		let Some(binary) = find_binary_in_bundle(bundle) else {
			eprintln!("[ofx] {}: no plugin binary in bundle", bundle.display());
			return;
		};
		let Some(handle) = dl_open(&binary) else {
			eprintln!("[ofx] {}: dlopen failed", binary.display());
			return;
		};
		{
			let bins = self.binaries.lock().unwrap_or_else(|e| e.into_inner());
			if bins.iter().any(|b| b.bundle_path == bundle) {
				unsafe { dlclose(handle) };
				return;
			}
		}
		let mut loaded = Vec::new();
		let plugins =
			unsafe { self.collect_plugins_with_loaded(handle, bundle, Some(&mut loaded)) };
		if plugins.is_empty() {
			eprintln!(
				"[ofx] {}: no usable plugins (setHost/load/describe failed)",
				binary.display()
			);
			notify_binary_unload(&loaded);
			unsafe { dlclose(handle) };
			return;
		}
		let mut plugs = self.plugins.lock().unwrap_or_else(|e| e.into_inner());
		let mut bins = self.binaries.lock().unwrap_or_else(|e| e.into_inner());
		for p in plugins {
			// Dedupe by identifier (later loads are ignored; HS semantics).
			if !plugs.iter().any(|e| e.identifier == p.identifier) {
				plugs.push(p);
			}
		}
		bins.push(LoadedBinary {
			handle,
			bundle_path: bundle.to_path_buf(),
			loaded,
		});
	}

	/// Collects plugins from a loaded binary (setHost → load → describe).
	///
	/// # Safety
	/// `handle` must be a valid dlopen handle.
	#[cfg(test)]
	unsafe fn collect_plugins(&self, handle: *mut c_void, bundle: &Path) -> Vec<Arc<Plugin>> {
		unsafe { self.collect_plugins_with_loaded(handle, bundle, None) }
	}

	/// Variant of [`Self::collect_plugins`] that also records every successful
	/// Load action for the binary-scoped Unload lifecycle.
	unsafe fn collect_plugins_with_loaded(
		&self,
		handle: *mut c_void,
		bundle: &Path,
		mut loaded: Option<&mut Vec<Arc<Plugin>>>,
	) -> Vec<Arc<Plugin>> {
		unsafe {
			if let Some(set_host) =
				dlsym_fn::<unsafe extern "C" fn(*const OfxHost) -> c_int>(handle, "OfxSetHost")
			{
				if set_host(global_ofx_host()) != status::OK {
					return Vec::new();
				}
			}
		}
		let get_no: unsafe extern "C" fn() -> c_int =
			match unsafe { dlsym_fn(handle, "OfxGetNumberOfPlugins") } {
				Some(f) => f,
				None => {
					return Vec::new();
				}
			};
		let get_plug: unsafe extern "C" fn(c_int) -> *mut OfxPlugin =
			match unsafe { dlsym_fn(handle, "OfxGetPlugin") } {
				Some(f) => f,
				None => {
					return Vec::new();
				}
			};
		let count = unsafe { get_no() };
		if count <= 0 {
			return Vec::new();
		}
		let mut out = Vec::new();
		for i in 0..count {
			let ofx = unsafe { get_plug(i) };
			if ofx.is_null() {
				continue;
			}
			if let Some(p) =
				unsafe { self.build_plugin_with_loaded(ofx, handle, bundle, loaded.as_deref_mut()) }
			{
				out.push(p);
			}
		}
		out
	}

	/// Validates the `OfxPlugin` header and runs setHost → load → describe in order to
	/// build a plugin record.
	///
	/// Only accepts plugins whose API is `OfxImageEffectPluginAPI` v1, whose identifier
	/// is readable, and that have a main entry; the process-level host struct handed to
	/// setHost comes from [`global_ofx_host`]. load and describe accept
	/// `kOfxStatOK`/`kOfxStatReplyDefault`; any other status, a null pointer, or invalid
	/// UTF-8 returns `None` with one diagnostic log line. After describe, the supported
	/// contexts are read and only Filter/Generator/Transition/General are kept; if none
	/// remains, `None` is returned as well.
	///
	/// `lib` is the dlopen handle, stored verbatim in the new plugin for later main entry
	/// calls; `bundle` is used for diagnostics and the descriptor's
	/// `OfxPropPluginFilePath`. The returned plugin is not yet in the cache—the caller
	/// (`collect_plugins`) dedupes by identifier and registers it.
	///
	/// # Safety
	///
	/// `ofx` must point to a valid `OfxPlugin` struct exported by the plugin, and `lib`
	/// must be the dlopen handle of the library containing that plugin, still unloaded;
	/// `bundle` must stay alive until this call returns.
	#[cfg(test)]
	unsafe fn build_plugin(
		&self,
		ofx: *mut OfxPlugin,
		lib: *mut c_void,
		bundle: &Path,
	) -> Option<Arc<Plugin>> {
		unsafe { self.build_plugin_with_loaded(ofx, lib, bundle, None) }
	}

	/// Variant of [`Self::build_plugin`] that preserves every successful Load
	/// for binary teardown, including when Describe or context filtering rejects
	/// the effect before this function returns.
	unsafe fn build_plugin_with_loaded(
		&self,
		ofx: *mut OfxPlugin,
		lib: *mut c_void,
		bundle: &Path,
		mut loaded: Option<&mut Vec<Arc<Plugin>>>,
	) -> Option<Arc<Plugin>> {
		let ofx_ref = unsafe { &*ofx };
		// API match (kOfxImageEffectPluginApi "OfxImageEffectPluginAPI" v1,
		// ofxImageEffect.h:28-32). Every rejection branch logs a diagnostic
		// (silent rejection leaves the effect library missing plugins with no clue).
		let api = if ofx_ref.plugin_api.is_null() {
			eprintln!("[ofx] {}: null plugin_api", bundle.display());
			return None;
		} else {
			unsafe { CStr::from_ptr(ofx_ref.plugin_api) }
				.to_str()
				.ok()?
		};
		if api != "OfxImageEffectPluginAPI" || ofx_ref.api_version != 1 {
			eprintln!(
				"[ofx] {}: unsupported api {api} v{}",
				bundle.display(),
				ofx_ref.api_version
			);
			return None;
		}
		let identifier = unsafe { CStr::from_ptr(ofx_ref.plugin_identifier) }
			.to_str()
			.ok()?
			.to_string();
		let entry = ofx_ref.main_entry?;

		// setHost is the mandatory first call (ofxCore.h:124-132). The host
		// struct is a process-level static (ofxs only stores the pointer; see
		// global_ofx_host).
		if let Some(f) = ofx_ref.set_host {
			unsafe { f(host_for_plugin(&identifier)) };
		}

		let plugin = Plugin {
			identifier,
			version: (ofx_ref.plugin_version_major, ofx_ref.plugin_version_minor),
			bundle_path: bundle.to_path_buf(),
			contexts: Vec::new(),
			descriptor: EffectDescriptor::new(),
			lib,
			entry,
			ofx_plugin: ofx as *mut c_void,
			unloaded: std::sync::atomic::AtomicBool::new(false),
		};

		// Root descriptor properties (HS: effectDescriptorStuff, ofxhImageEffect.cpp:133-155).
		init_descriptor_props(&plugin.descriptor.props, bundle);

		// load (HS: ofxhImageEffectAPI.cpp:158-165; OK/ReplyDefault accepted).
		let stat = unsafe { plugin.call_action(ACTION_LOAD, ptr::null_mut(), None, None) };
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			eprintln!("[ofx] {}: load action returned {stat}", plugin.identifier);
			return None;
		}
		let mut plugin = Arc::new(plugin);

		// describe (handle = the tagged descriptor; HS: ofxhImageEffectAPI.cpp:173-180).
		let desc_handle = crate::suites::tag::make(
			&plugin.descriptor.props as *const PropertySet,
			crate::suites::tag::DESCRIPTOR,
		);
		let stat = unsafe { plugin.call_action(ACTION_DESCRIBE, desc_handle, None, None) };
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			eprintln!(
				"[ofx] {}: describe action returned {stat}",
				plugin.identifier
			);
			if let Some(loaded) = loaded.as_deref_mut() {
				loaded.push(plugin.clone());
			}
			return None;
		}

		// Supported contexts (a describe product; HS reads them from props).
		let contexts = read_contexts(&plugin.descriptor.props);
		// An interactive-only effect needs a callable overlay before it can be offered.
		let available = read_contexts(props_for_plugin(&plugin.identifier));
		let mut contexts: Vec<String> = contexts
			.into_iter()
			.filter(|c| {
				available.contains(c)
					&& (!interactive_context(c)
						|| overlay_interact_entry(&plugin.descriptor.props).is_some())
			})
			.collect();
		contexts.sort_by_key(|c| interactive_context(c) || c.as_str() == RETIMER);
		if contexts.is_empty()
			|| crate::instance::depth::preferred(&plugin.descriptor.props).is_none()
		{
			eprintln!(
				"[ofx] {}: no supported context or pixel depth after describe",
				plugin.identifier
			);
			if let Some(loaded) = loaded.as_deref_mut() {
				loaded.push(plugin.clone());
			}
			return None;
		}
		Arc::get_mut(&mut plugin)
			.expect("new plugin is uniquely owned")
			.contexts = contexts;
		if let Some(loaded) = loaded.as_deref_mut() {
			loaded.push(plugin.clone());
		}
		Some(plugin)
	}

	/// Snapshot for node registration including hidden legacy constructors.
	pub(crate) fn plugins_for_registration(&self) -> Vec<(Arc<Plugin>, bool)> {
		self.plugins
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.iter()
			.map(|p| (p.clone(), !visible(&p)))
			.collect()
	}
	/// Number of plugins available for new effects.
	pub fn count(&self) -> usize {
		self.plugins
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.iter()
			.filter(visible)
			.count()
	}

	/// The `index`-th loaded plugin, in discovery (load) order; returns `None` when out
	/// of range.
	///
	/// Returns a shared handle; the plugin is not unloaded while the caller holds it. Use
	/// together with [`PluginCache::count`] when iterating the whole table.
	pub fn at(&self, index: usize) -> Option<Arc<Plugin>> {
		self.plugins
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.iter()
			.filter(visible)
			.nth(index)
			.cloned()
	}

	/// Finds a loaded plugin by its plugin identifier and returns a shared handle;
	/// returns `None` when it is not loaded.
	///
	/// The identifier comparison is case-sensitive and must exactly match the identifier
	/// the plugin reports during describe; only the first loaded record is kept for a
	/// given identifier (see `PluginCache::load_bundle`).
	pub fn find(&self, identifier: &str) -> Option<Arc<Plugin>> {
		self.plugins
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.iter()
			.find(|p| p.identifier == identifier)
			.cloned()
	}

	/// Unloads everything (the shutdown path). `scanned_paths` is cleared as well—
	/// otherwise a scan after re-init would be short-circuited by dedupe (the cache is
	/// empty but the paths remain). Each binary receives Unload once before its
	/// entries are marked `unloaded` and before `dlclose`; no cache lock is held
	/// while calling plug-in code.
	pub(crate) fn unload_all(&self) {
		let plugins = {
			let mut plugins = self.plugins.lock().unwrap_or_else(|e| e.into_inner());
			std::mem::take(&mut *plugins)
		};
		let binaries = {
			let mut binaries = self.binaries.lock().unwrap_or_else(|e| e.into_inner());
			std::mem::take(&mut *binaries)
		};
		for binary in &binaries {
			notify_binary_unload(&binary.loaded);
		}
		for plugin in plugins {
			plugin
				.unloaded
				.store(true, std::sync::atomic::Ordering::Release);
		}
		drop(binaries); // LoadedBinary::drop → dlclose, after every Unload.
		self.scanned_paths
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.clear();
	}
}

/// Recursively enumerates bundle directories under a directory.
///
/// Starts at `dir`, with `depth` the current depth (callers pass 0); returns
/// immediately when `depth > max_depth`. Only directories whose name ends in
/// `.bundle`/`.plugin` are collected into `out` (see [`is_bundle_dir`]), and bundle
/// interiors are not entered. The depth cap also guards against symlink loops;
/// directories that fail to read are skipped silently.
fn walk_dirs(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
	if depth > max_depth {
		return;
	}
	let Ok(entries) = fs::read_dir(dir) else {
		return;
	};
	for e in entries.flatten() {
		let p = e.path();
		if !p.is_dir() {
			continue;
		}
		if is_bundle_dir(&p) {
			out.push(p);
		} else {
			walk_dirs(&p, depth + 1, max_depth, out);
		}
	}
}

/// Writes the root descriptor (effect descriptor) property table; called before the
/// describe action (HS: a subset of effectDescriptorStuff,
/// ofxhImageEffect.cpp:133-155).
///
/// `props` is the plugin's descriptor property set, and `bundle` is used for
/// `OfxPropPluginFilePath` so the plugin knows which bundle it lives in. What is
/// preset here is the "property universe + defaults": type `OfxTypeImageEffect`,
/// empty label/grouping/description, tile and multi-resolution support, overlay
/// interact V1/V2 and GL capability slots as null pointers or `false`, and ofxColour
/// style None; the plugin overrides them as needed through the property suite during
/// describe. This only writes properties and never calls plugin code.
fn init_descriptor_props(props: &PropertySet, bundle: &Path) {
	props.set_one(PROP_TYPE, Value::String(cs("OfxTypeImageEffect")));
	props.set_one(PROP_LABEL, Value::String(cs("")));
	props.set_one("OfxPropShortLabel", Value::String(cs("")));
	props.set_one("OfxPropLongLabel", Value::String(cs("")));
	props.define("OfxPropVersion", vec![Value::Int(0)]);
	props.set_one("OfxPropVersionLabel", Value::String(cs("")));
	props.set_one("OfxPropPluginDescription", Value::String(cs("")));
	props.define(PROP_SUPPORTED_CONTEXTS, vec![]);
	props.set_one("OfxImageEffectPluginPropGrouping", Value::String(cs("")));
	props.set_one("OfxImageEffectPluginPropSingleInstance", Value::Int(0));
	props.set_one(
		"OfxImageEffectPluginRenderThreadSafety",
		Value::String(cs("OfxImageEffectRenderInstanceSafe")),
	);
	props.set_one("OfxImageEffectPluginPropHostFrameThreading", Value::Int(1));
	props.set_one(
		"OfxImageEffectPluginPropOverlayInteractV1",
		Value::Pointer(ptr::null_mut()),
	);
	// overlay interact V2 (ofxImageEffect.h:825): the plugin declares a
	// custom interact entry during describe (Pointer→OfxPluginEntryPoint; V2
	// requires the Draw suite for drawing); the host predefines a null-pointer
	// default (propSet does not create properties; the host predefines the
	// property universe, same as V1).
	props.set_one(PROP_OVERLAY_INTERACT_V2, Value::Pointer(ptr::null_mut()));
	props.set_one("OfxImageEffectPropSupportsMultiResolution", Value::Int(1));
	props.set_one(PROP_SUPPORTS_TILES, Value::Int(1));
	props.set_one("OfxImageEffectPropTemporalClipAccess", Value::Int(0));
	props.define(crate::instance::depth::SUPPORTED, vec![]);
	props.set_one(crate::instance::depth::MULTIPLE, Value::Int(0));
	props.set_one(
		"OfxImageEffectPluginPropFieldRenderTwiceAlways",
		Value::Int(1),
	);
	props.set_one(
		"OfxImageEffectPropSupportsMultipleClipDepths",
		Value::Int(0),
	);
	props.set_one("OfxImageEffectPropSupportsMultipleClipPARs", Value::Int(0));
	props.define("OfxImageEffectPropClipPreferencesSlaveParam", vec![]);
	props.set_one(PROP_SEQUENTIAL, Value::Int(0));
	props.set_one(
		PROP_PLUGIN_FILE_PATH,
		Value::String(cs(bundle.to_str().unwrap_or(""))),
	);

	props.set_one(PROP_CPU_RENDER_SUPPORTED, ofx_enum_bool(true));
	write_cuda_capability_props(props, CudaCapabilities::default());
	// GL capability declaration (M11 §4; ofxGPURender.h): the descriptor
	// predefines OpenGLRenderSupported (default "false") and
	// kOfxOpenGLPropPixelDepth (empty array) — the plugin writes them via the
	// property suite during describe (same as HostSupport: propSet does not
	// create properties; the host predefines the property universe).
	props.set_one(SINGLE, Value::Int(0));
	props.set_one(OBSOLETE, Value::Int(0));
	props.set_one(PROP_GL_RENDER_SUPPORTED, Value::String(cs("false")));
	props.set_one(crate::opencl::SUPPORT, Value::String(cs("false")));
	props.define(PROP_GL_PIXEL_DEPTH, vec![]);
	// ofxColour descriptor predefinition (M11 §4; ofxColour.h): style
	// (default None) and available configs (empty array); the plugin declares
	// its own capabilities during describe.
	props.set_one(
		PROP_COLOUR_STYLE,
		Value::String(cs("OfxImageEffectColourManagementNone")),
	);
	props.define(PROP_COLOUR_AVAILABLE_CONFIGS, vec![]);
}

/// Reads the supported contexts the plugin writes during describe
/// (`OfxImageEffectPropSupportedContexts`).
///
/// Reads the String value of each property dimension in turn, skipping non-string
/// slots; returns an empty `Vec` when the property is absent. The order matches the
/// plugin's write order and no filtering is done—standard-context selection is the
/// caller's (`build_plugin`) responsibility.
fn read_contexts(props: &PropertySet) -> Vec<String> {
	let mut out = Vec::new();
	let dim = props.dimension(PROP_SUPPORTED_CONTEXTS);
	for i in 0..dim {
		if let Some(Value::String(s)) = props.get(PROP_SUPPORTED_CONTEXTS, i) {
			out.push(s.to_string_lossy().into_owned());
		}
	}
	out
}

// ---- Host -----------------------------------------------------------------

/// The host. Owns the host-level property set (kOfxPropName/Version and the
/// capability declaration properties) and the plugin cache; it is the registration
/// and dispatch point for suites.
pub struct Host {
	/// The host property set (kOfxProp* host-level properties; capability declarations
	/// such as kOfxImageEffectPropSupportedPixelDepths—the host-side input to
	/// negotiation).
	pub props: PropertySet,
	/// Plugin cache.
	pub cache: PluginCache,
	/// Registry of live instances (leak assertions and debugging).
	pub(crate) instances: Mutex<Vec<std::sync::Weak<RefBox<Instance>>>>,
}

impl Host {
	/// The process singleton. The first call builds the host property set (capability
	/// declarations are written here).
	pub fn global() -> &'static Host {
		static HOST: OnceLock<Host> = OnceLock::new();
		HOST.get_or_init(|| {
			let props = PropertySet::new();
			init_host_props(&props);
			Host {
				props,
				cache: PluginCache {
					plugins: Mutex::new(Vec::new()),
					scanned_paths: Mutex::new(Vec::new()),
					binaries: Mutex::new(Vec::new()),
				},
				instances: Mutex::new(Vec::new()),
			}
		})
	}

	/// Returns the host-level CUDA buffer and stream capabilities published to
	/// plug-ins through the OFX host property set.
	pub fn cuda_capabilities(&self) -> CudaCapabilities {
		#[cfg(test)]
		if let Some(capabilities) = cuda::test_capabilities() {
			return capabilities;
		}
		CudaCapabilities {
			render: string_prop_is(&self.props, PROP_CUDA_RENDER_SUPPORTED, "true"),
			stream: string_prop_is(&self.props, PROP_CUDA_STREAM_SUPPORTED, "true"),
		}
	}

	/// Context selection + instantiation (filter first; on failure, fall back in the
	/// order general → remaining legacy contexts → tracker → paint—plugins such
	/// as TrackerPM describe filter support, but their createInstance blows up with
	/// BadHandle outside paint/tracker/general because it cannot grab the Mask clip; in
	/// Natron it naturally instantiates in the tracker context). Returns the context
	/// actually used together with the instance; when every context fails, returns the
	/// last error.
	pub fn create_instance_preferred(
		&self,
		identifier: &str,
	) -> error::Result<(String, Arc<RefBox<Instance>>)> {
		let plugin = self.cache.find(identifier).ok_or(error::Error::NotFound)?;
		let mut order: Vec<&str> = Vec::with_capacity(plugin.contexts.len());
		for pref in [
			"OfxImageEffectContextFilter",
			"OfxImageEffectContextGeneral",
			TRACKER,
			PAINT,
		] {
			if plugin.contexts.iter().any(|c| c == pref) {
				order.push(pref);
			}
		}
		for c in &plugin.contexts {
			if !order.contains(&c.as_str()) {
				order.push(c);
			}
		}
		order.sort_by_key(|c| interactive_context(c) || *c == RETIMER);
		let mut last_err = error::Error::Failed("plugin has no supported context".into());
		for ctx in order {
			match self.create_instance(identifier, Some(ctx)) {
				Ok(inst) => return Ok((ctx.to_string(), inst)),
				Err(e) => last_err = e,
			}
		}
		Err(last_err)
	}

	/// Creates an instance by identifier (describeInContext → createInstance). References
	/// HS: ofxhImageEffectAPI.cpp:200-238 (describeInContext's in-args contain only
	/// kOfxImageEffectPropContext) and ofxhImageEffect.cpp:389-460 (populate: clip/param
	/// instantiation). An empty `context` uses the plugin's first supported context.
	/// Failures return [`crate::error::Error::Failed`]/[`crate::error::Error::NotFound`].
	pub fn create_instance(
		&self,
		identifier: &str,
		context: Option<&str>,
	) -> error::Result<Arc<RefBox<Instance>>> {
		let plugin = self.cache.find(identifier).ok_or(error::Error::NotFound)?;

		let context = match context {
			Some(c) => c.to_string(),
			None => plugin
				.contexts
				.first()
				.cloned()
				.ok_or(error::Error::Failed(
					"plugin has no supported context".into(),
				))?,
		};
		if !plugin.contexts.iter().any(|c| c == &context) {
			return Err(error::Error::OfxAction {
				action: ACTION_DESCRIBE_IN_CONTEXT,
				status: status::ERR_UNSUPPORTED,
			});
		}

		// describeInContext: the context descriptor = a copy of the root
		// descriptor properties + the plugin redefining params/clips in the action.
		let mut ctx_desc = EffectDescriptor::new();
		ctx_desc.props = plugin.descriptor.props.clone();
		let in_args = PropertySet::new();
		in_args.set_one(PROP_CONTEXT, Value::String(cs(&context)));
		let desc_handle = crate::suites::tag::make(
			&ctx_desc.props as *const PropertySet,
			crate::suites::tag::DESCRIPTOR,
		);
		let stat = unsafe {
			plugin.call_action(
				ACTION_DESCRIBE_IN_CONTEXT,
				desc_handle,
				Some(&in_args),
				Some(&in_args),
			)
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			return Err(error::Error::OfxAction {
				action: ACTION_DESCRIBE_IN_CONTEXT,
				status: stat,
			});
		}
		if (interactive_context(&context) || context == RETIMER)
			&& !["Source", "Output"]
				.iter()
				.all(|name| ctx_desc.clips.iter().any(|c| &c.name == name))
		{
			return Err(error::Error::OfxAction {
				action: ACTION_DESCRIBE_IN_CONTEXT,
				status: status::ERR_UNSUPPORTED,
			});
		}

		if context == RETIMER {
			match ctx_desc.param("SourceTime") {
				Some(p) if p.ofx_type != param::TYPE_DOUBLE => {
					return Err(error::Error::OfxAction {
						action: ACTION_DESCRIBE_IN_CONTEXT,
						status: status::ERR_UNSUPPORTED,
					})
				}
				None => ctx_desc.params.push(Box::new(param::ParamDef::new(
					"SourceTime",
					param::TYPE_DOUBLE,
				))),
				_ => {}
			}
			ctx_desc
				.props
				.set_one(crate::descriptor::CLIP_TEMPORAL_ACCESS, Value::Int(1));
		}
		if crate::instance::depth::preferred(&ctx_desc.props).is_none() {
			return Err(error::Error::OfxAction {
				action: ACTION_DESCRIBE_IN_CONTEXT,
				status: status::ERR_UNSUPPORTED,
			});
		}
		// populate (HS: Instance::populate: clip instances + param instances,
		// ofxhImageEffect.cpp:389-460).
		let clips = ctx_desc
			.clips
			.iter()
			.map(|c| Box::new(clip::ClipInstance::from_descriptor(c.as_ref())))
			.collect();
		let params = param::ParamSetInstance {
			params: ctx_desc
				.params
				.iter()
				.map(|d| Box::new(param::ParamInstance::from_def((**d).clone())))
				.collect(),
		};

		let mut lifecycle = crate::instance::LifecycleState::new();
		if matches!(ctx_desc.props.get(SINGLE, 0), Some(Value::Int(1))) {
			lifecycle.single = Some(SingleLease::acquire(identifier)?);
		}
		let instance = Instance {
			props: PropertySet::new(),
			plugin,
			context: context.clone(),
			params,
			clips,
			node_identity: std::sync::atomic::AtomicUsize::new(0),
			destroyed: std::sync::atomic::AtomicBool::new(false),
			sequence_range: std::sync::Mutex::new(None),
			creation_project: current_project_metadata(),
			cuda_sequence: std::sync::Mutex::new(None),
			progress_cb: std::sync::Mutex::new(None),
			cancel: std::sync::atomic::AtomicBool::new(false),
			edit: std::sync::Mutex::new(crate::instance::EditTransaction::new()),
			lifecycle: std::sync::Mutex::new(lifecycle),
			render_lock: std::sync::Mutex::new(()),
			interact: std::sync::Mutex::new(None),
		};
		init_instance_props(&instance.props, &instance, &ctx_desc.props);
		let metadata = CREATION_CLIPS.take().unwrap_or_default();
		for clip in &instance.clips {
			clip.apply_creation_metadata(
				&metadata,
				None,
				0.0,
				instance.creation_project.frame_rate,
			);
		}

		let arc = Arc::new(RefBox {
			refs: std::sync::atomic::AtomicU32::new(1),
			value: instance,
		});

		// createInstance action (HS: ofxhImageEffect.cpp:675-688).
		let _clock = crate::suites::FrameClock::enter(arc.value.creation_project.frame_rate)?;
		let inst_handle = crate::suites::tag::make(
			&arc.value.props as *const PropertySet,
			crate::suites::tag::INSTANCE,
		);
		let stat = unsafe {
			arc.value
				.plugin
				.call_action(ACTION_CREATE_INSTANCE, inst_handle, None, None)
		};
		if stat != status::OK && stat != status::REPLY_DEFAULT {
			// The plugin rejected createInstance — it never claimed this
			// instance; set the destroyed gate so the subsequent drop skips
			// the destroyInstance notification (otherwise the plugin returns
			// BadIndex etc. for an instance it never created).
			arc.value
				.destroyed
				.store(true, std::sync::atomic::Ordering::Relaxed);
			return Err(error::Error::Failed(format!(
				"createInstance failed: {stat}"
			)));
		}

		// Register in the live-instance table (for leak assertions) + the
		// param→instance write-back table.
		self.instances
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.push(Arc::downgrade(&arc));
		for p in &arc.value.params.params {
			let p_addr = &p.props as *const PropertySet as usize;
			crate::suites::param::register_param_owner(p_addr, &arc);
		}

		Ok(arc)
	}

	/// Sends PurgeCaches to every live, non-destroyed instance.
	///
	/// Dispatch is best-effort across the whole set: the first error is returned
	/// only after all remaining instances have been offered the action. No host
	/// registry lock is held while plug-in code runs.
	pub fn purge_caches(&self) -> error::Result<()> {
		let live: Vec<_> = {
			let instances = self.instances.lock().unwrap_or_else(|e| e.into_inner());
			instances
				.iter()
				.filter_map(std::sync::Weak::upgrade)
				.collect()
		};
		let mut first_error = None;
		for instance in live {
			if instance
				.value
				.destroyed
				.load(std::sync::atomic::Ordering::Acquire)
				|| instance
					.value
					.plugin
					.unloaded
					.load(std::sync::atomic::Ordering::Acquire)
			{
				continue;
			}
			if let Err(error) = instance.value.purge_caches() {
				if first_error.is_none() {
					first_error = Some(error);
				}
			}
		}
		match first_error {
			Some(error) => Err(error),
			None => Ok(()),
		}
	}

	/// Shuts down the host (the host side of `quercusplugin_host_shutdown`):
	/// 1. set cancel flags—handles still held by the C side after shutdown must not call
	///    unloaded plugin entry points again (the render entry short-circuits);
	/// 2. send destroyInstance to all live instances without holding the registry lock;
	/// 3. send Unload once per binary, then unload plugins and binaries.
	///
	/// Note: C-side handles hold the Arc, so the host cannot (and should not) force
	/// destruction—instance memory is released with the handle; the destroyed flag
	/// ensures Drop no longer touches plugin entry points.
	pub fn shutdown(&self) {
		let list = {
			let mut instances = self.instances.lock().unwrap_or_else(|e| e.into_inner());
			std::mem::take(&mut *instances)
		};
		for w in list.iter() {
			if let Some(arc) = w.upgrade() {
				arc.value
					.cancel
					.store(true, std::sync::atomic::Ordering::Relaxed);
				if !arc
					.value
					.destroyed
					.load(std::sync::atomic::Ordering::Acquire)
				{
					arc.value.notify_destroy();
				}
			}
		}
		self.cache.unload_all();
	}

	/// Current number of live instances (leak assertion).
	pub fn alive_count(&self) -> usize {
		let mut list = self.instances.lock().unwrap_or_else(|e| e.into_inner());
		let alive = list.iter().filter(|w| w.strong_count() > 0).count();
		list.retain(|w| w.strong_count() > 0);
		alive
	}
}

pub(crate) const RETIMER: &str = "OfxImageEffectContextRetimer";
pub(crate) const TRACKER: &str = "OfxImageEffectContextTracker";
pub(crate) const PAINT: &str = "OfxImageEffectContextPaint";

pub(crate) fn interactive_context(context: &str) -> bool {
	matches!(context, TRACKER | PAINT)
}

/// Builds the host-level property set (called exactly once when the process singleton
/// [`Host::global`] initializes; cf. C++ `OliveHost::OliveHost`,
/// olivehost.cpp:193-207).
///
/// First writes the three identity entries Name/Label/Version, then all capability
/// slots the ofxs support library reads with `throwOnFailure=true`:
/// OfxType=OfxTypeImageEffectHost, OfxPropAPIVersion 1.5, supported
/// contexts/components/pixel depths (phase 1 only
/// `OfxBitDepthFloat` and RGBA/RGB/Alpha), temporal clip access,
/// tile/multi-resolution support, GL render and overlay support, and ofxColour's
/// OCIO mode + native config.
///
/// A missing entry makes the first plugin's load fail outright (once
/// gHostDescriptionHasInit is set, plugins only see a half-initialized description).
/// `props` must be an empty property set and this must run before any plugin is
/// loaded.
fn init_host_props(props: &PropertySet) {
	// Required entries of the ofxCore.h host property set: OfxType=OfxTypeImageEffectHost
	// and OfxPropAPIVersion (int[2], the API version the host implements) — the
	// ofxs support library's loadAction reads them with throwOnFailure=true;
	// missing ones map to kOfxStatErrMissingHostFeature and fail plugin load
	// outright.
	props.set_one("OfxPropType", Value::String(cs("OfxTypeImageEffectHost")));
	props.define("OfxPropAPIVersion", vec![Value::Int(1), Value::Int(5)]);
	props.set_one("OfxPropName", Value::String(cs("Quercus Video Editor")));
	props.set_one("OfxPropLabel", Value::String(cs("Quercus Video Editor")));
	props.set_one(
		"OfxPropVersionLabel",
		Value::String(cs(env!("CARGO_PKG_VERSION"))),
	);
	props.define(
		"OfxPropVersion",
		vec![Value::Int(0), Value::Int(0), Value::Int(0)],
	);
	props.define(
		crate::instance::depth::SUPPORTED,
		crate::instance::depth::DEPTHS
			.iter()
			.map(|d| Value::String(cs(d.to_ofx())))
			.collect(),
	);
	props.define(
		"OfxImageEffectPropSupportedComponents",
		vec![
			Value::String(cs("OfxImageComponentRGBA")),
			Value::String(cs("OfxImageComponentRGB")),
			Value::String(cs("OfxImageComponentAlpha")),
		],
	);
	// All host capability bits the ofxs support library's fetchHostDescription
	// reads with throwOnFailure=true (IsBackground missing any one of them
	// breaks the read chain — gHostDescriptionHasInit is already set, later
	// plugins see a half-initialized description, temporalClipAccess is 0 →
	// temporal plugins all refuse to load).
	props.set_one("OfxImageEffectHostPropIsBackground", Value::Int(0));
	props.set_one("OfxParamHostPropSupportsStringAnimation", Value::Int(0));
	props.set_one("OfxParamHostPropSupportsChoiceAnimation", Value::Int(0));
	props.set_one("OfxParamHostPropSupportsStrChoice", Value::Int(1));
	props.set_one("OfxParamHostPropSupportsStrChoiceAnimation", Value::Int(0));
	props.set_one("OfxParamHostPropSupportsBooleanAnimation", Value::Int(0));
	props.set_one("OfxParamHostPropSupportsCustomAnimation", Value::Int(0));
	// Host support for custom interacts (viewer overlays).
	props.set_one("OfxParamHostPropSupportsCustomInteract", Value::Int(1));
	// Input frames are cached by time and GetFramesNeeded is honoured (#32).
	props.set_one("OfxImageEffectPropTemporalClipAccess", Value::Int(1));
	props.set_one("OfxImageEffectPropSupportsMultiResolution", Value::Int(1));
	props.set_one("OfxImageEffectPropSupportsTiles", Value::Int(1));
	props.set_one("OfxImageEffectPropSupportsMultipleClipPARs", Value::Int(1));
	for key in [
		crate::instance::depth::MULTIPLE,
		crate::instance::depth::LEGACY,
	] {
		props.set_one(key, Value::Int(1));
	}
	props.set_one("OfxImageEffectPropSetableFrameRate", Value::Int(0));
	props.set_one("OfxImageEffectPropSetableFielding", Value::Int(0));
	// The remaining fetchHostDescription reads (some ofxs versions read them
	// with throwOnFailure=true; the first plugin's load blows up if one is
	// missing): sequential render status 0=not forced by the host; Draft
	// render quality support (playback downshift); no parameter-count cap; no
	// parametric curve animation; no OS window handle on macOS; native
	// coordinate origin defaults to BottomLeft per the OFX spec.
	props.set_one(PROP_SEQUENTIAL, Value::Int(2));
	props.set_one("OfxImageEffectPropRenderQualityDraft", Value::Int(1));
	props.set_one("OfxParamHostPropMaxParameters", Value::Int(-1));
	// No cap on parameter pages; page row/column 0,0 = automatic layout
	// (these two are also read with throwOnFailure=true).
	props.set_one("OfxParamHostPropMaxPages", Value::Int(-1));
	props.define(
		"OfxParamHostPropPageRowColumnCount",
		vec![Value::Int(0), Value::Int(0)],
	);
	props.set_one("OfxParamHostPropSupportsParametricAnimation", Value::Int(0));
	props.set_one("OfxPropHostOSHandle", Value::Pointer(ptr::null_mut()));
	props.set_one(
		"OfxImageEffectHostPropNativeOrigin",
		Value::String(cs("kOfxImageEffectHostPropNativeOriginBottomLeft")),
	);
	// Sequential render: the plugin may choose freely (0 = not forced by the host).
	props.set_one("OfxImageEffectPropSequentialRenderStatus", Value::Int(0));
	props.set_one(PROP_CPU_RENDER_SUPPORTED, ofx_enum_bool(true));
	write_cuda_capability_props(props, detect_cuda_capabilities());
	// GL capability declaration (M11 §4; ofxGPURender.h "OpenGL House Keeping":
	// the host sets "true" in the descriptor).
	props.set_one(PROP_GL_RENDER_SUPPORTED, Value::String(cs("true")));
	props.set_one(
		crate::opencl::SUPPORT,
		Value::String(cs(if crate::opencl::runtime().is_some() {
			"true"
		} else {
			"false"
		})),
	);
	// overlay capability declaration (ofxImageEffect.h:801): the host allows
	// plugins to draw overlays on the output image (prerequisite for interact draw).
	props.set_one(PROP_SUPPORTS_OVERLAYS, Value::Int(1));
	publish_contexts(props);
	// ofxColour capability declaration (M11 §4): OCIO mode + native config list.
	props.set_one(PROP_COLOUR_STYLE, Value::String(cs(COLOUR_STYLE_OCIO)));
	props.define(
		PROP_COLOUR_AVAILABLE_CONFIGS,
		vec![Value::String(cs(NATIVE_CONFIG_ID))],
	);
}

fn publish_contexts(props: &PropertySet) {
	let mut names = vec![
		"OfxImageEffectContextFilter",
		"OfxImageEffectContextGenerator",
		"OfxImageEffectContextTransition",
		"OfxImageEffectContextGeneral",
	];
	if matches!(props.get(PROP_SUPPORTS_OVERLAYS, 0), Some(Value::Int(1))) {
		if matches!(
			props.get("OfxImageEffectPropTemporalClipAccess", 0),
			Some(Value::Int(1))
		) && matches!(props.get(PROP_SEQUENTIAL, 0), Some(Value::Int(1 | 2)))
		{
			names.push(TRACKER);
		}
		names.push(PAINT);
	}
	if matches!(
		props.get(crate::descriptor::CLIP_TEMPORAL_ACCESS, 0),
		Some(Value::Int(1))
	) {
		names.push(RETIMER);
	}
	props.define(
		"OfxImageEffectPropSupportedContexts",
		names.into_iter().map(|n| Value::String(cs(n))).collect(),
	);
}

/// Writes the instance-level property table (HS: the phase 1 subset of
/// effectInstanceStuff, ofxhImageEffect.cpp:313-330); called before createInstance.
///
/// `props` is the new instance's property set; `instance` supplies the context name
/// (OfxPropContext) and the plugin handle (OfxImageEffectPropPluginHandle). Project
/// size/offset/extent come from the current project snapshot (legacy defaults
/// are 1920×1080, PAR 1.0, frame rate 24, duration 1.0). Render jobs overwrite
/// them again with their own project metadata. Colour management is fixed to
/// OCIO mode + the native config.
fn init_instance_props(props: &PropertySet, instance: &Instance, descriptor: &PropertySet) {
	props.set_one(PROP_TYPE, Value::String(cs("OfxTypeImageEffectInstance")));
	use crate::instance::depth::{LEGACY, MULTIPLE, SUPPORTED};
	props.define(
		SUPPORTED,
		(0..descriptor.dimension(SUPPORTED))
			.filter_map(|i| descriptor.get(SUPPORTED, i))
			.collect(),
	);
	for name in [
		MULTIPLE,
		LEGACY,
		crate::descriptor::CLIP_TEMPORAL_ACCESS,
		PROP_CPU_RENDER_SUPPORTED,
		crate::opencl::SUPPORT,
		PROP_CUDA_RENDER_SUPPORTED,
		PROP_CUDA_STREAM_SUPPORTED,
	] {
		if let Some(value) = descriptor.get(name, 0) {
			props.set_one(name, value);
		}
	}
	props.set_one(PROP_CONTEXT, Value::String(cs(&instance.context)));
	props.set_one(
		PROP_PLUGIN_HANDLE,
		Value::Pointer(instance.plugin.ofx_plugin),
	);
	props.set_one(
		PROP_SEQUENTIAL,
		descriptor.get(PROP_SEQUENTIAL, 0).unwrap_or(Value::Int(0)),
	);
	props.set_one(
		PROP_SUPPORTS_TILES,
		descriptor
			.get(PROP_SUPPORTS_TILES, 0)
			.unwrap_or(Value::Int(1)),
	);
	// ofxColour instance-time negotiation result (M11 §4; ofxColour.h: the host
	// must set style/config/OCIOConfig on the instance).
	props.set_one(PROP_COLOUR_STYLE, Value::String(cs(COLOUR_STYLE_OCIO)));
	props.set_one(PROP_COLOUR_CONFIG, Value::String(cs(NATIVE_CONFIG_ID)));
	props.set_one(PROP_OCIO_CONFIG, Value::String(cs(OCIO_CONFIG_URI)));
	instance.set_project_metadata(instance.creation_project);
}

static PROJECT_METADATA: OnceLock<Mutex<quercus_render::eval::ProjectMetadata>> = OnceLock::new();

fn project_metadata_slot() -> &'static Mutex<quercus_render::eval::ProjectMetadata> {
	PROJECT_METADATA.get_or_init(|| Mutex::new(quercus_render::eval::ProjectMetadata::default()))
}

/// Sets the metadata used for instances created outside a render job (for
/// example inspector instances). Render jobs carry their own snapshot and do
/// not rely on this process-global fallback.
pub fn set_project_metadata(metadata: quercus_render::eval::ProjectMetadata) {
	*project_metadata_slot()
		.lock()
		.unwrap_or_else(|e| e.into_inner()) = metadata.sanitized();
}

thread_local! {
 static CREATION_CLIPS:std::cell::Cell<Option<quercus_render::eval::ClipMetadata>>=const{std::cell::Cell::new(None)};
 static CREATION_PROJECT:std::cell::Cell<Option<quercus_render::eval::ProjectMetadata>>=const{std::cell::Cell::new(None)};
}
/// Supply source metadata for the next instance on this thread only.
pub fn with_clip_metadata<T>(
	metadata: quercus_render::eval::ClipMetadata,
	create: impl FnOnce() -> T,
) -> T {
	struct Restore(Option<quercus_render::eval::ClipMetadata>);
	impl Drop for Restore {
		fn drop(&mut self) {
			CREATION_CLIPS.set(self.0.take());
		}
	}
	let _restore = Restore(CREATION_CLIPS.replace(Some(metadata)));
	create()
}

/// Scope lazy instance creation to a worker job without replacing inspector defaults.
pub fn with_project_metadata<T>(
	project: quercus_render::eval::ProjectMetadata,
	create: impl FnOnce() -> T,
) -> T {
	struct Restore(Option<quercus_render::eval::ProjectMetadata>);
	impl Drop for Restore {
		fn drop(&mut self) {
			CREATION_PROJECT.set(self.0);
		}
	}
	let _restore = Restore(CREATION_PROJECT.replace(Some(project.sanitized())));
	create()
}

/// Returns the metadata used for the next non-render instance creation.
pub fn current_project_metadata() -> quercus_render::eval::ProjectMetadata {
	if let Some(project) = CREATION_PROJECT.get() {
		return project;
	}
	*project_metadata_slot()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests;
