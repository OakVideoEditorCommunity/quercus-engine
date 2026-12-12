use std::ffi::{c_int, c_void};
use std::ptr;
use std::sync::{Arc, OnceLock};

use crate::error::{Error, Result};

use super::{CudaApi, CudaCapabilities};

/// Process-wide CUDA primary context and its dynamically loaded Driver API.
///
/// The primary context may move between threads, but every operation is
/// bracketed by `CudaActionContext`, which restores the calling thread's
/// previous context on drop.
struct CudaRuntime {
	api: CudaApi,
	device: c_int,
	context: *mut c_void,
	capabilities: CudaCapabilities,
}

unsafe impl Send for CudaRuntime {}
unsafe impl Sync for CudaRuntime {}

impl CudaRuntime {
	fn load() -> Option<Arc<Self>> {
		let api = CudaApi::load()?;
		let capabilities = api.probe();
		if !capabilities.render {
			return None;
		}
		let device = 0;
		let mut context = ptr::null_mut();
		if unsafe { (api.device_primary_ctx_retain)(&mut context, device) } != 0 {
			return None;
		}
		Some(Arc::new(Self {
			api,
			device,
			context,
			capabilities,
		}))
	}

	fn synchronize(self: &Arc<Self>, stream: Option<*mut c_void>) -> Result<()> {
		let _guard = CudaActionContext::from_runtime(self)?;
		unsafe {
			let status = if let Some(stream) = stream {
				let synchronize = self.api.stream_synchronize.ok_or_else(|| {
					Error::Failed("CUDA stream synchronization is unavailable".into())
				})?;
				synchronize(stream)
			} else {
				(self.api.ctx_synchronize)()
			};
			if status != 0 {
				return Err(Error::Failed(format!(
					"CUDA synchronization failed: {status}"
				)));
			}
		}
		Ok(())
	}
}

impl Drop for CudaRuntime {
	fn drop(&mut self) {
		unsafe {
			(self.api.device_primary_ctx_release)(self.device);
		}
	}
}

fn shared_runtime() -> Option<Arc<CudaRuntime>> {
	static RUNTIME: OnceLock<Option<Arc<CudaRuntime>>> = OnceLock::new();
	RUNTIME.get_or_init(CudaRuntime::load).clone()
}

/// Keeps the shared primary context current for one OFX action on this thread.
pub(crate) struct CudaActionContext {
	runtime: Option<Arc<CudaRuntime>>,
	previous: *mut c_void,
	#[cfg(test)]
	test_factory: Option<CudaTestFactory>,
}

impl CudaActionContext {
	/// Activates the host context for a CUDA render action.
	pub(crate) fn new() -> Result<Self> {
		let runtime = shared_runtime()
			.ok_or_else(|| Error::Failed("CUDA rendering is unavailable on this host".into()))?;
		Self::from_runtime(&runtime)
	}

	fn from_runtime(runtime: &Arc<CudaRuntime>) -> Result<Self> {
		unsafe {
			let mut previous = ptr::null_mut();
			if (runtime.api.ctx_get_current)(&mut previous) != 0 {
				return Err(Error::Failed(
					"failed to query the current CUDA context".into(),
				));
			}
			if (runtime.api.ctx_set_current)(runtime.context) != 0 {
				return Err(Error::Failed("failed to activate the CUDA context".into()));
			}
			Ok(Self {
				runtime: Some(runtime.clone()),
				previous,
				#[cfg(test)]
				test_factory: None,
			})
		}
	}

	/// Allows CPU-only tests to exercise the action path without a driver.
	pub(crate) fn optional() -> Result<Option<Self>> {
		#[cfg(test)]
		if let Some(factory) = test_factory() {
			(factory.activate)()?;
			return Ok(Some(Self {
				runtime: None,
				previous: ptr::null_mut(),
				test_factory: Some(factory),
			}));
		}
		if shared_runtime().is_none() {
			return Ok(None);
		}
		Self::new().map(Some)
	}

	pub(crate) fn synchronize(&self, stream: Option<*mut c_void>) -> Result<()> {
		if let Some(runtime) = &self.runtime {
			return runtime.synchronize(stream);
		}
		#[cfg(test)]
		if let Some(factory) = self.test_factory {
			return (factory.synchronize)(stream);
		}
		Ok(())
	}
}

impl Drop for CudaActionContext {
	fn drop(&mut self) {
		if let Some(runtime) = &self.runtime {
			unsafe {
				(runtime.api.ctx_set_current)(self.previous);
			}
		}
	}
}

pub(super) fn detect() -> CudaCapabilities {
	shared_runtime().map_or_else(CudaCapabilities::default, |runtime| runtime.capabilities)
}

/// Host-owned CUDA stream passed to a plug-in as `kOfxImageEffectPropCudaStream`.
pub(crate) struct CudaStream {
	runtime: Option<Arc<CudaRuntime>>,
	raw: *mut c_void,
}

unsafe impl Send for CudaStream {}
unsafe impl Sync for CudaStream {}

impl CudaStream {
	/// Creates a stream only when the shared runtime negotiated stream support.
	pub(crate) fn new() -> Result<Option<Arc<Self>>> {
		#[cfg(test)]
		if let Some(factory) = test_factory() {
			return (factory.stream_create)()
				.map(|raw| raw.map(|raw| Arc::new(Self { runtime: None, raw })));
		}
		let Some(runtime) = shared_runtime() else {
			return Ok(None);
		};
		if !runtime.capabilities.stream {
			return Ok(None);
		}
		let _guard = CudaActionContext::from_runtime(&runtime)?;
		let create = runtime
			.api
			.stream_create
			.ok_or_else(|| Error::Failed("CUDA stream creation is unavailable".into()))?;
		let mut raw = ptr::null_mut();
		if unsafe { create(&mut raw, 0) } != 0 {
			return Err(Error::Failed("CUDA stream creation failed".into()));
		}
		drop(_guard);
		Ok(Some(Arc::new(Self {
			runtime: Some(runtime),
			raw,
		})))
	}

	pub(crate) fn raw(&self) -> *mut c_void {
		self.raw
	}
}

impl Drop for CudaStream {
	fn drop(&mut self) {
		let Some(runtime) = &self.runtime else {
			return;
		};
		let _ = runtime.synchronize(Some(self.raw));
		if let Ok(_guard) = CudaActionContext::from_runtime(runtime) {
			if let Some(destroy) = runtime.api.stream_destroy {
				unsafe {
					destroy(self.raw);
				}
			}
		}
	}
}

/// Device-memory operations needed by the OFX CUDA image backing.
pub(crate) trait CudaMemory: Send + Sync {
	fn device_ptr(&self) -> u64;
	fn synchronize(&self, stream: Option<*mut c_void>) -> Result<()>;
	fn download(&self, stream: Option<*mut c_void>) -> Result<Vec<u8>>;
}

/// RAII owner of one CUDA device allocation.
pub(crate) struct CudaBuffer {
	runtime: Arc<CudaRuntime>,
	ptr: u64,
	size: usize,
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) struct CudaTestFactory {
	pub capabilities: CudaCapabilities,
	pub activate: fn() -> Result<()>,
	pub from_bytes: fn(&[u8]) -> Arc<dyn CudaMemory>,
	pub zeroed: fn(usize, Option<*mut c_void>) -> Arc<dyn CudaMemory>,
	pub synchronize: fn(Option<*mut c_void>) -> Result<()>,
	pub stream_create: fn() -> Result<Option<*mut c_void>>,
}

#[cfg(test)]
thread_local! {
	static TEST_FACTORY: std::cell::RefCell<Option<CudaTestFactory>> =
		const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct CudaTestFactoryGuard {
	previous: Option<CudaTestFactory>,
}

#[cfg(test)]
impl CudaTestFactoryGuard {
	pub(crate) fn new(factory: CudaTestFactory) -> Self {
		let previous = TEST_FACTORY.with(|current| current.replace(Some(factory)));
		Self { previous }
	}
}

#[cfg(test)]
impl Drop for CudaTestFactoryGuard {
	fn drop(&mut self) {
		TEST_FACTORY.with(|current| {
			current.replace(self.previous);
		});
	}
}

#[cfg(test)]
pub(crate) fn test_factory() -> Option<CudaTestFactory> {
	TEST_FACTORY.with(|current| *current.borrow())
}

#[cfg(test)]
pub(super) fn test_capabilities() -> Option<CudaCapabilities> {
	test_factory().map(|factory| factory.capabilities)
}

unsafe impl Send for CudaBuffer {}
unsafe impl Sync for CudaBuffer {}

impl CudaBuffer {
	/// Allocates and zeroes device memory without staging through a CPU buffer.
	pub(crate) fn zeroed(size: usize, stream: Option<*mut c_void>) -> Result<Arc<dyn CudaMemory>> {
		#[cfg(test)]
		if let Some(factory) = test_factory() {
			return Ok((factory.zeroed)(size, stream));
		}
		let runtime = shared_runtime()
			.ok_or_else(|| Error::Failed("CUDA rendering is unavailable on this host".into()))?;
		let _guard = CudaActionContext::from_runtime(&runtime)?;
		let mut ptr = 0_u64;
		let allocation_size = size
			.checked_add(3)
			.ok_or_else(|| Error::Failed("CUDA allocation size overflow".into()))?;
		let status = unsafe { (runtime.api.mem_alloc)(&mut ptr, allocation_size) };
		if status != 0 {
			return Err(Error::NoMem);
		}
		// Streamed output initialization is ordered before the plug-in's work on
		// that same stream. Only the no-stream path needs an explicit wait here.
		let raw_stream = stream.unwrap_or(ptr::null_mut());
		let cleared =
			unsafe { (runtime.api.mem_set_d32_async)(ptr, 0, allocation_size / 4, raw_stream) };
		if cleared == 0 && stream.is_none() {
			match runtime.synchronize(stream) {
				Ok(()) => {}
				Err(err) => {
					unsafe {
						(runtime.api.mem_free)(ptr);
					}
					return Err(err);
				}
			}
		}
		if cleared != 0 {
			unsafe {
				(runtime.api.mem_free)(ptr);
			}
			return Err(Error::Failed(format!(
				"CUDA device-memory initialization failed: {cleared}"
			)));
		}
		drop(_guard);
		Ok(Arc::new(Self { runtime, ptr, size }))
	}

	/// Allocates device memory and initializes it from a complete OFX image
	/// buffer, including any row padding.
	pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Arc<dyn CudaMemory>> {
		#[cfg(test)]
		if let Some(factory) = test_factory() {
			return Ok((factory.from_bytes)(bytes));
		}
		let runtime = shared_runtime()
			.ok_or_else(|| Error::Failed("CUDA rendering is unavailable on this host".into()))?;
		let _guard = CudaActionContext::from_runtime(&runtime)?;
		let mut ptr = 0_u64;
		let status = unsafe { (runtime.api.mem_alloc)(&mut ptr, bytes.len()) };
		if status != 0 {
			return Err(Error::NoMem);
		}
		let copied =
			unsafe { (runtime.api.memcpy_htod)(ptr, bytes.as_ptr() as *const c_void, bytes.len()) };
		if copied != 0 {
			unsafe {
				(runtime.api.mem_free)(ptr);
			}
			return Err(Error::Failed(format!(
				"CUDA host-to-device copy failed: {copied}"
			)));
		}
		drop(_guard);
		Ok(Arc::new(Self {
			runtime,
			ptr,
			size: bytes.len(),
		}))
	}
}

impl CudaMemory for CudaBuffer {
	fn device_ptr(&self) -> u64 {
		self.ptr
	}

	fn synchronize(&self, stream: Option<*mut c_void>) -> Result<()> {
		self.runtime.synchronize(stream)
	}

	fn download(&self, _stream: Option<*mut c_void>) -> Result<Vec<u8>> {
		let _guard = CudaActionContext::from_runtime(&self.runtime)?;
		let mut bytes = vec![0_u8; self.size];
		let status = unsafe {
			(self.runtime.api.memcpy_dtoh)(bytes.as_mut_ptr() as *mut c_void, self.ptr, self.size)
		};
		if status != 0 {
			return Err(Error::Failed(format!(
				"CUDA device-to-host copy failed: {status}"
			)));
		}
		Ok(bytes)
	}
}

impl Drop for CudaBuffer {
	fn drop(&mut self) {
		if let Ok(_guard) = CudaActionContext::from_runtime(&self.runtime) {
			unsafe {
				(self.runtime.api.mem_free)(self.ptr);
			}
		}
	}
}
