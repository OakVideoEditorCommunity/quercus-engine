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

//! M3: the single OpenFX host process (`quercus-worker --ofx-host`).
//!
//! These tests spawn the real worker binary in host mode against the
//! crate's bundled test plugin and assert the milestone's acceptance
//! points: a plugin job renders and its progress events reach the app
//! callback, a crashed host is respawned and the in-flight job is
//! re-posted, and three consecutive crashes exhaust the budget (the
//! evaluator's purple fallback is asserted by the eval unit test).

use quercus_render::procpool;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use quercus_core::texture::Texture;
use quercus_core::{PixelFormat, Rational};
use quercus_render::eval::{JobSpec, generate_frame};
use quercus_render::ofxhost::{OfxHost, OfxHostConfig};

/// The plugin runtime and the progress callback are process-wide.
static LOCK: Mutex<()> = Mutex::new(());

/// Assemble the bundled test plugin into an OFX bundle and return the
/// directory that contains it (`OFX_PLUGIN_PATH`). `None` when the test
/// plugin was not built (release builds).
fn bundle_parent(tag: &str) -> Option<PathBuf> {
	let lib = quercus_ofx_plugin::bundled_test_plugin()?;
	let root = env::temp_dir().join(format!("quercus-ofx-host-{tag}-{}", process::id()));
	let bundle = root.join("QuercusTest.ofx.bundle");
	let platform = if cfg!(target_os = "macos") {
		"MacOS"
	} else if cfg!(target_os = "windows") {
		"Win64"
	} else if cfg!(target_arch = "aarch64") {
		"Linux-aarch64"
	} else {
		"Linux-x86-64"
	};
	let dest = bundle.join("Contents").join(platform);
	fs::create_dir_all(&dest).ok()?;
	let name = lib.file_name()?;
	fs::copy(&lib, dest.join(name)).ok()?;
	Some(root)
}

/// The worker executable: `QUERCUS_WORKER_BIN`, else the workspace target dir.
/// Tests skip when it is not built (e.g. `cargo test -p quercus-engine` alone).
fn worker_binary() -> Option<PathBuf> {
	if let Some(path) = env::var_os("QUERCUS_WORKER_BIN") {
		let path = PathBuf::from(path);
		return path.is_file().then_some(path);
	}
	let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
	["debug/quercus-worker", "release/quercus-worker"]
		.into_iter()
		.map(|relative| target.join(relative))
		.find(|path| path.is_file())
}

/// Builds an OFX host client that spawns the worker binary in host mode.
///
/// `bin` is the worker executable, `plugin_dir` the directory exported to the
/// host as `OFX_PLUGIN_PATH`, `args` extra host arguments (the crash hooks these
/// tests rely on) and `max_failures` the consecutive-crash budget after which
/// the client is permanently dead (a successful job resets it). Panics if the
/// host client cannot be constructed — tests treat that as a setup failure.
fn host(bin: PathBuf, plugin_dir: &Path, args: Vec<String>, max_failures: u32) -> Arc<OfxHost> {
	OfxHost::new(OfxHostConfig {
		host_bin: Some(bin),
		max_failures,
		host_args: args,
		env: vec![(
			"OFX_PLUGIN_PATH".to_string(),
			plugin_dir.to_string_lossy().into_owned(),
		)],
		..Default::default()
	})
	.expect("host client")
}

/// Builds a `w`×`h` test source texture filled with the constant RGBA color
/// (0.1, 0.2, 0.3, 1.0).
///
/// `w`/`h` are the frame dimensions in pixels and must be positive (the job
/// generator panics otherwise), matching the job spec the host receives. The
/// frame is generated in `PixelFormat::F32` and wrapped into a `Texture` so it
/// can be handed to a plugin job; any generation failure panics, as this is
/// test-only setup.
fn source_texture(w: i32, h: i32) -> Texture {
	let mut frame = generate_frame(Rational::new(0, 1), (w, h), PixelFormat::F32).unwrap();
	for px in frame.data.chunks_exact_mut(16) {
		for (c, v) in px.chunks_exact_mut(4).zip([0.1f32, 0.2, 0.3, 1.0]) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}
	Texture::wrap_frame(frame)
}

/// The bundled test plugin's filter (`org.quercus.test-plugin`) paints a
/// constant 0.5 grey with alpha 1.
fn plugin_spec(src: &Texture) -> JobSpec {
	JobSpec::Plugin {
		instance: 0,
		type_id: "org.quercus.test-plugin".to_string(),
		time: 0.0,
		effect_input_id: Some("Source".to_string()),
		inputs: vec![("Source".to_string(), src.clone())],
		values: Vec::new(),
		animations: Vec::new(),
	}
}

fn animation_track() -> quercus_node::keyframe::KeyframeTrack {
	use quercus_node::keyframe::{ExtrapolationMode, Interpolation, Keyframe, TrackBehavior};
	let mut track = quercus_node::keyframe::KeyframeTrack::default();
	track.behavior = TrackBehavior {
		pre: ExtrapolationMode::Relative,
		post: ExtrapolationMode::PingPong,
	};
	track.set_key(Keyframe {
		time: Rational::new(0, 1),
		value: quercus_node::value::NodeValue::Float(0.0),
		interpolation: Interpolation::Linear,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	track.set_key(Keyframe {
		time: Rational::new(1, 1),
		value: quercus_node::value::NodeValue::Float(1.0),
		interpolation: Interpolation::Linear,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	track
}

fn animated_spec(
	src: &Texture,
	instance: u64,
	time: f64,
	track: &quercus_node::keyframe::KeyframeTrack,
) -> JobSpec {
	let value = track
		.value_at(Rational::from_double(time))
		.expect("animated value");
	JobSpec::Plugin {
		instance,
		type_id: "org.quercus.test-plugin".to_string(),
		time,
		effect_input_id: Some("Source".to_string()),
		inputs: vec![("Source".to_string(), src.clone())],
		values: vec![("animatedGain".to_string(), value)],
		animations: vec![("animatedGain".to_string(), track.clone())],
	}
}

fn main_process_render(
	dir: &Path,
	src: &Texture,
	time: f64,
	track: &quercus_node::keyframe::KeyframeTrack,
) -> [f32; 4] {
	let host = quercus_ofx_plugin::host::Host::global();
	host.cache.scan_path(dir).expect("scan test plugin");
	let instance = host
		.create_instance("org.quercus.test-plugin", None)
		.expect("main-process plugin instance");
	let instance_id = quercus_ofx_plugin::node_factory::register_instance(instance.clone());
	let (width, height) = src.size();
	let dst = generate_frame(
		Rational::from_double(time),
		(width, height),
		PixelFormat::F32,
	)
	.expect("destination frame");
	let value = track
		.value_at(Rational::from_double(time))
		.expect("animated value")
		.to_double();
	let job = quercus_ofx_plugin::render_driver::RenderJob {
		time,
		dst: Texture::wrap_frame(dst),
		src: Some(src.clone()),
		effect_input_id: Some("Source".into()),
		inputs: Vec::new(),
		values: vec![(
			"animatedGain".to_string(),
			quercus_ofx_plugin::node::Value::float(value),
		)],
		animations: vec![("animatedGain".to_string(), track.clone())],
		..Default::default()
	};
	let (out, _) = quercus_ofx_plugin::render_driver::render_frame(&instance.value, &job)
		.expect("main-process render");
	quercus_ofx_plugin::node_factory::unregister_instance(instance_id);
	let frame = out.to_frame().expect("main-process frame");
	first_pixel(&frame)
}

fn first_pixel(frame: &quercus_core::texture::Frame) -> [f32; 4] {
	let mut out = [0f32; 4];
	for (i, value) in out.iter_mut().enumerate() {
		*value = f32::from_le_bytes(frame.data[i * 4..i * 4 + 4].try_into().unwrap());
	}
	out
}

#[test]
fn host_renders_plugin_job_and_forwards_progress() {
	let Some(bin) = worker_binary() else {
		eprintln!("SKIP: build quercus-worker to run the OFX host process tests");
		return;
	};
	let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let dir =
		bundle_parent("render").expect("the bundled test plugin must exist (build.rs compiles it)");
	let events: Arc<Mutex<Vec<(String, String, f64)>>> = Arc::new(Mutex::new(Vec::new()));
	let sink = events.clone();
	procpool::set_plugin_progress_cb(Some(Arc::new(move |label, message, fraction| {
		sink.lock()
			.unwrap_or_else(|e| e.into_inner())
			.push((label, message, fraction));
	})));

	let client = host(bin.clone(), &dir, Vec::new(), 3);
	let src = source_texture(16, 16);
	let out = client
		.submit(&plugin_spec(&src), &src)
		.expect("the host renders the plugin job");
	assert_eq!((out.width, out.height), (16, 16));
	assert_eq!(out.format, PixelFormat::F32);
	let px = first_pixel(&out);
	assert!(
		(px[0] - 0.5).abs() < 1e-3 && (px[3] - 1.0).abs() < 1e-6,
		"the test plugin's constant grey must come back: {px:?}"
	);

	let seen = events.lock().unwrap_or_else(|e| e.into_inner()).clone();
	assert!(
		seen.iter()
			.any(|(label, _, fraction)| label == "render" && (*fraction - 0.5).abs() < 1e-6),
		"the plugin's progressUpdate must reach the app callback: {seen:?}"
	);
	assert!(
		seen.iter()
			.any(|(_, _, fraction)| (*fraction - 1.0).abs() < 1e-6),
		"progressEnd closes the dialog: {seen:?}"
	);

	procpool::set_plugin_progress_cb(None);
	client.shutdown();
	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn host_respawns_and_reposts_after_a_crash() {
	let Some(bin) = worker_binary() else {
		eprintln!("SKIP: build quercus-worker to run the OFX host process tests");
		return;
	};
	let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let dir = bundle_parent("respawn")
		.expect("the bundled test plugin must exist (build.rs compiles it)");
	let marker = dir.join("crash-once.marker");
	let client = host(
		bin.clone(),
		&dir,
		vec![
			"--ofx-crash-once".to_string(),
			marker.to_string_lossy().into_owned(),
		],
		3,
	);
	let src = source_texture(16, 16);
	let out = client
		.submit(&plugin_spec(&src), &src)
		.expect("the in-flight job is re-posted to the respawned host");
	assert_eq!(out.width, 16);
	assert!(client.restarts() >= 1, "the crashed host was respawned");
	assert_eq!(
		client.failures(),
		0,
		"a successful re-post clears the crash count"
	);
	assert_eq!(first_pixel(&out)[0], 0.5, "the re-posted job still renders");

	client.shutdown();
	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn host_animation_matches_main_process_random_seek_and_retry() {
	let Some(bin) = worker_binary() else {
		eprintln!("SKIP: build quercus-worker to run the OFX host process tests");
		return;
	};
	let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let dir = bundle_parent("animation-random")
		.expect("the bundled test plugin must exist (build.rs compiles it)");
	let client = host(bin.clone(), &dir, Vec::new(), 3);
	let track = animation_track();
	let src = source_texture(4, 4);
	for time in [-1.25, -0.5, 0.0, 0.25, 0.75, 1.25, 2.5] {
		let worker = client
			.submit(&animated_spec(&src, 11, time, &track), &src)
			.expect("worker animated render");
		let expected = main_process_render(&dir, &src, time, &track);
		let actual = first_pixel(&worker);
		for (actual, expected) in actual.into_iter().zip(expected) {
			assert!(
				(actual - expected).abs() < 1e-5,
				"time={time}: main={expected}, worker={actual}"
			);
		}
	}
	client.shutdown();
	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn host_animation_retry_is_deterministic() {
	let Some(bin) = worker_binary() else {
		eprintln!("SKIP: build quercus-worker to run the OFX host process tests");
		return;
	};
	let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let dir = bundle_parent("animation-retry")
		.expect("the bundled test plugin must exist (build.rs compiles it)");
	let marker = dir.join("crash-once.marker");
	let client = host(
		bin.clone(),
		&dir,
		vec![
			"--ofx-crash-once".to_string(),
			marker.to_string_lossy().into_owned(),
		],
		3,
	);
	let track = animation_track();
	let src = source_texture(4, 4);
	let out = client
		.submit(&animated_spec(&src, 77, 1.25, &track), &src)
		.expect("the animated in-flight job is re-posted");
	assert!(client.restarts() >= 1);
	assert_eq!(client.failures(), 0);
	let expected = main_process_render(&dir, &src, 1.25, &track);
	assert_eq!(first_pixel(&out), expected);

	client.shutdown();
	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn host_cancels_an_in_flight_slow_render() {
	let Some(bin) = worker_binary() else {
		eprintln!("SKIP: build quercus-worker to run the OFX host process tests");
		return;
	};
	let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let dir = bundle_parent("cancel").expect("the bundled test plugin must exist");
	let client = host(bin.clone(), &dir, Vec::new(), 3);
	let src = source_texture(16, 16);
	let spec = JobSpec::Plugin {
		instance: 0,
		type_id: "org.quercus.test-plugin.slow".to_string(),
		time: 0.0,
		effect_input_id: Some("Source".to_string()),
		inputs: vec![("Source".to_string(), src.clone())],
		values: Vec::new(),
		animations: Vec::new(),
	};
	let submitter = client.clone();
	let src_for_job = src.clone();
	let (progress_tx, progress_rx) = std::sync::mpsc::channel();
	procpool::set_plugin_progress_cb(Some(Arc::new(move |label, _, _| {
		if label == "slow-render" {
			let _ = progress_tx.send(());
		}
	})));
	let job = thread::spawn(move || submitter.submit(&spec, &src_for_job));
	// Wait for the actual render to start rather than racing plugin/host
	// initialization: the next progressUpdate must observe the cancel.
	progress_rx
		.recv_timeout(Duration::from_secs(5))
		.expect("the slow plugin starts rendering");
	client.cancel();
	let result = job.join().expect("the submit thread must not panic");
	assert!(
		result.is_err(),
		"a cancelled slow render must fail instead of returning a frame"
	);
	assert_eq!(
		client.failures(),
		0,
		"a cancel is not a crash; the budget stays untouched"
	);

	client.shutdown();
	procpool::set_plugin_progress_cb(None);
	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn host_serializes_concurrent_submits() {
	let Some(bin) = worker_binary() else {
		eprintln!("SKIP: build quercus-worker to run the OFX host process tests");
		return;
	};
	let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let dir = bundle_parent("concurrent").expect("the bundled test plugin must exist");
	let client = host(bin.clone(), &dir, Vec::new(), 3);
	let src = source_texture(16, 16);

	let a = client.clone();
	let spec_a = plugin_spec(&src);
	let src_a = src.clone();
	let first = thread::spawn(move || a.submit(&spec_a, &src_a));
	let b = client.clone();
	let spec_b = plugin_spec(&src);
	let src_b = src.clone();
	let second = thread::spawn(move || b.submit(&spec_b, &src_b));

	// The submit lock serializes the jobs (each writes the shared input
	// pool); both must come back with the plugin's constant grey.
	for handle in [first, second] {
		let frame = handle.join().expect("submit thread").expect("job renders");
		assert_eq!(first_pixel(&frame)[0], 0.5);
	}

	client.shutdown();
	let _ = fs::remove_dir_all(&dir);
}

#[test]
fn host_gives_up_after_three_consecutive_crashes() {
	let Some(bin) = worker_binary() else {
		eprintln!("SKIP: build quercus-worker to run the OFX host process tests");
		return;
	};
	let _lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let dir =
		bundle_parent("giveup").expect("the bundled test plugin must exist (build.rs compiles it)");
	let client = host(bin.clone(), &dir, vec!["--ofx-crash-always".to_string()], 3);
	let src = source_texture(8, 8);
	let err = client
		.submit(&plugin_spec(&src), &src)
		.expect_err("three consecutive crashes must give up");
	let _ = err;
	assert_eq!(client.failures(), 3);
	assert!(client.is_permanently_dead());
	// Fast-fail afterwards: no more spawns.
	let restarts = client.restarts();
	assert!(client.submit(&plugin_spec(&src), &src).is_err());
	assert_eq!(client.restarts(), restarts);

	client.shutdown();
	let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Binary-level contract (moved from quercus-worker/tests/worker.rs)
// ---------------------------------------------------------------------------

#[test]
fn backend_none_exits_one_like_the_cpp_main() {
	let Some(bin) = worker_binary() else {
		eprintln!("SKIP: build quercus-worker to run the binary contract tests");
		return;
	};
	let out = process::Command::new(bin)
		.args(["--backend", "none"])
		.output()
		.expect("spawn quercus-worker");
	assert_eq!(out.status.code(), Some(1));
	let stderr = String::from_utf8_lossy(&out.stderr);
	assert!(
		stderr.contains("no renderer initialized"),
		"stderr: {stderr}"
	);
}

#[test]
fn backend_cpu_is_headless_but_fully_operational() {
	let Some(bin) = worker_binary() else {
		eprintln!("SKIP: build quercus-worker to run the binary contract tests");
		return;
	};
	let mut child = process::Command::new(bin)
		.args(["--backend", "cpu"])
		.stdin(process::Stdio::piped())
		.stdout(process::Stdio::piped())
		.stderr(process::Stdio::piped())
		.spawn()
		.expect("spawn quercus-worker");
	drop(child.stdin.take());
	let out = child.wait_with_output().expect("wait quercus-worker");
	assert_eq!(out.status.code(), Some(0));
	let stdout = String::from_utf8_lossy(&out.stdout);
	let first = stdout.lines().next().unwrap_or("");
	assert!(
		first.contains("\"type\":\"handshake\""),
		"startup handshake on stdout, got: {stdout:?}"
	);
	assert!(
		first.contains("\"protocol_version\":1"),
		"protocol version 1, got: {first:?}"
	);
}
