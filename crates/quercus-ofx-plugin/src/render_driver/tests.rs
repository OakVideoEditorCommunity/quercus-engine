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

	fn download(&self, _: Option<*mut std::ffi::c_void>) -> crate::error::Result<Vec<u8>> {
		Ok(self.bytes.clone())
	}
}

fn fake_from_bytes(
	bytes: &[u8],
	stream: Option<*mut std::ffi::c_void>,
) -> std::sync::Arc<dyn crate::host::CudaMemory> {
	LAST_UPLOAD_STREAM.with(|last| last.set(stream.map_or(0, |stream| stream as usize)));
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
	static LAST_UPLOAD_STREAM: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
	if matches!(
		action_name.as_str(),
		crate::host::ACTION_BEGIN_SEQUENCE | crate::host::ACTION_END_SEQUENCE
	) && !in_args.is_null()
	{
		let args = unsafe { &*(in_args as *const PropertySet) };
		for (key, index) in [
			(crate::host::PROP_FRAME_STEP, 0),
			(crate::host::PROP_FRAME_RANGE, 1),
			(crate::host::PROP_INTERACTIVE_RENDER, 0),
		] {
			if let Some(v) = args.get(key, index) {
				inst_props.set_one(&format!("{action_name}.{key}"), v);
			}
		}
	}
	if out_args.is_null() {
		if action_name == crate::host::ACTION_INSTANCE_CHANGED {
			if let Some(Value::Int(st)) = inst_props.get("test.time_changed_status", 0) {
				return st;
			}
		}
		return crate::suites::status::OK;
	}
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
				if let Some(Value::Int(flag)) = args.get(crate::host::PROP_SEQUENTIAL_RENDER, 0) {
					let mut history = match inst_props.get("test.order", 0) {
						Some(Value::String(v)) => v.to_string_lossy().into_owned(),
						_ => String::new(),
					};
					let frame = match args.get(crate::host::PROP_TIME, 0) {
						Some(Value::Double(t)) => t.to_string(),
						_ => String::new(),
					};
					history.push_str(&format!("{label}{frame}={flag} "));
					inst_props.set_one(
						"test.order",
						Value::String(std::ffi::CString::new(history).unwrap()),
					);
				}
				if matches!(
					args.get(crate::host::PROP_CUDA_RENDER_ENABLED, 0),
					Some(Value::Int(1))
				) {
					"cuda"
				} else if matches!(args.get(crate::opencl::ENABLED, 0), Some(Value::Int(1))) {
					"opencl"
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
	if action_name == crate::host::ACTION_BEGIN_SEQUENCE
		&& inst_props.get("test.fatal_begin", 0).is_some()
	{
		return crate::suites::status::ERR_FATAL;
	}
	if action_name == crate::host::ACTION_GET_OUTPUT_COLOURSPACE {
		if let Some(Value::String(output_space)) = inst_props.get("test.output_space", 0) {
			out_args.set_one(
				crate::host::PROP_CLIP_COLOURSPACE,
				Value::String(output_space.clone()),
			);
			return crate::suites::status::OK;
		}
		return crate::suites::status::REPLY_DEFAULT;
	}
	if action_name == crate::host::ACTION_GET_CLIP_PREFERENCES {
		if let Some(par) = inst_props.get("test.source_par", 0) {
			out_args.set_one(
				&crate::host::clip_pref_prop(crate::host::CLIP_PREF_PAR, "Source"),
				par,
			);
		}
		if let Some(rate) = inst_props.get("test.rate", 0) {
			out_args.set_one(crate::host::PROP_FRAME_RATE, rate);
			out_args.set_one(crate::host::PROP_CONTINUOUS_SAMPLES, Value::Int(1));
		}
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
	} else if action_name == crate::host::ACTION_INSTANCE_CHANGED {
		if let Some(Value::Int(st)) = inst_props.get("test.time_changed_status", 0) {
			return st;
		}
	} else if action_name == crate::host::ACTION_RENDER {
		let in_args = unsafe { &*(in_args as *const PropertySet) };
		for k in [
			crate::host::PROP_INTERACTIVE_RENDER,
			crate::host::PROP_RENDER_QUALITY_DRAFT,
			crate::host::PROP_FIELD_TO_RENDER,
		] {
			if let Some(v) = in_args.get(k, 0) {
				inst_props.set_one(&format!("test.{k}"), v)
			}
		}
		if matches!(in_args.get(crate::opencl::ENABLED, 0), Some(Value::Int(1))) {
			if inst_props.get("test.fatal_render", 0).is_some() {
				return crate::suites::status::ERR_FATAL;
			}
			let ran = crate::opencl::fixture::run(handle.cast_mut(), in_args).is_some();
			if ran && inst_props.get("test.progress_cl", 0).is_some() {
				unsafe { (crate::suites::progress::suite_v1().update)(handle.cast_mut(), 0.5) };
				return crate::suites::status::FAILED;
			}
			if ran && inst_props.get("test.cancel_cl", 0).is_some() {
				// SAFETY: the fixture handle identifies the synchronous render owner.
				let inst =
					unsafe { &*(crate::suites::tag::strip(handle.cast_mut()) as *const Instance) };
				inst.cancel
					.store(true, std::sync::atomic::Ordering::Relaxed);
			}
			return if ran && inst_props.get("test.decline", 0).is_none() {
				0
			} else {
				crate::suites::status::FAILED
			};
		}
		if inst_props.get("test.probe_inputs", 0).is_some() {
			// SAFETY: this action receives the live fixture instance.
			let inst =
				unsafe { &*(crate::suites::tag::strip(handle.cast_mut()) as *const Instance) };
			for clip in inst.clips.iter().filter(|c| c.name != "Output") {
				let attached = clip.input_texture_value().is_some();
				let connected = matches!(
					clip.props.get(crate::host::PROP_CLIP_CONNECTED, 0),
					Some(Value::Int(1))
				);
				let fetched = clip.fetch_image(0., RenderScale { x: 1., y: 1. }, None);
				let consistent = if connected {
					attached && fetched.is_ok()
				} else {
					!attached && matches!(fetched, Err(Error::NotFound))
				};
				inst_props.set_one(
					&format!("test.live.{}", clip.name),
					Value::Int(if consistent { i32::from(connected) } else { -1 }),
				);
			}
		}
		if inst_props.get("test.source_par", 0).is_some() {
			// Request the right half in canonical coordinates, crossing the RoD.
			let region = OfxRectD {
				x1: 4.,
				y1: -1.,
				x2: 12.,
				y2: 8.,
			};
			let suite = crate::suites::image_effect::suite_v1();
			let mut clip = std::ptr::null_mut();
			let mut image = std::ptr::null_mut();
			// SAFETY: live fixture instance, stack arguments and a balanced image handle.
			unsafe {
				if (suite.clip_get_handle)(
					handle.cast_mut(),
					c"Source".as_ptr(),
					&mut clip,
					std::ptr::null_mut(),
				) != 0
					|| (suite.clip_get_image)(
						clip,
						0.,
						std::ptr::from_ref(&region).cast(),
						&mut image,
					) != 0
				{
					return crate::suites::status::FAILED;
				}
				let props = &*(crate::suites::tag::strip(image) as *const PropertySet);
				for name in [
					crate::image::K_IMAGE_PROP_BOUNDS,
					crate::image::K_IMAGE_PROP_ROD,
					crate::image::K_IMAGE_PROP_ROW_BYTES,
					"OfxImagePropPixelAspectRatio",
					crate::host::PROP_RENDER_SCALE,
				] {
					for index in 0..4 {
						if let Some(v) = props.get(name, index) {
							inst_props.set_one(&format!("test.{name}.{index}"), v);
						}
					}
				}
				if let Some(Value::Pointer(ptr)) = props.get(crate::image::K_IMAGE_PROP_DATA, 0) {
					let value = std::ptr::read_unaligned(ptr.cast::<f32>());
					inst_props.set_one("test.sample", Value::Double(value as f64));
				}
				(suite.clip_release_image)(image);
			}
			if let Some(output) = crate::suites::current_output() {
				if let Some(par) = output.props().get("OfxImagePropPixelAspectRatio", 0) {
					inst_props.set_one("test.output_par", par);
				}
			}
			for key in [
				crate::host::PROP_RENDER_WINDOW,
				crate::host::PROP_RENDER_SCALE,
			] {
				if let Some(v) = in_args.get(key, 0) {
					inst_props.set_one(&format!("action.{key}"), v);
				}
			}
		}
		if let Some(time) = in_args.get(crate::host::PROP_TIME, 0) {
			inst_props.set_one("test.time", time);
		}
		if matches!(
			inst_props.get("test.cancel_on_render", 0),
			Some(Value::Int(1))
		) {
			unsafe {
				(crate::suites::progress::suite_v1().update)(std::ptr::null_mut(), 0.5);
			}
		}
		if matches!(
			inst_props.get("test.transient_abort", 0),
			Some(Value::Int(1))
		) {
			// SAFETY: the render action receives our tagged live Instance.
			let inst =
				unsafe { &*(crate::suites::tag::strip(handle.cast_mut()) as *const Instance) };
			inst.cancel
				.store(true, std::sync::atomic::Ordering::Relaxed);
			unsafe {
				(crate::suites::image_effect::suite_v1().abort)(handle.cast_mut());
			}
			inst.cancel
				.store(false, std::sync::atomic::Ordering::Relaxed);
		}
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
		// Lifecycle callbacks require a live instance, including TimeChanged.
		destroyed: std::sync::atomic::AtomicBool::new(false),
		sequence_range: std::sync::Mutex::new(None),
		creation_project: Default::default(),
		cuda_sequence: std::sync::Mutex::new(None),
		progress_cb: std::sync::Mutex::new(None),
		cancel: std::sync::atomic::AtomicBool::new(false),
		edit: std::sync::Mutex::new(crate::instance::EditTransaction::new()),
		lifecycle: std::sync::Mutex::new(crate::instance::LifecycleState::new()),
		render_lock: std::sync::Mutex::new(()),
		interact: std::sync::Mutex::new(None),
	}
}

fn managed_colour_instance(inst_props: Vec<(&'static str, Value)>) -> Instance {
	make_instance(
		vec![(
			crate::host::PROP_COLOUR_STYLE,
			Value::String(cs(crate::host::COLOUR_STYLE_OCIO)),
		)],
		inst_props,
		&["Source", "Output"],
		vec![],
	)
}

fn job(dst: Texture, src: Option<Texture>) -> RenderJob {
	RenderJob {
		time: 0.0,
		dst,
		src,
		effect_input_id: Some("Source".into()),
		project: quercus_render::eval::ProjectMetadata::default(),
		inputs: Vec::new(),
		temporal_inputs: Vec::new(),

		values: Vec::new(),
		metadata: Default::default(),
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
	assert!(is_recoverable_cuda_error(&crate::error::Error::OfxAction {
		action: crate::host::ACTION_RENDER,
		status: crate::suites::status::GPU_RENDER_FAILED,
	}));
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
	let _upload = crate::host::CudaBuffer::from_bytes(&[0; 4], Some(stream)).expect("fake upload");
	LAST_UPLOAD_STREAM.with(|last| assert_eq!(last.get(), stream as usize));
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
				Value::Int(crate::suites::status::GPU_RENDER_FAILED),
			),
		],
		&["Source", "Output"],
		vec![],
	);
	let range = OfxRangeD { min: 0.0, max: 1.0 };
	begin_sequence(&inst, range, None).expect("CUDA begin");
	let render_job = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	let (output, _) = render_frame(&inst, &render_job).expect("CPU fallback");
	assert!(inst.backend_report().contains("CPU · CUDA fallback"));
	render_frame(&inst, &render_job).unwrap();
	assert!(inst.backend_report().contains("CPU · CUDA fallback"));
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
fn unbracketed_dual_backend_render_prefers_gl_and_float_depth() {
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
			("test.gl_succeed", Value::Int(1)),
			("test.record_actions", Value::Int(1)),
			("test.depth", Value::String(cs("OfxBitDepthByte"))),
		],
		&["Source", "Output"],
		vec![],
	);
	let mut render_job = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	render_job.renderer = Some(std::sync::Arc::new(crate::render::GlKindMarker));
	render_frame(&inst, &render_job).expect("unbracketed GL render");
	assert!(matches!(
		inst.props.get("test.action_log", 0),
		Some(Value::String(log)) if log.to_string_lossy() == "render.gl;"
	));
	assert!(matches!(
		inst.clips[1].props.get(crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH, 0),
		Some(Value::String(depth)) if depth.to_bytes() == b"OfxBitDepthFloat"
	));
}

#[test]
fn begin_sequence_gl_setup_failure_falls_back_to_cuda_or_cpu() {
	let range = OfxRangeD { min: 0.0, max: 1.0 };
	let renderer: Renderer = std::sync::Arc::new(crate::render::GlKindMarker);
	{
		let _environment = install_cuda_test_environment();
		let _gl = GlAcquireTestGuard::new(true);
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
				("test.gl_succeed", Value::Int(1)),
				("test.record_actions", Value::Int(1)),
			],
			&["Output"],
			vec![],
		);
		begin_sequence(&inst, range, Some(renderer.clone())).expect("CUDA fallback");
		assert_eq!(
			inst.sequence_mode(),
			Some(crate::instance::RenderMode::Cuda)
		);
		assert!(matches!(
			inst.props.get("test.action_log", 0),
			Some(Value::String(log)) if log.to_string_lossy() == "begin.cuda;"
		));
	}
	{
		let _gl = GlAcquireTestGuard::new(true);
		let inst = make_instance(
			vec![(
				crate::host::PROP_GL_RENDER_SUPPORTED,
				Value::String(cs("true")),
			)],
			vec![
				("test.gl_succeed", Value::Int(1)),
				("test.record_actions", Value::Int(1)),
			],
			&["Output"],
			vec![],
		);
		begin_sequence(&inst, range, Some(renderer)).expect("CPU fallback");
		assert_eq!(inst.sequence_mode(), Some(crate::instance::RenderMode::Cpu));
		assert!(matches!(
			inst.props.get("test.action_log", 0),
			Some(Value::String(log)) if log.to_string_lossy() == "begin.cpu;"
		));
	}
}

#[test]
fn begin_sequence_rejects_cpu_disabled_instance_without_dispatch() {
	let inst = make_instance(
		vec![],
		vec![
			(
				crate::host::PROP_CPU_RENDER_SUPPORTED,
				Value::String(cs("false")),
			),
			("test.record_actions", Value::Int(1)),
		],
		&["Output"],
		vec![],
	);
	assert!(begin_sequence(&inst, OfxRangeD { min: 0.0, max: 1.0 }, None).is_err());
	assert!(inst.props.get("test.action_log", 0).is_none());
	assert_eq!(inst.sequence_mode(), None);
}

#[test]
fn cuda_gl_setup_failure_still_falls_back_to_cpu_sequence() {
	let _environment = install_cuda_test_environment();
	let _gl = GlAcquireTestGuard::new(true);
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
			("test.record_actions", Value::Int(1)),
		],
		&["Source", "Output"],
		vec![],
	);
	let range = OfxRangeD { min: 0.0, max: 1.0 };
	begin_sequence(&inst, range, None).expect("CUDA begin");
	let mut render_job = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	render_job.renderer = Some(std::sync::Arc::new(crate::render::GlKindMarker));
	render_frame(&inst, &render_job).expect("CPU fallback after GL setup failure");
	assert_eq!(inst.sequence_mode(), Some(crate::instance::RenderMode::Cpu));
	assert!(matches!(
		inst.props.get("test.action_log", 0),
		Some(Value::String(log)) if log.to_string_lossy() == "begin.cuda;render.cuda;end.cuda;begin.cpu;render.cpu;"
	));
	end_sequence(&inst, range, None).expect("matching CPU end");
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
	assert_eq!(observed, [24.0, 48.0]);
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

#[test]
fn render_frame_default_output_colourspace_is_acescg() {
	let inst = managed_colour_instance(vec![]);
	let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	render_frame(&inst, &j).expect("default colourspace negotiation should render");
	assert!(matches!(
		inst.clips[1].props.get(crate::host::PROP_CLIP_COLOURSPACE, 0),
		Some(Value::String(space)) if space.to_bytes() == b"ACEScg"
	));
}

#[test]
fn render_frame_resolves_output_colourspace_clip_reference() {
	let inst = managed_colour_instance(vec![(
		"test.output_space",
		Value::String(cs("OfxColourspace_Source")),
	)]);
	// A stale input tag must not survive into an ACEScg render.
	inst.clips[0].props.set_one(
		crate::host::PROP_CLIP_COLOURSPACE,
		Value::String(cs("sRGB")),
	);
	let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	render_frame(&inst, &j).expect("clip colourspace reference should render");
	assert!(matches!(
		inst.clips[1].props.get(crate::host::PROP_CLIP_COLOURSPACE, 0),
		Some(Value::String(space)) if space.to_bytes() == b"ACEScg"
	));
}

#[test]
fn render_frame_rejects_unknown_output_colourspace() {
	let space = "DefinitelyNotAColourspace";
	let inst = managed_colour_instance(vec![(
		"test.output_space",
		Value::String(cs(space)),
	)]);
	let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	let error = render_frame(&inst, &j).expect_err("unknown output colourspace must fail");
	assert!(
		matches!(&error, Error::Failed(message) if message.contains(space)),
		"error should identify the unknown colourspace: {error}"
	);
}

#[test]
fn identity_bypasses_plugin_output_conversion() {
	let inst = managed_colour_instance(vec![
		("test.output_space", Value::String(cs("sRGB"))),
		("test.identity_clip", Value::String(cs("Source"))),
		("test.identity_time", Value::Double(0.0)),
	]);
	inst.clips[0].props.set_one(
		crate::host::PROP_CLIP_COLOURSPACE,
		Value::String(cs("sRGB")),
	);
	let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	let (output, _) = render_frame(&inst, &j).expect("sRGB identity should render");
	let pixel = first_pixel(&output);
	// No plugin pixels were produced. This is the original ACEScg input.
	assert_eq!(pixel, [0.5; 4]);
}

/// render_frame: the cancel flag short-circuits before any plugin call.
#[test]
fn render_frame_cancel_short_circuits() {
	let inst = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
	inst.cancel
		.store(true, std::sync::atomic::Ordering::Relaxed);
	let j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	assert!(matches!(render_frame(&inst, &j), Err(Error::Failed(_))));
	assert!(!inst.clips[0].has_input_time(j.time));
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
		let (output, _) =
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
			render::texture_get_params(&output).format,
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

/// A TimeChanged action failure is a render error, not a successful frame.
#[test]
fn render_frame_propagates_time_changed_failure() {
	let param = ParamInstance::from_def(ParamDef::new("gain", crate::param::TYPE_DOUBLE));
	let inst = make_instance(
		vec![],
		vec![(
			"test.time_changed_status",
			Value::Int(crate::suites::status::FAILED),
		)],
		&["Source", "Output"],
		vec![Box::new(param)],
	);
	let mut track = quercus_node::keyframe::KeyframeTrack::default();
	track.set_key(quercus_node::keyframe::Keyframe {
		time: quercus_core::Rational::new(0, 1),
		value: quercus_node::value::NodeValue::Float(1.0),
		interpolation: quercus_node::keyframe::Interpolation::Linear,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	let mut j = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	j.animations.push(("gain".into(), track));
	assert!(matches!(
		frames_needed_for_job(
			&inst,
			&j.values,
			&j.animations,
			j.time,
			j.project,
			&j.metadata,
			&j.inputs
		),
		Err(Error::OfxAction {
			action: crate::host::ACTION_INSTANCE_CHANGED,
			status: crate::suites::status::FAILED,
		})
	));
	assert!(matches!(
		render_frame(&inst, &j),
		Err(Error::OfxAction {
			action: crate::host::ACTION_INSTANCE_CHANGED,
			status: crate::suites::status::FAILED,
		})
	));
}

#[test]
fn input_state_follows_each_job_even_after_early_exit() {
	let inst = make_instance(
		vec![],
		vec![("test.probe_inputs", Value::Int(1))],
		&["Source", "Matte", "Output"],
		vec![],
	);
	let mut j = job(f32_texture(2, 2, 0.), Some(f32_texture(2, 2, 0.5)));
	let matte = &inst.clips[1];
	for supplied in [true, false, true] {
		j.inputs.clear();
		if supplied {
			j.inputs.push(("Matte".into(), f32_texture(2, 2, 0.75)));
		}
		// Read live texture state inside Render. The temporal guard releases
		// every snapshot as soon as the action completes.
		inst.props.set_one("test.live.Matte", Value::Int(-1));
		inst.props.set_one("test.live.Source", Value::Int(-1));
		render_frame(&inst, &j).unwrap();
		assert!(matches!(
			inst.props.get("test.live.Source", 0),
			Some(Value::Int(1))
		));
		assert!(
			matches!(inst.props.get("test.live.Matte",0),Some(Value::Int(n)) if n==i32::from(supplied))
		);
		assert!(
			matches!(matte.props.get(crate::host::PROP_CLIP_CONNECTED,0),Some(Value::Int(n)) if n==i32::from(supplied))
		);
		assert!(matte.input_texture_value().is_none());
		assert!(matches!(
			matte.fetch_image(0., RenderScale { x: 1., y: 1. }, None),
			Err(Error::NotFound)
		));
	}
	matte.set_input_texture(Some(f32_texture(2, 2, 1.)), 0.);
	j.inputs.clear();
	inst.cancel
		.store(true, std::sync::atomic::Ordering::Relaxed);
	assert!(render_frame(&inst, &j).is_err());
	assert!(!matte.has_input_time(0.));
	assert!(matches!(
		matte.props.get(crate::host::PROP_CLIP_CONNECTED, 0),
		Some(Value::Int(0))
	));
}

/// render_frame: same-time isIdentity hit → passthrough the referenced input
/// clip's frame; a reference to an unknown clip → explicit failure.
#[test]
fn render_frame_byte_identity_preserves_float() {
	let inst = make_instance(
		vec![],
		vec![
			(
				crate::instance::depth::SUPPORTED,
				Value::String(cs("OfxBitDepthByte")),
			),
			("test.identity_clip", Value::String(cs("Source"))),
			("test.identity_time", Value::Double(0.0)),
		],
		&["Source", "Output"],
		vec![],
	);
	let src_tex = f32_texture(2, 2, 0.5);
	inst.clips[0].set_input_texture(Some(src_tex.clone()), 0.0);
	let j = job(f32_texture(2, 2, 0.25), Some(src_tex));
	let (out, _) = render_frame(&inst, &j).expect("passthrough should succeed");
	assert_eq!(first_pixel(&out), [0.5, 0.5, 0.5, 0.5]);
}
#[test]
fn render_frame_identity_passthrough() {
	let inst = make_instance(
		vec![],
		vec![
			("test.identity_clip", Value::String(cs("Source"))),
			("test.identity_time", Value::Double(0.0)),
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
	assert_eq!(gain(), ParamValue::Double([0.25, 0.0, 0.0], 1));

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

#[test]
fn ordinary_effects_do_not_request_temporal_inputs() {
	let inst = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
	assert!(inst.get_frames_needed(1.0, 30.0).unwrap().is_empty());
}

#[test]
fn clip_metadata_tracks_job_preferences_and_disconnects() {
	use crate::host::{PROP_CLIP_CONNECTED, PROP_CONTINUOUS_SAMPLES, PROP_FRAME_RATE};
	let inst = make_instance(vec![], vec![], &["Source", "Mask", "Output"], vec![]);
	let mut render = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	render.time = 1.25;
	render.project.frame_rate = 30.0;
	render.metadata.interval = Some([1.0, 3.0]);
	render.metadata.sources.insert(
		"Source".into(),
		quercus_render::eval::SourceMetadata {
			pixel_aspect: None,
			frame_rate: 25.0,
			duration_seconds: 5.0,
			pixel_format: 0,
			channels: 3,
		},
	);
	render.inputs.push(("Mask".into(), f32_texture(2, 2, 0.25)));
	render_frame(&inst, &render).unwrap();
	let (source, mask, output) = (&inst.clips[0], &inst.clips[1], &inst.clips[2]);
	let range = source.frame_range().unwrap();
	assert_eq!((range.min, range.max), (30.0, 89.0));
	assert!(matches!(
		source.props.get(PROP_FRAME_RATE, 0),
		Some(Value::Double(30.0))
	));
	assert!(matches!(
		source.props.get("OfxImageEffectPropUnmappedFrameRate", 0),
		Some(Value::Double(25.0))
	));
	assert!(matches!(
		source.props.get("OfxImageEffectPropUnmappedFrameRange", 1),
		Some(Value::Double(124.0))
	));
	assert!(
		matches!(source.props.get("OfxImageClipPropUnmappedPixelDepth",0),Some(Value::String(s)) if s == cs("OfxBitDepthFloat"))
	);
	assert!(
		matches!(source.props.get("OfxImageClipPropUnmappedComponents",0),Some(Value::String(s)) if s == cs("OfxImageComponentRGBA"))
	);
	assert!(matches!(
		mask.props.get(PROP_CLIP_CONNECTED, 0),
		Some(Value::Int(1))
	));
	render.inputs.clear();
	render.time = 1.5;
	inst.props.set_one("test.rate", Value::Double(60.0));
	render_frame(&inst, &render).unwrap();
	assert!(matches!(
		mask.props.get(PROP_CLIP_CONNECTED, 0),
		Some(Value::Int(0))
	));
	assert!(mask.input_texture_value().is_none());
	assert!(matches!(
		output.props.get(PROP_FRAME_RATE, 0),
		Some(Value::Double(30.0))
	));
	assert!(matches!(
		output.props.get(PROP_CONTINUOUS_SAMPLES, 0),
		Some(Value::Int(1))
	));
	assert_eq!(output.frame_range().unwrap().max, 89.0);
	assert!(matches!(
		inst.props.get("test.time", 0),
		Some(Value::Double(45.0))
	));
	render.metadata.interval = Some([0., 0.05]);
	render.time = 0.;
	render_frame(&inst, &render).unwrap();
	assert_eq!(output.frame_range().unwrap().max, 1.0);
	render.project.frame_rate = f64::NAN;
	render.time = 1.0;
	render_frame(&inst, &render).unwrap();
	assert!(matches!(
		inst.props.get("test.time", 0),
		Some(Value::Double(24.0))
	));
	assert!(matches!(
		output.props.get(PROP_FRAME_RATE, 0),
		Some(Value::Double(24.0))
	));
	inst.props.remove("test.rate");
	render.metadata.interval = Some([0., 0.]);
	render_frame(&inst, &render).unwrap();
	assert_eq!(output.frame_range().unwrap().max, 0.0);
	assert!(matches!(
		output.props.get(PROP_CONTINUOUS_SAMPLES, 0),
		Some(Value::Int(0))
	));
}

#[test]
fn sequential_effect_rejects_seeks_and_resets_order_on_end() {
	use crate::host::PROP_SEQUENTIAL;
	let inst = make_instance(
		vec![],
		vec![
			(PROP_SEQUENTIAL, Value::Int(1)),
			("test.record_actions", Value::Int(1)),
		],
		&["Source", "Output"],
		vec![],
	);
	let mut j = job(f32_texture(2, 2, 0.), Some(f32_texture(2, 2, 1.)));
	let range = OfxRangeD {
		min: 0.,
		max: 2. / 24.,
	};
	assert!(render_frame(&inst, &j).is_err());
	begin_sequence(&inst, range, None).unwrap();
	render_frame(&inst, &j).unwrap();
	assert!(render_frame(&inst, &j).is_err());
	j.time = 2. / 24.;
	assert!(render_frame(&inst, &j).is_err());
	j.time = 1. / 24.;
	inst.cancel
		.store(true, std::sync::atomic::Ordering::Relaxed);
	assert!(render_frame(&inst, &j).is_err());
	inst.cancel
		.store(false, std::sync::atomic::Ordering::Relaxed);
	render_frame(&inst, &j).unwrap();
	j.time = 0.;
	assert!(render_frame(&inst, &j).is_err());
	j.time = 2. / 24.;
	render_frame(&inst, &j).unwrap();
	end_sequence(&inst, range, None).unwrap();
	let single = OfxRangeD {
		min: j.time,
		max: j.time,
	};
	begin_sequence(&inst, single, None).unwrap();
	render_frame(&inst, &j).unwrap();
	end_sequence(&inst, single, None).unwrap();

	inst.props.set_one(PROP_SEQUENTIAL, Value::Int(2));
	begin_sequence(&inst, range, None).unwrap();
	render_frame(&inst, &j).unwrap();
	j.time = 0.;
	render_frame(&inst, &j).unwrap();
	inst.props.set_one(PROP_SEQUENTIAL, Value::Int(1));
	assert!(render_frame(&inst, &j).is_err());
	end_sequence(&inst, range, None).unwrap();
	assert!(
		matches!(inst.props.get("test.order",0), Some(Value::String(v)) if v.to_str().unwrap()==concat!(
		"begin=1 render0=1 render1=1 render2=1 end=1 ",
		"begin=1 render2=1 end=1 ",
		"begin=0 render2=0 render0=0 end=0 "))
	);
}

#[test]
fn interrupted_ordered_frame_requires_new_sequence() {
	unsafe extern "C" fn cancel(_: f64, _: *mut std::ffi::c_void) -> i32 {
		1
	}
	for (key, value) in [
		("test.transient_abort", 1),
		("test.cancel_on_render", 1),
		("test.render_status", crate::suites::status::FAILED),
	] {
		let inst = make_instance(
			vec![],
			vec![
				(crate::host::PROP_SEQUENTIAL, Value::Int(1)),
				(key, Value::Int(value)),
			],
			&["Source", "Output"],
			vec![],
		);
		*inst.progress_cb.lock().unwrap() = Some((cancel, 0));
		let mut j = job(f32_texture(2, 2, 0.), Some(f32_texture(2, 2, 1.)));
		let range = OfxRangeD {
			min: 0.,
			max: 1. / 24.,
		};
		begin_sequence(&inst, range, None).unwrap();
		assert!(render_frame(&inst, &j).is_err());
		inst.props.set_one(key, Value::Int(0));
		assert!(render_frame(&inst, &j).is_err());
		j.time = range.max;
		assert!(render_frame(&inst, &j).is_err());
		end_sequence(&inst, range, None).unwrap();
		j.time = 0.;
		begin_sequence(&inst, range, None).unwrap();
		render_frame(&inst, &j).unwrap();
		end_sequence(&inst, range, None).unwrap();
	}
}

#[test]
fn proxy_tile_preserves_exterior_and_maps_canonical_inputs() {
	for name in [
		"OfxImageEffectPropSupportsTiles",
		"OfxImageEffectPropSupportsMultiResolution",
		"OfxImageEffectPropSupportsMultipleClipPARs",
	] {
		assert!(matches!(
			crate::host::Host::global().props.get(name, 0),
			Some(Value::Int(1))
		));
	}
	let inst = make_instance(
		vec![("OfxImageEffectPropSupportsMultipleClipPARs", Value::Int(1))],
		vec![("test.source_par", Value::Double(2.))],
		&["Source", "Output"],
		vec![],
	);
	let mut frame = f32_frame(4, 4, 0.);
	for (i, p) in frame.data.chunks_exact_mut(16).enumerate() {
		p[..4].copy_from_slice(&(i as f32).to_le_bytes());
	}
	let mut j = job(f32_texture(2, 2, 0.75), Some(Texture::wrap_frame(frame)));
	j.project.pixel_aspect_ratio = 1.5;
	let window = OfxRectD {
		x1: 1.,
		y1: 0.,
		x2: 2.,
		y2: 2.,
	};
	let scale = RenderScale { x: 0.5, y: 0.5 };
	let (out, _) = render_frame_region(&inst, &j, scale, Some(window)).unwrap();
	let frame = render::texture_get_frame(&out).unwrap();
	let red: Vec<_> = frame
		.data
		.chunks_exact(16)
		.map(|p| f32::from_le_bytes(p[..4].try_into().unwrap()))
		.collect();
	assert_eq!(red, vec![0.75, 0., 0.75, 0.]);
	for (key, expected) in [
		("test.sample", 7.),
		("test.OfxImagePropPixelAspectRatio.0", 2.),
		("test.output_par", 1.5),
		("test.OfxImageEffectPropRenderScale.0", 0.5),
		("action.OfxImageEffectPropRenderScale", 0.5),
	] {
		assert!(
			matches!(inst.props.get(key,0),Some(Value::Double(v)) if v==expected),
			"{key}"
		);
	}
	for (key, expected) in [
		("test.OfxImagePropBounds.0", 1),
		("test.OfxImagePropBounds.1", 0),
		("test.OfxImagePropBounds.2", 2),
		("test.OfxImagePropBounds.3", 2),
		("test.OfxImagePropRegionOfDefinition.0", 0),
		("test.OfxImagePropRowBytes.0", 16),
		("action.OfxImageEffectPropRenderWindow", 1),
	] {
		assert!(
			matches!(inst.props.get(key,0),Some(Value::Int(v)) if v==expected),
			"{key}"
		);
	}
	assert!(render_frame_region(&inst, &j, scale, Some(OfxRectD { x2: 3., ..window })).is_err());
	assert!(render_frame_region(
		&inst,
		&j,
		RenderScale {
			x: f64::NAN,
			..scale
		},
		None
	)
	.is_err());
}

#[test]
fn non_tiled_effect_receives_full_raster_for_tile_request() {
	let inst = make_instance(
		vec![("OfxImageEffectPropSupportsMultipleClipPARs", Value::Int(1))],
		vec![
			("test.source_par", Value::Double(2.)),
			(crate::host::PROP_SUPPORTS_TILES, Value::Int(0)),
		],
		&["Source", "Output"],
		vec![],
	);
	let j = job(f32_texture(2, 2, 0.75), Some(f32_texture(4, 4, 0.25)));
	let tile = OfxRectD {
		x1: 1.,
		x2: 2.,
		y1: 0.,
		y2: 2.,
	};
	let (out, _) =
		render_frame_region(&inst, &j, RenderScale { x: 0.5, y: 0.5 }, Some(tile)).unwrap();
	for key in [
		"test.OfxImagePropBounds.0",
		"action.OfxImageEffectPropRenderWindow",
	] {
		assert!(matches!(inst.props.get(key, 0), Some(Value::Int(0))));
	}
	assert_eq!(first_pixel(&out), [0.75; 4]);
	assert!(render_frame_region(&inst, &j, RenderScale { x: 1e-310, y: 1. }, None).is_err());
}

#[test]
fn square_input_keeps_its_own_aspect_in_anamorphic_project() {
	let inst = make_instance(
		vec![("OfxImageEffectPropSupportsMultipleClipPARs", Value::Int(1))],
		vec![],
		&["Source", "Output"],
		vec![],
	);
	let mut source = f32_frame(4, 2, 0.);
	source.params.pixel_aspect_num = 1;
	source.params.pixel_aspect_den = 1;
	let mut j = job(f32_texture(4, 2, 0.), Some(Texture::wrap_frame(source)));
	j.project.pixel_aspect_ratio = 1.5;
	let single = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
	assert!(render_frame(&single, &j).is_err());
	let (output, _) = render_frame(&inst, &j).unwrap();
	let next = make_instance(
		vec![("OfxImageEffectPropSupportsMultipleClipPARs", Value::Int(1))],
		vec![],
		&["Source", "Output"],
		vec![],
	);
	let next_job = job(f32_texture(4, 2, 0.), Some(output));
	render_frame(&next, &next_job).unwrap();
	assert_eq!(next.clips[0].pixel_aspect(), 1.5);
	assert_eq!(inst.clips[0].pixel_aspect(), 1.);
	assert_eq!(inst.clips[1].pixel_aspect(), 1.5);
	let region = OfxRectD {
		x1: 2.,
		x2: 4.,
		y1: 0.,
		y2: 2.,
	};
	// A render may release its input snapshot when the action ends.
	inst.clips[0].set_input_texture(j.src.clone(), j.time);
	let bounds = inst.clips[0]
		.fetch_image(0., RenderScale { x: 1., y: 1. }, Some(region))
		.unwrap()
		.bounds();
	assert_eq!((bounds.x1, bounds.x2), (2., 4.));
}

#[test]
fn temporal_region_samples_the_selected_frame_at_proxy_scale() {
	let inst = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
	let clip = &inst.clips[0];
	clip.set_input_frames(
		[(0., f32_texture(4, 4, 0.25)), (1., f32_texture(4, 4, 0.75))],
		24.,
		1.,
	);
	clip.set_video_params(4, 4);
	let region = OfxRectD {
		x1: 2.,
		x2: 4.,
		y1: 0.,
		y2: 4.,
	};
	for (t, expected) in [(0., 0.25), (1., 0.75)] {
		let image = clip
			.fetch_image(t, RenderScale { x: 0.5, y: 0.5 }, Some(region))
			.unwrap();
		assert_eq!((image.bounds().x1, image.bounds().x2), (1., 2.));
		assert_eq!(
			f32::from_le_bytes(image.data[..4].try_into().unwrap()),
			expected
		);
	}
	clip.clear_input_frames();
	assert!(!clip.has_input_time(0.));
}

#[test]
fn packed_mask_prevents_rgba_gl_dispatch() {
	let _gl = GlAcquireTestGuard::new(false);
	let inst = make_instance(
		vec![],
		vec![("test.record_actions", Value::Int(1))],
		&["Source", "Output", "Mask"],
		vec![],
	);
	inst.clips[2].props.define(
		crate::descriptor::CLIP_SUPPORTED_COMPONENTS,
		vec![Value::String(cs("OfxImageComponentAlpha"))],
	);
	let range = OfxRangeD { min: 0., max: 1. };
	inst.begin_sequence_inner_locked(range, crate::instance::RenderMode::OpenGl, None)
		.unwrap();
	let mut j = job(f32_texture(2, 2, 0.), Some(f32_texture(2, 2, 0.5)));
	j.renderer = Some(std::sync::Arc::new(crate::render::GlKindMarker));
	j.inputs.push(("Mask".into(), f32_texture(2, 2, 0.25)));
	render_frame(&inst, &j).unwrap();
	assert_eq!(inst.sequence_mode(), Some(crate::instance::RenderMode::Cpu));
	assert_eq!(inst.clips[2].negotiated_channels(), 1);
	assert!(
		matches!(inst.props.get("test.action_log",0),Some(Value::String(log)) if log.to_string_lossy()=="begin.gl;end.gl;begin.cpu;render.cpu;")
	);
	end_sequence(&inst, range, None).unwrap();
}

#[test]
fn explicit_gl_depth_is_independent_of_cpu_depth() {
	for (depth, expected) in [
		(None, true),
		(Some("OfxBitDepthFloat"), true),
		(Some("OfxBitDepthHalf"), true),
		(Some("OfxBitDepthShort"), true),
		(Some("OfxBitDepthByte"), true),
		(Some("OfxBitDepthUnknown"), false),
	] {
		let mut props = vec![(
			crate::host::PROP_GL_RENDER_SUPPORTED,
			Value::String(cs("needed")),
		)];
		if let Some(depth) = depth {
			props.push((crate::host::PROP_GL_PIXEL_DEPTH, Value::String(cs(depth))));
		}
		let inst = make_instance(
			props,
			vec![
				("test.gl_succeed", Value::Int(1)),
				(
					crate::instance::depth::SUPPORTED,
					Value::String(cs("OfxBitDepthByte")),
				),
			],
			&["Source", "Output"],
			vec![],
		);
		let marker: Renderer = std::sync::Arc::new(crate::render::GlKindMarker);
		assert_eq!(
			should_use_opengl(&inst, &Some(marker)),
			expected,
			"{depth:?}"
		);
	}
}

#[test]
fn opencl_negotiation_and_frame() {
	use crate::{opencl, suites::fetch_suite};
	let enabled = opencl::runtime().is_some();
	assert_eq!(fetch_suite("OfxOpenCLProgramSuite", 1).is_some(), enabled);
	assert!(fetch_suite("OfxOpenCLProgramSuite", 2).is_none());
	if std::env::var_os("QUERCUS_TEST_REQUIRE_OPENCL").is_some() {
		assert!(enabled);
	}
	let request = job(f32_texture(2, 2, 0.), Some(f32_texture(2, 2, 0.25)));
	let range = OfxRangeD { min: 0., max: 1. };
	for (decline, cpu) in [(false, true), (true, true), (false, false), (true, false)] {
		let inst = make_instance(
			vec![],
			vec![
				(opencl::SUPPORT, Value::String(cs("true"))),
				("test.record_actions", Value::Int(1)),
				(
					crate::host::PROP_CPU_RENDER_SUPPORTED,
					Value::String(cs(if cpu { "true" } else { "false" })),
				),
			],
			&["Source", "Output"],
			vec![],
		);
		if decline {
			inst.props.set_one("test.decline", Value::Int(1));
		}
		if !enabled && !cpu {
			assert!(begin_sequence(&inst, range, None).is_err());
			assert!(render_frame(&inst, &request).is_err());
			continue;
		}
		begin_sequence(&inst, range, None).unwrap();
		let result = render_frame(&inst, &request);
		if decline && !cpu {
			assert!(result.is_err())
		} else {
			assert_eq!(
				first_pixel(&result.unwrap().0),
				if enabled && !decline {
					[0.75; 4]
				} else {
					[0.; 4]
				}
			);
		}
		end_sequence(&inst, range, None).unwrap();
		let Some(Value::String(actions)) = inst.props.get("test.action_log", 0) else {
			panic!()
		};
		assert_eq!(
			actions.to_str().unwrap(),
			if !enabled {
				"begin.cpu;render.cpu;end.cpu;"
			} else if decline && cpu {
				"begin.opencl;render.opencl;end.opencl;begin.cpu;render.cpu;end.cpu;"
			} else {
				"begin.opencl;render.opencl;end.opencl;"
			}
		);
		inst.cancel
			.store(true, std::sync::atomic::Ordering::Relaxed);
		assert!(render_frame(&inst, &request).is_err());
	}

	if enabled {
		for flag in [
			"test.fatal_begin",
			"test.fatal_render",
			"test.cancel_cl",
			"test.progress_cl",
		] {
			let inst = make_instance(
				vec![],
				vec![
					(opencl::SUPPORT, Value::String(cs("true"))),
					("test.record_actions", Value::Int(1)),
					(flag, Value::Int(1)),
				],
				&["Source", "Output"],
				vec![],
			);
			if flag == "test.progress_cl" {
				unsafe extern "C" fn cancel(_: f64, _: *mut std::ffi::c_void) -> i32 {
					1
				}
				*inst.progress_cb.lock().unwrap() = Some((cancel, 0));
			}
			if flag == "test.fatal_begin" {
				assert_eq!(
					begin_sequence(&inst, range, None).unwrap_err().ofx_status(),
					Some(crate::suites::status::ERR_FATAL)
				);
			} else {
				let err = render_frame(&inst, &request).err().unwrap();
				if flag == "test.progress_cl" {
					assert!(matches!(err, Error::Failed(_)))
				} else if flag == "test.cancel_cl" {
					assert!(inst.cancel.load(std::sync::atomic::Ordering::Relaxed))
				} else {
					assert_eq!(err.ofx_status(), Some(crate::suites::status::ERR_FATAL));
				}
			}
			assert!(
				matches!(inst.props.get("test.action_log",0),Some(Value::String(v)) if !v.to_string_lossy().contains("cpu"))
			);
		}
	}
	assert_eq!(opencl::LIVE.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn preview_draft_resets_for_export() {
	let inst = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
	let mut j = job(f32_texture(2, 2, 0.), Some(f32_texture(2, 2, 0.2)));
	for (preview, project) in [(true, false), (false, false), (false, true), (false, false)] {
		j.interactive = preview;
		j.project.draft = preview;
		j.project.interactive = project;
		render_frame(&inst, &j).unwrap();
		for k in [
			crate::host::PROP_INTERACTIVE_RENDER,
			crate::host::PROP_RENDER_QUALITY_DRAFT,
		] {
			assert!(
				matches!(inst.props.get(&format!("test.{k}"),0),Some(Value::Int(v)) if v==i32::from(preview || (project && k==crate::host::PROP_INTERACTIVE_RENDER)))
			)
		}
		assert!(
			matches!(inst.props.get("test.OfxImageEffectPropFieldToRender",0),Some(Value::String(v)) if v.to_bytes()==b"OfxFieldNone")
		);
	}
}

#[test]
fn fields_plan_both_samples_and_report_matching_sequence() {
	use crate::host::*;
	let inst = make_instance(
		vec![],
		vec![(crate::descriptor::CLIP_TEMPORAL_ACCESS, Value::Int(1))],
		&["Source", "Output"],
		vec![],
	);
	let mut frame = f32_frame(2, 4, 0.5);
	frame.params.interlacing = 1;
	let src = Texture::wrap_frame(frame.clone());
	let mut j = job(f32_texture(2, 4, 0.), Some(src.clone()));
	j.project.frame_rate = 25.;
	j.interactive = true;
	let plan = frames_needed_for_job(
		&inst,
		&[],
		&[],
		0.,
		j.project,
		&j.metadata,
		&[("Source".into(), src)],
	)
	.unwrap();
	assert_eq!(plan[0].1, [(0., 0.), (0.5, 0.5)]);
	let _clock = crate::suites::FrameClock::enter(25.).unwrap();
	prepare_clips(&inst, &j);
	let range = OfxRangeD {
		min: 0.,
		max: 0.5 / 25.,
	};
	begin_sequence_locked(&inst, range, None).unwrap();
	render_frame_locked(&inst, &j).unwrap();
	end_sequence_locked(&inst, range).unwrap();
	for action in [ACTION_BEGIN_SEQUENCE, ACTION_END_SEQUENCE] {
		for key in [PROP_FRAME_STEP, PROP_FRAME_RANGE] {
			assert!(matches!(
				inst.props.get(&format!("{action}.{key}"), 0),
				Some(Value::Double(0.5))
			));
		}
		assert!(matches!(
			inst.props
				.get(&format!("{action}.{PROP_INTERACTIVE_RENDER}"), 0),
			Some(Value::Int(1))
		));
	}
	assert!(render_frame_region(&inst, &j, RenderScale { x: 0.5, y: 0.5 }, None).is_err());
	j.dst = f32_texture(2, 3, 0.);
	assert!(render_frame(&inst, &j).is_err());
	j.dst = f32_texture(2, 4, 0.);
	frame.params.interlacing = 2;
	j.inputs
		.push(("Other".into(), Texture::wrap_frame(frame.clone())));
	assert!(render_frame(&inst, &j).is_err());
	j.inputs.clear();
	inst.props.set_one(
		PROP_CPU_RENDER_SUPPORTED,
		Value::String(std::ffi::CString::new("false").unwrap()),
	);
	assert!(render_frame(&inst, &j).is_err());
	inst.props.set_one(
		PROP_CPU_RENDER_SUPPORTED,
		Value::String(std::ffi::CString::new("true").unwrap()),
	);
	j.dst = Texture::wrap_frame(frame);
	assert!(render_frame(&inst, &j).is_err());
}

#[test]
fn cuda_output_uses_ticket_scale() {
	let _environment = install_cuda_test_environment();
	let inst = make_instance(vec![], vec![], &["Source", "Output"], vec![]);
	let (output, _) = super::prepare_cuda_output(
		crate::instance::RenderScale { x: 0.5, y: 0.25 },
		&inst,
		crate::image::BitDepth::Float,
		crate::image::Components::Rgba,
		crate::instance::OfxRectD {
			x1: 0.,
			y1: 0.,
			x2: 2.,
			y2: 2.,
		},
		false,
	)
	.unwrap();
	for (index, expected) in [0.5, 0.25].into_iter().enumerate() {
		assert!(
			matches!(output.props.get(crate::host::PROP_RENDER_SCALE,index),Some(Value::Double(x)) if x==expected)
		);
	}
}

#[test]
fn chained_input_uses_effect_output_par_and_scaled_identity() {
	let inst = make_instance(
		vec![],
		vec![
			("OfxImageEffectPropSupportsMultipleClipPARs", Value::Int(1)),
			("test.identity_clip", Value::String(cs("Source"))),
			("test.identity_time", Value::Double(0.)),
		],
		&["Source", "Output"],
		vec![],
	);
	let mut j = job(f32_texture(2, 2, 0.), Some(f32_texture(2, 2, 0.5)));
	j.project.width = 5.;
	j.project.height = 4.;
	j.project.pixel_aspect_ratio = 1.25;
	j.project.render_size = Some((2, 2));
	j.metadata.sources.insert(
		"Source".into(),
		quercus_render::eval::SourceMetadata {
			pixel_aspect: Some(1.),
			frame_rate: 25.,
			duration_seconds: 1.,
			pixel_format: 0,
			channels: 4,
		},
	);
	let _scale = super::GraphScale::enter(&j);
	super::prepare_clips(&inst, &j);
	assert_eq!(inst.clips[0].pixel_aspect(), 1.);
	j.metadata.project_inputs.push("Source".into());
	super::prepare_clips(&inst, &j);
	assert_eq!(inst.clips[0].pixel_aspect(), 1.25);
	let (out, _) = render_frame(&inst, &j).unwrap();
	assert_eq!(first_pixel(&out), [0.5; 4]);
}

#[test]
fn respects_boolean_gpu_toggle_on_each_ticket() {
	let _environment = install_cuda_test_environment();
	let mut inst = make_instance(
		vec![],
		vec![(
			crate::host::PROP_CUDA_RENDER_SUPPORTED,
			Value::String(cs("true")),
		)],
		&["Source", "Output"],
		vec![Box::new(ParamInstance::from_def(ParamDef::new(
			"useGPU",
			crate::param::TYPE_BOOLEAN,
		)))],
	);
	let mut ticket = job(f32_texture(2, 2, 0.0), Some(f32_texture(2, 2, 0.5)));
	for name in ["useGPU", "UseGpu", "use_gpu", "enableGPU", "enable_gpu"] {
		inst.params.params[0].def.name = name.into();
		for enabled in [true, false, true] {
			ticket.values = vec![(name.into(), crate::node::Value::bool_(enabled))];
			render_frame(&inst, &ticket).unwrap();
			assert!(
				matches!(inst.props.get("test.cuda_enabled", 0), Some(Value::Int(v)) if v == i32::from(enabled))
			);
		}
	}
	inst.params.params[0].def.name = "gpuDevice".into();
	inst.params.params[0].set_ofx(crate::param::ParamValue::Bool(false));
	assert!(!cpu_requested(&inst, 0.));
	inst.params.params[0] = Box::new(ParamInstance::from_def(ParamDef::new(
		"useGPU",
		crate::param::TYPE_CHOICE,
	)));
	assert!(!cpu_requested(&inst, 0.));
}
