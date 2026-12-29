#![cfg(any(feature = "engine-rlib", feature = "engine-cdylib"))]

// Final shutdown is irreversible. Keep this in a dedicated test process.
use quercus_engine_rs::render::{GpuBackend, gpu_init, gpu_kind, gpu_shutdown};

#[test]
fn retire_gpu_only_at_process_exit() {
	let available = gpu_init(GpuBackend::Auto);
	assert_eq!(gpu_kind().is_some(), available);
	assert!(gpu_shutdown());
	assert!(gpu_kind().is_none());
	assert!(!gpu_init(GpuBackend::Auto));
	assert!(gpu_shutdown());
}
