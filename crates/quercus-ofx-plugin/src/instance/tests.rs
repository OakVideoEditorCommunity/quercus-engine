use super::*;
use crate::descriptor::{ClipDescriptor, EffectDescriptor};
use crate::image::{BitDepth, Components, Image};
use crate::param::{ChangeReason, ParamDef, ParamInstance};
use crate::property::Value as PropValue;
use crate::suites::status;
use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn cs(s: &str) -> CString {
	CString::new(s).unwrap()
}

fn action_is(action: *const c_char, name: &str) -> bool {
	!action.is_null() && unsafe { std::ffi::CStr::from_ptr(action) }.to_bytes() == name.as_bytes()
}

fn prop_string(props: &PropertySet, name: &str) -> Option<String> {
	match props.get(name, 0) {
		Some(PropValue::String(s)) => Some(s.to_string_lossy().into_owned()),
		_ => None,
	}
}

unsafe extern "C" fn entry_ok(
	_: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	status::OK
}

unsafe extern "C" fn entry_default(
	_: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	status::REPLY_DEFAULT
}

unsafe extern "C" fn entry_err(
	_: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	status::ERR_FATAL
}

fn param_set(defs: Vec<ParamDef>) -> ParamSetInstance {
	ParamSetInstance {
		params: defs
			.into_iter()
			.map(|d| Box::new(ParamInstance::from_def(d)))
			.collect(),
	}
}

fn clip(name: &str) -> ClipInstance {
	ClipInstance::from_descriptor(&ClipDescriptor::new(name))
}

fn make_instance_with(
	entry: crate::host::EntryPoint,
	params: ParamSetInstance,
	clips: Vec<ClipInstance>,
) -> Arc<Instance> {
	let plugin = Arc::new(Plugin {
		identifier: "test.instance".into(),
		version: (1, 0),
		bundle_path: std::path::PathBuf::new(),
		contexts: vec![],
		descriptor: EffectDescriptor::new(),
		lib: std::ptr::null_mut(),
		entry,
		ofx_plugin: std::ptr::null_mut(),
		unloaded: AtomicBool::new(false),
	});
	Arc::new(Instance {
		props: PropertySet::new(),
		plugin,
		context: "OfxImageEffectContextFilter".into(),
		params,
		clips: clips.into_iter().map(Box::new).collect(),
		node_identity: AtomicUsize::new(0),
		destroyed: AtomicBool::new(false),
		sequence_range: Mutex::new(None),
		creation_project: Default::default(),
		cuda_sequence: Mutex::new(None),
		progress_cb: Mutex::new(None),
		cancel: AtomicBool::new(false),
		edit: Mutex::new(EditTransaction::new()),
		lifecycle: Mutex::new(LifecycleState::new()),
		render_lock: Mutex::new(()),
		interact: Mutex::new(None),
	})
}

fn make_instance(entry: crate::host::EntryPoint, clips: Vec<ClipInstance>) -> Arc<Instance> {
	make_instance_with(entry, param_set(vec![]), clips)
}

static UNSAFE_RENDER_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static UNSAFE_RENDER_OVERLAPPED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn entry_track_unsafe_render(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_RENDER) {
		let previous = UNSAFE_RENDER_ACTIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
		if previous != 0 {
			UNSAFE_RENDER_OVERLAPPED.store(true, std::sync::atomic::Ordering::SeqCst);
		}
		std::thread::sleep(std::time::Duration::from_millis(30));
		UNSAFE_RENDER_ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
	}
	status::OK
}

fn scale() -> RenderScale {
	RenderScale { x: 1.0, y: 1.0 }
}

fn window() -> OfxRectD {
	OfxRectD {
		x1: 0.0,
		y1: 0.0,
		x2: 2.0,
		y2: 2.0,
	}
}

fn out_image() -> Arc<Image> {
	Arc::new(Image::allocate(BitDepth::Float, Components::Rgba, window()))
}

// ---- parameter edit transaction --------------------------------------

#[test]
fn edit_transaction_nesting_and_multi() {
	use quercus_undo::undocommand::UndoCommand;
	let inst = make_instance(entry_ok, vec![]);
	assert!(!inst.in_edit());

	// Nested begin: the first entry resets the transaction state.
	inst.edit_begin();
	inst.edit_begin();
	inst.submit_undo_command(UndoCommand::from_closures(|| {}, || {}), "one");
	{
		let e = inst.edit.lock().unwrap_or_else(|e| e.into_inner());
		assert_eq!(e.depth, 2);
		assert_eq!(e.param_count, 1);
		assert_eq!(e.first_label, "one");
		assert_eq!(e.multi.as_ref().expect("multi").multi_child_count(), 1);
	}
	inst.submit_undo_command(UndoCommand::from_closures(|| {}, || {}), "two");
	{
		let e = inst.edit.lock().unwrap_or_else(|e| e.into_inner());
		assert_eq!(e.multi.as_ref().expect("multi").multi_child_count(), 2);
		assert_eq!(e.first_label, "one", "first label preserved");
	}
	// Inner end: still inside the transaction, the multi is kept.
	inst.edit_end();
	assert!(inst.in_edit());
	// Outer end: redo and clear.
	inst.edit_end();
	assert!(!inst.in_edit());
	{
		let e = inst.edit.lock().unwrap_or_else(|e| e.into_inner());
		assert!(e.multi.is_none());
		assert_eq!(e.param_count, 0);
		assert!(e.first_label.is_empty());
	}
	// end outside a transaction: depth does not go out of bounds.
	inst.edit_end();

	// A new transaction counts afresh (the first entry takes the reset branch).
	inst.edit_begin();
	{
		let e = inst.edit.lock().unwrap_or_else(|e| e.into_inner());
		assert!(e.multi.is_none());
		assert_eq!(e.param_count, 0);
	}
	inst.edit_end();

	// Submit outside a transaction → redo immediately.
	let ran = Arc::new(AtomicBool::new(false));
	let flag = ran.clone();
	inst.submit_undo_command(
		UndoCommand::from_closures(
			move || flag.store(true, std::sync::atomic::Ordering::Relaxed),
			|| {},
		),
		"solo",
	);
	assert!(ran.load(std::sync::atomic::Ordering::Relaxed));
}

// ---- clip preferences -------------------------------------------------

unsafe extern "C" fn entry_prefs_wrong_types(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	out_args: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_GET_CLIP_PREFERENCES) {
		let out = unsafe { &*(out_args as *const PropertySet) };
		out.define(
			&crate::host::clip_pref_prop(crate::host::CLIP_PREF_COMPONENTS, "Output"),
			vec![PropValue::Int(1)],
		);
		out.define(
			&crate::host::clip_pref_prop(crate::host::CLIP_PREF_DEPTH, "Output"),
			vec![PropValue::Int(1)],
		);
		out.define(
			&crate::host::clip_pref_prop(crate::host::CLIP_PREF_PAR, "Output"),
			vec![PropValue::String(cs("x"))],
		);
		out.set_one(crate::host::PROP_FRAME_RATE, PropValue::Int(30));
		out.set_one(crate::host::PROP_FIELD_ORDER, PropValue::Int(1));
	}
	status::OK
}

#[test]
fn clip_preferences_default_and_reply_default_paths() {
	let inst = make_instance(entry_ok, vec![clip("Source"), clip("Output")]);
	let prefs = inst.get_clip_preferences().expect("default negotiation");
	assert_eq!(prefs.output_components, "OfxImageComponentRGBA");
	assert_eq!(prefs.output_bit_depth, "OfxBitDepthFloat");
	assert_eq!(prefs.pixel_aspect_ratio, 1.0);
	// The plugin writes nothing back → the default project frame rate is 24.
	assert_eq!(prefs.frame_rate, 24.0);
	assert_eq!(prefs.field, "");
	// per-clip feed-back (components/bit depth/PAR).
	let source = inst.clips.iter().find(|c| c.name == "Source").unwrap();
	assert_eq!(
		prop_string(&source.props, crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS).as_deref(),
		Some("OfxImageComponentRGBA")
	);
	assert_eq!(
		prop_string(&source.props, crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH).as_deref(),
		Some("OfxBitDepthFloat")
	);
	assert!(matches!(
		source.props.get("OfxImagePropPixelAspectRatio", 0),
		Some(PropValue::Double(d)) if d == 1.0
	));

	// ReplyDefault is accepted as well.
	let inst = make_instance(entry_default, vec![clip("Output")]);
	assert!(inst.get_clip_preferences().is_ok());
	// Failure status → Err.
	let inst = make_instance(entry_err, vec![clip("Output")]);
	assert!(inst.get_clip_preferences().is_err());
}

#[test]
fn clip_preferences_wrong_out_types_fall_back() {
	let inst = make_instance(entry_prefs_wrong_types, vec![clip("Output")]);
	let prefs = inst
		.get_clip_preferences()
		.expect("wrong types should fall back");
	assert_eq!(prefs.output_components, "OfxImageComponentRGBA");
	assert_eq!(prefs.output_bit_depth, "OfxBitDepthFloat");
	assert_eq!(prefs.pixel_aspect_ratio, 1.0);
	assert_eq!(prefs.frame_rate, 24.0);
	assert_eq!(prefs.field, "");
}

unsafe extern "C" fn entry_prefs_unpremultiplied(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	out_args: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_GET_CLIP_PREFERENCES) {
		let out = unsafe { &*(out_args as *const PropertySet) };
		out.set_one(
			crate::host::PROP_PREMULT,
			PropValue::String(cs("OfxImageAlphaUnPremultiplied")),
		);
	}
	status::OK
}

#[test]
fn clip_preferences_propagates_premultiplication() {
	let inst = make_instance(
		entry_prefs_unpremultiplied,
		vec![clip("Source"), clip("Output")],
	);
	inst.get_clip_preferences().expect("negotiation");
	for props in [&inst.props, &inst.clips[0].props, &inst.clips[1].props] {
		assert_eq!(
			prop_string(props, crate::host::PROP_PREMULT).as_deref(),
			Some("OfxImageAlphaUnPremultiplied")
		);
	}
}

// ---- region of definition / interest ---------------------------------

unsafe extern "C" fn entry_rod_ok(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	out_args: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_GET_ROD) {
		let out = unsafe { &*(out_args as *const PropertySet) };
		out.define(
			crate::host::PROP_ROD,
			vec![
				PropValue::Double(1.0),
				PropValue::Double(2.0),
				PropValue::Double(3.0),
				PropValue::Double(4.0),
			],
		);
	}
	status::OK
}

unsafe extern "C" fn entry_roi_source(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	out_args: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_GET_ROI) {
		let out = unsafe { &*(out_args as *const PropertySet) };
		out.define(
			"OfxImageEffectPropRegionOfInterest_Source",
			vec![
				PropValue::Double(1.0),
				PropValue::Double(2.0),
				PropValue::Double(3.0),
				PropValue::Double(4.0),
			],
		);
	}
	status::OK
}

#[test]
fn region_of_definition_and_roi_paths() {
	let inst = make_instance(entry_rod_ok, vec![]);
	let rod = inst.get_region_of_definition(0.5, scale()).expect("rod");
	assert_eq!((rod.x1, rod.y1, rod.x2, rod.y2), (1.0, 2.0, 3.0, 4.0));
	let inst = make_instance(entry_err, vec![]);
	assert!(inst.get_region_of_definition(0.0, scale()).is_err());

	let inst = make_instance(entry_roi_source, vec![clip("Source"), clip("Output")]);
	let region = OfxRectD {
		x1: 10.0,
		y1: 11.0,
		x2: 12.0,
		y2: 13.0,
	};
	let rois = inst
		.get_regions_of_interest(0.0, scale(), region)
		.expect("rois");
	assert_eq!(rois.len(), 2);
	assert_eq!(
		(rois[0].x1, rois[0].y1, rois[0].x2, rois[0].y2),
		(1.0, 2.0, 3.0, 4.0)
	);
	// Untouched clips retain the requested canonical region.
	assert_eq!(
		(rois[1].x1, rois[1].y1, rois[1].x2, rois[1].y2),
		(10., 11., 12., 13.)
	);
	let inst = make_instance(entry_err, vec![clip("Source")]);
	assert!(inst.get_regions_of_interest(0.0, scale(), region).is_err());
}

// ---- isIdentity -------------------------------------------------------

unsafe extern "C" fn entry_identity_source(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	out_args: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_IS_IDENTITY) {
		let out = unsafe { &*(out_args as *const PropertySet) };
		out.set_one(crate::param::PROP_NAME, PropValue::String(cs("Source")));
		out.set_one(crate::host::PROP_TIME, PropValue::Double(2.5));
	}
	status::OK
}

unsafe extern "C" fn entry_identity_time_int(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	out_args: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_IS_IDENTITY) {
		let out = unsafe { &*(out_args as *const PropertySet) };
		out.set_one(crate::param::PROP_NAME, PropValue::String(cs("Source")));
		out.set_one(crate::host::PROP_TIME, PropValue::Int(3));
	}
	status::OK
}

#[test]
fn is_identity_paths() {
	let inst = make_instance(entry_identity_source, vec![]);
	let (time, name) = inst.is_identity(0.0).unwrap().expect("identity");
	assert_eq!(time, 2.5);
	assert_eq!(name, "Source");

	// Pass-through time is not a Double → falls back to the input time.
	let inst = make_instance(entry_identity_time_int, vec![]);
	let (time, name) = inst.is_identity(1.25).unwrap().expect("identity");
	assert_eq!(time, 1.25);
	assert_eq!(name, "Source");

	// Empty identity → None.
	let inst = make_instance(entry_ok, vec![]);
	assert!(inst.is_identity(0.0).unwrap().is_none());
	// Plugin failure → treated as not identity (not fatal).
	let inst = make_instance(entry_err, vec![]);
	assert!(inst.is_identity(0.0).unwrap().is_none());
}

// ---- render / render_gl ----------------------------------------------

unsafe extern "C" fn progress_cb(_: f64, _: *mut c_void) -> c_int {
	0
}

struct NoopUi;
impl crate::progress::UiProgressReporter for NoopUi {
	fn update(&mut self, _progress: f64) -> bool {
		true
	}
}

struct FakeGpu;
impl quercus_core::backend::GpuContextLike for FakeGpu {
	fn kind(&self) -> quercus_core::backend::BackendKind {
		quercus_core::backend::BackendKind::Cpu
	}
	fn destroy_texture(&self, _token: u64) {}
	fn upload(
		&self,
		_token: u64,
		_frame: &quercus_core::texture::Frame,
	) -> quercus_render::error::Result<()> {
		Ok(())
	}
	fn download(&self, _token: u64) -> quercus_render::error::Result<quercus_core::texture::Frame> {
		Ok(quercus_core::texture::Frame::new())
	}
	fn blit(
		&self,
		_src: u64,
		_dst: u64,
		_processor: Option<&quercus_core::color::ColorProcessor>,
	) -> quercus_render::error::Result<()> {
		Ok(())
	}
}

fn fake_renderer() -> crate::render::Renderer {
	Arc::new(FakeGpu)
}

struct FakeCudaMemory {
	bytes: Vec<u8>,
	drops: Arc<AtomicUsize>,
}

impl crate::host::CudaMemory for FakeCudaMemory {
	fn device_ptr(&self) -> u64 {
		0x1234_5678
	}

	fn download(&self, _: Option<*mut c_void>) -> crate::error::Result<Vec<u8>> {
		Ok(self.bytes.clone())
	}
}

impl Drop for FakeCudaMemory {
	fn drop(&mut self) {
		self.drops
			.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	}
}

fn cuda_output_with_counter() -> (Arc<crate::image::CudaImage>, Arc<AtomicUsize>) {
	let output = out_image();
	let drops = Arc::new(AtomicUsize::new(0));
	let cuda = Arc::new(crate::image::CudaImage::from_image_with_memory(
		&output,
		Arc::new(FakeCudaMemory {
			bytes: output.data.clone(),
			drops: drops.clone(),
		}),
	));
	(cuda, drops)
}

fn fake_cuda_allocation(
	bytes: &[u8],
	_stream: Option<*mut c_void>,
) -> Arc<dyn crate::host::CudaMemory> {
	Arc::new(FakeCudaMemory {
		bytes: bytes.to_vec(),
		drops: Arc::new(AtomicUsize::new(0)),
	})
}

fn fake_cuda_zeroed(size: usize, _stream: Option<*mut c_void>) -> Arc<dyn crate::host::CudaMemory> {
	fake_cuda_allocation(&vec![0; size], None)
}

fn fake_cuda_factory(activate: fn() -> crate::error::Result<()>) -> crate::host::CudaTestFactory {
	crate::host::CudaTestFactory {
		capabilities: crate::host::CudaCapabilities {
			render: true,
			stream: false,
		},
		activate,
		from_bytes: fake_cuda_allocation,
		zeroed: fake_cuda_zeroed,
		synchronize: |_| Ok(()),
		stream_create: || Ok(None),
	}
}

fn install_fake_cuda_action() -> crate::host::CudaTestFactoryGuard {
	crate::host::CudaTestFactoryGuard::new(fake_cuda_factory(|| Ok(())))
}

static CUDA_EARLY_EXIT_SYNCS: AtomicUsize = AtomicUsize::new(0);

fn count_cuda_early_exit_sync(_: Option<*mut c_void>) -> crate::error::Result<()> {
	CUDA_EARLY_EXIT_SYNCS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
	Ok(())
}

#[test]
fn render_paths_and_progress_reporters() {
	// facade cancel flag → the entry short-circuits immediately.
	let inst = make_instance(entry_err, vec![]);
	inst.cancel
		.store(true, std::sync::atomic::Ordering::Relaxed);
	assert!(inst.render(0.0, scale(), window(), out_image()).is_err());

	// facade progress-callback branch.
	let inst = make_instance(entry_ok, vec![]);
	*inst.progress_cb.lock().unwrap_or_else(|e| e.into_inner()) = Some((progress_cb, 0));
	inst.render(0.0, scale(), window(), out_image())
		.expect("render with callback");

	// UI factory branch (no callback + factory registered).
	static FACTORY_LOCK: Mutex<()> = Mutex::new(());
	let _g = FACTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	crate::progress::set_reporter_factory(Some(Arc::new(|_, _| Box::new(NoopUi))));
	let inst = make_instance(entry_ok, vec![]);
	let result = inst.render(0.0, scale(), window(), out_image());
	crate::progress::set_reporter_factory(None);
	result.expect("render with UI factory");

	// Plugin render fails → Err.
	let inst = make_instance(entry_err, vec![]);
	assert!(inst.render(0.0, scale(), window(), out_image()).is_err());

	// CUDA uses the same action path without OpenGL attach/detach.
	let _cuda_factory = install_fake_cuda_action();
	let inst = make_instance(entry_ok, vec![]);
	let (cuda, drops) = cuda_output_with_counter();
	inst.render_cuda(
		0.0,
		scale(),
		window(),
		cuda.clone(),
		Some(0x1234_usize as *mut c_void),
	)
	.expect("CUDA render");
	assert_eq!(drops.load(std::sync::atomic::Ordering::Relaxed), 0);
	drop(cuda);
	assert_eq!(drops.load(std::sync::atomic::Ordering::Relaxed), 1);

	let inst = make_instance(entry_err, vec![]);
	let (cuda, drops) = cuda_output_with_counter();
	let err = inst
		.render_cuda(
			0.0,
			scale(),
			window(),
			cuda.clone(),
			Some(0x1234_usize as *mut c_void),
		)
		.unwrap_err();
	assert_eq!(err.ofx_status(), Some(status::ERR_FATAL));
	drop(cuda);
	assert_eq!(drops.load(std::sync::atomic::Ordering::Relaxed), 1);

	let inst = make_instance(entry_ok, vec![]);
	inst.cancel
		.store(true, std::sync::atomic::Ordering::Relaxed);
	let (cuda, drops) = cuda_output_with_counter();
	assert!(inst
		.render_cuda(0.0, scale(), window(), cuda.clone(), None)
		.is_err());
	drop(cuda);
	assert_eq!(drops.load(std::sync::atomic::Ordering::Relaxed), 1);

	// in-args: both GL switch states.
	let gl = inst.render_in_args(0.0, scale(), window(), RenderMode::OpenGl, None);
	assert!(matches!(
		gl.get(crate::host::PROP_GL_ENABLED, 0),
		Some(PropValue::Int(1))
	));
	let cpu = inst.render_in_args(0.0, scale(), window(), RenderMode::Cpu, None);
	assert!(matches!(
		cpu.get(crate::host::PROP_GL_ENABLED, 0),
		Some(PropValue::Int(0))
	));
}

#[test]
fn cuda_sync_failure_does_not_replace_plugin_ofx_status() {
	let mut factory = fake_cuda_factory(|| Ok(()));
	factory.synchronize = |_| {
		Err(crate::error::Error::Failed(
			"injected CUDA synchronization failure".into(),
		))
	};
	let _cuda = crate::host::CudaTestFactoryGuard::new(factory);
	let inst = make_instance(entry_err, vec![]);
	let (cuda, _) = cuda_output_with_counter();
	let err = inst
		.render_cuda(0.0, scale(), window(), cuda, None)
		.expect_err("plug-in error must be preserved");
	assert_eq!(err.ofx_status(), Some(status::ERR_FATAL));
}

#[test]
fn cuda_early_exits_synchronize_pending_output_work() {
	let mut factory = fake_cuda_factory(|| Ok(()));
	factory.synchronize = count_cuda_early_exit_sync;
	let _cuda = crate::host::CudaTestFactoryGuard::new(factory);
	let stream = 0x1234_usize as *mut c_void;

	CUDA_EARLY_EXIT_SYNCS.store(0, std::sync::atomic::Ordering::SeqCst);
	let inst = make_instance(entry_ok, vec![]);
	inst.cancel
		.store(true, std::sync::atomic::Ordering::Relaxed);
	let (cuda, _) = cuda_output_with_counter();
	assert!(inst
		.render_cuda(0.0, scale(), window(), cuda, Some(stream))
		.is_err());
	assert_eq!(
		CUDA_EARLY_EXIT_SYNCS.load(std::sync::atomic::Ordering::SeqCst),
		1
	);

	CUDA_EARLY_EXIT_SYNCS.store(0, std::sync::atomic::Ordering::SeqCst);
	let inst = make_instance(entry_ok, vec![]);
	inst.begin_sequence_render(OfxRangeD { min: 0.0, max: 1.0 })
		.expect("CPU sequence");
	let (cuda, _) = cuda_output_with_counter();
	assert!(matches!(
		inst.render_cuda(0.0, scale(), window(), cuda, Some(stream)),
		Err(crate::error::Error::State)
	));
	assert_eq!(
		CUDA_EARLY_EXIT_SYNCS.load(std::sync::atomic::Ordering::SeqCst),
		1
	);
}

#[test]
fn render_unsafe_is_serialized_across_instances_of_the_same_effect() {
	UNSAFE_RENDER_ACTIVE.store(0, std::sync::atomic::Ordering::SeqCst);
	UNSAFE_RENDER_OVERLAPPED.store(false, std::sync::atomic::Ordering::SeqCst);
	let first = make_instance(entry_track_unsafe_render, vec![]);
	let second = make_instance(entry_track_unsafe_render, vec![]);
	for inst in [&first, &second] {
		inst.plugin.descriptor.props.set_one(
			crate::host::PROP_RENDER_THREAD_SAFETY,
			PropValue::String(cs(crate::host::RENDER_UNSAFE)),
		);
	}
	std::thread::scope(|scope| {
		for inst in [&first, &second] {
			scope.spawn(move || {
				inst.render(0.0, scale(), window(), out_image())
					.expect("unsafe render");
			});
		}
	});
	assert!(!UNSAFE_RENDER_OVERLAPPED.load(std::sync::atomic::Ordering::SeqCst));
}

fn assert_render_mode_args(
	props: &PropertySet,
	gl: i32,
	cuda: i32,
	expected_stream: Option<*mut c_void>,
) {
	assert!(matches!(
		props.get(crate::host::PROP_GL_ENABLED, 0),
		Some(PropValue::Int(value)) if value == gl
	));
	assert!(matches!(
		props.get(crate::host::PROP_CUDA_RENDER_ENABLED, 0),
		Some(PropValue::Int(value)) if value == cuda
	));
	match expected_stream {
		Some(stream) => assert!(matches!(
			props.get(crate::host::PROP_CUDA_STREAM, 0),
			Some(PropValue::Pointer(value)) if value == stream
		)),
		None => assert!(props.get(crate::host::PROP_CUDA_STREAM, 0).is_none()),
	}
}

#[test]
fn cuda_render_args_follow_ofx_contract() {
	let inst = make_instance(entry_ok, vec![]);
	let stream = 0x1234_usize as *mut c_void;
	for args in [
		inst.render_in_args(0.0, scale(), window(), RenderMode::Cpu, Some(stream)),
		Instance::sequence_in_args(
			OfxRangeD { min: 1.0, max: 2.0 },
			RenderMode::Cpu,
			Some(stream),
		),
	] {
		assert_render_mode_args(&args, 0, 0, None);
	}
	for args in [
		inst.render_in_args(0.0, scale(), window(), RenderMode::OpenGl, None),
		Instance::sequence_in_args(OfxRangeD { min: 1.0, max: 2.0 }, RenderMode::OpenGl, None),
	] {
		assert_render_mode_args(&args, 1, 0, None);
	}
	for args in [
		inst.render_in_args(0.0, scale(), window(), RenderMode::Cuda, Some(stream)),
		Instance::sequence_in_args(
			OfxRangeD { min: 1.0, max: 2.0 },
			RenderMode::Cuda,
			Some(stream),
		),
	] {
		assert_render_mode_args(&args, 0, 1, Some(stream));
	}

	let without_stream = inst.render_in_args(0.0, scale(), window(), RenderMode::Cuda, None);
	assert_render_mode_args(&without_stream, 0, 1, None);
	let null_stream = Instance::sequence_in_args(
		OfxRangeD { min: 1.0, max: 2.0 },
		RenderMode::Cuda,
		Some(std::ptr::null_mut()),
	);
	assert_render_mode_args(&null_stream, 0, 1, None);
}

unsafe extern "C" fn entry_gl_attach_fails(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_GL_CONTEXT_ATTACHED) {
		status::ERR_FATAL
	} else {
		status::OK
	}
}

unsafe extern "C" fn entry_gl_render_fails(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_RENDER) {
		status::ERR_FATAL
	} else {
		status::OK
	}
}

#[test]
fn render_gl_paths() {
	// Success: attach → render → detach; empty bit-depth list → default F32.
	let inst = make_instance(entry_ok, vec![]);
	inst.render_gl(
		0.0,
		scale(),
		window(),
		fake_renderer(),
		crate::render::Texture::dummy(),
		Some(7),
	)
	.expect("GL render");
	assert!(crate::suites::gl_ctx().is_none(), "GL context cleaned up");

	// Plugin declares an F32 bit-depth list → pick takes the hit branch.
	let inst = make_instance(entry_ok, vec![]);
	inst.plugin.descriptor.props.define(
		crate::host::PROP_GL_PIXEL_DEPTH,
		vec![PropValue::String(cs("OfxBitDepthFloat"))],
	);
	inst.render_gl(
		0.0,
		scale(),
		window(),
		fake_renderer(),
		crate::render::Texture::dummy(),
		None,
	)
	.expect("GL render with declared bit depth");

	// attach fails → cleanup + Err.
	let inst = make_instance(entry_gl_attach_fails, vec![]);
	assert!(inst
		.render_gl(
			0.0,
			scale(),
			window(),
			fake_renderer(),
			crate::render::Texture::dummy(),
			None,
		)
		.is_err());
	assert!(crate::suites::gl_ctx().is_none());

	// render fails → detach is still sent + Err.
	let inst = make_instance(entry_gl_render_fails, vec![]);
	assert!(inst
		.render_gl(
			0.0,
			scale(),
			window(),
			fake_renderer(),
			crate::render::Texture::dummy(),
			None,
		)
		.is_err());

	// Cancel → the entry short-circuits immediately.
	let inst = make_instance(entry_ok, vec![]);
	inst.cancel
		.store(true, std::sync::atomic::Ordering::Relaxed);
	assert!(inst
		.render_gl(
			0.0,
			scale(),
			window(),
			fake_renderer(),
			crate::render::Texture::dummy(),
			None,
		)
		.is_err());
}

// ---- output colourspace ----------------------------------------------

unsafe extern "C" fn entry_colourspace_value(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	out_args: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_GET_OUTPUT_COLOURSPACE) {
		let out = unsafe { &*(out_args as *const PropertySet) };
		out.set_one(
			crate::host::PROP_CLIP_COLOURSPACE,
			PropValue::String(cs("ACEScg")),
		);
	}
	status::OK
}

unsafe extern "C" fn entry_colourspace_cross(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	out_args: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_GET_OUTPUT_COLOURSPACE) {
		let out = unsafe { &*(out_args as *const PropertySet) };
		out.set_one(
			crate::host::PROP_CLIP_COLOURSPACE,
			PropValue::String(cs("OfxColourspace_Source")),
		);
	}
	status::OK
}

unsafe extern "C" fn entry_colourspace_int(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	out_args: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_GET_OUTPUT_COLOURSPACE) {
		let out = unsafe { &*(out_args as *const PropertySet) };
		out.set_one(crate::host::PROP_CLIP_COLOURSPACE, PropValue::Int(1));
	}
	status::OK
}

#[test]
fn output_colourspace_paths() {
	// OK + a direct value.
	let inst = make_instance(
		entry_colourspace_value,
		vec![clip("Source"), clip("Output")],
	);
	assert_eq!(
		inst.get_output_colourspace(&["sRGB".to_string()]).unwrap(),
		"ACEScg"
	);
	// Write back to the Output clip.
	inst.set_output_colourspace("sRGB");
	assert_eq!(
		prop_string(
			&inst
				.clips
				.iter()
				.find(|c| c.name == "Output")
				.unwrap()
				.props,
			crate::host::PROP_CLIP_COLOURSPACE
		)
		.as_deref(),
		Some("sRGB")
	);

	// A cross-reference resolves to the referenced clip's actual colour space.
	let inst = make_instance(
		entry_colourspace_cross,
		vec![clip("Source"), clip("Output")],
	);
	let expected = prop_string(&inst.clips[0].props, crate::host::PROP_CLIP_COLOURSPACE).unwrap();
	assert_eq!(inst.get_output_colourspace(&[]).unwrap(), expected);
	// The referenced clip's colour-space type mismatches → the reference string
	// is returned unchanged.
	inst.clips[0]
		.props
		.set_one(crate::host::PROP_CLIP_COLOURSPACE, PropValue::Int(1));
	assert_eq!(
		inst.get_output_colourspace(&[]).unwrap(),
		"OfxColourspace_Source"
	);
	// Unknown referenced clip / non-reference returned unchanged.
	assert_eq!(
		inst.resolve_colourspace("OfxColourspace_Nope".into()),
		"OfxColourspace_Nope"
	);
	assert_eq!(inst.resolve_colourspace("sRGB".into()), "sRGB");

	// OK but empty value → Err; OK but not a String → Err.
	let inst = make_instance(entry_ok, vec![clip("Output")]);
	assert!(inst.get_output_colourspace(&[]).is_err());
	let inst = make_instance(entry_colourspace_int, vec![clip("Output")]);
	assert!(inst.get_output_colourspace(&[]).is_err());

	// ReplyDefault: the first input clip's colour space.
	let inst = make_instance(entry_default, vec![clip("Source"), clip("Output")]);
	let expected = prop_string(&inst.clips[0].props, crate::host::PROP_CLIP_COLOURSPACE).unwrap();
	assert_eq!(inst.get_output_colourspace(&[]).unwrap(), expected);
	// No input clip → empty string.
	let inst = make_instance(entry_default, vec![clip("Output")]);
	assert_eq!(inst.get_output_colourspace(&[]).unwrap(), "");
	// The input clip has no colourspace property → empty string.
	let inst = make_instance(entry_default, vec![clip("Source")]);
	inst.clips[0]
		.props
		.remove(crate::host::PROP_CLIP_COLOURSPACE);
	assert_eq!(inst.get_output_colourspace(&[]).unwrap(), "");

	// Any other status code → Err.
	let inst = make_instance(entry_err, vec![clip("Output")]);
	assert!(inst.get_output_colourspace(&[]).is_err());

	// No Output clip → set_output_colourspace is a no-op.
	let inst = make_instance(entry_ok, vec![clip("Source")]);
	inst.set_output_colourspace("x");
}

// ---- sequence render --------------------------------------------------

unsafe extern "C" fn entry_begin_fails(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_BEGIN_SEQUENCE) {
		status::ERR_FATAL
	} else {
		status::OK
	}
}

unsafe extern "C" fn entry_end_fails(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_END_SEQUENCE) {
		status::ERR_FATAL
	} else {
		status::OK
	}
}

#[test]
fn sequence_render_paths() {
	let range = OfxRangeD {
		min: 1.0,
		max: 10.0,
	};

	let inst = make_instance(entry_ok, vec![]);
	inst.begin_sequence_render(range).expect("begin");
	assert_eq!(
		inst.sequence_range
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.map(|r| r.min),
		Some(1.0)
	);
	inst.end_sequence_render(range).expect("end");
	assert!(inst
		.sequence_range
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.is_none());

	// GL variant (in args carry OpenGLEnabled).
	let inst = make_instance(entry_ok, vec![]);
	inst.begin_sequence_render_gl(range).expect("gl begin");
	inst.end_sequence_render_gl(range).expect("gl end");

	let inst = make_instance(entry_default, vec![]);
	inst.begin_sequence_render_cuda(range, None)
		.expect("ReplyDefault begin");
	inst.end_sequence_render_cuda(range)
		.expect("ReplyDefault end");

	// CUDA variant owns its sequence state until the end action.
	let inst = make_instance(entry_ok, vec![]);
	inst.begin_sequence_render_cuda(range, None)
		.expect("CUDA begin");
	assert!(inst.cuda_sequence_active());
	let fallback = 0x1234_usize as *mut c_void;
	assert!(inst.cuda_stream_for_action(Some(fallback)).is_none());
	inst.end_sequence_render_cuda(range).expect("CUDA end");
	assert!(!inst.cuda_sequence_active());
	assert_eq!(inst.cuda_stream_for_action(Some(fallback)), Some(fallback));

	let inst = make_instance(entry_ok, vec![]);
	inst.begin_sequence_render_cuda(range, None)
		.expect("first CUDA begin");
	assert!(matches!(
		inst.begin_sequence_render_cuda(range, None),
		Err(crate::error::Error::State)
	));
	assert!(matches!(
		inst.render(0.0, scale(), window(), out_image()),
		Err(crate::error::Error::State)
	));
	inst.end_sequence_render_cuda(range)
		.expect("end after rejected begin");

	let inst = make_instance(entry_begin_fails, vec![]);
	assert!(inst.begin_sequence_render_cuda(range, None).is_err());
	assert!(!inst.cuda_sequence_active());
	assert!(inst
		.sequence_range
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.is_none());

	let inst = make_instance(entry_ok, vec![]);
	inst.begin_sequence_render_cuda(range, None)
		.expect("CUDA begin before destruction");
	inst.notify_destroy();
	assert!(!inst.cuda_sequence_active());

	// Failure status → Err (end still clears the range after dispatch).
	let inst = make_instance(entry_begin_fails, vec![]);
	assert!(inst.begin_sequence_render(range).is_err());
	let inst = make_instance(entry_end_fails, vec![]);
	inst.begin_sequence_render(range)
		.expect("begin before failed end");
	assert!(inst.end_sequence_render(range).is_err());
	assert!(inst
		.sequence_range
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.is_none());

	// A wrong-mode end is rejected before taking the active sequence.
	let inst = make_instance(entry_ok, vec![]);
	inst.begin_sequence_render(range).expect("CPU begin");
	assert!(matches!(
		inst.end_sequence_render_cuda(range),
		Err(crate::error::Error::State)
	));
	assert_eq!(inst.sequence_mode(), Some(RenderMode::Cpu));
	assert!(inst
		.sequence_range
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.is_some());
	inst.end_sequence_render(range)
		.expect("matching end after wrong-mode rejection");

	// in-args: both GL switch states.
	let gl = Instance::sequence_in_args(range, RenderMode::OpenGl, None);
	assert!(matches!(
		gl.get(crate::host::PROP_GL_ENABLED, 0),
		Some(PropValue::Int(1))
	));
	let cpu = Instance::sequence_in_args(range, RenderMode::Cpu, None);
	assert!(matches!(
		cpu.get(crate::host::PROP_GL_ENABLED, 0),
		Some(PropValue::Int(0))
	));
}

#[test]
fn cuda_end_context_failure_preserves_sequence_for_retry() {
	fn fail_activation() -> crate::error::Result<()> {
		Err(crate::error::Error::Failed(
			"injected CUDA activation failure".into(),
		))
	}

	let _cuda = install_fake_cuda_action();
	let inst = make_instance(entry_ok, vec![]);
	let range = OfxRangeD { min: 1.0, max: 2.0 };
	inst.begin_sequence_render_cuda(range, None)
		.expect("CUDA begin");
	{
		let _failure = crate::host::CudaTestFactoryGuard::new(fake_cuda_factory(fail_activation));
		assert!(inst.end_sequence_render_cuda(range).is_err());
		assert_eq!(inst.sequence_mode(), Some(RenderMode::Cuda));
		assert!(inst
			.sequence_range
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.is_some());
	}
	inst.end_sequence_render_cuda(range)
		.expect("CUDA end after context recovery");
	assert_eq!(inst.sequence_mode(), None);
	assert!(inst
		.sequence_range
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.is_none());
}

// ---- instanceChanged / interact --------------------------------------

static LIFECYCLE_EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static LIFECYCLE_TEST_LOCK: Mutex<()> = Mutex::new(());

unsafe extern "C" fn entry_record_lifecycle(
	action: *const c_char,
	_: *const c_void,
	in_args: *mut c_void,
	_: *mut c_void,
) -> c_int {
	let lifecycle = [
		crate::host::ACTION_PURGE_CACHES,
		crate::host::ACTION_SYNC_PRIVATE_DATA,
		crate::host::ACTION_BEGIN_INSTANCE_CHANGED,
		crate::host::ACTION_INSTANCE_CHANGED,
		crate::host::ACTION_END_INSTANCE_CHANGED,
		crate::host::ACTION_BEGIN_INSTANCE_EDIT,
		crate::host::ACTION_END_INSTANCE_EDIT,
	];
	let Some(action) = lifecycle.into_iter().find(|name| action_is(action, name)) else {
		return status::OK;
	};
	let mut event = action.to_string();
	if !in_args.is_null() {
		let props = unsafe { &*(in_args as *const PropertySet) };
		if let Some(reason) = prop_string(props, crate::host::PROP_CHANGE_REASON) {
			event.push('|');
			event.push_str(&reason);
		}
	}
	LIFECYCLE_EVENTS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.push(event);
	status::OK
}

fn lifecycle_events() -> Vec<String> {
	LIFECYCLE_EVENTS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clone()
}

#[test]
fn lifecycle_scopes_nest_and_close_in_order() {
	let _guard = LIFECYCLE_TEST_LOCK
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	LIFECYCLE_EVENTS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clear();
	let inst = make_instance(entry_record_lifecycle, vec![]);
	inst.purge_caches().expect("purge action");
	inst.sync_private_data().expect("sync action");

	{
		let outer = inst
			.instance_changed_scope(ChangeReason::UserEdited)
			.expect("outer change scope");
		{
			let _nested = inst
				.instance_changed_scope(ChangeReason::PluginEdited)
				.expect("nested change scope");
			inst.instance_changed("gain", ChangeReason::PluginEdited, 1.0, scale())
				.expect("nested change");
		}
		inst.instance_changed("mode", ChangeReason::UserEdited, 2.0, scale())
			.expect("outer change");
		drop(outer);
	}
	assert_eq!(
		lifecycle_events(),
		vec![
			"OfxActionPurgeCaches",
			"OfxActionSyncPrivateData",
			"OfxActionBeginInstanceChanged|OfxChangeUserEdited",
			"OfxActionInstanceChanged|OfxChangePluginEdited",
			"OfxActionInstanceChanged|OfxChangeUserEdited",
			"OfxActionEndInstanceChanged|OfxChangeUserEdited",
		]
	);

	LIFECYCLE_EVENTS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clear();
	let first = inst.instance_edit_scope().expect("first editor");
	let second = inst.instance_edit_scope().expect("second editor");
	drop(first);
	assert_eq!(lifecycle_events(), vec!["OfxActionBeginInstanceEdit"]);
	second.finish().expect("last editor closes");
	assert_eq!(
		lifecycle_events(),
		vec!["OfxActionBeginInstanceEdit", "OfxActionEndInstanceEdit"]
	);
	assert_eq!(inst.lifecycle.lock().unwrap().instance_changed_depth, 0);
	assert_eq!(inst.lifecycle.lock().unwrap().instance_edit_depth, 0);
}

fn overlay_owner(
	entry: crate::host::EntryPoint,
	clips: Vec<ClipInstance>,
) -> Arc<RefBox<Instance>> {
	Arc::new(RefBox {
		refs: std::sync::atomic::AtomicU32::new(1),
		value: Arc::into_inner(make_instance(entry, clips)).unwrap(),
	})
}

#[test]
fn interact_create_and_destroy_bracket_instance_edit() {
	let _guard = LIFECYCLE_TEST_LOCK
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	LIFECYCLE_EVENTS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clear();
	let inst = overlay_owner(entry_record_lifecycle, vec![]);
	inst.value.plugin.descriptor.props.set_one(
		crate::host::PROP_OVERLAY_INTERACT_V2,
		PropValue::Pointer(entry_record_lifecycle as *const () as *mut c_void),
	);
	let interact = inst.new_interact().expect("overlay interact");
	assert_eq!(interact.create_instance(), status::OK);
	assert_eq!(lifecycle_events(), vec!["OfxActionBeginInstanceEdit"]);
	assert!(
		inst.new_interact().is_none(),
		"cannot replace a live overlay"
	);
	interact.destroy();
	assert!(inst.value.interact().is_none());
	let next = inst.new_interact().unwrap();
	interact.destroy();
	assert!(Arc::ptr_eq(&next, &inst.value.interact().unwrap()));
	assert_eq!(interact.create_instance(), status::ERR_BAD_HANDLE);
	assert_eq!(
		lifecycle_events(),
		vec!["OfxActionBeginInstanceEdit", "OfxActionEndInstanceEdit"]
	);
}

#[test]
fn interact_teardown_balances_edit_on_owner_drop_and_concurrent_destroy() {
	let _guard = LIFECYCLE_TEST_LOCK
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	for concurrent in [false, true] {
		LIFECYCLE_EVENTS.lock().unwrap().clear();
		let inst = overlay_owner(entry_record_lifecycle, vec![]);
		inst.value.plugin.descriptor.props.set_one(
			crate::host::PROP_OVERLAY_INTERACT_V2,
			PropValue::Pointer(entry_record_lifecycle as *const () as *mut c_void),
		);
		let interact = inst.new_interact().unwrap();
		assert_eq!(interact.create_instance(), status::OK);
		if concurrent {
			let barrier = std::sync::Barrier::new(2);
			std::thread::scope(|scope| {
				scope.spawn(|| {
					barrier.wait();
					interact.destroy();
				});
				barrier.wait();
				drop(inst);
			});
		} else {
			drop(inst);
		}
		interact.destroy();
		assert_eq!(interact.create_instance(), status::ERR_BAD_HANDLE);
		assert_eq!(interact.idle(), status::ERR_BAD_HANDLE);
		assert_eq!(
			lifecycle_events(),
			vec!["OfxActionBeginInstanceEdit", "OfxActionEndInstanceEdit"]
		);
	}
}

#[test]
fn lifecycle_reply_default_and_unmatched_end() {
	let inst = make_instance(entry_default, vec![]);
	inst.purge_caches().expect("purge ReplyDefault");
	inst.sync_private_data().expect("sync ReplyDefault");
	inst.instance_changed_scope(ChangeReason::TimeChanged)
		.expect("change ReplyDefault")
		.finish()
		.expect("change end ReplyDefault");
	inst.instance_edit_scope()
		.expect("edit ReplyDefault")
		.finish()
		.expect("edit end ReplyDefault");
	assert!(matches!(
		inst.end_lifecycle_scope(LifecycleScope::InstanceChanged),
		Err(crate::error::Error::State)
	));
	assert!(matches!(
		inst.end_lifecycle_scope(LifecycleScope::InstanceEdit),
		Err(crate::error::Error::State)
	));
}

unsafe extern "C" fn entry_fail_end_changed(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_END_INSTANCE_CHANGED) {
		status::ERR_FATAL
	} else {
		status::OK
	}
}

#[test]
fn lifecycle_failures_preserve_status_and_reset_depth() {
	let inst = make_instance(entry_err, vec![]);
	for result in [
		inst.purge_caches(),
		inst.sync_private_data(),
		inst.instance_changed_scope(ChangeReason::UserEdited)
			.map(|_| ()),
		inst.instance_edit_scope().map(|_| ()),
	] {
		assert!(matches!(
			result,
			Err(crate::error::Error::OfxAction {
				status: status::ERR_FATAL,
				..
			})
		));
	}
	assert_eq!(inst.lifecycle.lock().unwrap().instance_changed_depth, 0);
	assert_eq!(inst.lifecycle.lock().unwrap().instance_edit_depth, 0);

	let inst = make_instance(entry_fail_end_changed, vec![]);
	let error = inst
		.instance_changed_scope(ChangeReason::UserEdited)
		.expect("begin succeeds")
		.finish()
		.expect_err("end failure is returned");
	assert_eq!(error.ofx_status(), Some(status::ERR_FATAL));
	assert_eq!(inst.lifecycle.lock().unwrap().instance_changed_depth, 0);
}

static LIFECYCLE_ENTRY_CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn entry_count_lifecycle(
	_: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	LIFECYCLE_ENTRY_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
	status::OK
}

#[test]
fn lifecycle_destroyed_and_unloaded_instances_do_not_touch_entry() {
	LIFECYCLE_ENTRY_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
	let inst = make_instance(entry_count_lifecycle, vec![]);
	inst.destroyed
		.store(true, std::sync::atomic::Ordering::SeqCst);
	assert!(matches!(
		inst.purge_caches(),
		Err(crate::error::Error::State)
	));
	assert!(matches!(
		inst.instance_changed_scope(ChangeReason::UserEdited),
		Err(crate::error::Error::State)
	));
	inst.destroyed
		.store(false, std::sync::atomic::Ordering::SeqCst);
	inst.plugin
		.unloaded
		.store(true, std::sync::atomic::Ordering::SeqCst);
	assert!(matches!(
		inst.sync_private_data(),
		Err(crate::error::Error::State)
	));
	assert!(matches!(
		inst.instance_edit_scope(),
		Err(crate::error::Error::State)
	));
	assert_eq!(
		LIFECYCLE_ENTRY_CALLS.load(std::sync::atomic::Ordering::SeqCst),
		0
	);
}

static CHANGED_REASONS: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "C" fn entry_record_reason(
	action: *const c_char,
	_: *const c_void,
	in_args: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_INSTANCE_CHANGED) {
		let props = unsafe { &*(in_args as *const PropertySet) };
		if let Some(PropValue::String(s)) = props.get(crate::host::PROP_CHANGE_REASON, 0) {
			CHANGED_REASONS
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.push(s.to_string_lossy().into_owned());
		}
	}
	status::OK
}

#[test]
fn instance_changed_reasons_and_failure() {
	CHANGED_REASONS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clear();
	let inst = make_instance(entry_record_reason, vec![]);
	inst.instance_changed("gain", ChangeReason::UserEdited, 0.0, scale())
		.unwrap();
	inst.instance_changed("gain", ChangeReason::PluginEdited, 0.0, scale())
		.unwrap();
	inst.instance_changed("gain", ChangeReason::TimeChanged, 0.0, scale())
		.unwrap();
	assert_eq!(
		*CHANGED_REASONS.lock().unwrap_or_else(|e| e.into_inner()),
		vec![
			"OfxChangeUserEdited".to_string(),
			"OfxChangePluginEdited".to_string(),
			"OfxChangeTime".to_string(),
		]
	);

	let inst = make_instance(entry_err, vec![]);
	assert!(inst
		.instance_changed("gain", ChangeReason::UserEdited, 0.0, scale())
		.is_err());
}

static CHANGE_ACTIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static CHANGE_OUT_ARGS_NULL: AtomicBool = AtomicBool::new(true);

unsafe extern "C" fn entry_record_change_protocol(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	out_args: *mut c_void,
) -> c_int {
	CHANGE_OUT_ARGS_NULL.store(
		CHANGE_OUT_ARGS_NULL.load(Ordering::SeqCst) && out_args.is_null(),
		Ordering::SeqCst,
	);
	CHANGE_ACTIONS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.push(
			unsafe { std::ffi::CStr::from_ptr(action) }
				.to_string_lossy()
				.into_owned(),
		);
	status::OK
}

#[test]
fn instance_changed_uses_begin_end_brackets_and_null_out_args() {
	CHANGE_ACTIONS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clear();
	CHANGE_OUT_ARGS_NULL.store(true, Ordering::SeqCst);
	let inst = make_instance(entry_record_change_protocol, vec![]);
	inst.instance_changed("gain", ChangeReason::UserEdited, 0.0, scale())
		.unwrap();
	assert_eq!(
		*CHANGE_ACTIONS.lock().unwrap_or_else(|e| e.into_inner()),
		vec![
			crate::host::ACTION_BEGIN_INSTANCE_CHANGED,
			crate::host::ACTION_INSTANCE_CHANGED,
			crate::host::ACTION_END_INSTANCE_CHANGED,
		]
	);
	assert!(CHANGE_OUT_ARGS_NULL.load(Ordering::SeqCst));
}

static REENTRANT_CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn entry_reentrant_edit(
	action: *const c_char,
	handle: *const c_void,
	_in_args: *mut c_void,
	_out_args: *mut c_void,
) -> c_int {
	if !action_is(action, crate::host::ACTION_INSTANCE_CHANGED) {
		return status::OK;
	}
	let call = REENTRANT_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
	if call != 1 {
		return status::OK;
	}
	let suite = crate::suites::param::suite_v1();
	let name = CString::new("gain").unwrap();
	let mut param = std::ptr::null_mut();
	let status = unsafe {
		(suite.param_get_handle)(
			handle as *mut c_void,
			name.as_ptr(),
			&mut param,
			std::ptr::null_mut(),
		)
	};
	if status != 0 {
		return status;
	}
	unsafe { (suite.param_set_value)(param, 1.0_f64) }
}

#[test]
fn instance_changed_reentrant_edit_is_queued() {
	REENTRANT_CALLS.store(0, Ordering::SeqCst);
	let inst = make_instance_with(
		entry_reentrant_edit,
		param_set(vec![ParamDef::new("gain", crate::param::TYPE_DOUBLE)]),
		vec![],
	);
	let param = inst.params.find("gain").unwrap();
	crate::suites::param::register_param_owner(&param.props as *const _ as usize, &inst);
	inst.instance_changed("gain", ChangeReason::PluginEdited, 0.0, scale())
		.unwrap();
	assert_eq!(REENTRANT_CALLS.load(Ordering::SeqCst), 2);
	assert_eq!(
		inst.params.find("gain").unwrap().get(),
		crate::param::ParamValue::Double([1.0, 0.0, 0.0], 1)
	);
	crate::suites::param::unregister_params_of(&inst.props as *const _ as usize);
}

#[test]
fn time_changed_is_deduplicated_per_instance() {
	CHANGED_REASONS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clear();
	let inst = make_instance(entry_record_reason, vec![]);
	inst.time_changed("gain", 0.5, scale()).unwrap();
	inst.time_changed("gain", 0.5, scale()).unwrap();
	inst.time_changed("color", 0.5, scale()).unwrap();
	inst.time_changed("gain", 0.5, scale()).unwrap();
	inst.time_changed("gain", 1.0, scale()).unwrap();
	assert_eq!(
		CHANGED_REASONS
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.iter()
			.filter(|reason| reason.as_str() == "OfxChangeTime")
			.count(),
		3
	);
}

// Keep independent callback counts isolated while each test can still spawn workers.
static CHANGE_COUNTER_TEST_LOCK: Mutex<()> = Mutex::new(());
static CONCURRENT_CHANGED_CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn entry_count_concurrent_changes(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if action_is(action, crate::host::ACTION_INSTANCE_CHANGED) {
		CONCURRENT_CHANGED_CALLS.fetch_add(1, Ordering::SeqCst);
	}
	status::OK
}

#[test]
fn concurrent_instance_changed_does_not_drop_queued_events() {
	let _guard = CHANGE_COUNTER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	CONCURRENT_CHANGED_CALLS.store(0, Ordering::SeqCst);
	let inst = make_instance(entry_count_concurrent_changes, vec![]);
	let mut workers = Vec::new();
	for worker in 0..4 {
		let inst = inst.clone();
		workers.push(std::thread::spawn(move || {
			for event in 0..8 {
				inst.instance_changed(
					&format!("param-{worker}-{event}"),
					ChangeReason::PluginEdited,
					0.0,
					scale(),
				)
				.unwrap();
			}
		}));
	}
	for worker in workers {
		worker.join().unwrap();
	}
	assert_eq!(CONCURRENT_CHANGED_CALLS.load(Ordering::SeqCst), 4 * 8);
}

#[test]
fn change_drain_allows_64_and_recovers_after_aborted_queues() {
	let _guard = CHANGE_COUNTER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	CONCURRENT_CHANGED_CALLS.store(0, Ordering::SeqCst);
	let inst = make_instance(entry_count_concurrent_changes, vec![]);
	let key = &inst.props as *const _ as usize;
	let event = |index| PendingChange {
		param_name: format!("param-{index}"),
		reason: ChangeReason::PluginEdited,
		time: 0.0,
		scale: scale(),
	};
	{
		let mut guard = changes().lock().unwrap();
		let state = guard.entry(key).or_insert_with(ChangeState::new);
		state.dispatching = true;
		state.pending = (0..64).map(event).collect();
	}
	inst.drain_changes(key).unwrap();
	assert_eq!(CONCURRENT_CHANGED_CALLS.load(Ordering::SeqCst), 64);
	{
		let mut guard = changes().lock().unwrap();
		let state = guard.entry(key).or_insert_with(ChangeState::new);
		state.dispatching = true;
		state.pending = (0..65).map(event).collect();
	}
	assert!(inst.drain_changes(key).is_err());
	assert!(changes().lock().unwrap()[&key].pending.is_empty());
	assert!(inst
		.instance_changed("bad\0name", ChangeReason::PluginEdited, 0.0, scale())
		.is_err());
	inst.instance_changed("valid", ChangeReason::PluginEdited, 0.0, scale())
		.unwrap();
	assert_eq!(CONCURRENT_CHANGED_CALLS.load(Ordering::SeqCst), 129);
}

unsafe extern "C" fn overlay_default(
	_: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	status::REPLY_DEFAULT
}

#[test]
fn new_interact_and_describe_paths() {
	// Not created → interact None / describe BadHandle.
	let inst = overlay_owner(entry_ok, vec![]);
	assert!(inst.value.interact().is_none());
	assert_eq!(inst.value.describe_interact(), status::ERR_BAD_HANDLE);

	// ReplyDefault with no overlay declared → no interact.
	let inst = overlay_owner(entry_default, vec![]);
	assert!(inst.new_interact().is_none());

	// The main entry alone does not declare an interact.
	let inst = overlay_owner(entry_ok, vec![]);
	assert!(inst.new_interact().is_none());

	// A declared overlay entry uses the official describe/create sequence.
	let inst = overlay_owner(entry_ok, vec![]);
	inst.value.plugin.descriptor.props.set_one(
		crate::host::PROP_OVERLAY_INTERACT_V2,
		PropValue::Pointer(entry_ok as *const () as *mut c_void),
	);
	let interact = inst.new_interact().expect("new_interact");
	assert_eq!(inst.value.describe_interact(), status::OK);
	assert!(inst.value.interact().is_some());
	assert_eq!(Arc::strong_count(&interact), 2);

	// Overlay entry declared + ReplyDefault → still creates (official
	// describe/create sequence).
	let inst = overlay_owner(overlay_default, vec![]);
	inst.value.plugin.descriptor.props.set_one(
		crate::host::PROP_OVERLAY_INTERACT_V2,
		PropValue::Pointer(overlay_default as *const () as *mut c_void),
	);
	assert!(inst.new_interact().is_some());
	assert_eq!(inst.value.describe_interact(), status::REPLY_DEFAULT);
}

// ---- read_rect --------------------------------------------------------

#[test]
fn read_rect_rejects_wrong_types_and_missing() {
	let props = PropertySet::new();
	assert!(read_rect(&props, "missing").is_none());
	props.define(
		"r",
		vec![
			PropValue::Int(1),
			PropValue::Double(2.0),
			PropValue::Double(3.0),
			PropValue::Double(4.0),
		],
	);
	assert!(read_rect(&props, "r").is_none());
	props.define(
		"r",
		vec![
			PropValue::Double(1.0),
			PropValue::Int(2),
			PropValue::Double(3.0),
			PropValue::Double(4.0),
		],
	);
	assert!(read_rect(&props, "r").is_none());
	props.define(
		"r",
		vec![
			PropValue::Double(1.0),
			PropValue::Double(2.0),
			PropValue::Int(3),
			PropValue::Double(4.0),
		],
	);
	assert!(read_rect(&props, "r").is_none());
	props.define(
		"r",
		vec![
			PropValue::Double(1.0),
			PropValue::Double(2.0),
			PropValue::Double(3.0),
			PropValue::Int(4),
		],
	);
	assert!(read_rect(&props, "r").is_none());
	props.define(
		"r",
		vec![
			PropValue::Double(1.0),
			PropValue::Double(2.0),
			PropValue::Double(3.0),
			PropValue::Double(4.0),
		],
	);
	assert_eq!(read_rect(&props, "r").map(|r| r.x2), Some(3.0));
}

// ---- trace probes -----------------------------------------------------

/// Trace-probe branches enabled by QUERCUS_OFX_TRACE (logging for clip
/// prefs/RoD/RoI/isIdentity and the isIdentity failure path).
///
/// The probe's only effect besides the normal action result is a trace
/// line on stderr (no test-installable sink), so each call is pinned by
/// its return value; the env override is restored before the assertions
/// run so a failing expectation cannot leak `QUERCUS_OFX_TRACE` into the
/// next serialized test.
#[test]
fn trace_probe_branches() {
	static TRACE_LOCK: Mutex<()> = Mutex::new(());
	let _g = TRACE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let prev = std::env::var_os("QUERCUS_OFX_TRACE");
	std::env::set_var("QUERCUS_OFX_TRACE", "1");

	let inst = make_instance(entry_ok, vec![clip("Source"), clip("Output")]);
	let prefs = inst.get_clip_preferences();
	let rod = inst.get_region_of_definition(0.0, scale());
	let region = OfxRectD {
		x1: 1.0,
		y1: 2.0,
		x2: 3.0,
		y2: 4.0,
	};
	let rois = inst.get_regions_of_interest(0.0, scale(), region);
	let identity = inst.is_identity(0.0);
	let bad = make_instance(entry_err, vec![]);
	let bad_identity = bad.is_identity(0.0);

	match prev {
		Some(v) => std::env::set_var("QUERCUS_OFX_TRACE", v),
		None => std::env::remove_var("QUERCUS_OFX_TRACE"),
	}

	// entry_ok writes nothing back: every negotiated value stays at the
	// host pre-set default, which is what the probe branch observes.
	let prefs = prefs.expect("entry_ok answers OK");
	assert_eq!(prefs.output_components, "OfxImageComponentRGBA");
	assert_eq!(prefs.output_bit_depth, "OfxBitDepthFloat");
	assert_eq!(prefs.pixel_aspect_ratio, 1.0);
	assert_eq!(prefs.frame_rate, 24.0);
	assert_eq!(prefs.field, "");

	let rod = rod.expect("getRoD answers OK");
	assert_eq!(
		(rod.x1, rod.y1, rod.x2, rod.y2),
		(0.0, 0.0, 0.0, 0.0),
		"an untouched pre-defined RoD stays at the zero default"
	);

	// The plugin leaves the pre-defined per-clip ROI properties alone:
	// unmodified inputs inherit the requested canonical region.
	let rois = rois.expect("getRoI answers OK");
	assert_eq!(rois.len(), 2, "one RoI per clip");
	assert!(
		rois.iter()
			.all(|r| (r.x1, r.y1, r.x2, r.y2) == (1.0, 2.0, 3.0, 4.0)),
		"untouched RoIs inherit the requested region: {rois:?}"
	);

	// entry_ok leaves kOfxPropName empty: an OK action
	// without an identity declaration means "not an identity".
	assert!(
		identity.expect("isIdentity answers OK").is_none(),
		"an empty identity property means render"
	);

	// entry_err fails the action: the failure is logged and answered
	// None (never propagated as an error).
	assert!(
		bad_identity
			.expect("failed isIdentity is tolerated")
			.is_none(),
		"a failed isIdentity falls back to render"
	);
}

#[test]
fn alpha_only_inputs_negotiate_one_channel() {
	let mask = clip("Mask");
	mask.props.define(
		crate::descriptor::CLIP_SUPPORTED_COMPONENTS,
		vec![PropValue::String(
			CString::new("OfxImageComponentAlpha").unwrap(),
		)],
	);
	let inst = make_instance(entry_ok, vec![mask, clip("Output")]);
	inst.get_clip_preferences().unwrap();
	assert_eq!(inst.clips[0].negotiated_channels(), 1);
	assert_eq!(inst.clips[1].negotiated_channels(), 4);
}
