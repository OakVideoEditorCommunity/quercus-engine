//! Safe Rust SDK over the quercus-engine C ABI.
//!
//! The engine ships as an rlib by default, with an optional cdylib linkage.
//! Both modes use the same exported `extern "C"` symbols — the same surface
//! a C consumer sees — wrapped in idiomatic Rust types and error handling.

#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]
//!
#![doc = include_str!("../README.md")]

pub mod audio;
pub mod audio_analysis;
pub mod codec;
pub mod color;
pub mod composition;
pub mod core;
pub mod edit;
pub mod editor;
pub mod effect;
pub mod mediaio;
pub mod node;
pub mod ofx;
pub mod otio;
pub mod plugin;
pub mod preview;
pub mod preview_audio;
pub mod preview_video;
pub mod render;
pub mod state;
pub mod storage;
pub mod task;
pub mod thumbnail;
pub mod timeline;
pub mod types;
pub mod utils;
pub mod vecs;
pub mod worker;

#[cfg(feature = "engine-rlib")]
#[used]
static QUERCUS_ENGINE_RLIB: fn() = quercus_engine::force_link;

#[cfg(all(feature = "engine-rlib", feature = "engine-cdylib"))]
compile_error!("engine-rlib and engine-cdylib are mutually exclusive");

#[cfg(test)]
mod test_support;
pub use quercus_captions as captions;
