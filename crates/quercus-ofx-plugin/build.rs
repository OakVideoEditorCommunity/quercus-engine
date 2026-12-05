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

//! Build script: compiles the C shims under `cbits/`. For the rationale see
//! the README's dependency register (the "C variadic" entry): stable Rust
//! cannot define C-variadic functions, so the entry points stay in C. The
//! `cc` crate takes part in the build only and does not enter the artifacts.

fn main() {
	println!("cargo:rerun-if-changed=cbits/ofx_message_shim.c");
	cc::Build::new()
		.file("cbits/ofx_message_shim.c")
		.warnings(true)
		.compile("ofx_message_shim");
	println!("cargo:rerun-if-changed=cbits/ofx_param_shim.c");
	cc::Build::new()
		.file("cbits/ofx_param_shim.c")
		.warnings(true)
		.compile("ofx_param_shim");
	// Minimal test plugin (M11 §2.4): shared library (dlopen target); at run
	// time common::test_plugin_dir assembles it into a bundle directory.
	// cc's compile() only produces static libs, so call the system compiler
	// directly to get a dylib/so.
	println!("cargo:rerun-if-changed=cbits/quercus_test_plugin.c");
	build_test_plugin();
}

/// Compile the minimal test plugin into a shared library
/// (`$OUT_DIR/quercus_test_plugin.{dylib,so}`).
fn build_test_plugin() {
	use std::process::Command;
	let out = std::env::var("OUT_DIR").expect("OUT_DIR");
	if cfg!(target_os = "windows") {
		// MSVC DLL. `cl` is only on PATH inside a Visual Studio developer
		// prompt; CI without it still builds the workspace, and the GPU
		// tests skip because the bundle is absent.
		let cl = std::env::var("CL").unwrap_or_else(|_| "cl".into());
		let dll = format!("{out}/quercus_test_plugin.dll");
		let out_arg = format!("/OUT:{dll}");
		let status = Command::new(&cl)
			.args([
				"/nologo",
				"/LD",
				"/Iofx",
				"cbits/quercus_test_plugin.c",
				"/link",
			])
			.arg(out_arg)
			.args(["opengl32.lib", "user32.lib", "gdi32.lib"])
			.status();
		match status {
			Ok(s) if s.success() => {}
			_ => println!(
				"cargo:warning=test plugin DLL not built (run from a VS developer prompt to enable GPU tests)"
			),
		}
		return;
	}
	let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
	let (link_flag, ext) = if cfg!(target_os = "macos") {
		("-dynamiclib", "dylib")
	} else {
		("-shared", "so")
	};
	let mut args = vec![
		"-fPIC".to_string(),
		"-Iofx".to_string(),
		"cbits/quercus_test_plugin.c".to_string(),
		link_flag.to_string(),
		"-o".to_string(),
		format!("{out}/quercus_test_plugin.{ext}"),
	];
	// GL end-to-end test: the plugin's GL variant really draws on macOS
	// (glClear), so it needs OpenGL.framework.
	if cfg!(target_os = "macos") {
		args.push("-framework".into());
		args.push("OpenGL".into());
	} else if cfg!(target_os = "linux") {
		// The test plugin's GL variant calls glClear; link libGL so the
		// shared object resolves those symbols when dlopen'd.
		args.push("-lGL".into());
		args.push("-ldl".into());
	}
	let status = Command::new(&cc)
		.args(&args)
		.status()
		.expect("failed to build test plugin");
	assert!(status.success(), "test plugin build failed");
}
