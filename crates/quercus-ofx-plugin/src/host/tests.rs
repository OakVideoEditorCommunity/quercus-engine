use super::*;
use std::sync::atomic::AtomicUsize;

/// The default path table includes every home- and app-relative location
/// plus the platform-gated OFX standard locations.
#[test]
fn default_paths_cover_home_and_standard_locations() {
	let home = Path::new("/home/octa");
	let paths = default_plugin_paths(Some(home));
	// Olive legacy + home locations.
	assert!(paths.contains(&home.join(".OFX/Plugins")));
	assert!(paths.contains(&home.join(".local/share/OFX/Plugins")));
	assert!(paths.contains(&home.join(".local/share/olive/ofx/Plugins")));
	// App-relative (C++ parity).
	assert!(paths.contains(&PathBuf::from("../OFX/Plugins")));
	assert!(paths.contains(&PathBuf::from("../share/olive/ofx/Plugins")));
	assert!(paths.contains(&PathBuf::from("../lib/olive/ofx/Plugins")));
	// OFX standard locations, gated by platform.
	#[cfg(target_os = "macos")]
	{
		assert!(paths.contains(&home.join("Library/OFX/Plugins")));
		assert!(paths.contains(&PathBuf::from("/Library/OFX/Plugins")));
	}
	#[cfg(target_os = "linux")]
	{
		assert!(paths.contains(&PathBuf::from("/usr/OFX/Plugins")));
		assert!(paths.contains(&PathBuf::from("/usr/local/OFX/Plugins")));
	}
	#[cfg(target_os = "windows")]
	{
		assert!(paths.iter().any(|p| p.ends_with("Common Files/OFX/Plugins")
			|| p.ends_with("Common Files\\OFX\\Plugins")));
	}
}

/// With no `$HOME` the home-based entries are skipped; the rest remain.
#[test]
fn default_paths_skip_home_entries_when_home_unset() {
	let paths = default_plugin_paths(None);
	assert!(!paths
		.iter()
		.any(|p| p.to_string_lossy().starts_with("/home/")));
	assert!(paths.contains(&PathBuf::from("../OFX/Plugins")));
	assert_eq!(
		paths
			.iter()
			.filter(|p| p.to_string_lossy().contains(".OFX"))
			.count(),
		0
	);
}

#[test]
fn ofx_1_5_property_contract() {
	let props = PropertySet::new();
	init_host_props(&props);
	assert!(matches!(
		props.get("OfxPropType", 0),
		Some(Value::String(ref value)) if value.to_bytes() == b"OfxTypeImageEffectHost"
	));
	assert!(matches!(
		props.get("OfxPropAPIVersion", 0),
		Some(Value::Int(1))
	));
	assert!(matches!(
		props.get("OfxPropAPIVersion", 1),
		Some(Value::Int(5))
	));
	assert!(matches!(
		props.get("OfxImageEffectPropTemporalClipAccess", 0),
		Some(Value::Int(1))
	));
	assert!(matches!(
		props.get("OfxImageEffectHostPropNativeOrigin", 0),
		Some(Value::String(ref value))
			if value.to_bytes() == b"kOfxImageEffectHostPropNativeOriginBottomLeft"
	));
	assert!(matches!(
		props.get("OfxParamHostPropSupportsStrChoice", 0),
		Some(Value::Int(1))
	));
	assert!(matches!(
		props.get("OfxParamHostPropSupportsStrChoiceAnimation", 0),
		Some(Value::Int(0))
	));
	assert!(props
		.get("OfxImageEffectPropRenderThreadSafety", 0)
		.is_none());

	let clip = crate::descriptor::ClipDescriptor::new("Source");
	assert!(matches!(
		clip.props.get(crate::descriptor::CLIP_FIELD_EXTRACTION, 0),
		Some(Value::String(ref value)) if value.to_bytes() == b"OfxFieldDoubled"
	));

	let choice = crate::param::ParamDef::new("choice", crate::param::TYPE_CHOICE);
	assert!(choice.props.get("OfxParamPropChoiceOption", 0).is_none());
	assert!(choice
		.props
		.get("OfxParamPropChoiceLabelOption", 0)
		.is_none());
}

#[test]
fn cuda_capability_property_matrix_uses_ofx_string_enums() {
	for capabilities in [
		CudaCapabilities::default(),
		CudaCapabilities {
			render: true,
			stream: false,
		},
		CudaCapabilities {
			render: true,
			stream: true,
		},
	] {
		let host = local_host(vec![]);
		write_cuda_capability_props(&host.props, capabilities);
		assert_eq!(host.cuda_capabilities(), capabilities);
		assert!(matches!(
			host.props.get(PROP_CUDA_RENDER_SUPPORTED, 0),
			Some(Value::String(ref value))
				if value.to_bytes()
					== (if capabilities.render { "true" } else { "false" }).as_bytes()
		));
		assert!(matches!(
			host.props.get(PROP_CUDA_STREAM_SUPPORTED, 0),
			Some(Value::String(ref value))
				if value.to_bytes()
					== (if capabilities.stream { "true" } else { "false" }).as_bytes()
		));
	}

	let descriptor = PropertySet::new();
	init_descriptor_props(&descriptor, Path::new("test.ofx.bundle"));
	assert!(matches!(
		descriptor.get(PROP_CPU_RENDER_SUPPORTED, 0),
		Some(Value::String(ref value)) if value.to_bytes() == b"true"
	));
	assert!(matches!(
		descriptor.get(PROP_CUDA_RENDER_SUPPORTED, 0),
		Some(Value::String(ref value)) if value.to_bytes() == b"false"
	));
	assert!(matches!(
		descriptor.get(PROP_CUDA_STREAM_SUPPORTED, 0),
		Some(Value::String(ref value)) if value.to_bytes() == b"false"
	));
}

/// The dedupe record rejects an already-seen path and keeps first-seen
/// order.
#[test]
fn record_scanned_path_dedupes() {
	let mut seen: Vec<PathBuf> = Vec::new();
	assert!(record_scanned_path(&mut seen, PathBuf::from("/a/Plugins")));
	assert!(record_scanned_path(&mut seen, PathBuf::from("/b/Plugins")));
	// A duplicate is rejected without being recorded again.
	assert!(!record_scanned_path(&mut seen, PathBuf::from("/a/Plugins")));
	assert_eq!(
		seen,
		vec![PathBuf::from("/a/Plugins"), PathBuf::from("/b/Plugins")]
	);
}

/// Scanning an existing directory twice only records it once, and a
/// non-existent directory is skipped without error.
#[test]
fn scan_path_skips_missing_and_dedupes_existing() {
	let dir = std::env::temp_dir().join(format!("quercusplugin-scan-{}", std::process::id()));
	std::fs::create_dir_all(&dir).unwrap();
	let cache = PluginCache {
		plugins: Mutex::new(Vec::new()),
		scanned_paths: Mutex::new(Vec::new()),
		binaries: Mutex::new(Vec::new()),
	};
	cache.scan_path(&dir).expect("existing dir scans");
	cache.scan_path(&dir).expect("duplicate scan is a no-op");
	{
		let seen = cache
			.scanned_paths
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		assert_eq!(seen.len(), 1, "the same directory is scanned only once");
	} // drop the guard before scanning again

	// A missing directory is skipped (no error, no plugin scan).
	let missing = dir.join("does-not-exist");
	cache
		.scan_path(&missing)
		.expect("missing dir scan is a no-op");
	let plugins = cache.plugins.lock().unwrap_or_else(|e| e.into_inner());
	assert!(plugins.is_empty(), "no bundles were loaded");

	let _ = std::fs::remove_dir_all(&dir);
}

// ---- branch coverage batch: loader/cache/host ------------------------

fn temp_dir(tag: &str) -> PathBuf {
	let dir = std::env::temp_dir().join(format!(
		"quercus-ofx-plugin-host-{}-{tag}",
		std::process::id()
	));
	let _ = std::fs::remove_dir_all(&dir);
	std::fs::create_dir_all(&dir).unwrap();
	dir
}

fn test_cache() -> PluginCache {
	PluginCache {
		plugins: Mutex::new(Vec::new()),
		scanned_paths: Mutex::new(Vec::new()),
		binaries: Mutex::new(Vec::new()),
	}
}

/// The minimal test-plugin shared library built by build.rs.
fn fixture_lib() -> Option<PathBuf> {
	let out = PathBuf::from(env!("OUT_DIR"));
	let lib = out.join(if cfg!(target_os = "macos") {
		"quercus_test_plugin.dylib"
	} else if cfg!(target_os = "windows") {
		"quercus_test_plugin.dll"
	} else {
		"quercus_test_plugin.so"
	});
	lib.is_file().then_some(lib)
}

/// Assembles a `.ofx.bundle` containing the test-plugin binary on the fly (platform
/// directory probing).
fn make_fixture_bundle(tag: &str) -> Option<(PathBuf, PathBuf)> {
	let lib = fixture_lib()?;
	let platform = if cfg!(target_os = "macos") {
		"MacOS"
	} else if cfg!(target_os = "windows") {
		"Win64"
	} else {
		"Linux-x86-64"
	};
	let root = temp_dir(tag);
	let bundle = root.join("quercus-test-plugin.ofx.bundle");
	let bin_dir = bundle.join("Contents").join(platform);
	std::fs::create_dir_all(&bin_dir).unwrap();
	let target = bin_dir.join(if cfg!(target_os = "windows") {
		"plugin.dll"
	} else {
		"plugin"
	});
	std::fs::copy(&lib, &target).unwrap();
	Some((root, bundle))
}

fn action_is(action: *const c_char, name: &str) -> bool {
	!action.is_null() && unsafe { CStr::from_ptr(action) }.to_bytes() == name.as_bytes()
}

unsafe extern "C" fn entry_ok(
	_: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	status::OK
}

unsafe extern "C" fn entry_reply_default(
	_: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	status::REPLY_DEFAULT
}

unsafe extern "C" fn entry_cuda_context_overrides(
	action: *const c_char,
	handle: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, ACTION_DESCRIBE_IN_CONTEXT) {
		let props = unsafe { &*(crate::suites::tag::strip(handle as *mut c_void)) };
		props.set_one(PROP_CPU_RENDER_SUPPORTED, Value::String(cs("false")));
		props.set_one(crate::opencl::SUPPORT, Value::String(cs("true")));
		props.set_one(PROP_CUDA_RENDER_SUPPORTED, Value::String(cs("true")));
		props.set_one(PROP_CUDA_STREAM_SUPPORTED, Value::String(cs("true")));
	}
	status::OK
}

unsafe extern "C" fn entry_describe_fails(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, ACTION_DESCRIBE_IN_CONTEXT) {
		status::ERR_FATAL
	} else {
		status::OK
	}
}

unsafe extern "C" fn entry_create_fails(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, ACTION_CREATE_INSTANCE) {
		status::ERR_FATAL
	} else {
		status::OK
	}
}

fn fake_plugin(identifier: &str, contexts: Vec<String>, entry: EntryPoint) -> Arc<Plugin> {
	Arc::new(Plugin {
		identifier: identifier.into(),
		version: (1, 0),
		bundle_path: PathBuf::new(),
		contexts,
		descriptor: EffectDescriptor::new(),
		lib: std::ptr::null_mut(),
		entry,
		ofx_plugin: std::ptr::null_mut(),
		unloaded: std::sync::atomic::AtomicBool::new(false),
	})
}

/// An isolated Host (local cache/instances, avoiding the process singleton).
fn local_host(plugins: Vec<Arc<Plugin>>) -> Host {
	Host {
		props: PropertySet::new(),
		cache: PluginCache {
			plugins: Mutex::new(plugins),
			scanned_paths: Mutex::new(Vec::new()),
			binaries: Mutex::new(Vec::new()),
		},
		instances: Mutex::new(Vec::new()),
	}
}

#[test]
fn instance_inherits_cuda_capabilities_from_context_descriptor() {
	let plugin = fake_plugin(
		"test.cuda.inheritance",
		vec!["OfxImageEffectContextFilter".into()],
		entry_cuda_context_overrides,
	);
	init_descriptor_props(&plugin.descriptor.props, Path::new("test.ofx.bundle"));
	let host = local_host(vec![plugin]);
	let instance = host
		.create_instance("test.cuda.inheritance", None)
		.expect("CUDA test instance");
	assert!(string_prop_is(
		&instance.value.props,
		crate::opencl::SUPPORT,
		"true"
	));
	assert!(matches!(
		instance.value.props.get(PROP_CPU_RENDER_SUPPORTED, 0),
		Some(Value::String(ref value)) if value.to_bytes() == b"false"
	));
	assert!(matches!(
		instance.value.props.get(PROP_CUDA_RENDER_SUPPORTED, 0),
		Some(Value::String(ref value)) if value.to_bytes() == b"true"
	));
	assert!(matches!(
		instance.value.props.get(PROP_CUDA_STREAM_SUPPORTED, 0),
		Some(Value::String(ref value)) if value.to_bytes() == b"true"
	));
}

// ---- dlopen/dlsym error paths ----------------------------------------

#[cfg(not(target_os = "windows"))]
#[test]
fn dl_open_and_dl_sym_error_paths_return_none() {
	// Nonexistent library → None.
	assert!(dl_open(Path::new("/definitely/not/a/library-quercus.so")).is_none());
	// Loadable library + nonexistent symbol → None.
	let lib = fixture_lib().expect("test plugin library built by build.rs");
	let handle = dl_open(&lib).expect("test plugin library loads");
	assert!(dl_sym(handle, "quercus_definitely_missing_symbol").is_none());
	unsafe { dlclose(handle) };
}

// ---- fetchSuite entry -------------------------------------------------

#[test]
fn host_fetch_suite_null_args_and_trace_paths() {
	use std::ffi::c_void as cv;
	static TRACE_LOCK: Mutex<()> = Mutex::new(());
	let _g = TRACE_LOCK.lock().unwrap_or_else(|e| e.into_inner());

	let host_set = PropertySet::new();
	let host = &host_set as *const PropertySet as *mut cv;
	let name = CString::new("OfxPropertySuite").unwrap();
	let bogus = CString::new("OfxBogusSuite").unwrap();

	// NULL host / NULL name → None (the suite dispatch table is never reached).
	assert!(unsafe { host_fetch_suite(std::ptr::null_mut(), name.as_ptr(), 1) }.is_null());
	assert!(unsafe { host_fetch_suite(host, std::ptr::null(), 1) }.is_null());

	// QUERCUS_OFX_TRACE on: the hit and miss diagnostic branches.
	let prev = std::env::var_os("QUERCUS_OFX_TRACE");
	std::env::set_var("QUERCUS_OFX_TRACE", "1");
	assert!(!unsafe { host_fetch_suite(host, name.as_ptr(), 1) }.is_null());
	assert!(unsafe { host_fetch_suite(host, bogus.as_ptr(), 1) }.is_null());
	// A version mismatch also takes the miss path.
	assert!(unsafe { host_fetch_suite(host, name.as_ptr(), 2) }.is_null());
	match prev {
		Some(v) => std::env::set_var("QUERCUS_OFX_TRACE", v),
		None => std::env::remove_var("QUERCUS_OFX_TRACE"),
	}
}

// ---- overlay interact entry declaration -------------------------------

#[test]
fn overlay_interact_entry_null_pointer_and_v1_fallback() {
	unsafe extern "C" fn overlay(
		_: *const c_char,
		_: *const c_void,
		_: *mut c_void,
		_: *mut c_void,
	) -> c_int {
		status::OK
	}
	let props = PropertySet::new();
	// Property absent → None.
	assert!(overlay_interact_entry(&props).is_none());
	// Null pointer → skipped (V2 null, V1 also absent).
	props.set_one(
		PROP_OVERLAY_INTERACT_V2,
		Value::Pointer(std::ptr::null_mut()),
	);
	assert!(overlay_interact_entry(&props).is_none());
	// Not a Pointer type → skipped.
	props.set_one(PROP_OVERLAY_INTERACT_V2, Value::Int(1));
	assert!(overlay_interact_entry(&props).is_none());
	// V1 fallback hits.
	props.set_one(
		PROP_OVERLAY_INTERACT_V1,
		Value::Pointer(overlay as *const () as *mut std::ffi::c_void),
	);
	assert!(overlay_interact_entry(&props).is_some());
	// V2 takes precedence.
	props.set_one(
		PROP_OVERLAY_INTERACT_V2,
		Value::Pointer(overlay as *const () as *mut std::ffi::c_void),
	);
	assert!(overlay_interact_entry(&props).is_some());
}

// ---- Entry protection after unload ------------------------------------

static UNLOAD_CALLS: AtomicUsize = AtomicUsize::new(0);
static PURGE_OK_CALLS: AtomicUsize = AtomicUsize::new(0);
static PURGE_FAIL_CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn entry_record_unload(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, ACTION_UNLOAD) {
		UNLOAD_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
	}
	status::OK
}

unsafe extern "C" fn entry_record_purge_ok(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, ACTION_PURGE_CACHES) {
		PURGE_OK_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
	}
	status::OK
}

unsafe extern "C" fn entry_record_purge_fail(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, ACTION_PURGE_CACHES) {
		PURGE_FAIL_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
		return status::ERR_FATAL;
	}
	status::OK
}

#[test]
fn unload_is_binary_scoped_and_blocks_later_entries() {
	UNLOAD_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
	let Some(path) = fixture_lib() else {
		eprintln!("SKIP: test plugin not built");
		return;
	};
	let handle = dl_open(&path).expect("dlopen fixture");
	let mut first = fake_plugin("test.unload.first", vec![], entry_record_unload);
	let mut second = fake_plugin("test.unload.second", vec![], entry_record_unload);
	Arc::get_mut(&mut first).unwrap().lib = handle;
	Arc::get_mut(&mut second).unwrap().lib = handle;
	let cache = test_cache();
	cache
		.plugins
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.extend([first.clone(), second.clone()]);
	cache
		.binaries
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.push(LoadedBinary {
			handle,
			bundle_path: path,
			loaded: vec![first.clone(), second.clone()],
		});

	cache.unload_all();
	assert_eq!(UNLOAD_CALLS.load(std::sync::atomic::Ordering::SeqCst), 1);
	assert!(first.unloaded.load(std::sync::atomic::Ordering::Acquire));
	assert!(second.unloaded.load(std::sync::atomic::Ordering::Acquire));
	let stat = unsafe { first.call_action(ACTION_UNLOAD, std::ptr::null_mut(), None, None) };
	assert_eq!(stat, status::ERR_FATAL);
	cache.unload_all();
	assert_eq!(
		UNLOAD_CALLS.load(std::sync::atomic::Ordering::SeqCst),
		1,
		"repeated shutdown cannot repeat Unload or touch an unloaded entry"
	);
}

static FAILED_DESCRIBE_UNLOADS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn entry_load_then_fail_describe(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, ACTION_DESCRIBE) {
		return status::ERR_FATAL;
	}
	if action_is(action, ACTION_UNLOAD) {
		FAILED_DESCRIBE_UNLOADS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
	}
	status::OK
}

#[test]
fn successful_load_is_recorded_before_describe_failure() {
	FAILED_DESCRIBE_UNLOADS.store(0, std::sync::atomic::Ordering::SeqCst);
	let cache = test_cache();
	let api = CString::new("OfxImageEffectPluginAPI").unwrap();
	let identifier = CString::new("test.describe.unload").unwrap();
	let mut ofx = raw_ofx_plugin(
		Some(&api),
		1,
		Some(&identifier),
		None,
		Some(entry_load_then_fail_describe),
	);
	let mut loaded = Vec::new();
	let plugin = unsafe {
		cache.build_plugin_with_loaded(
			&mut ofx,
			std::ptr::null_mut(),
			Path::new("describe-failure.ofx.bundle"),
			Some(&mut loaded),
		)
	};
	assert!(plugin.is_none());
	assert_eq!(loaded.len(), 1);
	notify_binary_unload(&loaded);
	assert_eq!(FAILED_DESCRIBE_UNLOADS.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn host_purge_is_best_effort_and_returns_first_error() {
	PURGE_OK_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
	PURGE_FAIL_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
	let host = local_host(vec![
		fake_plugin(
			"test.purge.fail",
			vec!["OfxImageEffectContextFilter".into()],
			entry_record_purge_fail,
		),
		fake_plugin(
			"test.purge.ok",
			vec!["OfxImageEffectContextFilter".into()],
			entry_record_purge_ok,
		),
	]);
	let failing = host.create_instance("test.purge.fail", None).unwrap();
	let succeeding = host.create_instance("test.purge.ok", None).unwrap();
	let error = host.purge_caches().expect_err("first failure is returned");
	assert_eq!(error.ofx_status(), Some(status::ERR_FATAL));
	assert_eq!(
		PURGE_FAIL_CALLS.load(std::sync::atomic::Ordering::SeqCst),
		1
	);
	assert_eq!(
		PURGE_OK_CALLS.load(std::sync::atomic::Ordering::SeqCst),
		1,
		"later instances still receive PurgeCaches"
	);
	drop(failing);
	drop(succeeding);
}

#[test]
fn unloaded_plugin_actions_fail_without_touching_entry() {
	let plugin = fake_plugin("test.unloaded", vec![], entry_ok);
	plugin
		.unloaded
		.store(true, std::sync::atomic::Ordering::Release);
	let empty = PropertySet::new();
	let st = unsafe {
		plugin.call_action(
			ACTION_LOAD,
			std::ptr::null_mut(),
			Some(&empty),
			Some(&empty),
		)
	};
	assert_eq!(st, status::ERR_FATAL);
	let st =
		unsafe { plugin.call_entry(entry_ok, ACTION_LOAD, std::ptr::null_mut(), &empty, &empty) };
	assert_eq!(st, status::ERR_FATAL);
}

// ---- bundle/binary probing --------------------------------------------

#[test]
fn is_bundle_dir_matches_suffixes_only() {
	assert!(is_bundle_dir(Path::new("/tmp/Foo.bundle")));
	assert!(is_bundle_dir(Path::new("Bar.plugin")));
	assert!(!is_bundle_dir(Path::new("/tmp/NotIt")));
	// No file_name (root path) → false.
	assert!(!is_bundle_dir(Path::new("/")));
}

#[test]
fn find_binary_in_bundle_prefers_platform_dir_and_falls_back_to_root() {
	let dir = temp_dir("find-bin");

	// Empty bundle → None.
	assert!(find_binary_in_bundle(&dir).is_none());

	// Root-dir .so fallback.
	std::fs::write(dir.join("libquercus.so"), b"not a real lib").unwrap();
	assert_eq!(
		find_binary_in_bundle(&dir).unwrap(),
		dir.join("libquercus.so")
	);

	// Platform directory preferred, and .plist skipped.
	let platform = dir.join("Contents").join("Linux-x86-64");
	std::fs::create_dir_all(&platform).unwrap();
	std::fs::write(platform.join("Info.plist"), b"meta").unwrap();
	std::fs::write(platform.join("plugin"), b"bin").unwrap();
	assert_eq!(
		find_binary_in_bundle(&dir).unwrap(),
		platform.join("plugin")
	);

	// Platform directory holds only .plist → fall back to the root dir.
	std::fs::remove_file(platform.join("plugin")).unwrap();
	assert_eq!(
		find_binary_in_bundle(&dir).unwrap(),
		dir.join("libquercus.so")
	);

	let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn walk_dirs_respects_depth_and_read_errors() {
	let root = temp_dir("walk");
	std::fs::write(root.join("file.txt"), b"x").unwrap();
	let a = root.join("a");
	let bundle = a.join("One.bundle");
	let b = a.join("b");
	let c = b.join("c");
	std::fs::create_dir_all(&bundle).unwrap();
	std::fs::create_dir_all(&c).unwrap();
	std::fs::create_dir_all(b.join("Two.bundle")).unwrap();

	let mut out = Vec::new();
	walk_dirs(&root, 0, 1, &mut out);
	assert_eq!(
		out,
		vec![bundle.clone()],
		"only One.bundle found within depth 1 (files and deeper dirs skipped)"
	);

	// Everything within the depth cap is collected.
	let mut deep = Vec::new();
	walk_dirs(&root, 0, 4, &mut deep);
	assert_eq!(deep.len(), 2);

	// read_dir fails (the path is a file) → empty return.
	let mut errs = Vec::new();
	walk_dirs(&root.join("file.txt"), 0, 4, &mut errs);
	assert!(errs.is_empty());

	let _ = std::fs::remove_dir_all(&root);
}

// ---- load_bundle ------------------------------------------------------

#[test]
fn load_bundle_reports_missing_and_invalid_binaries() {
	let cache = test_cache();

	// Empty directory (no binary) → logged and returns.
	let empty = temp_dir("load-empty");
	cache.load_bundle(&empty);
	assert_eq!(cache.count(), 0);

	// Garbage .so in the root dir → dlopen fails, logged and returns.
	let bad = temp_dir("load-bad");
	std::fs::write(bad.join("garbage.so"), b"definitely not an ELF").unwrap();
	cache.load_bundle(&bad);
	assert_eq!(cache.count(), 0);
	assert!(cache
		.binaries
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.is_empty());

	let _ = std::fs::remove_dir_all(&empty);
	let _ = std::fs::remove_dir_all(&bad);
}

#[test]
fn load_bundle_loads_fixture_plugins_and_dedupes() {
	let Some((root, bundle)) = make_fixture_bundle("load-ok") else {
		eprintln!("SKIP: test plugin not built");
		return;
	};
	let cache = test_cache();
	cache.load_bundle(&bundle);
	let expected = 19 + usize::from(crate::host::Host::global().cuda_capabilities().render);
	assert_eq!(
		cache.count(),
		expected,
		"test plugin exports all compatible effects"
	);
	assert!(cache.find("org.quercus.test-plugin").is_some());
	assert!(cache.find("org.quercus.test-plugin.animation").is_some());
	assert!(cache.find("org.quercus.test-plugin.temporal").is_some());
	if crate::host::Host::global().cuda_capabilities().render {
		assert!(cache.find("org.quercus.test-plugin.cuda").is_some());
	}
	assert_eq!(
		cache
			.binaries
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.len(),
		1
	);

	// Loading the same bundle twice → deduped by path (dlclose then return).
	cache.load_bundle(&bundle);
	assert_eq!(cache.count(), expected);
	assert_eq!(
		cache
			.binaries
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.len(),
		1
	);

	// at()/find() boundaries.
	assert!(cache.at(0).is_some());
	assert!(cache.at(usize::MAX).is_none());
	assert!(cache.find("org.quercus.test-plugin.nope").is_none());

	let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn load_bundle_ignores_duplicate_plugin_identifiers() {
	let Some((root1, bundle1)) = make_fixture_bundle("dup-a") else {
		eprintln!("SKIP: test plugin not built");
		return;
	};
	let Some((root2, bundle2)) = make_fixture_bundle("dup-b") else {
		eprintln!("SKIP: test plugin not built");
		return;
	};
	let cache = test_cache();
	cache.load_bundle(&bundle1);
	let expected = 19 + usize::from(crate::host::Host::global().cuda_capabilities().render);
	assert_eq!(cache.count(), expected);
	// Every identifier in the second bundle is a duplicate → ignored, but the
	// binary is registered twice.
	cache.load_bundle(&bundle2);
	assert_eq!(cache.count(), expected);
	assert_eq!(
		cache
			.binaries
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.len(),
		2
	);
	let _ = std::fs::remove_dir_all(&root1);
	let _ = std::fs::remove_dir_all(&root2);
}

/// A loadable library with no OFX export symbols → collect_plugins is empty (Linux
/// libc).
#[cfg(target_os = "linux")]
#[test]
fn collect_plugins_without_ofx_symbols_is_empty() {
	let Some(libc) = [
		"/lib/x86_64-linux-gnu/libc.so.6",
		"/usr/lib/x86_64-linux-gnu/libc.so.6",
		"/lib64/libc.so.6",
		"/usr/lib64/libc.so.6",
		"/lib/libc.so.6",
		"/usr/lib/libc.so.6",
	]
	.iter()
	.map(PathBuf::from)
	.find(|p| p.is_file()) else {
		eprintln!("SKIP: libc not found");
		return;
	};
	let Some(handle) = dl_open(&libc) else {
		eprintln!("SKIP: libc cannot be dlopened");
		return;
	};
	let cache = test_cache();
	let plugins = unsafe { cache.collect_plugins(handle, Path::new("no-ofx")) };
	unsafe { dlclose(handle) };
	assert!(plugins.is_empty());
}

/// A loadable bundle with no plugins → logs no usable plugins and dlcloses.
#[cfg(target_os = "linux")]
#[test]
fn load_bundle_without_ofx_plugins_reports_and_unloads() {
	let Some(libc) = [
		"/lib/x86_64-linux-gnu/libc.so.6",
		"/usr/lib/x86_64-linux-gnu/libc.so.6",
		"/lib64/libc.so.6",
		"/usr/lib64/libc.so.6",
		"/lib/libc.so.6",
		"/usr/lib/libc.so.6",
	]
	.iter()
	.map(PathBuf::from)
	.find(|p| p.is_file()) else {
		eprintln!("SKIP: libc not found");
		return;
	};
	let dir = temp_dir("load-no-plugin");
	let platform = dir.join("Contents").join("Linux-x86-64");
	std::fs::create_dir_all(&platform).unwrap();
	std::os::unix::fs::symlink(&libc, platform.join("plugin")).unwrap();

	let cache = test_cache();
	cache.load_bundle(&dir);
	assert_eq!(cache.count(), 0);
	assert!(cache
		.binaries
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.is_empty());

	let _ = std::fs::remove_dir_all(&dir);
}

// ---- build_plugin rejection and context filtering ---------------------

unsafe extern "C" fn noop_set_host(_: *mut OfxHost) {}

fn raw_ofx_plugin(
	api: Option<&CString>,
	api_version: c_int,
	identifier: Option<&CString>,
	set_host: Option<unsafe extern "C" fn(*mut OfxHost)>,
	main_entry: Option<EntryPoint>,
) -> OfxPlugin {
	OfxPlugin {
		plugin_api: api.map_or(std::ptr::null(), |c| c.as_ptr()),
		api_version,
		plugin_identifier: identifier.map_or(std::ptr::null(), |c| c.as_ptr()),
		plugin_version_major: 1,
		plugin_version_minor: 0,
		set_host,
		main_entry,
	}
}

unsafe extern "C" fn entry_multi_contexts(
	_: *const c_char,
	handle: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if !handle.is_null() {
		let props = unsafe { &*crate::suites::tag::strip(handle as *mut c_void) };
		props.define(
			PROP_SUPPORTED_CONTEXTS,
			vec![
				Value::String(CString::new("OfxImageEffectContextGeneral").unwrap()),
				Value::String(CString::new("OfxImageEffectContextTransition").unwrap()),
				Value::String(CString::new("OfxImageEffectContextGenerator").unwrap()),
				Value::String(CString::new("OfxImageEffectContextFilter").unwrap()),
				Value::String(CString::new("OfxBogusContext").unwrap()),
			],
		);
	}
	status::OK
}

unsafe extern "C" fn entry_bogus_contexts(
	_: *const c_char,
	handle: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if !handle.is_null() {
		let props = unsafe { &*crate::suites::tag::strip(handle as *mut c_void) };
		props.define(
			PROP_SUPPORTED_CONTEXTS,
			vec![Value::String(
				CString::new("OfxImageEffectContextUnsupported").unwrap(),
			)],
		);
	}
	status::OK
}

unsafe extern "C" fn entry_load_fails(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, ACTION_LOAD) {
		status::ERR_FATAL
	} else {
		status::OK
	}
}

unsafe extern "C" fn entry_build_describe_fails(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, ACTION_DESCRIBE) {
		status::ERR_FATAL
	} else {
		status::OK
	}
}

#[test]
fn build_plugin_rejects_invalid_headers_and_filters_contexts() {
	let cache = test_cache();
	let bundle = Path::new("test-build.ofx.bundle");
	let api = CString::new("OfxImageEffectPluginAPI").unwrap();
	let wrong_api = CString::new("OfxSomethingElsePluginAPI").unwrap();
	let identifier = CString::new("test.build").unwrap();

	// NULL plugin_api → None.
	let mut ofx = raw_ofx_plugin(None, 1, Some(&identifier), None, Some(entry_ok));
	assert!(unsafe { cache.build_plugin(&mut ofx, std::ptr::null_mut(), bundle) }.is_none());

	// API name mismatch → None.
	let mut ofx = raw_ofx_plugin(Some(&wrong_api), 1, Some(&identifier), None, Some(entry_ok));
	assert!(unsafe { cache.build_plugin(&mut ofx, std::ptr::null_mut(), bundle) }.is_none());

	// API version mismatch → None.
	let mut ofx = raw_ofx_plugin(Some(&api), 2, Some(&identifier), None, Some(entry_ok));
	assert!(unsafe { cache.build_plugin(&mut ofx, std::ptr::null_mut(), bundle) }.is_none());

	// main_entry missing → None.
	let mut ofx = raw_ofx_plugin(Some(&api), 1, Some(&identifier), None, None);
	assert!(unsafe { cache.build_plugin(&mut ofx, std::ptr::null_mut(), bundle) }.is_none());

	// load action fails → None (the setHost-present branch is also exercised).
	let mut ofx = raw_ofx_plugin(
		Some(&api),
		1,
		Some(&identifier),
		Some(noop_set_host),
		Some(entry_load_fails),
	);
	assert!(unsafe { cache.build_plugin(&mut ofx, std::ptr::null_mut(), bundle) }.is_none());

	// describe action fails → None.
	let mut ofx = raw_ofx_plugin(
		Some(&api),
		1,
		Some(&identifier),
		None,
		Some(entry_build_describe_fails),
	);
	assert!(unsafe { cache.build_plugin(&mut ofx, std::ptr::null_mut(), bundle) }.is_none());

	// Only non-standard contexts after describe → None.
	let mut ofx = raw_ofx_plugin(
		Some(&api),
		1,
		Some(&identifier),
		None,
		Some(entry_bogus_contexts),
	);
	assert!(unsafe { cache.build_plugin(&mut ofx, std::ptr::null_mut(), bundle) }.is_none());

	// All four standard contexts are accepted; non-standard values are filtered out.
	let mut ofx = raw_ofx_plugin(
		Some(&api),
		1,
		Some(&identifier),
		Some(noop_set_host),
		Some(entry_multi_contexts),
	);
	let plugin = unsafe { cache.build_plugin(&mut ofx, std::ptr::null_mut(), bundle) }
		.expect("standard contexts accepted");
	assert_eq!(plugin.identifier, "test.build");
	assert_eq!(plugin.contexts.len(), 4);
	assert!(!plugin.contexts.iter().any(|c| c == "OfxBogusContext"));
	assert_eq!(plugin.version, (1, 0));
}

// ---- scan environment variables ---------------------------------------

#[test]
fn scan_reads_plugin_path_env_vars() {
	static ENV_LOCK: Mutex<()> = Mutex::new(());
	let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let Some((root, _bundle)) = make_fixture_bundle("scan-env") else {
		eprintln!("SKIP: test plugin not built");
		return;
	};

	let prev = std::env::var_os("OLIVE_OFX_PLUGIN_PATH");
	std::env::set_var("OLIVE_OFX_PLUGIN_PATH", &root);
	let cache = test_cache();
	let result = cache.scan();
	match prev {
		Some(v) => std::env::set_var("OLIVE_OFX_PLUGIN_PATH", v),
		None => std::env::remove_var("OLIVE_OFX_PLUGIN_PATH"),
	}
	result.expect("scan");
	assert!(
		cache.find("org.quercus.test-plugin").is_some(),
		"bundle in env var dir should be discovered"
	);
	let _ = std::fs::remove_dir_all(&root);
}

// ---- create_instance / create_instance_preferred ---------------------

#[test]
fn create_instance_preferred_uses_custom_context_fallback() {
	let host = local_host(vec![fake_plugin(
		"test.pref.custom",
		vec!["OfxImageEffectContextCustom".into()],
		entry_ok,
	)]);
	let (context, inst) = host
		.create_instance_preferred("test.pref.custom")
		.expect("custom context instantiable");
	assert_eq!(context, "OfxImageEffectContextCustom");
	assert_eq!(inst.value.context, "OfxImageEffectContextCustom");
	// The instance property table (init_instance_props) has been built.
	assert!(inst.value.props.get("OfxPropType", 0).is_some());
	// Unregistered identifier → NotFound.
	assert!(host.create_instance_preferred("nope").is_err());
}

#[test]
fn create_instance_preferred_returns_last_error() {
	let host = local_host(vec![fake_plugin(
		"test.pref.fail",
		vec![
			"OfxImageEffectContextFilter".into(),
			"OfxImageEffectContextGeneral".into(),
		],
		entry_describe_fails,
	)]);
	let err = host
		.create_instance_preferred("test.pref.fail")
		.err()
		.expect("all contexts failing should return an error");
	assert!(matches!(
		err,
		crate::error::Error::OfxAction {
			action: ACTION_DESCRIBE_IN_CONTEXT,
			status: status::ERR_FATAL
		}
	));
}

#[test]
fn create_instance_rejects_unsupported_context_and_missing_contexts() {
	let host = local_host(vec![fake_plugin(
		"test.ctx.one",
		vec!["OfxImageEffectContextFilter".into()],
		entry_ok,
	)]);
	// The plugin does not support the requested context.
	assert!(host
		.create_instance("test.ctx.one", Some("OfxImageEffectContextGenerator"))
		.is_err());
	// None → takes the first supported context and succeeds.
	let inst = host
		.create_instance("test.ctx.one", None)
		.expect("first context");
	assert_eq!(inst.value.context, "OfxImageEffectContextFilter");

	// No supported contexts → fails.
	let none = local_host(vec![fake_plugin("test.ctx.none", vec![], entry_ok)]);
	assert!(none.create_instance("test.ctx.none", None).is_err());
	// Unregistered identifier → fails.
	assert!(none.create_instance("missing", None).is_err());

	// ReplyDefault from describeInContext/createInstance is accepted too.
	let default = local_host(vec![fake_plugin(
		"test.ctx.default",
		vec!["OfxImageEffectContextFilter".into()],
		entry_reply_default,
	)]);
	assert!(default.create_instance("test.ctx.default", None).is_ok());
}

#[test]
fn create_instance_action_failure_is_not_registered_alive() {
	let host = local_host(vec![fake_plugin(
		"test.create.fail",
		vec!["OfxImageEffectContextFilter".into()],
		entry_create_fails,
	)]);
	let err = host
		.create_instance("test.create.fail", None)
		.err()
		.expect("createInstance fails");
	assert!(matches!(
		err,
		crate::error::Error::Failed(ref m) if m.contains("createInstance")
	));
	assert_eq!(host.alive_count(), 0);
}

#[test]
fn alive_count_prunes_released_instances() {
	let host = local_host(vec![fake_plugin(
		"test.alive",
		vec!["OfxImageEffectContextFilter".into()],
		entry_ok,
	)]);
	let a = host.create_instance("test.alive", None).expect("a");
	let b = host.create_instance("test.alive", None).expect("b");
	assert_eq!(host.alive_count(), 2);
	drop(a);
	assert_eq!(host.alive_count(), 1);
	drop(b);
	assert_eq!(host.alive_count(), 0);
}

/// `register_plugin_nodes` logs the reason and skips cache entries that cannot be
/// instantiated, and registers instantiable ones as dynamic nodes.
#[test]
fn register_plugin_nodes_skips_uninstantiable_and_registers_ok_plugins() {
	static LOCK: Mutex<()> = Mutex::new(());
	let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());

	let failing_id = "test.node-factory.fail";
	let ok_id = "test.node-factory.ok";
	{
		let mut plugins = Host::global()
			.cache
			.plugins
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		plugins.push(fake_plugin(failing_id, vec![], entry_ok));
		plugins.push(fake_plugin(
			ok_id,
			vec!["OfxImageEffectContextFilter".into()],
			entry_ok,
		));
	}

	let registered = crate::node_factory::register_plugin_nodes();

	{
		let mut plugins = Host::global()
			.cache
			.plugins
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		plugins.retain(|p| p.identifier != failing_id && p.identifier != ok_id);
	}

	assert!(
		registered.iter().any(|id| id == ok_id),
		"instantiable plugins should register as dynamic nodes"
	);
	assert!(
		!registered.iter().any(|id| id == failing_id),
		"uninstantiable plugins should be skipped"
	);
}

#[test]
fn interactive_contexts_require_overlay_and_temporal_capabilities() {
	let props = PropertySet::new();
	init_host_props(&props);
	for (overlays, temporal, seq) in [(1, 1, 2), (1, 0, 2), (1, 1, 0), (0, 1, 2)] {
		props.set_one(PROP_SUPPORTS_OVERLAYS, Value::Int(overlays));
		props.set_one("OfxImageEffectPropTemporalClipAccess", Value::Int(temporal));
		props.set_one(PROP_SEQUENTIAL, Value::Int(seq));
		publish_contexts(&props);
		let contexts = read_contexts(&props);
		assert_eq!(contexts.contains(&RETIMER.to_owned()), temporal == 1);
		assert_eq!(contexts.contains(&PAINT.to_owned()), overlays == 1);
		assert_eq!(
			contexts.contains(&TRACKER.to_owned()),
			overlays == 1 && temporal == 1 && seq > 0
		);
		assert_eq!(
			contexts
				.iter()
				.filter(|s| !interactive_context(s) && s.as_str() != RETIMER)
				.count(),
			4
		);
	}
}

#[test]
fn legacy_contexts_precede_interactive_fallbacks() {
	let host = local_host(vec![fake_plugin(
		"mixed",
		vec![
			PAINT.into(),
			"OfxImageEffectContextTransition".into(),
			"OfxImageEffectContextGenerator".into(),
		],
		entry_ok,
	)]);
	assert_eq!(
		host.create_instance_preferred("mixed").unwrap().0,
		"OfxImageEffectContextTransition"
	);
}

#[test]
fn single_instance_lease_and_obsolete_enumeration() {
	let plugin = fake_plugin(
		"single.fixture",
		vec!["OfxImageEffectContextFilter".into()],
		entry_ok,
	);
	plugin.descriptor.props.set_one(SINGLE, Value::Int(1));
	let old = fake_plugin(
		"old.fixture",
		vec!["OfxImageEffectContextFilter".into()],
		entry_ok,
	);
	old.descriptor.props.set_one(OBSOLETE, Value::Int(1));
	let host = local_host(vec![old, plugin]);
	assert_eq!(host.cache.count(), 1);
	assert_eq!(host.cache.at(0).unwrap().identifier, "single.fixture");
	assert!(host.cache.at(1).is_none());
	assert!(host.cache.find("old.fixture").is_some());
	let first = host.create_instance("single.fixture", None).unwrap();
	assert_eq!(
		host.create_instance("single.fixture", None)
			.err()
			.unwrap()
			.ofx_status(),
		Some(status::ERR_EXISTS)
	);
	first.value.notify_destroy();
	let next = host.create_instance("single.fixture", None).unwrap();
	drop(first);
	assert!(host.create_instance("single.fixture", None).is_err());
	drop(next);
	let bad = fake_plugin(
		"single.bad",
		vec!["OfxImageEffectContextFilter".into()],
		entry_create_fails,
	);
	bad.descriptor.props.set_one(SINGLE, Value::Int(1));
	let host = local_host(vec![bad]);
	for _ in 0..2 {
		assert!(matches!(
			host.create_instance("single.bad", None),
			Err(error::Error::Failed(_))
		))
	}
}

#[test]
fn closed_enum_plugins_receive_an_independent_context_list() {
	let main = global_ofx_host();
	let compat = host_for_plugin("net.sf.openfx.Shadertoy");
	assert_ne!(main, compat);
	assert_eq!(compat, host_for_plugin("net.sf.cimg.CImgBilateral"));
	assert_eq!(main, host_for_plugin("org.quercus.test-plugin"));
	let contexts = |host: *mut OfxHost| {
		// SAFETY: both fixtures point to process-lifetime hosts with a PropertySet.
		unsafe { read_contexts(&*(*host).host.cast::<PropertySet>()) }
	};
	let mut expected = contexts(main);
	assert!(expected.iter().any(|s| s == TRACKER));
	expected.retain(|s| s != TRACKER);
	assert_eq!(contexts(compat), expected);
	assert!(contexts(main).iter().any(|s| s == TRACKER));
}

#[test]
fn registration_respects_the_contexts_advertised_to_each_plugin() {
	unsafe extern "C" fn entry(
		_: *const c_char,
		handle: *const c_void,
		_: *mut c_void,
		_: *mut c_void,
	) -> c_int {
		if !handle.is_null() {
			// SAFETY: build_plugin supplies a live descriptor on Describe.
			let props = unsafe { &*crate::suites::tag::strip(handle as *mut c_void) };
			props.define(
				PROP_SUPPORTED_CONTEXTS,
				vec![
					Value::String(cs(TRACKER)),
					Value::String(cs("OfxImageEffectContextFilter")),
				],
			);
			props.set_one(
				PROP_OVERLAY_INTERACT_V1,
				Value::Pointer(entry_ok as *const () as *mut c_void),
			);
		}
		status::OK
	}
	let cache = test_cache();
	let api = cs("OfxImageEffectPluginAPI");
	for (name, tracker) in [
		("net.sf.openfx.test", false),
		("net.sf.cimg.test", false),
		("org.quercus.test", true),
	] {
		let identifier = cs(name);
		let mut ofx = raw_ofx_plugin(
			Some(&api),
			1,
			Some(&identifier),
			Some(noop_set_host),
			Some(entry),
		);
		let plugin = unsafe {
			cache.build_plugin(
				&mut ofx,
				std::ptr::null_mut(),
				Path::new("contexts.ofx.bundle"),
			)
		}
		.unwrap();
		assert!(plugin
			.contexts
			.iter()
			.any(|s| s == "OfxImageEffectContextFilter"));
		assert_eq!(plugin.contexts.iter().any(|s| s == TRACKER), tracker);
	}
}
