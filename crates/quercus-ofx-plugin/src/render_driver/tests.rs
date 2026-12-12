use super::*;
use crate::descriptor::{ClipDescriptor, EffectDescriptor};
use crate::error::Error;
use crate::instance::Instance;
use crate::param::{ParamDef, ParamInstance, ParamSetInstance, ParamValue};
use crate::property::{PropertySet, Value};

fn cs(s: &str) -> std::ffi::CString {
	std::ffi::CString::new(s).unwrap()
}

struct FakeCudaMemory {
	bytes: Vec<u8>,
}

impl crate::host::CudaMemory for FakeCudaMemory {
	fn device_ptr(&self) -> u64 {
		0x1234_5678
	}

	fn synchronize(&self, _: Option<*mut std::ffi::c_void>) -> crate::error::Result<()> {
		Ok(())
	}

	fn download(&self, _: Option<*mut std::ffi::c_void>) -> crate::error::Result<Vec<u8>> {
		Ok(self.bytes.clone())
	}
}

fn fake_from_bytes(bytes: &[u8]) -> std::sync::Arc<dyn crate::host::CudaMemory> {
	std::sync::Arc::new(FakeCudaMemory {
		bytes: bytes.to_vec(),
	})
}

fn fake_zeroed(
	size: usize,
	stream: Option<*mut std::ffi::c_void>,
) -> std::sync::Arc<dyn crate::host::CudaMemory> {
	LAST_ZERO_STREAM.with(|last| last.set(stream.map_or(0, |stream| stream as usize)));
	std::sync::Arc::new(FakeCudaMemory {
		bytes: vec![0; size],
	})
}

thread_local! {
	static LAST_ZERO_STREAM: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn fake_cuda_synchronize(_stream: Option<*mut std::ffi::c_void>) -> crate::error::Result<()> {
	Ok(())
}

fn no_fake_cuda_stream() -> crate::error::Result<Option<*mut std::ffi::c_void>> {
	Ok(None)
}

fn fail_fake_cuda_stream() -> crate::error::Result<Option<*mut std::ffi::c_void>> {
	Err(Error::Failed("injected stream creation failure".into()))
}

fn install_cuda_test_environment() -> crate::host::CudaTestFactoryGuard {
	crate::host::CudaTestFactoryGuard::new(crate::host::CudaTestFactory {
		capabilities: crate::host::CudaCapabilities {
			render: true,
			stream: false,
		},
		activate: || Ok(()),
		from_bytes: fake_from_bytes,
		zeroed: fake_zeroed,
		synchronize: fake_cuda_synchronize,
		stream_create: no_fake_cuda_stream,
	})
}

fn f32_frame(w: i32, h: i32, fill: f32) -> crate::render::Frame {
	let params = render::VideoParams {
		width: w,
		height: h,
		format: render::PIXEL_FORMAT_F32,
		..Default::default()
	};
	let mut frame = crate::render::Frame::new();
	frame.set_video_params(params);
	assert!(frame.allocate());
	for c in frame.data.as_chunks_mut::<4>().0 {
		c.copy_from_slice(&fill.to_le_bytes());
	}
	frame
}

fn f32_texture(w: i32, h: i32, fill: f32) -> Texture {
	Texture::wrap_frame(f32_frame(w, h, fill))
}

fn u8_texture(w: i32, h: i32) -> Texture {
	let params = render::VideoParams {
		width: w,
		height: h,
		format: render::PIXEL_FORMAT_U8,
		..Default::default()
	};
	let pixels = vec![0u8; w as usize * h as usize * 4];
	render::texture_create(&params, &pixels, 0).expect("U8 texture should be creatable")
}

fn f32_image(w: i32, h: i32, fill: f32) -> Image {
	let mut img = Image::allocate(
		crate::image::BitDepth::Float,
		crate::image::Components::Rgba,
		OfxRectD {
			x1: 0.0,
			y1: 0.0,
			x2: w as f64,
			y2: h as f64,
		},
	);
	for c in img.data.as_mut_slice().as_chunks_mut::<4>().0 {
		c.copy_from_slice(&fill.to_le_bytes());
	}
	img
}

/// Test entry point: impersonate plugin behavior using the test.*
/// configuration in the instance props. The instance handle (offset 0) is
/// the configuration store, avoiding global state shared between tests.
unsafe extern "C" fn test_entry(
	action: *const std::ffi::c_char,
	handle: *const std::ffi::c_void,
	in_args: *mut std::ffi::c_void,
	out_args: *mut std::ffi::c_void,
) -> std::ffi::c_int {
	let action_name = unsafe { std::ffi::CStr::from_ptr(action) }
		.to_string_lossy()
		.into_owned();
	let inst_props = unsafe { &*(crate::suites::tag::strip(handle as *mut std::ffi::c_void)) };
	let out_args = unsafe { &*(out_args as *const PropertySet) };
	if matches!(
		inst_props.get("test.record_actions", 0),
		Some(Value::Int(1))
	) {
		let label = if action_name == crate::host::ACTION_BEGIN_SEQUENCE {
			Some("begin")
		} else if action_name == crate::host::ACTION_END_SEQUENCE {
			Some("end")
		} else if action_name == crate::host::ACTION_RENDER {
			Some("render")
		} else {
			None
		};
		if let Some(label) = label {
			let mode = if in_args.is_null() {
				"unknown"
			} else {
				let args = unsafe { &*(in_args as *const PropertySet) };
				if matches!(
					args.get(crate::host::PROP_CUDA_RENDER_ENABLED, 0),
					Some(Value::Int(1))
				) {
					"cuda"
				} else if matches!(
					args.get(crate::host::PROP_GL_ENABLED, 0),
					Some(Value::Int(1))
				) {
					"gl"
				} else {
					"cpu"
				}
			};
			let entry = format!("{label}.{mode};");
			let previous = match inst_props.get("test.action_log", 0) {
				Some(Value::String(value)) => value.to_string_lossy().into_owned(),
				_ => String::new(),
			};
			inst_props.set_one(
				"test.action_log",
				Value::String(cs(&format!("{previous}{entry}"))),
			);
		}
	}
	if action_name == crate::host::ACTION_GET_CLIP_PREFERENCES {
		if let Some(Value::String(comps)) = inst_props.get("test.components", 0) {
			out_args.set_one(
				&crate::host::clip_pref_prop(crate::host::CLIP_PREF_COMPONENTS, "Output"),
				Value::String(comps.clone()),
			);
		}
		if let Some(Value::String(depth)) = inst_props.get("test.depth", 0) {
			out_args.set_one(
				&crate::host::clip_pref_prop(crate::host::CLIP_PREF_DEPTH, "Output"),
				Value::String(depth.clone()),
			);
		}
	} else if action_name == crate::host::ACTION_IS_IDENTITY {
		if let Some(Value::String(clip)) = inst_props.get("test.identity_clip", 0) {
			if !clip.to_string_lossy().is_empty() {
				out_args.set_one(crate::param::PROP_NAME, Value::String(clip.clone()));
				if let Some(Value::Double(t)) = inst_props.get("test.identity_time", 0) {
					out_args.set_one(crate::host::PROP_TIME, Value::Double(t));
				}
			}
		}
	} else if action_name == crate::host::ACTION_RENDER {
		let in_args = unsafe { &*(in_args as *const PropertySet) };
		let render_calls = match inst_props.get("test.render_calls", 0) {
			Some(Value::Int(value)) => value + 1,
			_ => 1,
		};
		inst_props.set_one("test.render_calls", Value::Int(render_calls));
		if let Some(Value::Int(enabled)) = in_args.get(crate::host::PROP_CUDA_RENDER_ENABLED, 0) {
			inst_props.set_one("test.cuda_enabled", Value::Int(enabled));
			if enabled == 1 {
				if let Some(Value::Int(status)) = inst_props.get("test.cuda_fail_status", 0) {
					return status;
				}
			}
		}
		// GL failure injection: only for GL-mode render (in args carry OpenGLEnabled=1).
		let gl_enabled = matches!(
			in_args.get(crate::host::PROP_GL_ENABLED, 0),
			Some(Value::Int(1))
		);
		if gl_enabled && matches!(inst_props.get("test.gl_fail", 0), Some(Value::Int(1))) {
			return crate::suites::status::FAILED;
		}
		if let Some(Value::Int(st)) = inst_props.get("test.render_status", 0) {
			return st;
		}
		if matches!(inst_props.get("test.serialize", 0), Some(Value::Int(1))) {
			let (lock, ready) = &*SERIALIZATION_STATE;
			let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
			state.active += 1;
			if state.active > 1 {
				state.overlapped = true;
				ready.notify_all();
			} else {
				let wait = std::time::Duration::from_millis(100);
				let (new_state, _) = ready
					.wait_timeout_while(state, wait, |state| state.active < 2)
					.unwrap_or_else(|e| e.into_inner());
				state = new_state;
			}
			drop(state);
			std::thread::sleep(std::time::Duration::from_millis(5));
			let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
			state.active -= 1;
			if let Some(Value::Double(time)) = in_args.get(crate::host::PROP_TIME, 0) {
				state.observed.push(time);
			}
		}
	}
	crate::suites::status::OK
}

#[derive(Default)]
struct SerializationState {
	active: usize,
	overlapped: bool,
	observed: Vec<f64>,
}

static SERIALIZATION_STATE: std::sync::LazyLock<(
	std::sync::Mutex<SerializationState>,
	std::sync::Condvar,
)> = std::sync::LazyLock::new(|| {
	(
		std::sync::Mutex::new(SerializationState::default()),
		std::sync::Condvar::new(),
	)
});

#[allow(clippy::vec_box)] // ParamSetInstance's field type is exactly Vec<Box<ParamInstance>>.
fn make_instance(
	desc_props: Vec<(&'static str, Value)>,
	inst_props: Vec<(&'static str, Value)>,
	clips: &[&str],
	params: Vec<Box<ParamInstance>>,
) -> Instance {
	let desc = EffectDescriptor::new();
	for (k, v) in desc_props {
		desc.props.set_one(k, v);
	}
	let props = PropertySet::new();
	for (k, v) in inst_props {
		props.set_one(k, v);
	}
	Instance {
		props,
		plugin: std::sync::Arc::new(crate::host::Plugin {
			identifier: "org.quercus.test-render-driver".into(),
			version: (1, 0),
			bundle_path: std::path::PathBuf::new(),
			contexts: vec![],
			descriptor: desc,
			lib: std::ptr::null_mut(),
			entry: test_entry,
			ofx_plugin: std::ptr::null_mut(),
			unloaded: std::sync::atomic::AtomicBool::new(false),
		}),
		context: "OfxImageEffectContextFilter".into(),
		params: ParamSetInstance { params },
		clips: clips
			.iter()
			.map(|n| {
				Box::new(crate::clip::ClipInstance::from_descriptor(
					&ClipDescriptor::new(n),
				))
			})
			.collect(),
		node_identity: std::sync::atomic::AtomicUsize::new(0),
		// Set the destroy gate: test instances do not send destroyInstance to the fake plugin on drop.
		destroyed: std::sync::atomic::AtomicBool::new(true),
		sequence_range: std::sync::Mutex::new(None),
		cuda_sequence: std::sync::Mutex::new(None),
		progress_cb: std::sync::Mutex::new(None),
		cancel: std::sync::atomic::AtomicBool::new(false),
		edit: std::sync::Mutex::new(crate::instance::EditTransaction::new()),
		render_lock: std::sync::Mutex::new(()),
		interact: std::sync::Mutex::new(None),
	}
}

fn job(dst: Texture, src: Option<Texture>) -> RenderJob {
	RenderJob {
		time: 0.0,
		dst,
		src,
		effect_input_id: Some("Source".into()),
		inputs: Vec::new(),
		values: Vec::new(),
		animations: Vec::new(),
		renderer: None,
		clear_destination: false,
		interactive: false,
	}
}

fn window(w: f64, h: f64) -> OfxRectD {
	OfxRectD {
		x1: 0.0,
		y1: 0.0,
		x2: w,
		y2: h,
	}
}

fn first_pixel(tex: &Texture) -> [f32; 4] {
	let frame = render::texture_get_frame(tex).unwrap();
	let mut out = [0f32; 4];
	for (i, v) in out.iter_mut().enumerate() {
		*v = f32::from_le_bytes(frame.data[i * 4..i * 4 + 4].try_into().unwrap());
	}
	out
}

/// RenderJob::default: default values for all fields.
#[test]
fn render_job_default() {
	let j = RenderJob::default();
	assert_eq!(j.time, 0.0);
	assert!(j.dst.is_dummy());
	assert!(j.src.is_none());
	assert!(j.effect_input_id.is_none());
	assert!(j.inputs.is_empty());
	assert!(j.values.is_empty());
	assert!(j.renderer.is_none());
	assert!(!j.clear_destination);
	assert!(!j.interactive);
}

/// read_dst: rejects non-F32; Invalid on 0 size; returns w/h normally.
#[test]
fn read_dst_validation() {
	let u8tex = u8_texture(2, 2);
	assert!(matches!(read_dst(&u8tex), Err(Error::Failed(_))));

	let params = render::VideoParams {
		format: render::PIXEL_FORMAT_F32,
		..Default::default()
	};
	let mut frame = crate::render::Frame::new();
	frame.set_video_params(params);
	let zero = Texture::wrap_frame(frame);
	assert!(matches!(read_dst(&zero), Err(Error::Invalid)));

	let (p, w, h) = read_dst(&f32_texture(3, 2, 0.0)).unwrap();
	assert_eq!((p.width, p.height), (3, 2));
	assert_eq!((w, h), (3.0, 2.0));
}

/// pixel_aspect: falls back to 1.0 when den == 0, otherwise the ratio.
#[test]
fn pixel_aspect_zero_den_falls_back() {
	let mut p = render::VideoParams {
		pixel_aspect_num: 4,
		pixel_aspect_den: 0,
		..Default::default()
	};
	assert_eq!(pixel_aspect(&p), 1.0);
	p.pixel_aspect_num = 3;
	p.pixel_aspect_den = 2;
	assert_eq!(pixel_aspect(&p), 1.5);
}

/// plugin_supports_opengl: true for "true"/"needed"; false otherwise, when
/// missing, or when not a string.
#[test]
fn plugin_supports_opengl_matrix() {
	let inst = make_instance(vec![], vec![], &[], vec![]);
	assert!(!plugin_supports_opengl(&inst), "missing property -> false");

	inst.plugin.descriptor.props.set_one(
		crate::host::PROP_GL_RENDER_SUPPORTED,
		Value::String(cs("true")),
	);
	assert!(plugin_supports_opengl(&inst));
	inst.plugin.descriptor.props.set_one(
		crate::host::PROP_GL_RENDER_SUPPORTED,
		Value::String(cs("needed")),
	);
	assert!(plugin_supports_opengl(&inst));
	inst.plugin.descriptor.props.set_one(
		crate::host::PROP_GL_RENDER_SUPPORTED,
		Value::String(cs("false")),
	);
	assert!(!plugin_supports_opengl(&inst));
	inst.plugin
		.descriptor
		.props
		.set_one(crate::host::PROP_GL_RENDER_SUPPORTED, Value::Int(1));
	assert!(!plugin_supports_opengl(&inst), "non-string value -> false");
}

#[test]
fn cuda_capabilities_read_current_instance_props() {
	let inst = make_instance(
		vec![
			(
				crate::host::PROP_CUDA_RENDER_SUPPORTED,
				Value::String(cs("false")),
			),
			(
				crate::host::PROP_CUDA_STREAM_SUPPORTED,
				Value::String(cs("false")),
			),
		],
		vec![
			(
				crate::host::PROP_CUDA_RENDER_SUPPORTED,
				Value::String(cs("true")),
			),
			(
				crate::host::PROP_CUDA_STREAM_SUPPORTED,
				Value::String(cs("true")),
			),
		],
		&[],
		vec![],
	);
	assert!(instance_supports_cuda(&inst));
	assert!(instance_supports_cuda_stream(&inst));

	inst.props.set_one(
		crate::host::PROP_CUDA_RENDER_SUPPORTED,
		Value::String(cs("false")),
	);
	inst.props.set_one(
		crate::host::PROP_CUDA_STREAM_SUPPORTED,
		Value::String(cs("false")),
	);
	assert!(!instance_supports_cuda(&inst));
	assert!(!instance_supports_cuda_stream(&inst));
}

#[test]
fn cuda_stream_requires_host_and_instance_support() {
	let inst = make_instance(
		vec![],
		vec![
			(
				crate::host::PROP_CUDA_RENDER_SUPPORTED,
				Value::String(cs("true")),
			),
			(
				crate::host::PROP_CUDA_STREAM_SUPPORTED,
				Value::String(cs("true")),
			),
		],
		&[],
		vec![],
	);
	for (host, expected) in [
		(crate::host::CudaCapabilities::default(), false),
		(
			crate::host::CudaCapabilities {
				render: true,
				stream: false,
			},
			false,
		),
		(
			crate::host::CudaCapabilities {
				render: false,
				stream: true,
			},
			false,
		),
		(
			crate::host::CudaCapabilities {
				render: true,
				stream: true,
			},
			true,
		),
	] {
		assert_eq!(should_provide_cuda_stream(host, &inst), expected);
	}
	inst.props.set_one(
		crate::host::PROP_CUDA_STREAM_SUPPORTED,
		Value::String(cs("false")),
	);
	assert!(!should_provide_cuda_stream(
		crate::host::CudaCapabilities {
			render: true,
			stream: true,
		},
		&inst,
	));
}

#[test]
fn cpu_capability_defaults_to_true_and_rejects_explicit_false() {
	let inst = make_instance(vec![], vec![], &["Output"], vec![]);
	assert!(instance_supports_cpu(&inst));
	inst.props.set_one(
		crate::host::PROP_CPU_RENDER_SUPPORTED,
		Value::String(cs("false")),
	);
	assert!(!instance_supports_cpu(&inst));

	let mut render_job = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	render_job.renderer = None;
	assert!(render_frame(&inst, &render_job).is_err());
	assert!(inst.props.get("test.render_calls", 0).is_none());
}

#[test]
fn cuda_selection_preserves_cpu_fallback_and_golden_output() {
	let inst = make_instance(
		vec![],
		vec![(
			crate::host::PROP_CUDA_RENDER_SUPPORTED,
			Value::String(cs("true")),
		)],
		&["Source", "Output"],
		vec![],
	);
	let render_job = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	let (output, _) = render_frame(&inst, &render_job).expect("render should succeed");
	assert_eq!(first_pixel(&output), [0.0, 0.0, 0.0, 0.0]);
	let expected = i32::from(crate::host::Host::global().cuda_capabilities().render);
	assert!(matches!(
		inst.props.get("test.cuda_enabled", 0),
		Some(Value::Int(value)) if value == expected
	));
}

/// pick_input: effect_input_id hit uses src; hit but src missing continues;
/// inputs table hit; Source fallback; unknown clip → None.
#[test]
fn pick_input_selection_rules() {
	let src = f32_texture(1, 1, 0.25);
	let matte = f32_texture(1, 1, 0.5);

	let mut j = job(f32_texture(1, 1, 0.0), Some(src.clone()));
	assert!(pick_input("Source", &j).is_some());

	// effect_input_id hit but src missing, inputs table has a same-named entry → use the table.
	j.src = None;
	j.inputs = vec![("Source".into(), matte.clone())];
	assert!(pick_input("Source", &j).is_some());

	// inputs table hits a non-Source clip.
	j.inputs.push(("Matte".into(), matte.clone()));
	assert!(pick_input("Matte", &j).is_some());

	// effect_input_id hit but src missing, no inputs, not Source → None.
	let j2 = job(f32_texture(1, 1, 0.0), None);
	let mut j2 = j2;
	j2.effect_input_id = Some("Matte".into());
	assert!(pick_input("Matte", &j2).is_none());

	// Source fallback (effect_input_id is not Source, no inputs, src present).
	j2.src = Some(src);
	assert!(pick_input("Source", &j2).is_some());

	// Unknown clip → None.
	assert!(pick_input("Nope", &j2).is_none());
}

/// begin/endSequenceRender: CPU path uses the non-GL variants; GL path fails
/// explicitly without a GL environment (with GL it uses the GL variants).
#[test]
fn begin_end_sequence_cpu_and_gl() {
	let inst = make_instance(vec![], vec![], &[], vec![]);
	let range = OfxRangeD {
		min: 0.0,
		max: 10.0,
	};
	assert!(begin_sequence(&inst, range, None).is_ok());
	assert!(end_sequence(&inst, range, None).is_ok());

	let renderer: Renderer = std::sync::Arc::new(crate::render::GlKindMarker);
	let began = begin_sequence(&inst, range, Some(renderer.clone()));
	if began.is_ok() {
		assert!(end_sequence(&inst, range, Some(renderer)).is_ok());
	} else {
		// In a real GL environment begin may also fail due to instance/plugin state; this branch
		// only verifies the CPU path and GL availability, it is not an error assertion.
		println!("SKIP: GL sequence bracket begin failed (GL or instance state unavailable)");
	}
}

#[test]
fn cuda_fallback_closes_old_sequence_and_opens_cpu_sequence() {
	let range = OfxRangeD { min: 0.0, max: 1.0 };
	let inst = make_instance(vec![], vec![], &[], vec![]);
	inst.begin_sequence_render_cuda(range, None)
		.expect("CUDA begin");
	transition_cuda_fallback(&inst, false).expect("CPU transition");
	assert_eq!(inst.sequence_mode(), Some(crate::instance::RenderMode::Cpu));
	assert!(is_recoverable_cuda_error(&crate::error::Error::OfxAction {
		action: crate::host::ACTION_RENDER,
		status: crate::suites::status::ERR_MEMORY,
	}));
	assert!(is_recoverable_cuda_error(&crate::error::Error::OfxAction {
		action: crate::host::ACTION_RENDER,
		status: crate::suites::status::GPU_OUT_OF_MEMORY,
	}));
	assert!(!is_recoverable_cuda_error(
		&crate::error::Error::OfxAction {
			action: crate::host::ACTION_RENDER,
			status: crate::suites::status::GPU_RENDER_FAILED,
		}
	));
}

#[test]
fn cuda_sequence_setup_failure_uses_cpu_fallback() {
	let _environment = crate::host::CudaTestFactoryGuard::new(crate::host::CudaTestFactory {
		capabilities: crate::host::CudaCapabilities {
			render: true,
			stream: true,
		},
		activate: || Ok(()),
		from_bytes: fake_from_bytes,
		zeroed: fake_zeroed,
		synchronize: fake_cuda_synchronize,
		stream_create: fail_fake_cuda_stream,
	});
	let inst = make_instance(
		vec![],
		vec![
			(
				crate::host::PROP_CUDA_RENDER_SUPPORTED,
				Value::String(cs("true")),
			),
			(
				crate::host::PROP_CUDA_STREAM_SUPPORTED,
				Value::String(cs("true")),
			),
		],
		&["Output"],
		vec![],
	);
	begin_sequence(&inst, OfxRangeD { min: 0.0, max: 1.0 }, None)
		.expect("CPU fallback after stream setup failure");
	assert_eq!(inst.sequence_mode(), Some(crate::instance::RenderMode::Cpu));
}

#[test]
fn cuda_test_environment_is_thread_local_and_zero_uses_the_render_stream() {
	let outside_before = std::thread::spawn(|| crate::host::Host::global().cuda_capabilities())
		.join()
		.unwrap();
	let _environment = install_cuda_test_environment();
	assert_eq!(
		crate::host::Host::global().cuda_capabilities(),
		crate::host::CudaCapabilities {
			render: true,
			stream: false,
		}
	);
	let outside = std::thread::spawn(|| crate::host::Host::global().cuda_capabilities())
		.join()
		.unwrap();
	assert_eq!(outside, outside_before);
	let stream = 0x1234_usize as *mut std::ffi::c_void;
	let _allocation = crate::host::CudaBuffer::zeroed(64, Some(stream)).expect("fake allocation");
	LAST_ZERO_STREAM.with(|last| assert_eq!(last.get(), stream as usize));
}

#[test]
fn render_frame_recoverable_cuda_error_falls_back_to_cpu() {
	let _environment = install_cuda_test_environment();
	let inst = make_instance(
		vec![],
		vec![
			(
				crate::host::PROP_CUDA_RENDER_SUPPORTED,
				Value::String(cs("true")),
			),
			(
				"test.cuda_fail_status",
				Value::Int(crate::suites::status::ERR_MEMORY),
			),
		],
		&["Source", "Output"],
		vec![],
	);
	let range = OfxRangeD { min: 0.0, max: 1.0 };
	begin_sequence(&inst, range, None).expect("CUDA begin");
	let render_job = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	let (output, _) = render_frame(&inst, &render_job).expect("CPU fallback");
	assert_eq!(first_pixel(&output), [0.0, 0.0, 0.0, 0.0]);
	assert_eq!(inst.sequence_mode(), Some(crate::instance::RenderMode::Cpu));
	assert!(matches!(
		inst.props.get("test.cuda_enabled", 0),
		Some(Value::Int(0))
	));
}

#[test]
fn render_frame_preserves_cuda_error_when_fallback_also_fails() {
	let _environment = install_cuda_test_environment();
	let inst = make_instance(
		vec![],
		vec![
			(
				crate::host::PROP_CUDA_RENDER_SUPPORTED,
				Value::String(cs("true")),
			),
			(
				"test.cuda_fail_status",
				Value::Int(crate::suites::status::ERR_MEMORY),
			),
			(
				"test.render_status",
				Value::Int(crate::suites::status::FAILED),
			),
		],
		&["Source", "Output"],
		vec![],
	);
	let range = OfxRangeD { min: 0.0, max: 1.0 };
	begin_sequence(&inst, range, None).expect("CUDA begin");
	let render_job = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	let err = render_frame(&inst, &render_job).unwrap_err();
	assert_eq!(err.ofx_status(), Some(crate::suites::status::ERR_MEMORY));
}

#[test]
fn render_frame_gl_error_transitions_active_sequence_to_cpu() {
	let _gl = GlAcquireTestGuard::new(false);
	let inst = make_instance(
		vec![],
		vec![
			("test.gl_fail", Value::Int(1)),
			("test.record_actions", Value::Int(1)),
			("test.depth", Value::String(cs("OfxBitDepthByte"))),
			(
				"test.components",
				Value::String(cs("OfxImageComponentAlpha")),
			),
		],
		&["Source", "Output"],
		vec![],
	);
	let range = OfxRangeD { min: 0.0, max: 1.0 };
	inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::OpenGl, None)
		.expect("GL begin");
	let mut render_job = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	render_job.renderer = Some(std::sync::Arc::new(crate::render::GlKindMarker));
	render_frame(&inst, &render_job).expect("GL to CPU fallback");
	assert_eq!(inst.sequence_mode(), Some(crate::instance::RenderMode::Cpu));
	assert!(matches!(
		inst.props.get("test.action_log", 0),
		Some(Value::String(log)) if log.to_string_lossy() == "begin.gl;end.gl;begin.cpu;render.cpu;"
	));
	assert!(matches!(
		inst.clips[0].props.get(crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH, 0),
		Some(Value::String(depth)) if depth.to_bytes() == b"OfxBitDepthByte"
	));
	assert!(matches!(
		inst.clips[0].props.get(crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS, 0),
		Some(Value::String(components)) if components.to_bytes() == b"OfxImageComponentRGBA"
	));
	assert!(matches!(
		inst.clips[1].props.get(crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS, 0),
		Some(Value::String(components)) if components.to_bytes() == b"OfxImageComponentAlpha"
	));
}

#[test]
fn gl_end_acquisition_failure_preserves_sequence_for_retry() {
	let inst = make_instance(vec![], vec![], &["Output"], vec![]);
	let range = OfxRangeD { min: 0.0, max: 1.0 };
	inst.begin_sequence_render_gl(range).expect("GL begin");
	{
		let _gl = GlAcquireTestGuard::new(true);
		assert!(end_sequence(&inst, range, None).is_err());
		assert_eq!(
			inst.sequence_mode(),
			Some(crate::instance::RenderMode::OpenGl)
		);
		assert!(inst
			.sequence_range
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.is_some());
	}
	let _gl = GlAcquireTestGuard::new(false);
	end_sequence(&inst, range, None).expect("GL end retry");
	assert_eq!(inst.sequence_mode(), None);
	assert!(inst
		.sequence_range
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.is_none());
}

#[test]
fn cuda_to_gl_retry_preserves_input_components() {
	let _environment = install_cuda_test_environment();
	let _gl = GlAcquireTestGuard::new(false);
	let inst = make_instance(
		vec![(
			crate::host::PROP_GL_RENDER_SUPPORTED,
			Value::String(cs("true")),
		)],
		vec![
			(
				crate::host::PROP_CUDA_RENDER_SUPPORTED,
				Value::String(cs("true")),
			),
			(
				"test.cuda_fail_status",
				Value::Int(crate::suites::status::ERR_MEMORY),
			),
			("test.gl_succeed", Value::Int(1)),
			(
				"test.components",
				Value::String(cs("OfxImageComponentAlpha")),
			),
		],
		&["Source", "Output"],
		vec![],
	);
	let range = OfxRangeD { min: 0.0, max: 1.0 };
	begin_sequence(&inst, range, None).expect("CUDA begin");
	let mut render_job = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	render_job.renderer = Some(std::sync::Arc::new(crate::render::GlKindMarker));
	render_frame(&inst, &render_job).expect("GL fallback");
	assert_eq!(
		inst.sequence_mode(),
		Some(crate::instance::RenderMode::OpenGl)
	);
	assert!(matches!(
		inst.clips[0].props.get(crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH, 0),
		Some(Value::String(depth)) if depth.to_bytes() == b"OfxBitDepthFloat"
	));
	assert!(matches!(
		inst.clips[0].props.get(crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS, 0),
		Some(Value::String(components)) if components.to_bytes() == b"OfxImageComponentRGBA"
	));
	assert!(matches!(
		inst.clips[1].props.get(crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS, 0),
		Some(Value::String(components)) if components.to_bytes() == b"OfxImageComponentAlpha"
	));
}

#[test]
fn render_frame_serializes_work_on_the_same_instance() {
	*SERIALIZATION_STATE
		.0
		.lock()
		.unwrap_or_else(|e| e.into_inner()) = SerializationState::default();
	let inst = std::sync::Arc::new(make_instance(
		vec![],
		vec![("test.serialize", Value::Int(1))],
		&["Source", "Output"],
		vec![],
	));
	std::thread::scope(|scope| {
		let mut workers = Vec::new();
		for time in [1.0_f64, 2.0_f64] {
			let inst = inst.clone();
			workers.push(scope.spawn(move || {
				let mut render_job =
					job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, time as f32)));
				render_job.time = time;
				render_frame(&inst, &render_job).expect("concurrent render_frame");
			}));
		}
		for worker in workers {
			worker.join().unwrap();
		}
	});
	let state = SERIALIZATION_STATE
		.0
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	assert!(
		!state.overlapped,
		"Render actions overlapped on one instance"
	);
	let mut observed = state.observed.clone();
	observed.sort_by(f64::total_cmp);
	assert_eq!(observed, [1.0, 2.0]);
}

/// render_frame CPU full chain: input collection, negotiation, RoD/RoI,
/// render and output assembly; the returned RoI list is paired with the
/// input clips (excluding Output).
#[test]
fn render_frame_cpu_happy_path() {
	let inst = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
	let j = job(f32_texture(2, 2, 0.25), Some(f32_texture(2, 2, 0.75)));
	let (out, rois) = render_frame(&inst, &j).expect("CPU render_frame should succeed");
	assert_eq!(rois.len(), 1, "Output clip is not part of the RoI list");
	assert_eq!(rois[0].0, "Source");
	// Input clip is connected (readable through the property suite).
	assert!(matches!(
		inst.clips[0].props.get(crate::host::PROP_CLIP_CONNECTED, 0),
		Some(Value::Int(1))
	));
	// Fake plugin render writes no pixels → output is zero-filled (Image::allocate zero-initializes).
	assert_eq!(first_pixel(&out), [0.0, 0.0, 0.0, 0.0]);
}

/// render_frame: the cancel flag short-circuits before any plugin call.
#[test]
fn render_frame_cancel_short_circuits() {
	let inst = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
	inst.cancel
		.store(true, std::sync::atomic::Ordering::Relaxed);
	let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	assert!(matches!(render_frame(&inst, &j), Err(Error::Failed(_))));
}

/// render_frame: returns before any plugin call when destination texture validation fails.
#[test]
fn render_frame_rejects_bad_destination() {
	let inst = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
	let j = job(u8_texture(2, 2), None);
	assert!(matches!(render_frame(&inst, &j), Err(Error::Failed(_))));

	let params = render::VideoParams {
		format: render::PIXEL_FORMAT_F32,
		..Default::default()
	};
	let mut frame = crate::render::Frame::new();
	frame.set_video_params(params);
	let j = job(Texture::wrap_frame(frame), None);
	assert!(matches!(render_frame(&inst, &j), Err(Error::Invalid)));
}

/// render_frame: instance has no Output clip → explicit failure.
#[test]
fn render_frame_requires_output_clip() {
	let inst = make_instance(vec![], vec![], &["Source"], vec![]);
	let j = job(f32_texture(2, 2, 0.0), None);
	assert!(matches!(render_frame(&inst, &j), Err(Error::Failed(_))));
}

/// render_frame: negotiated components RGBA/RGB/Alpha and unknown values.
#[test]
fn render_frame_component_negotiation() {
	for comps in [
		"OfxImageComponentRGB",
		"OfxImageComponentAlpha",
		"OfxImageComponentRGBA",
	] {
		let inst = make_instance(
			vec![],
			vec![("test.components", Value::String(cs(comps)))],
			&["Source", "Output"],
			vec![],
		);
		let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
		render_frame(&inst, &j).expect("known components should render");
		let got = inst.clips[1]
			.props
			.get(crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS, 0);
		assert!(
			matches!(&got, Some(Value::String(s)) if s.to_string_lossy() == comps),
			"{comps} should be written back to the Output clip"
		);
	}

	// Unknown components → negotiation failure.
	let inst = make_instance(
		vec![],
		vec![(
			"test.components",
			Value::String(cs("OfxImageComponentBogus")),
		)],
		&["Source", "Output"],
		vec![],
	);
	let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	assert!(matches!(render_frame(&inst, &j), Err(Error::Failed(_))));
}

/// render_frame: negotiated bit depths Byte/Short/Half/Float and unknown
/// values. Low bit-depth outputs are converted back to F32 by convert_depth
/// before assembly; unknown bit depth fails before render.
#[test]
fn render_frame_depth_negotiation() {
	for depth in [
		"OfxBitDepthByte",
		"OfxBitDepthShort",
		"OfxBitDepthHalf",
		"OfxBitDepthFloat",
	] {
		let inst = make_instance(
			vec![],
			vec![("test.depth", Value::String(cs(depth)))],
			&["Source", "Output"],
			vec![],
		);
		let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
		render_frame(&inst, &j).unwrap_or_else(|e| panic!("{depth} should render: {e}"));
		// Negotiation result written back to the Output clip (Format number reproduced via set_video_params).
		let got = inst.clips[1]
			.props
			.get(crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH, 0);
		assert!(
			matches!(&got, Some(Value::String(s)) if s.to_string_lossy() == depth),
			"{depth} should be written back to the Output clip"
		);
		// Returned texture is always F32 (pipeline working format).
		assert_eq!(
			render::texture_get_params(&j.dst).format,
			render::PIXEL_FORMAT_F32
		);
	}

	let inst = make_instance(
		vec![],
		vec![("test.depth", Value::String(cs("OfxBitDepthBogus")))],
		&["Source", "Output"],
		vec![],
	);
	let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	assert!(matches!(render_frame(&inst, &j), Err(Error::Failed(_))));
}

/// render_frame: a failing render action is propagated as-is.
#[test]
fn render_frame_propagates_render_failure() {
	for status in [
		crate::suites::status::FAILED,
		crate::suites::status::GPU_OUT_OF_MEMORY,
		crate::suites::status::GPU_RENDER_FAILED,
	] {
		let inst = make_instance(
			vec![],
			vec![("test.render_status", Value::Int(status))],
			&["Source", "Output"],
			vec![],
		);
		let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
		let err = render_frame(&inst, &j).unwrap_err();
		assert_eq!(err.ofx_status(), Some(status));
	}
}

/// render_frame: isIdentity hit → passthrough the referenced input clip's
/// frame; a reference to an unknown clip → explicit failure.
#[test]
fn render_frame_identity_passthrough() {
	let inst = make_instance(
		vec![],
		vec![
			("test.identity_clip", Value::String(cs("Source"))),
			("test.identity_time", Value::Double(7.0)),
		],
		&["Source", "Output"],
		vec![],
	);
	let src_tex = f32_texture(2, 2, 0.5);
	inst.clips[0].set_input_texture(Some(src_tex.clone()), 0.0);
	let j = job(f32_texture(2, 2, 0.25), Some(src_tex));
	let (out, _) = render_frame(&inst, &j).expect("passthrough should succeed");
	assert_eq!(first_pixel(&out), [0.5, 0.5, 0.5, 0.5]);

	// Reference to an unknown clip → passthrough fails.
	let inst = make_instance(
		vec![],
		vec![("test.identity_clip", Value::String(cs("Nope")))],
		&["Source", "Output"],
		vec![],
	);
	let j = job(f32_texture(2, 2, 0.25), Some(f32_texture(2, 2, 0.5)));
	assert!(matches!(render_frame(&inst, &j), Err(Error::Failed(_))));
}

/// render_frame: GL renderer + plugin declares GL support. Falls back to CPU
/// without a GL environment (the decision chain's gl gate fails); with GL it
/// takes the real GL path.
#[test]
fn render_frame_gl_decision_and_path() {
	let inst = make_instance(
		vec![(
			crate::host::PROP_GL_RENDER_SUPPORTED,
			Value::String(cs("true")),
		)],
		vec![],
		&["Source", "Output"],
		vec![],
	);
	let mut j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	j.renderer = Some(std::sync::Arc::new(crate::render::GlKindMarker));
	if crate::gl_bridge::gl_available() {
		// Real GL path: read-back contents are uncleared (undefined pixel values) — only assert
		// assembly success and the output format/size.
		let (out, _) = render_frame(&inst, &j).expect("GL path should succeed");
		let params = render::texture_get_params(&out);
		assert_eq!(
			(params.width, params.height, params.format),
			(2, 2, render::PIXEL_FORMAT_F32)
		);
	} else {
		println!("SKIP: GL unavailable (Linux/Windows stub) - only covers the use_opengl fallback decision");
		let (out, _) = render_frame(&inst, &j).expect("GL unavailable should fall back to CPU");
		assert_eq!(first_pixel(&out), [0.0, 0.0, 0.0, 0.0]);
	}
}

/// render_frame: GL render action fails → falls back to CPU (in a GL environment).
#[test]
fn render_frame_gl_failure_falls_back_to_cpu() {
	if !crate::gl_bridge::gl_available() {
		println!("SKIP: GL unavailable - GL failure CPU fallback branch unreachable");
		return;
	}
	let inst = make_instance(
		vec![(
			crate::host::PROP_GL_RENDER_SUPPORTED,
			Value::String(cs("true")),
		)],
		vec![("test.gl_fail", Value::Int(1))],
		&["Source", "Output"],
		vec![],
	);
	let mut j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	j.renderer = Some(std::sync::Arc::new(crate::render::GlKindMarker));
	let (out, _) =
		render_frame(&inst, &j).expect("GL failure should fall back to CPU successfully");
	assert_eq!(first_pixel(&out), [0.0, 0.0, 0.0, 0.0]);
}

/// render_gl_frame: explicit failure when there is no GL context
/// (Linux/Windows stub or CGL creation failure); skipped when local GL is
/// available (this case only verifies the failure path).
#[test]
fn render_gl_frame_reports_unavailable_context() {
	if crate::gl_bridge::gl_available() {
		println!("SKIP: local GL available — this case only verifies explicit failure without GL");
		return;
	}
	let inst = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
	let j = job(f32_texture(2, 2, 0.0), None);
	let params = read_dst(&j.dst).unwrap().0;
	let res = render_gl_frame(
		&inst,
		&j,
		RenderScale { x: 1.0, y: 1.0 },
		window(2.0, 2.0),
		2.0,
		2.0,
		&params,
	);
	assert!(
		res.is_err(),
		"render_gl_frame should fail without a GL environment"
	);
}

/// apply_param_overrides: unknown parameter names and type mismatches are
/// skipped; NaN/Inf cleaning and Min/Max clamping for Double scalars.
#[test]
fn apply_param_overrides_scrubs_and_clamps() {
	let def = ParamDef::new("gain", crate::param::TYPE_DOUBLE);
	def.props
		.set_one(crate::param::P_DEFAULT, Value::Double(0.25));
	def.props.set_one(crate::param::P_MIN, Value::Double(-1.0));
	def.props.set_one(crate::param::P_MAX, Value::Double(1.0));
	let inst = make_instance(
		vec![],
		vec![],
		&[],
		vec![Box::new(ParamInstance::from_def(def))],
	);
	let gain = || inst.params.find("gain").unwrap().get();

	// Unknown key + mismatched-type key → both skipped, value unchanged.
	apply_param_overrides(
		&inst,
		&[
			("nope".into(), crate::node::Value::float(2.0)),
			("gain".into(), crate::node::Value::int(3)),
		],
	);
	assert_eq!(gain(), ParamValue::Double([0.0, 0.0, 0.0], 1));

	// Above max → clamp to max.
	apply_param_overrides(&inst, &[("gain".into(), crate::node::Value::float(5.0))]);
	assert_eq!(gain(), ParamValue::Double([1.0, 0.0, 0.0], 1));

	// Below min → clamp to min.
	apply_param_overrides(&inst, &[("gain".into(), crate::node::Value::float(-5.0))]);
	assert_eq!(gain(), ParamValue::Double([-1.0, 0.0, 0.0], 1));

	// NaN → falls back to default (0.25), then goes through clamping.
	apply_param_overrides(
		&inst,
		&[("gain".into(), crate::node::Value::float(f64::NAN))],
	);
	assert_eq!(gain(), ParamValue::Double([0.25, 0.0, 0.0], 1));

	// +Inf → likewise falls back to default.
	apply_param_overrides(
		&inst,
		&[("gain".into(), crate::node::Value::float(f64::INFINITY))],
	);
	assert_eq!(gain(), ParamValue::Double([0.25, 0.0, 0.0], 1));

	// Multi-dimensional Double bypasses the scalar cleaning path: Double2D is written directly.
	let def2 = ParamDef::new("pos", crate::param::TYPE_DOUBLE2D);
	let inst = make_instance(
		vec![],
		vec![],
		&[],
		vec![Box::new(ParamInstance::from_def(def2))],
	);
	apply_param_overrides(
		&inst,
		&[("pos".into(), crate::node::Value::vec(&[1.0, 2.0]))],
	);
	assert_eq!(
		inst.params.find("pos").unwrap().get(),
		ParamValue::Double([1.0, 2.0, 0.0], 2)
	);
}

/// prop_double: Double, Int promotion, and missing properties default to 0.
#[test]
fn prop_double_reads_double_int_and_default() {
	let set = PropertySet::new();
	set.set_one("d", Value::Double(2.5));
	set.set_one("i", Value::Int(3));
	set.set_one("s", Value::String(cs("x")));
	assert_eq!(prop_double(&set, "d", 0), 2.5);
	assert_eq!(prop_double(&set, "i", 0), 3.0);
	assert_eq!(prop_double(&set, "s", 0), 0.0);
	assert_eq!(prop_double(&set, "missing", 0), 0.0);
}

/// write_output_frame: non-F32/size mismatch error; in-place CPU write-back;
/// GPU write-back through upload; Planar fails at the readback stage (the
/// Planar branch is defensively unreachable, see the test comments).
#[test]
fn write_output_frame_validation_and_writeback() {
	let image = f32_image(2, 2, 0.5);

	let mut u8dst = u8_texture(2, 2);
	assert!(matches!(
		write_output_frame(&mut u8dst, &image),
		Err(Error::Failed(_))
	));

	let mut baddst = f32_texture(3, 1, 0.0);
	assert!(matches!(
		write_output_frame(&mut baddst, &image),
		Err(Error::Failed(_))
	));

	let mut cpudst = f32_texture(2, 2, 0.0);
	write_output_frame(&mut cpudst, &image).unwrap();
	let frame = render::texture_get_frame(&cpudst).unwrap();
	assert_eq!(frame.data.as_slice(), image.data.as_slice());

	// GPU: the downloaded frame passes the size check, then is written back via upload.
	let ctx = std::sync::Arc::new(FakeUpload {
		uploads: std::sync::Mutex::new(Vec::new()),
		fail: false,
	});
	let mut gpudst = Texture::gpu(ctx.clone(), 11, 2, 2, quercus_core::PixelFormat::F32);
	write_output_frame(&mut gpudst, &image).unwrap();
	{
		let uploads = ctx.uploads.lock().unwrap();
		assert_eq!(uploads.len(), 1);
		assert_eq!(uploads[0].0, 11);
		assert_eq!(uploads[0].1.data.as_slice(), image.data.as_slice());
	}

	// Upload failure → Failed.
	let ctx = std::sync::Arc::new(FakeUpload {
		uploads: std::sync::Mutex::new(Vec::new()),
		fail: true,
	});
	let mut gpudst = Texture::gpu(ctx, 12, 2, 2, quercus_core::PixelFormat::F32);
	assert!(matches!(
		write_output_frame(&mut gpudst, &image),
		Err(Error::Failed(_))
	));

	// Planar: texture_get_frame already fails before reaching the Planar match arm
	// (to_frame returns State for unresolvable planar textures) — that defensive arm is currently
	// unreachable, this test pins the "planar target rejected" behavior.
	let planar = Texture::wrap_planar(quercus_core::texture::PlanarTexture::new(
		std::sync::Arc::new(FakeUpload {
			uploads: std::sync::Mutex::new(Vec::new()),
			fail: false,
		}),
		quercus_core::texture::PlanarFormat::Nv12,
		(2, 2),
		(1, 2),
		quercus_core::backend::YuvTransform::bt601_limited(),
		(1, 1),
	));
	let mut planardst = planar;
	assert!(matches!(
		write_output_frame(&mut planardst, &image),
		Err(Error::Failed(_))
	));
}

/// zip_rois: skips Output, pairs in clips order, defaults to a zero rectangle when RoIs run short.
#[test]
fn zip_rois_pairs_inputs_only() {
	let inst = make_instance(vec![], vec![], &["Source", "Matte", "Output"], vec![]);
	let rect = OfxRectD {
		x1: 1.0,
		y1: 2.0,
		x2: 3.0,
		y2: 4.0,
	};
	let zipped = zip_rois(&inst, &[rect]);
	assert_eq!(zipped.len(), 2, "Output is not counted");
	assert_eq!(zipped[0].0, "Source");
	assert_eq!(zipped[0].1.x2, 3.0);
	assert_eq!(zipped[1].0, "Matte");
	assert_eq!(zipped[1].1.x1, 0.0, "default rect when RoI is insufficient");

	let empty = zip_rois(&inst, &[]);
	assert_eq!(empty.len(), 2);
	assert_eq!(empty[0].1.y2, 0.0);
}

/// The trace branch (print-point coverage) of the use_opengl decision and
/// CPU output dump when QUERCUS_OFX_TRACE is enabled. Serializes and
/// restores the environment variable.
#[test]
fn trace_branches_in_render_frame() {
	static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
	let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let prev = std::env::var_os("QUERCUS_OFX_TRACE");
	std::env::set_var("QUERCUS_OFX_TRACE", "1");
	let body = std::panic::catch_unwind(|| {
		// Plugin does not declare GL → use_opengl decision is false, but the trace branch
		// runs when the renderer is GL (prints the raw GL prop).
		let inst = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
		let mut j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
		j.renderer = Some(std::sync::Arc::new(crate::render::GlKindMarker));
		render_frame(&inst, &j).expect("CPU fallback should succeed");
	});
	match prev {
		Some(v) => std::env::set_var("QUERCUS_OFX_TRACE", v),
		None => std::env::remove_var("QUERCUS_OFX_TRACE"),
	}
	if let Err(p) = body {
		std::panic::resume_unwind(p);
	}
}

struct FakeUpload {
	uploads: std::sync::Mutex<Vec<(u64, crate::render::Frame)>>,
	fail: bool,
}

impl quercus_core::backend::GpuContextLike for FakeUpload {
	fn kind(&self) -> quercus_core::backend::BackendKind {
		quercus_core::backend::BackendKind::Cpu
	}
	fn destroy_texture(&self, _token: u64) {}
	fn upload(
		&self,
		token: u64,
		frame: &crate::render::Frame,
	) -> quercus_render::error::Result<()> {
		if self.fail {
			return Err(quercus_render::error::Error::State);
		}
		self.uploads
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.push((token, frame.clone()));
		Ok(())
	}
	fn download(&self, _token: u64) -> quercus_render::error::Result<crate::render::Frame> {
		Ok(f32_frame(2, 2, 0.0))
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
