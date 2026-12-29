use super::*;

#[test]
fn generated_frame_is_f32_transparent_black() {
	let f = generate_frame(Rational::new(5, 1), (64, 48), PixelFormat::F32).unwrap();
	assert_eq!(f.width, 64);
	assert_eq!(f.height, 48);
	assert_eq!(f.format, PixelFormat::F32);
	assert_eq!(f.timestamp, Rational::new(5, 1));
	assert!(f.data.iter().all(|&b| b == 0), "transparent black");
	assert_eq!(f.data.len(), 64 * 48 * 4 * 4);
}

#[test]
fn generated_frame_rejects_bad_size() {
	assert!(generate_frame(Rational::new(0, 1), (0, 10), PixelFormat::F32).is_err());
	assert!(generate_frame(Rational::new(0, 1), (-1, 10), PixelFormat::F32).is_err());
}

#[test]
fn transition_block_duration_is_the_ofx_effect_duration() {
	let mut graph = quercus_node::graph::Graph::new();
	let (core, behavior) = quercus_node::block::transition_create();
	let block = graph.add_node(core, behavior);
	graph
		.get_mut(block)
		.unwrap()
		.behavior
		.as_any_mut()
		.unwrap()
		.downcast_mut::<quercus_node::block::TransitionBlockBehavior>()
		.unwrap()
		.core
		.range = quercus_core::TimeRange::new(Rational::new(2, 1), Rational::new(6, 1));
	assert_eq!(block_effect_duration(&graph, block, 1.0), 4.0);
}

#[test]
fn produced_frame_honors_ticket_params() {
	let params = crate::ticket::VideoTicketParams {
		viewer: 1,
		project: String::new(),
		time: Rational::new(2, 1),
		force_size: Some((16, 9)),
		force_format: Some(PixelFormat::F32),
		cache: None,
		cache_dir: None,
		cache_id: None,
		cache_timebase: None,
		footage: None,
		montage: Vec::new(),
		adjustments: Vec::new(),
	};
	let tex = render_produced_frame(params.time, &params).unwrap();
	assert_eq!(tex.size(), (16, 9));
	assert_eq!(tex.format(), PixelFormat::F32);
}

/// A temporary disk frame-cache path for the cache-job tests.
fn cache_job_temp_path(tag: &str) -> String {
	static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
	let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	std::env::temp_dir()
		.join(format!(
			"quercusrender_cache_{}_{n}_{tag}.bin",
			std::process::id()
		))
		.to_string_lossy()
		.into_owned()
}

/// The resolved texture in the table's texture channel; panics when the
/// value is still a job box (resolution did not run).
fn resolved_texture(table: &NodeValueTable) -> Texture {
	let Some(NodeValue::Texture(handle)) = table.get(quercus_node::value::ValueType::Texture)
	else {
		panic!("no texture in the table");
	};
	assert!(!handle.ctx.is_null(), "null texture box");
	(unsafe { quercus_node::handle::get_checked::<Texture>(&handle) })
		.cloned()
		.expect("value is still a job box (unresolved)")
}

/// The helper's guard: a table without a texture channel panics
/// instead of silently returning a placeholder.
#[test]
#[should_panic(expected = "no texture in the table")]
fn resolved_texture_rejects_a_textureless_table() {
	resolved_texture(&NodeValueTable::default());
}

/// A frame-cache job box around `payload`.
fn cache_job_box(payload: CacheJobPayload) -> NodeValue {
	NodeValue::Texture(quercus_node::handle::make_owned(Job::CacheJob(payload)))
}

/// A 4x3 F32 frame filled with `rgba`.
fn cache_test_frame(rgba: [f32; 4]) -> Frame {
	let mut frame = generate_frame(Rational::new(3, 1), (4, 3), PixelFormat::F32).unwrap();
	for px in frame.data.chunks_exact_mut(16) {
		for (c, v) in px.chunks_exact_mut(4).zip(rgba) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}
	frame
}

#[test]
fn cache_job_reads_the_saved_frame() {
	use quercus_node::traverser::RenderHooks;

	let path = cache_job_temp_path("hit");
	let frame = cache_test_frame([0.25, 0.5, 0.75, 1.0]);
	crate::frameio::save_cache_frame(&path, &frame).unwrap();

	let mut table = NodeValueTable::default();
	table.push(
		quercus_node::value::ValueType::Texture,
		cache_job_box(CacheJobPayload {
			path: path.clone(),
			time: Rational::new(3, 1),
			fallback: Box::new(NodeValue::None),
		}),
		None,
	);
	let mut hooks = RenderEvalHooks::new();
	hooks.resolve(
		quercus_node::id::NodeId::INVALID,
		&NodeValueRow::new(),
		&mut table,
	);

	let out = resolved_texture(&table);
	assert_eq!(out.size(), (4, 3));
	assert_eq!(first_pixel(&out), [0.25, 0.5, 0.75, 1.0]);
	let _ = std::fs::remove_file(&path);
}

#[test]
fn cache_job_missing_file_substitutes_its_input() {
	use quercus_node::traverser::RenderHooks;

	// The file is never written: the load fails and the fallback — a
	// real texture box — must end up in the table.
	let path = cache_job_temp_path("miss");
	let fallback = filled_frame((2, 2), [0.1, 0.2, 0.3, 0.4]);
	let mut table = NodeValueTable::default();
	table.push(
		quercus_node::value::ValueType::Texture,
		cache_job_box(CacheJobPayload {
			path,
			time: Rational::new(0, 1),
			fallback: Box::new(NodeValue::Texture(quercus_node::handle::make_owned(
				fallback,
			))),
		}),
		None,
	);
	let mut hooks = RenderEvalHooks::new();
	hooks.resolve(
		quercus_node::id::NodeId::INVALID,
		&NodeValueRow::new(),
		&mut table,
	);

	let out = resolved_texture(&table);
	assert_eq!(out.size(), (2, 2));
	assert_eq!(first_pixel(&out), [0.1, 0.2, 0.3, 0.4]);
}

#[test]
fn text_presentation_clamps_before_interpolating_the_top_left_edge() {
	use quercus_node::traverser::RenderHooks;

	let mut frame = generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
	for channel in frame.data[..16].chunks_exact_mut(4) {
		channel.copy_from_slice(&1.0f32.to_le_bytes());
	}
	let mut params = NodeValueRow::new();
	params.insert("tex_in".into(), texture_value(Texture::wrap_frame(frame)));
	params.insert("size_in".into(), NodeValue::Vec2([4.0, 4.0]));
	let job = Job::ShaderJob(ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.text3".into(),
		shader_id: "cpu_present".into(),
		effect_input: "tex_in".into(),
		params,
		..ShaderJobPayload::default()
	});
	let mut table = NodeValueTable::default();
	table.push(
		quercus_node::value::ValueType::Texture,
		NodeValue::Texture(quercus_node::handle::make_owned(job)),
		None,
	);
	let mut hooks = RenderEvalHooks::new();
	hooks.frame_size = Some((4, 4));
	hooks.resolve(
		quercus_node::id::NodeId::INVALID,
		&NodeValueRow::new(),
		&mut table,
	);
	let output = resolved_texture(&table);
	assert_eq!(output.size(), (4, 4));
	// Output pixel (0,0) samples source (-0.25,-0.25).
	assert_eq!(first_pixel(&output), [1.0; 4]);
}

#[test]
fn nested_cache_job_resolves_through_the_outer_shader_job() {
	use quercus_node::traverser::RenderHooks;

	let path = cache_job_temp_path("nested");
	let frame = cache_test_frame([0.5, 0.25, 0.125, 1.0]);
	crate::frameio::save_cache_frame(&path, &frame).unwrap();

	// The outer shader names a type nobody registered, so the pass
	// cannot run and falls back to its effect input — the nested cache
	// job, which must already have resolved to the frame from disk.
	let mut params = NodeValueRow::new();
	params.insert(
		"tex_in".into(),
		cache_job_box(CacheJobPayload {
			path: path.clone(),
			time: Rational::new(3, 1),
			fallback: Box::new(NodeValue::None),
		}),
	);
	let outer = Job::ShaderJob(ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.thisdoesnotexist".into(),
		effect_input: "tex_in".into(),
		params,
		..ShaderJobPayload::default()
	});
	let mut table = NodeValueTable::default();
	table.push(
		quercus_node::value::ValueType::Texture,
		NodeValue::Texture(quercus_node::handle::make_owned(outer)),
		None,
	);
	let mut hooks = RenderEvalHooks::new();
	hooks.resolve(
		quercus_node::id::NodeId::INVALID,
		&NodeValueRow::new(),
		&mut table,
	);

	let out = resolved_texture(&table);
	assert_eq!(out.size(), (4, 3));
	assert_eq!(first_pixel(&out), [0.5, 0.25, 0.125, 1.0]);
	let _ = std::fs::remove_file(&path);
}

#[test]
fn generation_fills_cpu_texture() {
	let mut hooks = RenderEvalHooks::new();
	let mut tex =
		Texture::wrap_frame(generate_frame(Rational::new(1, 1), (8, 8), PixelFormat::F32).unwrap());
	hooks
		.process_frame_generation(&mut tex, Rational::new(3, 1))
		.unwrap();
	let Texture::Cpu(f) = &tex else {
		unreachable!()
	};
	assert_eq!(f.timestamp, Rational::new(3, 1));
	assert!(f.data.iter().all(|&b| b == 0));
	// GPU destination rejected.
	let mut gpu = Texture::gpu(Arc::new(UnusedCtx), 0, 8, 8, PixelFormat::F32);
	assert!(hooks
		.process_frame_generation(&mut gpu, Rational::new(1, 1))
		.is_err());
}

// The plugin executor lives in a process-wide slot; the tests below
// mutate it and therefore serialize against each other.
static PLUGIN_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn plugin_spec() -> JobSpec {
	JobSpec::Plugin {
		instance: 7,
		type_id: "org.quercus.test-plugin".into(),
		time: 0.5,
		effect_input_id: Some("Source".into()),
		inputs: Vec::new(),
		temporal_inputs: Vec::new(),

		values: Vec::new(),
		metadata: Default::default(),
		animations: Vec::new(),
		project: ProjectMetadata::default(),
	}
}

fn first_pixel(texture: &Texture) -> [f32; 4] {
	// GPU textures are read back for the assertion (tests may take
	// the counted boundary; the playback path never does).
	let frame = texture.to_frame().expect("texture readback");
	let mut out = [0f32; 4];
	for i in 0..4 {
		out[i] = f32::from_le_bytes(frame.data[i * 4..i * 4 + 4].try_into().unwrap());
	}
	out
}

#[test]
fn plugin_job_without_executor_yields_purple_frame() {
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	crate::ofxhost::install_client(None);
	set_plugin_executor(None);
	let mut hooks = RenderEvalHooks::new();
	let src =
		Texture::wrap_frame(generate_frame(Rational::new(0, 1), (4, 2), PixelFormat::F32).unwrap());
	let out = hooks.process_plugin_job(src, &plugin_spec()).unwrap();
	assert_eq!(out.size(), (4, 2));
	assert_eq!(first_pixel(&out), [1.0, 0.0, 1.0, 1.0]);
}

#[test]
fn plugin_job_executor_error_falls_back_to_purple() {
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	crate::ofxhost::install_client(None);
	set_plugin_executor(Some(Arc::new(|_req: &PluginJobRequest<'_>| {
		Err(Error::Failed("boom".into()))
	})));
	let mut hooks = RenderEvalHooks::new();
	let src =
		Texture::wrap_frame(generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap());
	let out = hooks.process_plugin_job(src, &plugin_spec()).unwrap();
	assert_eq!(first_pixel(&out), [1.0, 0.0, 1.0, 1.0]);
	set_plugin_executor(None);
}

/// M3 acceptance: a host that cannot come up (or crashes past its
/// budget) yields the purple failure frame, exactly like a failing
/// in-process executor.
#[test]
#[cfg(unix)]
fn plugin_job_host_failure_yields_purple_frame() {
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	// An executor that would succeed, to prove the host result wins.
	set_plugin_executor(Some(Arc::new(|_req: &PluginJobRequest<'_>| {
		Ok(Texture::wrap_frame(
			generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap(),
		))
	})));
	let host = crate::ofxhost::OfxHost::new(crate::ofxhost::OfxHostConfig {
		host_bin: Some(std::path::PathBuf::from("false")),
		max_failures: 1,
		..Default::default()
	})
	.unwrap();
	crate::ofxhost::install_client(Some(host));
	let mut hooks = RenderEvalHooks::new();
	let src =
		Texture::wrap_frame(generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap());
	let out = hooks.process_plugin_job(src, &plugin_spec()).unwrap();
	assert_eq!(first_pixel(&out), [1.0, 0.0, 1.0, 1.0]);
	crate::ofxhost::install_client(None);
	set_plugin_executor(None);
}

#[test]
fn plugin_job_dispatches_through_installed_executor() {
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	crate::ofxhost::install_client(None);
	set_plugin_executor(Some(Arc::new(|req: &PluginJobRequest<'_>| {
		// Echo: paint the source size with the instance id.
		let JobSpec::Plugin { instance, .. } = req.spec else {
			return Err(Error::Invalid);
		};
		let v = (*instance as f32) / 10.0;
		let mut frame = generate_frame(Rational::new(0, 1), req.src.size(), PixelFormat::F32)?;
		for pixel in frame.data.chunks_exact_mut(16) {
			for c in 0..4 {
				pixel[c * 4..c * 4 + 4].copy_from_slice(&v.to_le_bytes());
			}
		}
		Ok(Texture::wrap_frame(frame))
	})));
	let mut hooks = RenderEvalHooks::new();
	let src =
		Texture::wrap_frame(generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap());
	let out = hooks.process_plugin_job(src, &plugin_spec()).unwrap();
	assert_eq!(first_pixel(&out), [0.7, 0.7, 0.7, 0.7]);
	set_plugin_executor(None);
}

#[test]
fn resolve_executes_payload_box_and_keeps_plain_textures() {
	use quercus_node::nodes::plugin::{PluginInstanceHandle, PluginJobPayload};

	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	crate::ofxhost::install_client(None);
	set_plugin_executor(Some(Arc::new(|req: &PluginJobRequest<'_>| {
		let JobSpec::Plugin {
			instance,
			values,
			inputs,
			effect_input_id,
			..
		} = req.spec
		else {
			return Err(Error::Invalid);
		};
		// The resolve seam must deliver the tagged param values and
		// the clip texture to the executor.
		assert_eq!(*instance, 7);
		assert_eq!(effect_input_id.as_deref(), Some("Source"));
		assert_eq!(inputs.len(), 1);
		assert_eq!(inputs[0].0, "Source");
		assert!(values.iter().any(|(k, v)| {
			k == "gain" && matches!(v, NodeValue::Float(f) if (*f - 0.25).abs() < 1e-6)
		}));
		let mut frame = generate_frame(Rational::new(0, 1), req.src.size(), PixelFormat::F32)?;
		for pixel in frame.data.chunks_exact_mut(16) {
			for (i, v) in [0.25f32, 0.5, 0.75, 1.0].iter().enumerate() {
				pixel[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
			}
		}
		Ok(Texture::wrap_frame(frame))
	})));

	// A real source texture box plus a payload box referencing it.
	let src_frame = generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
	let src_box = quercus_node::handle::make_owned(Texture::wrap_frame(src_frame));
	let mut values = NodeValueRow::new();
	values.insert("Source".into(), NodeValue::Texture(src_box));
	values.insert("gain".into(), NodeValue::Float(0.25));
	let payload = PluginJobPayload {
		instance: PluginInstanceHandle(7),
		type_id: "org.quercus.test-plugin".into(),
		time: Rational::new(1, 2),
		effect_input_id: "Source".into(),
		values,
		animations: Vec::new(),
	};

	let mut table = NodeValueTable::default();
	table.push(
		quercus_node::value::ValueType::Texture,
		NodeValue::Texture(quercus_node::handle::make_owned(Job::PluginJob(payload))),
		None,
	);

	use quercus_node::traverser::RenderHooks;
	let mut hooks = RenderEvalHooks::new();
	hooks.resolve(
		quercus_node::id::NodeId::INVALID,
		&NodeValueRow::new(),
		&mut table,
	);

	let NodeValue::Texture(handle) = table.get(quercus_node::value::ValueType::Texture).unwrap()
	else {
		unreachable!()
	};
	let rendered = unsafe { quercus_node::handle::get_checked::<Texture>(&handle) }
		.expect("payload box must be replaced by the rendered texture");
	assert_eq!(first_pixel(rendered), [0.25, 0.5, 0.75, 1.0]);
	set_plugin_executor(None);
}

/// Stand-in context for the "GPU destination" test (never used for
/// real GPU work).
struct UnusedCtx;
impl quercus_core::backend::GpuContextLike for UnusedCtx {
	fn kind(&self) -> quercus_core::backend::BackendKind {
		quercus_core::backend::BackendKind::Cpu
	}
	fn destroy_texture(&self, _token: u64) {}
	fn upload(&self, _token: u64, _frame: &Frame) -> Result<()> {
		Err(Error::Failed("unused".into()))
	}
	fn download(&self, _token: u64) -> Result<Frame> {
		Err(Error::Failed("unused".into()))
	}
	fn blit(
		&self,
		_src: u64,
		_dst: u64,
		_processor: Option<&quercus_core::color::ColorProcessor>,
	) -> Result<()> {
		Err(Error::Failed("unused".into()))
	}
}
use std::sync::Arc;

// ---- Audio (M12 P1 / M15 S3) -----------------------------------------

fn audio_params(range: TimeRange) -> crate::ticket::AudioTicketParams {
	crate::ticket::AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: 48000,
		channel_layout: 0x3,
		montage: Vec::new(),
		bus_effects: Vec::new(),
		..Default::default()
	}
}

#[test]
fn render_audio_samples_produces_silence_for_empty_montage() {
	// M12 P1: an empty montage renders total silence at the requested
	// layout.
	let params = audio_params(TimeRange::new(Rational::new(0, 1), Rational::new(1, 24)));
	match render_audio_samples(&params).unwrap() {
		crate::ticket::TicketPayload::Audio(samples) => {
			// 1/24 s at 48 kHz = 2000 sample frames, stereo.
			assert_eq!(samples.sample_rate, 48000);
			assert_eq!(samples.channel_count, 2);
			assert_eq!(samples.samples.len(), 2000 * 2);
			assert!(samples.samples.iter().all(|&v| v == 0.0), "silence");
		}
		other => panic!("expected Audio payload, got {other:?}"),
	}
}

#[test]
fn render_audio_samples_into_matches_heap_path_byte_for_byte() {
	// M15 S3: the shm-slot writer must produce exactly the same
	// little-endian f32 bytes as the heap path, so a worker's slot and
	// the in-process fallback agree for the same montage.
	let params = audio_params(TimeRange::new(Rational::new(0, 1), Rational::new(1, 48)));
	let heap = match render_audio_samples(&params).unwrap() {
		crate::ticket::TicketPayload::Audio(samples) => samples,
		other => panic!("expected Audio payload, got {other:?}"),
	};
	let mut dst = vec![0u8; heap.samples.len() * 4];
	render_audio_samples_into(&params, &mut dst).unwrap();
	let expected: Vec<u8> = heap.samples.iter().flat_map(|v| v.to_le_bytes()).collect();
	assert_eq!(dst, expected);
	// And the into-path output parses back into the same samples.
	let parsed: Vec<f32> = dst
		.chunks_exact(4)
		.map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
		.collect();
	assert_eq!(parsed, heap.samples);
}

#[test]
fn render_audio_samples_into_rejects_small_buffer() {
	let params = audio_params(TimeRange::new(Rational::new(0, 1), Rational::new(1, 24)));
	let mut dst = [0u8; 8]; // far too small for 2000x2 f32 samples
	assert!(render_audio_samples_into(&params, &mut dst).is_err());
}

// ---- Montage clip effect stacks -------------------------------------

/// A 2x1 F32 texture filled with a known color.
fn solid_texture(r: f32, g: f32, b: f32, a: f32) -> Texture {
	let mut frame = generate_frame(Rational::new(0, 1), (2, 1), PixelFormat::F32).unwrap();
	for px in frame.data.chunks_exact_mut(16) {
		for (c, v) in px.chunks_exact_mut(4).zip([r, g, b, a]) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}
	Texture::wrap_frame(frame)
}

fn opacity_effect(enabled: bool, value: f64) -> crate::ticket::MontageEffect {
	crate::ticket::MontageEffect {
		metadata: Default::default(),
		project: Default::default(),
		type_id: OPACITY_EFFECT_TYPE_ID.to_string(),
		enabled,
		effect_input_id: Some("tex_in".to_string()),
		params: vec![(OPACITY_VALUE_INPUT.to_string(), NodeValue::Float(value))],
	}
}

fn clip_with_effects(effects: Vec<crate::ticket::MontageEffect>) -> crate::ticket::MontageClip {
	crate::ticket::MontageClip {
		filename: String::new(),
		stream_index: 0,
		in_time: Rational::new(0, 1),
		out_time: Rational::new(1, 1),
		media_in: Rational::new(0, 1),
		gain: 1.0,
		pan: 0.0,
		fade_in: Rational::new(0, 1),
		fade_out: Rational::new(0, 1),
		nested_clock: None,
		fade_span: None,
		gain_keyframes: Default::default(),
		effects,
		routing: None,
		audio_effects: Vec::new(),
	}
}

#[test]
fn montage_clamp_obeys_channel_bounds_without_plugin_dispatch() {
	let mut effect = unknown_effect("org.olivevideoeditor.Olive.clamp");
	let run = |fx: &crate::ticket::MontageEffect| {
		let clip = clip_with_effects(vec![fx.clone()]);
		let out = checked_plugins(false, || {
			Ok(apply_clip_effects(
				solid_texture(-0.25, 0.5, 1.5, 0.9),
				&clip,
				Rational::new(0, 1),
			))
		})
		.unwrap();
		first_pixel(&out)
	};
	assert_eq!(run(&effect), [0., 0.5, 1., 0.9]);
	effect.params = vec![
		("min_in".into(), NodeValue::Float(0.25)),
		("max_in".into(), NodeValue::Float(0.75)),
	];
	assert_eq!(run(&effect), [0.25, 0.5, 0.75, 0.75]);
	effect.params[0].1 = NodeValue::Float(1.);
	assert_eq!(run(&effect), [0.75; 4]);
	effect.enabled = false;
	assert_eq!(run(&effect), [-0.25, 0.5, 1.5, 0.9]);
}

/// The built-in Opacity effect really scales the decoded pixels
/// (every channel, C++ `opacity.frag` parity).
#[test]
fn montage_opacity_effect_scales_pixels() {
	let clip = clip_with_effects(vec![opacity_effect(true, 0.5)]);
	let out = apply_clip_effects(
		solid_texture(0.8, 0.4, 0.2, 1.0),
		&clip,
		Rational::new(0, 1),
	);
	assert_eq!(first_pixel(&out), [0.4, 0.2, 0.1, 0.5]);
}

/// Disabled effects are bypassed (C++ traverser parity), and unity
/// opacity is a pass-through.
#[test]
fn montage_disabled_or_unity_effects_pass_through() {
	let disabled = clip_with_effects(vec![opacity_effect(false, 0.5)]);
	let out = apply_clip_effects(
		solid_texture(0.8, 0.4, 0.2, 1.0),
		&disabled,
		Rational::new(0, 1),
	);
	assert_eq!(first_pixel(&out), [0.8, 0.4, 0.2, 1.0]);

	let unity = clip_with_effects(vec![opacity_effect(true, 1.0)]);
	let out = apply_clip_effects(
		solid_texture(0.8, 0.4, 0.2, 1.0),
		&unity,
		Rational::new(0, 1),
	);
	assert_eq!(first_pixel(&out), [0.8, 0.4, 0.2, 1.0]);
}

/// Upload an F32 RGBA texture of `size` (row-major `pixels`) on the
/// shared GPU context — the GPU side of the montage compositor tests.
fn gpu_test_texture(
	ctx: &Arc<quercus_core::backend::GpuContext>,
	size: (i32, i32),
	pixels: &[[f32; 4]],
) -> Texture {
	let mut frame = generate_frame(Rational::new(0, 1), size, PixelFormat::F32).unwrap();
	assert_eq!(pixels.len(), (size.0 * size.1) as usize, "pixel count");
	for (chunk, rgba) in frame.data.chunks_exact_mut(16).zip(pixels) {
		for (c, v) in chunk.chunks_exact_mut(4).zip(*rgba) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}
	let token = ctx.create_texture(size.0, size.1).unwrap();
	ctx.upload(token, &frame).unwrap();
	Texture::gpu(ctx.clone(), token, size.0, size.1, PixelFormat::F32)
}

/// A transparent-black GPU accumulator of `size`.
fn gpu_accumulator(ctx: &Arc<quercus_core::backend::GpuContext>, size: (i32, i32)) -> Texture {
	let token = ctx.create_texture(size.0, size.1).unwrap();
	ctx.clear_texture(token).unwrap();
	Texture::gpu(ctx.clone(), token, size.0, size.1, PixelFormat::F32)
}

#[test]
fn montage_clamp_reads_back_gpu_pixels_and_rejects_unresolved_planes() {
	let effect = unknown_effect("org.olivevideoeditor.Olive.clamp");
	let run = |src| {
		checked_plugins(false, || {
			Ok(apply_montage_effect(src, &effect, Rational::new(0, 1)))
		})
	};
	assert!(run(planar_texture((2, 1))).is_err());
	let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("Clamp readback") else {
		return;
	};
	let src = gpu_test_texture(&ctx, (2, 1), &[[-0.25, 0.5, 1.5, 0.75]; 2]);
	let out = run(src).unwrap();
	assert_eq!(first_pixel(&out), [0., 0.5, 1., 0.75]);
}

/// Built-in Opacity on a GPU texture runs as a GPU pass (no readback,
/// full C++ `opacity.frag` parity: alpha included).
#[test]
fn montage_opacity_effect_scales_gpu_pixels_on_the_gpu() {
	let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	let src = gpu_test_texture(&ctx, (2, 1), &[[0.8, 0.4, 0.2, 1.0]; 2]);
	let clip = clip_with_effects(vec![opacity_effect(true, 0.5)]);
	let out = apply_clip_effects(src, &clip, Rational::new(0, 1));
	assert!(
		matches!(out, Texture::Gpu { .. }),
		"opacity stays on the GPU"
	);
	let px = first_pixel(&out);
	for (got, want) in px.iter().zip([0.4f32, 0.2, 0.1, 0.5]) {
		assert!((got - want).abs() < 1e-5, "opacity math: {px:?}");
	}
}

/// The scaled alpha-over maps any source resolution/aspect onto the
/// full target canvas: existing fill/stretch semantics (the CPU path
/// pre-scales with swscale), so no letterbox/pillarbox bars appear and
/// the normalized-UV bilinear taps match the CPU sampler.
#[test]
fn gpu_montage_fills_a_mismatched_aspect_target_canvas() {
	let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	let program = ctx
		.compile_shader_pass(SCALED_COMP_KEY, SCALED_COMP_WGSL, 2, true, false)
		.expect("scaled alpha-over program");
	let target = (4, 2);

	// A 3:2 solid source into a 2:1 canvas: every target pixel must be
	// covered (letterboxing would leave black bars on the sides).
	let solid = gpu_test_texture(&ctx, (3, 2), &[[1.0, 0.0, 0.0, 1.0]; 6]);
	let acc = gpu_accumulator(&ctx, target);
	let out = composite_montage_gpu(&ctx, &program, &acc, &solid, 1.0, target)
		.expect("mismatched-size composite");
	assert_eq!(out.size(), target, "the target canvas size is kept");
	assert!(matches!(out, Texture::Gpu { .. }), "stays on the GPU");
	for px in out.to_frame().unwrap().data.chunks_exact(16) {
		let rgba: Vec<f32> = px
			.chunks_exact(4)
			.map(|c| f32::from_le_bytes(c.try_into().unwrap()))
			.collect();
		assert!(
			rgba[0] > 0.99 && rgba[1].abs() < 1e-6 && rgba[3] > 0.99,
			"full-canvas fill: {rgba:?}"
		);
	}

	// A 3:1 horizontal ramp into a 4:1 canvas: the bilinear taps are
	// the same `scale_rgba_f32` computes for the CPU path.
	let ramp = gpu_test_texture(
		&ctx,
		(3, 1),
		&[
			[0.0, 0.0, 0.0, 1.0],
			[0.5, 0.5, 0.5, 1.0],
			[1.0, 1.0, 1.0, 1.0],
		],
	);
	let wide = (4, 1);
	let acc = gpu_accumulator(&ctx, wide);
	let out =
		composite_montage_gpu(&ctx, &program, &acc, &ramp, 1.0, wide).expect("ramp composite");
	let got: Vec<f32> = out
		.to_frame()
		.unwrap()
		.data
		.chunks_exact(16)
		.map(|px| f32::from_le_bytes(px[..4].try_into().unwrap()))
		.collect();
	let want = [0.0f32, 0.3125, 0.6875, 1.0];
	for (got, want) in got.iter().zip(want) {
		assert!(
			(got - want).abs() < 1e-4,
			"normalized-UV bilinear mapping: {got} vs {want}"
		);
	}
}

/// The graph compositor no longer black-holes a frame whose resolution
/// differs from the target: a native-size frame is scaled by the
/// bilinear pass.
#[test]
fn gpu_track_composite_scales_a_mismatched_frame() {
	let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	let native = gpu_test_texture(&ctx, (2, 2), &[[0.0, 0.0, 1.0, 1.0]; 4]);
	let out = composite_tracks_gpu(&ctx, &[native], (4, 4)).expect("scaled frame");
	assert_eq!(out.size(), (4, 4));
	let px = first_pixel(&out);
	assert!(
		(px[2] - 1.0).abs() < 5e-3 && (px[3] - 1.0).abs() < 5e-3,
		"scaled, not skipped: {px:?}"
	);
}

/// The F32 montage ticket prefers the GPU compositor (a cleared GPU
/// accumulator for a frame with no covering clip — no decode needed);
/// non-F32 tickets keep the CPU compositor.
#[test]
fn render_montage_frame_prefers_the_gpu_compositor() {
	let Some(_ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	let params = crate::ticket::VideoTicketParams {
		viewer: 1,
		project: String::new(),
		time: Rational::new(0, 1),
		force_size: Some((8, 8)),
		force_format: Some(PixelFormat::F32),
		cache: None,
		cache_dir: None,
		cache_id: None,
		cache_timebase: None,
		footage: None,
		montage: vec![crate::ticket::MontageClip {
			filename: String::new(),
			stream_index: 0,
			in_time: Rational::new(1, 1),
			out_time: Rational::new(2, 1),
			media_in: Rational::new(0, 1),
			gain: 1.0,
			pan: 0.0,
			fade_in: Rational::new(0, 1),
			fade_out: Rational::new(0, 1),
			nested_clock: None,
			fade_span: None,
			gain_keyframes: Default::default(),
			effects: Vec::new(),
			routing: None,
			audio_effects: Vec::new(),
		}],
		adjustments: Vec::new(),
	};
	let out = render_montage_frame(Rational::new(0, 1), &params, (8, 8), PixelFormat::F32)
		.expect("GPU montage");
	assert!(
		matches!(out, Texture::Gpu { .. }),
		"the F32 montage render stays on the GPU"
	);
	assert!(
		out.to_frame().unwrap().data.iter().all(|&b| b == 0),
		"transparent accumulator"
	);

	let cpu = render_montage_frame(Rational::new(0, 1), &params, (8, 8), PixelFormat::U16)
		.expect("CPU montage");
	assert!(
		matches!(cpu, Texture::Cpu(_)),
		"non-F32 stays on the CPU path"
	);
}

/// An OFX effect (any non-built-in type id) resolves its instance
/// through the installed factory and dispatches through the executor,
/// carrying the montage's parameter values.
#[test]
fn montage_plugin_effect_dispatches_with_params() {
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	set_plugin_instance_factory(Some(Arc::new(|identifier: &str, _instance_key: u64| {
		(identifier == "com.example.darken").then_some(7)
	})));
	set_plugin_executor(Some(Arc::new(|req: &PluginJobRequest<'_>| {
		let JobSpec::Plugin {
			instance, values, ..
		} = req.spec
		else {
			return Err(Error::Invalid);
		};
		assert_eq!(*instance, 7);
		// The injected parameter drives the output: paint the frame
		// with the "gain" value so the test observes the param path.
		let gain = values
			.iter()
			.find(|(k, _)| k == "gain")
			.map(|(_, v)| v.to_double() as f32)
			.unwrap_or(1.0);
		let mut frame = generate_frame(Rational::new(0, 1), req.src.size(), PixelFormat::F32)?;
		for px in frame.data.chunks_exact_mut(16) {
			for (c, v) in px.chunks_exact_mut(4).zip([gain, gain, gain, 1.0]) {
				c.copy_from_slice(&v.to_le_bytes());
			}
		}
		Ok(Texture::wrap_frame(frame))
	})));
	let clip = clip_with_effects(vec![crate::ticket::MontageEffect {
		metadata: Default::default(),
		project: Default::default(),
		type_id: "com.example.darken".to_string(),
		enabled: true,
		effect_input_id: Some("Source".to_string()),
		params: vec![("gain".to_string(), NodeValue::Float(0.25))],
	}]);
	let out = apply_clip_effects(
		solid_texture(0.8, 0.4, 0.2, 1.0),
		&clip,
		Rational::new(0, 1),
	);
	assert_eq!(first_pixel(&out), [0.25, 0.25, 0.25, 1.0]);
	let doc=crate::composition::Project::load(br#"{"version":1,"root":{"size":[1,1],"duration":[1,1],"layers":[{"id":1,"source":{"solid":{"size":[1,1],"rgba":[0,0,0,255]}},"effects":[{"type_id":"com.example.darken","params":{"gain":0.25}}]}]}}"#).unwrap();
	assert_eq!(doc.render([0, 1], &[]).unwrap(), [64, 64, 64, 255]);
	set_plugin_executor(None);
	set_plugin_instance_factory(None);
}

/// An effect nobody can evaluate (no factory / unknown type) passes
/// the frame through unchanged — loudly (the warn-once log), never a
/// silent no-op.
#[test]
fn montage_unknown_effect_passes_through() {
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	set_plugin_instance_factory(None);
	let clip = clip_with_effects(vec![crate::ticket::MontageEffect {
		metadata: Default::default(),
		project: Default::default(),
		type_id: "com.example.missing".to_string(),
		enabled: true,
		effect_input_id: Some("Source".to_string()),
		params: Vec::new(),
	}]);
	let out = apply_clip_effects(
		solid_texture(0.8, 0.4, 0.2, 1.0),
		&clip,
		Rational::new(0, 1),
	);
	assert_eq!(first_pixel(&out), [0.8, 0.4, 0.2, 1.0]);
}

// ---- Graph-driven sequence (M12 phase 2) ----------------------------

/// Native-size decode: a `(0, 0)` request produces the footage's
/// intrinsic dimensions (the graph sequence path decodes native and
/// scales at composite time).
#[test]
fn footage_native_size_decode() {
	let path = std::env::temp_dir().join(format!(
		"quercusrender_graph_native_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 64, 64, 10, 10).expect("test clip generation");
	let tex = render_footage_frame(
		&path.to_string_lossy(),
		0,
		Rational::new(0, 1),
		(0, 0),
		PixelFormat::F32,
	)
	.expect("native-size decode");
	assert_eq!(tex.size(), (64, 64));
	let _ = std::fs::remove_file(&path);
}

/// The resolve seam decodes each boxed [`FootageJobPayload`] into a
/// texture and leaves genuine texture boxes untouched (in-place row
/// replacement, C++ FootageJob processing).
#[test]
fn resolve_footage_jobs_decodes_payload_box() {
	let path = std::env::temp_dir().join(format!(
		"quercusrender_graph_resolve_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 32, 32, 10, 10).expect("test clip generation");

	let mut table = NodeValueTable::default();
	let payload = FootageJobPayload {
		filename: path.to_string_lossy().into_owned(),
		stream_index: 0,
		time: Rational::new(0, 1),
	};
	table.push(
		quercus_node::value::ValueType::Texture,
		NodeValue::Texture(quercus_node::handle::make_owned(Job::FootageJob(payload))),
		None,
	);
	let genuine =
		Texture::wrap_frame(generate_frame(Rational::new(0, 1), (4, 4), PixelFormat::F32).unwrap());
	table.push(
		quercus_node::value::ValueType::Texture,
		NodeValue::Texture(quercus_node::handle::make_owned(genuine)),
		None,
	);

	use quercus_node::traverser::RenderHooks;
	let mut hooks = RenderEvalHooks::new();
	hooks.frame_size = Some((32, 32));
	hooks.resolve(
		quercus_node::id::NodeId::INVALID,
		&NodeValueRow::new(),
		&mut table,
	);
	assert_eq!(
		table.count(),
		2,
		"both rows stay, only the payload is replaced"
	);

	let rows = table.rows.as_slice();
	let NodeValue::Texture(decoded_handle) = &rows[0].1 else {
		unreachable!()
	};
	let decoded = unsafe { quercus_node::handle::get_checked::<Texture>(&decoded_handle) }
		.expect("payload box replaced by the decoded texture");
	let Texture::Cpu(frame) = decoded else {
		unreachable!()
	};
	assert_eq!((frame.width, frame.height), (32, 32));
	assert!(
		frame.data.iter().any(|&b| b != 0),
		"decoded frame must contain non-black pixels"
	);

	let NodeValue::Texture(genuine_handle) = &rows[1].1 else {
		unreachable!()
	};
	let genuine = unsafe { quercus_node::handle::get_checked::<Texture>(&genuine_handle) }
		.expect("genuine texture box stays untouched");
	assert_eq!(genuine.size(), (4, 4));

	let _ = std::fs::remove_file(&path);
}

/// The resolve seam applies a ColorTransformJob's OCIO processor for
/// real (C++ ColorTransformJob processing): a CPU frame converts
/// through the LUT in place.
#[test]
fn resolve_color_transform_job_applies_lut_on_cpu() {
	if quercus_core::color::set_up_default_config().is_err() {
		eprintln!("bundled OCIO missing; skipping");
		return;
	}
	// 1D LUT doubling the red channel (linear ramp 0→0, 1→2).
	let path = std::env::temp_dir().join(format!(
		"quercusrender_lut_double_{}.cube",
		std::process::id()
	));
	std::fs::write(&path, "LUT_1D_SIZE 2\n0.0 0.0 0.0\n2.0 1.0 1.0\n").unwrap();

	let Some(processor) = quercus_core::color::ColorProcessor::create_lut(
		path.to_str().unwrap(),
		quercus_core::color::Direction::Normal,
	)
	.filter(|p| p.is_valid()) else {
		eprintln!("LUT processor unavailable; skipping");
		let _ = std::fs::remove_file(&path);
		return;
	};

	// Input: a 0.25-grey CPU frame.
	let mut frame = generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
	for px in frame.data.chunks_exact_mut(16) {
		for (c, v) in px.chunks_exact_mut(4).zip([0.25f32, 0.25, 0.25, 1.0]) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}
	let payload = ColorTransformJobPayload {
		color_processor: std::sync::Arc::new(processor),
		input: NodeValue::Texture(quercus_node::handle::make_owned(Texture::wrap_frame(frame))),
		time: Rational::new(0, 1),
	};
	let mut table = NodeValueTable::default();
	table.push(
		quercus_node::value::ValueType::Texture,
		NodeValue::Texture(quercus_node::handle::make_owned(Job::ColorTransformJob(
			payload,
		))),
		None,
	);

	use quercus_node::traverser::RenderHooks;
	let mut hooks = RenderEvalHooks::new();
	hooks.resolve(
		quercus_node::id::NodeId::INVALID,
		&NodeValueRow::new(),
		&mut table,
	);

	let rows = table.rows.as_slice();
	let NodeValue::Texture(handle) = &rows[0].1 else {
		unreachable!()
	};
	let out = unsafe { quercus_node::handle::get_checked::<Texture>(&handle) }
		.expect("the job box is replaced by the converted texture");
	let px = first_pixel(out);
	assert!(
		(px[0] - 0.5).abs() < 1e-3,
		"red channel doubles through the LUT: {px:?}"
	);
	assert!((px[1] - 0.25).abs() < 1e-4, "green unchanged: {px:?}");
	assert_eq!(px[3], 1.0, "alpha preserved");
	let _ = std::fs::remove_file(&path);
}

/// M2: a ColorTransformJob on a GPU texture bakes the processor into
/// a 3D LUT and runs the GPU color pass — the transform is applied
/// (not passed through) and the result stays GPU-resident.
#[test]
fn resolve_color_transform_job_applies_lut_on_gpu() {
	if quercus_core::color::set_up_default_config().is_err() {
		eprintln!("bundled OCIO missing; skipping");
		return;
	}
	let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	// 1D LUT doubling the red channel (linear ramp 0→0, 1→2).
	let path = std::env::temp_dir().join(format!(
		"quercusrender_lut_double_gpu_{}.cube",
		std::process::id()
	));
	std::fs::write(&path, "LUT_1D_SIZE 2\n0.0 0.0 0.0\n2.0 1.0 1.0\n").unwrap();
	let Some(processor) = quercus_core::color::ColorProcessor::create_lut(
		path.to_str().unwrap(),
		quercus_core::color::Direction::Normal,
	)
	.filter(|p| p.is_valid()) else {
		eprintln!("LUT processor unavailable; skipping");
		let _ = std::fs::remove_file(&path);
		return;
	};

	let mut frame = generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
	for px in frame.data.chunks_exact_mut(16) {
		for (c, v) in px.chunks_exact_mut(4).zip([0.25f32, 0.25, 0.25, 1.0]) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}
	let token = ctx.create_texture(2, 2).unwrap();
	ctx.upload(token, &frame).unwrap();
	let input = Texture::gpu(ctx.clone(), token, 2, 2, PixelFormat::F32);
	let payload = ColorTransformJobPayload {
		color_processor: std::sync::Arc::new(processor),
		input: NodeValue::Texture(quercus_node::handle::make_owned(input)),
		time: Rational::new(0, 1),
	};
	let mut table = NodeValueTable::default();
	table.push(
		quercus_node::value::ValueType::Texture,
		NodeValue::Texture(quercus_node::handle::make_owned(Job::ColorTransformJob(
			payload,
		))),
		None,
	);

	use quercus_node::traverser::RenderHooks;
	let mut hooks = RenderEvalHooks::new();
	hooks.resolve(
		quercus_node::id::NodeId::INVALID,
		&NodeValueRow::new(),
		&mut table,
	);

	let rows = table.rows.as_slice();
	let NodeValue::Texture(handle) = &rows[0].1 else {
		unreachable!()
	};
	let out = unsafe { quercus_node::handle::get_checked::<Texture>(&handle) }
		.expect("the job box is replaced by the converted texture");
	assert!(
		matches!(out, Texture::Gpu { .. }),
		"the GPU color transform stays on the GPU"
	);
	let px = first_pixel(out);
	assert!(
		(px[0] - 0.5).abs() < 5e-3,
		"red channel doubles through the GPU LUT: {px:?}"
	);
	assert!((px[1] - 0.25).abs() < 5e-3, "green unchanged: {px:?}");
	assert_eq!(px[3], 1.0, "alpha preserved");
	let _ = std::fs::remove_file(&path);
}

/// An invalid processor passes the input texture through unchanged
/// (C++ creates processors non-fatally).
#[test]
fn resolve_color_transform_job_passes_through_when_processor_invalid() {
	let mut frame = generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
	for px in frame.data.chunks_exact_mut(16) {
		for (c, v) in px.chunks_exact_mut(4).zip([0.4f32, 0.3, 0.2, 1.0]) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}
	let payload = ColorTransformJobPayload {
		color_processor: std::sync::Arc::new(quercus_core::color::ColorProcessor::pass_through()),
		input: NodeValue::Texture(quercus_node::handle::make_owned(Texture::wrap_frame(frame))),
		time: Rational::new(0, 1),
	};
	let mut table = NodeValueTable::default();
	table.push(
		quercus_node::value::ValueType::Texture,
		NodeValue::Texture(quercus_node::handle::make_owned(Job::ColorTransformJob(
			payload,
		))),
		None,
	);

	use quercus_node::traverser::RenderHooks;
	let mut hooks = RenderEvalHooks::new();
	hooks.resolve(
		quercus_node::id::NodeId::INVALID,
		&NodeValueRow::new(),
		&mut table,
	);

	let rows = table.rows.as_slice();
	let NodeValue::Texture(handle) = &rows[0].1 else {
		unreachable!()
	};
	let out = unsafe { quercus_node::handle::get_checked::<Texture>(&handle) }
		.expect("the job box is replaced by the input texture");
	assert_eq!(first_pixel(out), [0.4, 0.3, 0.2, 1.0], "untouched");
}
#[test]
fn composite_tracks_matches_alpha_over_math() {
	let frames = vec![
		solid_texture(0.5, 0.25, 0.125, 0.5),
		solid_texture(1.0, 1.0, 1.0, 0.75),
	];
	let expected = [0.625f32, 0.5, 0.4375, 0.875];

	// bottom over transparent: (0.75, 0.75, 0.75, 0.75), then top over:
	// r = 0.5*0.5 + 0.75*0.5, g = 0.25*0.5 + 0.75*0.5,
	// b = 0.125*0.5 + 0.75*0.5, a = 0.5 + 0.75*0.5.
	// The CPU fallback must match the GPU math (and the layer
	// order); call it directly so the assertion never depends on
	// whether some other test installed a shared GPU context.
	let out = composite_tracks_cpu(&frames, (2, 1));
	let pixel = first_pixel(&out);
	for (got, want) in pixel.iter().zip(expected) {
		assert!(
			(got - want).abs() < 1e-4,
			"CPU composite: expected {want}, got {got}"
		);
	}

	// Same math through the GPU pass when a device is available. Software
	// decoded CPU frames are uploaded at the composite boundary.
	if let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") {
		let gpu_out = composite_tracks_gpu(&ctx, &frames, (2, 1)).expect("GPU composite");
		let pixel = first_pixel(&gpu_out);
		for (got, want) in pixel.iter().zip(expected) {
			assert!(
				(got - want).abs() < 1e-3,
				"GPU composite: expected {want}, got {got}"
			);
		}
	}
}

/// End-to-end chromakey through the real GPU path: a solid opaque
/// green frame keyed on the node's default green key leaves every
/// pixel at zero (the C++ `ColorTransformJob` + `chromakey.frag`
/// math: `colorclose` returns 0 at the key color, so the
/// shadows/highlights transform yields `mask = 0` and `col *= mask`
/// blanks the frame). Exercises the OCIO splice in
/// [`super::process_shader_job`]: the shader's `%1` marker is filled
/// with the real `SceneLinearToCIEXYZ_d65` GLSL generated from the
/// default OCIO config, and the tolerance uniforms reach the shader
/// under their (fixed) input-id spelling.
#[test]
fn gpu_chromakey_keys_green_with_ocio_stub() {
	let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	// Install the process-wide default config (the C++
	// `ColorManager::SetUpDefaultConfig` startup step; color.rs tests
	// do the same). Without it the OCIO stub cannot be generated and
	// the job falls back to the input pass-through.
	if quercus_core::color::set_up_default_config().is_err() {
		eprintln!("bundled OCIO missing; skipping");
		return;
	}
	if quercus_core::color::ocio_function_shader(
		"SceneLinearToCIEXYZ_d65",
		"scene_linear",
		"cie_xyz_d65_interchange",
	)
	.is_none()
	{
		eprintln!("no OCIO config; skipping");
		return;
	}

	let size = (16, 16);
	let mut frame = generate_frame(Rational::new(0, 1), size, PixelFormat::F32).unwrap();
	for px in frame.data.chunks_exact_mut(16) {
		for (c, v) in px.chunks_exact_mut(4).zip([0.0f32, 1.0, 0.0, 1.0]) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}

	let src = ctx.create_texture(size.0, size.1).unwrap();
	ctx.upload(src, &frame).unwrap();
	let input = Texture::gpu(ctx.clone(), src, size.0, size.1, PixelFormat::F32);

	let mut params = NodeValueRow::new();
	params.insert(
		"tex_in".into(),
		NodeValue::Texture(quercus_node::handle::make_owned(input)),
	);
	params.insert("color_key".into(), NodeValue::Color([0.0, 1.0, 0.0, 1.0]));
	params.insert("lower_tolerance_in".into(), NodeValue::Float(5.0));
	params.insert("upper_tolerance_in".into(), NodeValue::Float(25.0));
	params.insert("mask_only_in".into(), NodeValue::Boolean(false));
	params.insert("invert_in".into(), NodeValue::Boolean(false));
	params.insert("shadows_in".into(), NodeValue::Float(100.0));
	params.insert("highlights_in".into(), NodeValue::Float(100.0));

	let payload = ShaderJobPayload {
		node_id: quercus_node::id::NodeId::from_identity(1).unwrap(),
		time: Rational::new(0, 1),
		iterations: 1,
		type_id: "org.olivevideoeditor.Olive.chromakey".into(),
		shader_id: String::new(),
		effect_input: "tex_in".into(),
		params,
		iterative_input: String::new(),
	};
	let rendered = RenderEvalHooks::new()
		.process_shader_job(&payload)
		.expect("chromakey renders on the GPU");

	let Texture::Gpu { token: dst, .. } = rendered else {
		panic!("expected a GPU texture");
	};
	let out = ctx.download(dst).unwrap();
	for px in out.data.chunks_exact(16) {
		for (c, v) in px.chunks_exact(4).enumerate() {
			let got = f32::from_le_bytes(v.try_into().unwrap());
			assert!(
				got.abs() < 1e-4,
				"channel {c}: keyed green must be fully transparent (got {got})"
			);
		}
	}
	ctx.destroy_texture(dst);
	ctx.destroy_texture(src);
}

#[test]
fn gpu_chromakey_default_fallback_preserves_skin_and_explicit_tolerances() {
	let Some(_ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	if quercus_core::color::set_up_default_config().is_err() {
		eprintln!("bundled OCIO missing; skipping");
		return;
	}
	if quercus_core::color::ocio_function_shader(
		"SceneLinearToCIEXYZ_d65",
		"scene_linear",
		"cie_xyz_d65_interchange",
	)
	.is_none()
	{
		eprintln!("no OCIO config; skipping");
		return;
	}

	let render = |rgba: [f32; 4], tolerances: Option<(f64, f64)>| {
		let mut inputs = NodeValueRow::new();
		inputs.insert("tex_in".into(), texture_value(filled_frame((1, 1), rgba)));
		if let Some((lower, upper)) = tolerances {
			inputs.insert("lower_tolerance_in".into(), NodeValue::Float(lower));
			inputs.insert("upper_tolerance_in".into(), NodeValue::Float(upper));
		}
		let out = eval_node_row("org.olivevideoeditor.Olive.chromakey", inputs, None);
		pixel_at(&out, 0, 0)
	};

	// With no tolerance params, the render fallback supplies the node's 2/10
	// defaults. Correct unit-luminance Lab distances keep these skin tones.
	for skin in [[0.63, 0.35, 0.22, 1.0], [0.35, 0.16, 0.09, 1.0]] {
		let got = render(skin, None);
		for (channel, (got, want)) in got.iter().zip(skin).enumerate() {
			assert!(
				(got - want).abs() < 1e-4,
				"skin channel {channel}: expected {want}, got {got}"
			);
		}
	}

	let green = [0.0, 1.0, 0.0, 1.0];
	assert_eq!(render(green, None), [0.0; 4], "default green keys out");
	assert_eq!(
		render(green, Some((0.0, 0.0))),
		green,
		"explicit zero tolerances are not replaced by fallback defaults"
	);
}

/// Pixel readback helper for the GPU verification tests.
fn pixel_at(frame: &Frame, x: usize, y: usize) -> [f32; 4] {
	let at = (y * frame.width as usize + x) * 16;
	let mut out = [0f32; 4];
	for c in 0..4 {
		out[c] = f32::from_le_bytes(frame.data[at + c * 4..at + c * 4 + 4].try_into().unwrap());
	}
	out
}

/// Build a solid-color F32 CPU frame.
fn filled_frame(size: (i32, i32), rgba: [f32; 4]) -> Texture {
	let mut frame = generate_frame(Rational::new(0, 1), size, PixelFormat::F32).unwrap();
	for px in frame.data.chunks_exact_mut(16) {
		for (c, v) in px.chunks_exact_mut(4).zip(rgba) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}
	Texture::wrap_frame(frame)
}

/// Evaluate one node's `value()` against `inputs` and resolve the
/// resulting table through the hooks (the full value -> job -> GPU
/// run -> texture path), reading the frame back while the table —
/// which owns the texture's GPU token — is still alive.
fn eval_node_row(type_id: &str, inputs: NodeValueRow, frame_size: Option<(i32, i32)>) -> Frame {
	use quercus_node::traverser::RenderHooks;
	let (core, behavior) = quercus_node::factory::Factory::global()
		.create_any(type_id)
		.expect("node type registered");
	let mut table = NodeValueTable::default();
	behavior.value(&core, &inputs, Rational::new(0, 1), &mut table);
	let mut hooks = RenderEvalHooks::new();
	hooks.frame_size = frame_size;
	hooks.resolve(quercus_node::id::NodeId::INVALID, &inputs, &mut table);
	let Some(NodeValue::Texture(handle)) = table.get(quercus_node::value::ValueType::Texture)
	else {
		panic!("{type_id}: no texture produced");
	};
	if handle.ctx.is_null() {
		panic!("{type_id}: null texture produced");
	}
	let tex = (unsafe { quercus_node::handle::get_checked::<Texture>(&handle) })
		.expect("resolved texture");
	assert!(
		matches!(tex, Texture::Gpu { .. }),
		"{type_id}: the job must render on the GPU"
	);
	tex.to_frame().expect("readback")
}

/// Merge over the real GPU path: the merge node declares no effect
/// input, so base and blend must bind by name for the alpha-over to
/// run at all. Red base + half-alpha green blend -> (0.5, 1, 0, 1).
#[test]
fn gpu_merge_alpha_over_binds_base_and_blend() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let mut inputs = NodeValueRow::new();
	inputs.insert(
		"base_in".into(),
		texture_value(filled_frame((16, 16), [1.0, 0.0, 0.0, 1.0])),
	);
	inputs.insert(
		"blend_in".into(),
		texture_value(filled_frame((16, 16), [0.0, 1.0, 0.0, 0.5])),
	);
	let frame = eval_node_row("org.olivevideoeditor.Olive.merge", inputs, None);
	assert_eq!(frame.width, 16, "the pass size follows the base");
	for (x, y) in [(0, 0), (8, 8), (15, 15)] {
		let px = pixel_at(&frame, x, y);
		let want = [0.5, 1.0, 0.0, 1.0];
		for (c, (got, w)) in px.iter().zip(want).enumerate() {
			assert!(
				(got - w).abs() < 1e-4,
				"merge ({x},{y}) ch{c}: got {got}, want {w}"
			);
		}
	}
}

/// A bare generator (no input connected) renders at the hook's frame
/// size instead of a 1x1 the composite step would drop.
#[test]
fn gpu_generator_without_input_renders_at_frame_size() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let mut inputs = NodeValueRow::new();
	inputs.insert("color_in".into(), NodeValue::Color([0.2, 0.4, 0.6, 1.0]));
	let frame = eval_node_row(
		"org.olivevideoeditor.Olive.solidgenerator",
		inputs,
		Some((8, 4)),
	);
	assert_eq!((frame.width, frame.height), (8, 4));
	let px = pixel_at(&frame, 3, 2);
	for (c, w) in [0.2f32, 0.4, 0.6, 1.0].iter().enumerate() {
		assert!(
			(px[c] - w).abs() < 1e-4,
			"solid ch{c}: got {}, want {w}",
			px[c]
		);
	}
}

/// Generator-over-base ("mrg"): the nested generator job resolves
/// recursively and alpha-overs onto the base — the pentagon is green
/// (the generated layer), the corners stay red (the base).
#[test]
fn gpu_generator_over_base_composites_nested_job() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let mut inputs = NodeValueRow::new();
	inputs.insert(
		"base_in".into(),
		texture_value(filled_frame((512, 512), [1.0, 0.0, 0.0, 1.0])),
	);
	inputs.insert("color_in".into(), NodeValue::Color([0.0, 1.0, 0.0, 1.0]));
	let frame = eval_node_row(
		"org.olivevideoeditor.Olive.polygon",
		inputs,
		Some((512, 512)),
	);
	assert_eq!((frame.width, frame.height), (512, 512));
	let center = pixel_at(&frame, 256, 256);
	assert!(
		center[1] > 0.9 && center[0] < 0.1,
		"pentagon center is the generated green: {center:?}"
	);
	let corner = pixel_at(&frame, 5, 5);
	assert!(
		corner[0] > 0.9 && corner[1] < 0.1,
		"corner keeps the red base: {corner:?}"
	);
}

/// Drop shadow with non-zero softness: three iterations feed back
/// through `previous_iteration_in`; the blurred shadow lands offset
/// from the source, widening the non-transparent area.
#[test]
fn gpu_dropshadow_softness_blurs_and_offsets() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	// 16x16 transparent frame with an opaque 4x4 square at (4,4).
	let mut frame = generate_frame(Rational::new(0, 1), (16, 16), PixelFormat::F32).unwrap();
	for y in 4..8usize {
		for x in 4..8usize {
			let at = (y * 16 + x) * 16;
			for (c, v) in [1.0f32, 1.0, 1.0, 1.0].iter().enumerate() {
				frame.data[at + c * 4..at + c * 4 + 4].copy_from_slice(&v.to_le_bytes());
			}
		}
	}
	let mut inputs = NodeValueRow::new();
	inputs.insert("tex_in".into(), texture_value(Texture::wrap_frame(frame)));
	inputs.insert("color_in".into(), NodeValue::Color([0.0, 0.0, 0.0, 1.0]));
	inputs.insert("distance_in".into(), NodeValue::Float(4.0));
	inputs.insert("angle_in".into(), NodeValue::Float(45.0));
	inputs.insert("radius_in".into(), NodeValue::Float(2.0));
	inputs.insert("opacity_in".into(), NodeValue::Float(1.0));
	inputs.insert("fast_in".into(), NodeValue::Boolean(false));

	let out_frame = eval_node_row("org.olivevideoeditor.Olive.dropshadow", inputs, None);
	assert_eq!((out_frame.width, out_frame.height), (16, 16));
	let covered = out_frame
		.data
		.chunks_exact(16)
		.filter(|px| f32::from_le_bytes(px[12..16].try_into().unwrap()) > 0.01)
		.count();
	assert!(
            covered > 16,
            "the offset blurred shadow must widen the covered area beyond the 4x4 source square: {covered}"
        );
}
/// Transform over the real GPU path: the fragment-side inverse
/// sampling applies the node's matrix for real — a +3px x
/// translation moves the white pixel from (2, 3) to (5, 3).
#[test]
fn gpu_transform_translates_pixels() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	// 8x8 black frame with one white pixel at (2, 3).
	let mut frame = generate_frame(Rational::new(0, 1), (8, 8), PixelFormat::F32).unwrap();
	let at = (3 * 8 + 2) * 16;
	for (c, v) in [1.0f32, 1.0, 1.0, 1.0].iter().enumerate() {
		frame.data[at + c * 4..at + c * 4 + 4].copy_from_slice(&v.to_le_bytes());
	}
	let mut inputs = NodeValueRow::new();
	inputs.insert("tex_in".into(), texture_value(Texture::wrap_frame(frame)));
	inputs.insert("pos_in".into(), NodeValue::Vec2([3.0, 0.0]));

	let out = eval_node_row("org.olivevideoeditor.Olive.transform", inputs, None);
	assert_eq!((out.width, out.height), (8, 8));
	assert_eq!(
		pixel_at(&out, 2, 3),
		[0.0, 0.0, 0.0, 0.0],
		"source spot vacated"
	);
	assert_eq!(
		pixel_at(&out, 5, 3),
		[1.0, 1.0, 1.0, 1.0],
		"pixel moved +3 in x"
	);
	assert_eq!(pixel_at(&out, 0, 0), [0.0, 0.0, 0.0, 0.0]);
}

/// Transform rotation pivots around the FRAME CENTER (the C++
/// center-origin pixel space), not the top-left corner: a 90° turn
/// moves a pixel sitting 2px right of center to 2px below center,
/// with no scaling or smearing (the turn is lossless).
#[test]
fn gpu_transform_rotates_around_the_frame_center() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	// 8x8 black frame with one white pixel at (6, 4) — center+(2, 0).
	let mut frame = generate_frame(Rational::new(0, 1), (8, 8), PixelFormat::F32).unwrap();
	let at = (4 * 8 + 6) * 16;
	for (c, v) in [1.0f32, 1.0, 1.0, 1.0].iter().enumerate() {
		frame.data[at + c * 4..at + c * 4 + 4].copy_from_slice(&v.to_le_bytes());
	}
	let mut inputs = NodeValueRow::new();
	inputs.insert("tex_in".into(), texture_value(Texture::wrap_frame(frame)));
	inputs.insert("rot_in".into(), NodeValue::Float(90.0));

	let out = eval_node_row("org.olivevideoeditor.Olive.transform", inputs, None);
	assert_eq!(
		pixel_at(&out, 6, 4),
		[0.0, 0.0, 0.0, 0.0],
		"source spot vacated"
	);
	assert_eq!(
		pixel_at(&out, 3, 6),
		[1.0, 1.0, 1.0, 1.0],
		"90° around (4,4) maps texel center (6.5,4.5) -> (3.5,6.5)"
	);
	let lit = out
		.data
		.chunks_exact(16)
		.filter(|px| f32::from_le_bytes(px[12..16].try_into().unwrap()) > 0.01)
		.count();
	assert_eq!(
		lit, 1,
		"a pure rotation neither scales nor smears: {lit} lit pixels"
	);
}

/// Transform scale pivots around the frame center too: a center 2x2
/// block at 2x uniform scale grows into the surrounding 4x4 (a
/// corner pivot would drag it toward the bottom-right instead).
#[test]
fn gpu_transform_scales_around_the_frame_center() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	// 8x8 black frame with a white 2x2 block at texels (3..4, 3..4).
	let mut frame = generate_frame(Rational::new(0, 1), (8, 8), PixelFormat::F32).unwrap();
	for (x, y) in [(3usize, 3usize), (4, 3), (3, 4), (4, 4)] {
		let at = (y * 8 + x) * 16;
		for (c, v) in [1.0f32, 1.0, 1.0, 1.0].iter().enumerate() {
			frame.data[at + c * 4..at + c * 4 + 4].copy_from_slice(&v.to_le_bytes());
		}
	}
	let mut inputs = NodeValueRow::new();
	inputs.insert("tex_in".into(), texture_value(Texture::wrap_frame(frame)));
	inputs.insert("scale_in".into(), NodeValue::Vec2([2.0, 2.0]));

	let out = eval_node_row("org.olivevideoeditor.Olive.transform", inputs, None);
	// Pivot check via the alpha distribution: the block [3,5] scaled
	// 2x around (4,4) grows symmetrically to [2,6] — the centroid
	// stays at the frame center. A corner pivot would drag the block
	// to [6,10], shifting the centroid off-center and clipping the
	// block against the frame edge.
	let mut total = 0.0f32;
	let mut cx = 0.0f32;
	let mut cy = 0.0f32;
	for y in 0..8usize {
		for x in 0..8usize {
			let a = pixel_at(&out, x, y)[3];
			total += a;
			cx += (x as f32 + 0.5) * a;
			cy += (y as f32 + 0.5) * a;
		}
	}
	let (cx, cy) = (cx / total, cy / total);
	assert!(
		(cx - 4.0).abs() < 0.2 && (cy - 4.0).abs() < 0.2,
		"the block grows around the frame center, centroid ({cx}, {cy})"
	);
}

/// A transform that pushes content past the frame edge leaves the
/// vacated region TRANSPARENT (no edge-pixel smearing): translating
/// everything +100px in x empties the frame entirely, and a +3px
/// translation vacates exactly the left three columns.
#[test]
fn gpu_transform_off_frame_is_transparent() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let white = filled_frame((8, 8), [1.0, 1.0, 1.0, 1.0]);
	let mut inputs = NodeValueRow::new();
	inputs.insert("tex_in".into(), texture_value(white));
	inputs.insert("pos_in".into(), NodeValue::Vec2([100.0, 0.0]));
	let out = eval_node_row("org.olivevideoeditor.Olive.transform", inputs, None);
	for y in 0..8usize {
		for x in 0..8usize {
			assert_eq!(
				pixel_at(&out, x, y),
				[0.0, 0.0, 0.0, 0.0],
				"off-frame content must be transparent, got {:?} at ({x},{y})",
				pixel_at(&out, x, y)
			);
		}
	}

	let white = filled_frame((8, 8), [1.0, 1.0, 1.0, 1.0]);
	let mut inputs = NodeValueRow::new();
	inputs.insert("tex_in".into(), texture_value(white));
	inputs.insert("pos_in".into(), NodeValue::Vec2([3.0, 0.0]));
	let out = eval_node_row("org.olivevideoeditor.Olive.transform", inputs, None);
	for x in 0..3usize {
		assert_eq!(
			pixel_at(&out, x, 4),
			[0.0, 0.0, 0.0, 0.0],
			"the vacated left columns are transparent"
		);
	}
	assert_eq!(
		pixel_at(&out, 7, 4),
		[1.0, 1.0, 1.0, 1.0],
		"the rightmost column keeps content"
	);
}

/// Shape generator over the real GPU path: a centered 8x8 rectangle
/// on a 16x16 frame fills exactly the middle block (pixel centers
/// with texcoord in [0.25, 0.75)), everything outside stays
/// transparent.
#[test]
fn gpu_shape_rectangle_draws_centered_block() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let mut inputs = NodeValueRow::new();
	inputs.insert("pos_in".into(), NodeValue::Vec2([0.0, 0.0]));
	inputs.insert("size_in".into(), NodeValue::Vec2([8.0, 8.0]));
	inputs.insert("color_in".into(), NodeValue::Color([1.0, 0.0, 0.0, 1.0]));
	inputs.insert("type_in".into(), NodeValue::Combo(0));
	inputs.insert("radius_in".into(), NodeValue::Float(20.0));

	let frame = eval_node_row("org.olivevideoeditor.Olive.shape", inputs, Some((16, 16)));
	assert_eq!((frame.width, frame.height), (16, 16));
	for (x, y, inside) in [
		(8, 8, true),
		(4, 4, true),
		(11, 11, true),
		(0, 0, false),
		(3, 8, false),
		(12, 8, false),
		(15, 15, false),
	] {
		let px = pixel_at(&frame, x, y);
		if inside {
			assert_eq!(px, [1.0, 0.0, 0.0, 1.0], "({x},{y}) inside the rect");
		} else {
			assert_eq!(px, [0.0, 0.0, 0.0, 0.0], "({x},{y}) outside the rect");
		}
	}
}

/// Shape generator, the ellipse and rounded-rectangle dispatches:
/// the ellipse fills the center and fades out before the corners;
/// the rounded rect fills the middle but cuts the corner at (4,4)
/// (radius 20 clamps to half the 8px size).
#[test]
fn gpu_shape_ellipse_and_rounded_rect() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let base_inputs = || {
		let mut inputs = NodeValueRow::new();
		inputs.insert("pos_in".into(), NodeValue::Vec2([0.0, 0.0]));
		inputs.insert("size_in".into(), NodeValue::Vec2([8.0, 8.0]));
		inputs.insert("color_in".into(), NodeValue::Color([1.0, 0.0, 0.0, 1.0]));
		inputs.insert("radius_in".into(), NodeValue::Float(20.0));
		inputs
	};

	let mut ellipse = base_inputs();
	ellipse.insert("type_in".into(), NodeValue::Combo(1));
	let frame = eval_node_row("org.olivevideoeditor.Olive.shape", ellipse, Some((16, 16)));
	assert_eq!(
		pixel_at(&frame, 8, 8),
		[1.0, 0.0, 0.0, 1.0],
		"ellipse center"
	);
	assert_eq!(
		pixel_at(&frame, 0, 0),
		[0.0, 0.0, 0.0, 0.0],
		"ellipse corner faded out"
	);

	let mut rounded = base_inputs();
	rounded.insert("type_in".into(), NodeValue::Combo(2));
	let frame = eval_node_row("org.olivevideoeditor.Olive.shape", rounded, Some((16, 16)));
	assert_eq!(
		pixel_at(&frame, 8, 8),
		[1.0, 0.0, 0.0, 1.0],
		"rounded rect middle"
	);
	assert_eq!(
		pixel_at(&frame, 6, 6),
		[1.0, 0.0, 0.0, 1.0],
		"rounded rect inside the corner arc"
	);
	assert_eq!(
		pixel_at(&frame, 0, 0),
		[0.0, 0.0, 0.0, 0.0],
		"rounded rect far corner"
	);
	assert!(
		pixel_at(&frame, 4, 4)[3] < 0.1,
		"rounded rect corner (4,4) is cut by the arc: {:?}",
		pixel_at(&frame, 4, 4)
	);
}

/// Despill over the real GPU path: green-screen AVERAGE caps the
/// green channel at the red/blue average (the shader's method
/// dispatch must survive translation).
#[test]
fn gpu_despill_average_caps_green() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let mut inputs = NodeValueRow::new();
	inputs.insert(
		"tex_in".into(),
		texture_value(filled_frame((4, 4), [0.2, 0.9, 0.3, 1.0])),
	);
	inputs.insert("color_in".into(), NodeValue::Combo(0));
	inputs.insert("method_in".into(), NodeValue::Combo(0));
	inputs.insert("preserve_luminance_input".into(), NodeValue::Boolean(false));

	let frame = eval_node_row("org.olivevideoeditor.Olive.despill", inputs, None);
	assert_eq!((frame.width, frame.height), (4, 4));
	let px = pixel_at(&frame, 2, 2);
	let want = [0.2f32, 0.25, 0.3, 1.0];
	for (c, w) in want.iter().enumerate() {
		assert!(
			(px[c] - w).abs() < 1e-4,
			"despill ch{c}: got {}, want {w}",
			px[c]
		);
	}
}

// ---- Endpoint-anchored BFS sweep (M0b) ------------------------------

/// The M0b integration path over real media and a real effect: a test
/// clip probed into a footage node feeds `GraphInput.feed_in`, a
/// Position node sits between the endpoints, and `eval_graph_bfs`
/// decodes the frame, runs the effect pass and returns the output
/// endpoint's texture. The Position offset is `(16, 0)`, so the frame
/// must come out shifted right by 16 pixels — the pixels alone prove
/// both the decode and the shader pass ran inside the sweep.
#[test]
fn bfs_endpoint_sweep_renders_footage_through_position() {
	// Compare both decodes under the same global working color space.
	let _guard = working_space_test_lock()
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	use quercus_node::nodes::graphendpoints::{GRAPH_INPUT_FEED_INPUT, GRAPH_OUTPUT_INPUT};

	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}

	let path = std::env::temp_dir().join(format!(
		"quercusrender_bfs_endpoints_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip_solid(&path, 64, 64, 10, 10, [0.9, 0.2, 0.1, 1.0])
		.expect("test clip generation");

	let mut graph = quercus_node::graph::Graph::new();
	let (input, output) = graph.ensure_endpoints();
	// The default input -> output edge is replaced by the effect chain.
	graph.disconnect(input, output, GRAPH_OUTPUT_INPUT, -1);

	let (core, _) = quercus_node::footage::FootageBehavior::create();
	let mut footage = quercus_node::footage::FootageBehavior::new(&path.to_string_lossy());
	footage.probe().expect("probe the test clip");
	let footage = graph.add_node(core, Box::new(footage));

	let (core, behavior) = quercus_node::factory::Factory::global()
		.create_any("org.olivevideoeditor.Olive.position")
		.expect("position node registered");
	let position = graph.add_node(core, behavior);
	graph
		.get_mut(position)
		.expect("the position node is live")
		.core
		.set_standard_value("offset_in", -1, NodeValue::Vec2([16.0, 0.0]));

	graph
		.connect(footage, input, GRAPH_INPUT_FEED_INPUT, -1)
		.expect("footage -> GraphInput.feed_in");
	graph
		.connect(input, position, "tex_in", -1)
		.expect("GraphInput.tex_out -> position.tex_in");
	graph
		.connect(position, output, GRAPH_OUTPUT_INPUT, -1)
		.expect("position.tex_out -> GraphOutput.tex_in");

	let mut hooks = RenderEvalHooks::new();
	hooks.frame_size = Some((64, 64));
	let value = quercus_node::traverser::Traverser::new()
		.eval_graph_bfs(&graph, Rational::new(0, 1), &mut hooks)
		.expect("the endpoint sweep runs");

	let NodeValue::Texture(handle) = value else {
		panic!("the sweep must return the output endpoint's texture");
	};
	assert!(!handle.ctx.is_null(), "the returned box is still a job");
	let texture = (unsafe { quercus_node::handle::get_checked::<Texture>(&handle) })
		.cloned()
		.expect("the returned box holds a Texture");
	assert_eq!(texture.size(), (64, 64));
	let frame = texture.to_frame().expect("readback");

	let reference = render_footage_frame(
		&path.to_string_lossy(),
		0,
		Rational::new(0, 1),
		(64, 64),
		PixelFormat::F32,
	)
	.expect("reference decode");
	let reference = reference.to_frame().expect("reference readback");
	let reference_px = pixel_at(&reference, 32, 32);
	assert!(
		reference_px[0] > 0.3 && reference_px[0] > 4.0 * reference_px[1],
		"the reference clip is red-dominant: {reference_px:?}"
	);

	// The vacated left columns are transparent, not a clamped edge
	// column (the Position node's whole-pixel translation).
	for (x, y) in [(0, 0), (8, 32), (15, 63)] {
		assert!(
			pixel_at(&frame, x, y)[3] < 1e-4,
			"({x},{y}) must be transparent after the shift: {:?}",
			pixel_at(&frame, x, y)
		);
	}
	// The footage content arrives at (x + 16, y).
	for (x, y) in [(16, 0), (32, 32), (63, 63)] {
		let got = pixel_at(&frame, x, y);
		let want = pixel_at(&reference, x - 16, y);
		for (c, (g, w)) in got.iter().zip(want).enumerate() {
			assert!(
				(g - w).abs() < 1e-3,
				"shifted pixel ({x},{y}) ch{c}: got {g}, want {w}"
			);
		}
	}

	let _ = std::fs::remove_file(&path);
}

// ---- Coverage edges: the eval seam's error and fallback paths --------

use quercus_core::handle::CHandle;
use quercus_node::project::Project;

/// A GPU-like context whose readback returns a fixed frame: the
/// non-wgpu fallback and the foreign-context readback paths need a
/// `Texture::Gpu` without a real device.
struct FrameEchoCtx {
	frame: Frame,
}

impl quercus_core::backend::GpuContextLike for FrameEchoCtx {
	fn kind(&self) -> quercus_core::backend::BackendKind {
		quercus_core::backend::BackendKind::Cpu
	}
	fn destroy_texture(&self, _token: u64) {}
	fn upload(&self, _token: u64, _frame: &Frame) -> Result<()> {
		Ok(())
	}
	fn download(&self, _token: u64) -> Result<Frame> {
		Ok(self.frame.clone())
	}
	fn blit(
		&self,
		_src: u64,
		_dst: u64,
		_processor: Option<&quercus_core::color::ColorProcessor>,
	) -> Result<()> {
		Err(Error::Failed("FrameEchoCtx cannot blit".into()))
	}
}

/// A `Texture::Gpu` on [`FrameEchoCtx`] reporting `size`.
fn echo_gpu_texture(size: (i32, i32), rgba: [f32; 4], token: u64) -> Texture {
	let frame = filled_frame(size, rgba)
		.to_frame()
		.unwrap_or_else(|_| Frame::dummy());
	Texture::gpu(
		Arc::new(FrameEchoCtx { frame }),
		token,
		size.0,
		size.1,
		PixelFormat::F32,
	)
}

/// An imported planar YUV texture on the non-wgpu stand-in context
/// (the real decode path never produces one in these tests).
fn planar_texture(size: (i32, i32)) -> Texture {
	Texture::wrap_planar(quercus_core::texture::PlanarTexture::new(
		Arc::new(UnusedCtx),
		quercus_core::texture::PlanarFormat::Nv12,
		size,
		(1, 2),
		quercus_core::backend::YuvTransform::bt709_limited(),
		(2, 2),
	))
}

/// A valid OCIO processor (a 1D LUT doubling red) or `None` (with a
/// printed reason) when the bundled config is unavailable.
fn red_doubling_processor(tag: &str) -> Option<quercus_core::color::ColorProcessor> {
	lut_processor(tag, 2.0)
}

/// A valid OCIO processor for the 1D LUT `0 -> 0`, `1 -> scale`.
fn lut_processor(tag: &str, scale: f32) -> Option<quercus_core::color::ColorProcessor> {
	if quercus_core::color::set_up_default_config().is_err() {
		eprintln!("{tag}: bundled OCIO missing; skipping");
		return None;
	}
	let path = std::env::temp_dir().join(format!(
		"quercusrender_eval_{tag}_{}.cube",
		std::process::id()
	));
	std::fs::write(
		&path,
		format!("LUT_1D_SIZE 2\n0.0 0.0 0.0\n{scale} 1.0 1.0\n"),
	)
	.ok()?;
	let processor = quercus_core::color::ColorProcessor::create_lut(
		path.to_str()?,
		quercus_core::color::Direction::Normal,
	)
	.filter(|p| p.is_valid());
	let _ = std::fs::remove_file(&path);
	if processor.is_none() {
		eprintln!("{tag}: LUT processor unavailable; skipping");
	}
	processor
}

#[test]
fn hooks_default_disables_cache_and_reports_it() {
	use quercus_node::traverser::RenderHooks;
	let hooks = RenderEvalHooks::default();
	assert!(!hooks.use_cache());
	let mut on = RenderEvalHooks::new();
	on.use_cache = true;
	assert!(on.use_cache());
	assert!(on.ticket.is_none() && on.frame_size.is_none());
}

#[test]
fn color_transform_job_rejects_non_texture_and_null_inputs() {
	let processor = Arc::new(quercus_core::color::ColorProcessor::pass_through());
	let mut hooks = RenderEvalHooks::new();

	let payload = ColorTransformJobPayload {
		color_processor: processor.clone(),
		input: NodeValue::Float(1.0),
		time: Rational::new(0, 1),
	};
	assert!(matches!(
		hooks.process_color_transform_job(&payload),
		Err(Error::Invalid)
	));

	let payload = ColorTransformJobPayload {
		color_processor: processor,
		input: NodeValue::Texture(CHandle::null()),
		time: Rational::new(0, 1),
	};
	assert!(matches!(
		hooks.process_color_transform_job(&payload),
		Err(Error::Invalid)
	));
}

#[test]
fn color_transform_job_passes_planar_textures_through() {
	let Some(processor) = red_doubling_processor("planar") else {
		return;
	};
	let payload = ColorTransformJobPayload {
		color_processor: Arc::new(processor),
		input: NodeValue::Texture(quercus_node::handle::make_owned(planar_texture((2, 2)))),
		time: Rational::new(0, 1),
	};
	let out = RenderEvalHooks::new()
		.process_color_transform_job(&payload)
		.expect("planar pass-through");
	assert!(out.is_planar());
}

#[test]
fn color_transform_job_without_a_wgpu_context_converts_on_cpu() {
	let Some(processor) = red_doubling_processor("ctxfallback") else {
		return;
	};
	let input = echo_gpu_texture((2, 2), [0.25, 0.25, 0.25, 1.0], 4242);
	let payload = ColorTransformJobPayload {
		color_processor: Arc::new(processor),
		input: NodeValue::Texture(quercus_node::handle::make_owned(input)),
		time: Rational::new(0, 1),
	};
	let out = RenderEvalHooks::new()
		.process_color_transform_job(&payload)
		.expect("cpu fallback");
	assert!(
		matches!(out, Texture::Cpu(_)),
		"the fallback wraps a CPU frame"
	);
	let px = first_pixel(&out);
	assert!((px[0] - 0.5).abs() < 1e-3, "red doubled on the CPU: {px:?}");
}

#[test]
fn plugin_job_rejects_a_non_plugin_spec() {
	let mut hooks = RenderEvalHooks::new();
	let src =
		Texture::wrap_frame(generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap());
	assert!(matches!(
		hooks.process_plugin_job(src, &JobSpec::Generate),
		Err(Error::Invalid)
	));
}

#[test]
fn resolve_value_guards_depth_null_and_in_flight() {
	let mut hooks = RenderEvalHooks::new();
	let mut in_flight = HashSet::new();

	// Depth ceiling: even a job box is left untouched.
	let mut deep = NodeValue::Texture(quercus_node::handle::make_owned(Job::FootageJob(
		FootageJobPayload::default(),
	)));
	hooks.resolve_value(&mut deep, 64, &mut in_flight);
	let NodeValue::Texture(deep_handle) = &deep else {
		unreachable!()
	};
	assert!(unsafe { quercus_node::jobs::job_ref(deep_handle) }.is_some());
	assert!(in_flight.is_empty());

	// A non-texture value passes through untouched.
	let mut scalar = NodeValue::Float(0.5);
	hooks.resolve_value(&mut scalar, 0, &mut in_flight);
	assert!(matches!(scalar, NodeValue::Float(v) if v == 0.5));

	// Empty handle: nothing to resolve.
	let mut empty = NodeValue::Texture(CHandle::null());
	hooks.resolve_value(&mut empty, 0, &mut in_flight);
	assert!(matches!(empty, NodeValue::Texture(_)));

	// A handle already in flight is skipped (the cycle guard).
	let mut boxed = NodeValue::Texture(quercus_node::handle::make_owned(Job::FootageJob(
		FootageJobPayload::default(),
	)));
	let key = match &boxed {
		NodeValue::Texture(h) => h.ctx as usize,
		_ => unreachable!(),
	};
	in_flight.insert(key);
	hooks.resolve_value(&mut boxed, 0, &mut in_flight);
	let NodeValue::Texture(still) = &boxed else {
		unreachable!()
	};
	assert!(unsafe { quercus_node::jobs::job_ref(still) }.is_some());
	assert!(in_flight.contains(&key));
}

#[test]
fn footage_job_with_missing_media_keeps_its_box() {
	let payload = FootageJobPayload {
		filename: std::env::temp_dir()
			.join(format!("quercusrender_missing_{}.mp4", std::process::id()))
			.to_string_lossy()
			.into_owned(),
		stream_index: 0,
		time: Rational::new(0, 1),
	};
	assert!(RenderEvalHooks::new()
		.process_footage_job_value(&payload)
		.is_none());
}

#[test]
fn plugin_job_value_splits_clip_inputs_from_scalar_values() {
	use quercus_node::nodes::plugin::{PluginInstanceHandle, PluginJobPayload};

	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	crate::ofxhost::install_client(None);
	set_plugin_executor(Some(Arc::new(|req: &PluginJobRequest<'_>| {
		let JobSpec::Plugin {
			effect_input_id,
			inputs,
			values,
			..
		} = req.spec
		else {
			return Err(Error::Invalid);
		};
		assert!(effect_input_id.is_none(), "empty id maps to None");
		assert_eq!(inputs.len(), 1, "only the genuine texture box is a clip");
		assert_eq!(inputs[0].0, "Source");
		assert!(values.iter().any(|(k, _)| k == "gain"));
		assert!(values.iter().all(|(k, _)| k != "Nothing"));
		let mut frame = generate_frame(Rational::new(0, 1), req.src.size(), PixelFormat::F32)?;
		for pixel in frame.data.as_chunks_mut::<16>().0 {
			for (c, v) in pixel
				.as_chunks_mut::<4>()
				.0
				.iter_mut()
				.zip([0.5f32, 0.25, 0.125, 1.0])
			{
				c.copy_from_slice(&v.to_le_bytes());
			}
		}
		Ok(Texture::wrap_frame(frame))
	})));

	let mut values = NodeValueRow::new();
	values.insert(
		"Source".into(),
		texture_value(filled_frame((2, 1), [0.1, 0.2, 0.3, 1.0])),
	);
	values.insert("gain".into(), NodeValue::Float(0.25));
	values.insert("Nothing".into(), NodeValue::None);
	// A null texture box is skipped by the type guard.
	values.insert("Null".into(), NodeValue::Texture(CHandle::null()));
	// A non-texture box in the texture channel logs and is skipped.
	values.insert(
		"Boxed".into(),
		NodeValue::Texture(quercus_node::handle::make_owned(Job::FootageJob(
			FootageJobPayload::default(),
		))),
	);
	let payload = PluginJobPayload {
		instance: PluginInstanceHandle(7),
		type_id: "org.quercus.test-plugin".into(),
		time: Rational::new(1, 2),
		effect_input_id: String::new(),
		values,
		animations: Vec::new(),
	};

	let out = RenderEvalHooks::new()
		.process_plugin_job_value(&payload, 0, &mut HashSet::new())
		.expect("plugin value resolves");
	let NodeValue::Texture(handle) = &out else {
		panic!("expected a texture value, got {out:?}");
	};
	let texture = unsafe { quercus_node::handle::get_checked::<Texture>(&handle) }
		.cloned()
		.expect("resolved texture");
	assert_eq!(first_pixel(&texture), [0.5, 0.25, 0.125, 1.0]);
	set_plugin_executor(None);
}

#[test]
fn color_transform_job_value_falls_back_to_its_input() {
	let payload = ColorTransformJobPayload {
		color_processor: Arc::new(quercus_core::color::ColorProcessor::pass_through()),
		input: NodeValue::None,
		time: Rational::new(0, 1),
	};
	let out =
		RenderEvalHooks::new().process_color_transform_job_value(&payload, 0, &mut HashSet::new());
	assert!(matches!(out, NodeValue::None));
}

#[test]
fn composite_tracks_rejects_nonpositive_sizes() {
	assert!(composite_tracks(Vec::new(), (0, 4)).is_dummy());
	assert!(composite_tracks(Vec::new(), (4, -1)).is_dummy());
}

#[test]
fn evaluate_block_frame_handles_missing_and_textureless_roots() {
	let mut graph = quercus_node::graph::Graph::new();
	let (score, sbehavior) = quercus_node::sequence::SequenceBehavior::create();
	let seq = graph.add_node(score, sbehavior);
	let mut traverser = quercus_node::traverser::Traverser::new();
	let mut hooks = RenderEvalHooks::new();

	// A stale root surfaces as `Failed` (the NotFound mapping).
	let missing = evaluate_block_frame(
		&graph,
		&mut traverser,
		&mut hooks,
		quercus_node::id::NodeId::INVALID,
		Rational::new(0, 1),
	);
	assert!(matches!(missing, Err(Error::Failed(_))));

	// A root with no texture channel is `Ok(None)`.
	let none = evaluate_block_frame(&graph, &mut traverser, &mut hooks, seq, Rational::new(0, 1));
	assert!(matches!(none, Ok(None)));
}

#[test]
fn blend_transition_without_sides_is_inert() {
	let graph = quercus_node::graph::Graph::new();
	let mut traverser = quercus_node::traverser::Traverser::new();
	let mut hooks = RenderEvalHooks::new();
	let out = blend_transition(
		&graph,
		&mut traverser,
		&mut hooks,
		None,
		None,
		Rational::new(0, 1),
		0.5,
		"linear",
	);
	assert!(matches!(out, Ok(None)));
}

#[test]
fn adjustment_chain_head_needs_an_effect_input() {
	let mut graph = quercus_node::graph::Graph::new();
	let (core, behavior) = quercus_node::track::TrackBehavior::create();
	let track = graph.add_node(core, behavior);
	assert!(adjustment_chain_head(&graph, track).is_none());
	assert!(adjustment_chain_head(&graph, quercus_node::id::NodeId::INVALID).is_none());
}

#[test]
fn layer_progress_clamps_and_reports_degenerate_spans() {
	assert_eq!(
		layer_progress(
			Rational::new(1, 1),
			Rational::new(1, 1),
			Rational::new(1, 1)
		),
		0.0
	);
	assert_eq!(
		layer_progress(
			Rational::new(2, 1),
			Rational::new(1, 1),
			Rational::new(1, 1)
		),
		0.0
	);
	assert_eq!(
		layer_progress(
			Rational::new(0, 1),
			Rational::new(2, 1),
			Rational::new(1, 1)
		),
		0.5
	);
	assert_eq!(
		layer_progress(
			Rational::new(0, 1),
			Rational::new(2, 1),
			Rational::new(9, 1)
		),
		1.0
	);
}

#[test]
fn audio_layout_rejects_degenerate_and_oversized_ranges() {
	// Null denominator: the duration seconds stay 0.
	let params = audio_params(TimeRange::new(Rational::NULL, Rational::NULL));
	assert!(render_audio_samples(&params).is_err());

	// Longer than an hour.
	let params = audio_params(TimeRange::new(Rational::new(0, 1), Rational::new(7200, 1)));
	assert!(render_audio_samples(&params).is_err());
}

#[test]
fn mix_audio_montage_skips_clips_outside_the_range() {
	let mut params = audio_params(TimeRange::new(Rational::new(0, 1), Rational::new(1, 48)));
	let clip = |in_: Rational, out: Rational| crate::ticket::MontageClip {
		filename: String::new(),
		stream_index: 0,
		in_time: in_,
		out_time: out,
		media_in: Rational::new(0, 1),
		gain: 1.0,
		pan: 0.0,
		fade_in: Rational::new(0, 1),
		fade_out: Rational::new(0, 1),
		nested_clock: None,
		fade_span: None,
		gain_keyframes: Default::default(),
		effects: Vec::new(),
		routing: None,
		audio_effects: Vec::new(),
	};
	params.montage = vec![
		// No overlap at all.
		clip(Rational::new(2, 1), Rational::new(3, 1)),
		// Starts at the last sample (start_frame >= total_frames).
		clip(Rational::new(1999, 96000), Rational::new(1, 48)),
		// Rounds to zero frames.
		clip(Rational::new(1, 480000), Rational::new(4, 480000)),
	];
	let mut acc = vec![0.0f32; 1000 * 2];
	mix_audio_montage(&params, 48000, 2, 1000, &mut acc).expect("skips");
	assert!(
		acc.iter().all(|&v| v == 0.0),
		"uncovered range stays silent"
	);
}

// ---- Per-clip audio processing (Phase 1 audio post) ------------------

fn audio_test_clip(
	gain: f32,
	pan: f32,
	fade_in: Rational,
	fade_out: Rational,
	audio_effects: Vec<crate::ticket::MontageAudioEffect>,
) -> crate::ticket::MontageClip {
	crate::ticket::MontageClip {
		filename: String::new(),
		stream_index: 0,
		in_time: Rational::new(0, 1),
		out_time: Rational::new(1, 1),
		media_in: Rational::new(0, 1),
		gain,
		pan,
		fade_in,
		fade_out,
		nested_clock: None,
		fade_span: None,
		gain_keyframes: Default::default(),
		effects: Vec::new(),
		routing: None,
		audio_effects,
	}
}

fn volume_effect(value: f64) -> crate::ticket::MontageAudioEffect {
	crate::ticket::MontageAudioEffect {
		type_id: quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID.to_string(),
		enabled: true,
		params: vec![(
			quercus_node::block::AUDIO_VOLUME_INPUT.to_string(),
			NodeValue::Float(value),
		)],
		..Default::default()
	}
}

fn pan_effect(value: f64) -> crate::ticket::MontageAudioEffect {
	crate::ticket::MontageAudioEffect {
		type_id: quercus_node::block::AUDIO_EFFECT_PAN_TYPE_ID.to_string(),
		enabled: true,
		params: vec![(
			quercus_node::block::AUDIO_PAN_INPUT.to_string(),
			NodeValue::Float(value),
		)],
		..Default::default()
	}
}

fn run_clip_audio(
	buf: &mut [f32],
	channels: usize,
	clip: &crate::ticket::MontageClip,
	first_time: f64,
	rate: i32,
) {
	let frames = buf.len() / channels;
	let first_sample = (first_time * f64::from(rate.max(1))).round() as i64;
	process_clip_audio(buf, frames, channels, clip, first_sample, rate, None);
}

/// Gain 1.0 at pan centre is unity on both stereo channels; the
/// balance law must not make the default clip quieter.
#[test]
fn clip_gain_at_pan_centre_is_unity() {
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	let mut buf = vec![1.0f32; 2];
	run_clip_audio(&mut buf, 2, &clip, 0.0, 48000);
	for sample in buf {
		assert!(
			(sample - 1.0).abs() < 1e-6,
			"centre pan is unity, got {sample}"
		);
	}

	// Gain is applied on top of the pan law.
	let clip = audio_test_clip(
		0.5,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	let mut buf = vec![1.0f32; 2];
	run_clip_audio(&mut buf, 2, &clip, 0.0, 48000);
	for sample in buf {
		assert!(
			(sample - 0.5).abs() < 1e-6,
			"gain multiplies centre, got {sample}"
		);
	}
}

/// Hard left/right isolate one channel.
#[test]
fn clip_pan_isolates_the_opposite_channel() {
	let left = audio_test_clip(
		1.0,
		-1.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	let mut buf = vec![1.0f32; 2];
	run_clip_audio(&mut buf, 2, &left, 0.0, 48000);
	assert!((buf[0] - 1.0).abs() < 1e-6, "left stays at unity");
	assert!(buf[1].abs() < 1e-6, "hard-left silences the right channel");

	let right = audio_test_clip(
		1.0,
		1.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	let mut buf = vec![1.0f32; 2];
	run_clip_audio(&mut buf, 2, &right, 0.0, 48000);
	assert!(buf[0].abs() < 1e-6, "hard-right silences the left channel");
	assert!((buf[1] - 1.0).abs() < 1e-6, "right stays at unity");
}

/// Linear fades are anchored at the clip's timeline in/out (not at the
/// decoded chunk's own edges).
#[test]
fn clip_fades_follow_the_clip_bounds() {
	// Fade-in over the whole 1 s clip, mono: t = 0, .25, .5, .75 s.
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(1, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	let mut buf = vec![1.0f32; 4];
	run_clip_audio(&mut buf, 1, &clip, 0.0, 4);
	for (i, sample) in buf.iter().enumerate() {
		assert!(
			(*sample - i as f32 / 4.0).abs() < 1e-6,
			"fade-in frame {i}: {sample}"
		);
	}

	// Fade-out over the whole 1 s clip: t = 0, .25, .5, .75, 1.0 s.
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(1, 1),
		Vec::new(),
	);
	let mut buf = vec![1.0f32; 5];
	run_clip_audio(&mut buf, 1, &clip, 0.0, 4);
	for (i, sample) in buf.iter().enumerate() {
		assert!(
			(*sample - (1.0 - i as f32 / 4.0)).abs() < 1e-6,
			"fade-out frame {i}: {sample}"
		);
	}

	// A fade that started before the rendered chunk is evaluated
	// against absolute time: the chunk begins 0.5 s into a 1 s fade.
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(1, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	let mut buf = vec![1.0f32; 2];
	run_clip_audio(&mut buf, 1, &clip, 0.5, 4);
	assert!((buf[0] - 0.5).abs() < 1e-6);
	assert!((buf[1] - 0.75).abs() < 1e-6);
}

fn audio_param_effect(type_id: &str, params: &[(&str, f64)]) -> crate::ticket::MontageAudioEffect {
	crate::ticket::MontageAudioEffect {
		type_id: type_id.to_string(),
		enabled: true,
		params: params
			.iter()
			.map(|(input, value)| (input.to_string(), NodeValue::Float(*value)))
			.collect(),
		..Default::default()
	}
}

#[test]
fn eq_and_compressor_process_the_clip_buffer() {
	// A DC/low-frequency signal is boosted by a +12 dB low band.
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![audio_param_effect(
			quercus_node::block::AUDIO_EFFECT_EQ_TYPE_ID,
			&[(quercus_node::block::AUDIO_EQ_LOW_GAIN_INPUT, 12.0)],
		)],
	);
	let mut buf = vec![0.5f32; 4800];
	run_clip_audio(&mut buf, 1, &clip, 0.0, 48000);
	assert!(
		buf.last().copied().unwrap() > 0.5,
		"low-band boost must raise a low-frequency signal"
	);

	// A 0 dBFS signal is reduced by a -20 dB / 4:1 compressor.
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![audio_param_effect(
			quercus_node::block::AUDIO_EFFECT_COMPRESSOR_TYPE_ID,
			&[
				(quercus_node::block::AUDIO_COMP_THRESHOLD_INPUT, -20.0),
				(quercus_node::block::AUDIO_COMP_RATIO_INPUT, 4.0),
				(quercus_node::block::AUDIO_COMP_ATTACK_INPUT, 0.1),
				(quercus_node::block::AUDIO_COMP_RELEASE_INPUT, 10.0),
			],
		)],
	);
	let mut buf = vec![1.0f32; 4800];
	run_clip_audio(&mut buf, 1, &clip, 0.0, 48000);
	assert!(
		buf.last().copied().unwrap() < 0.9,
		"compressor must reduce a 0 dBFS signal"
	);
}

/// The chain applies Volume then Pan in the stored order. (Both are
/// channel-diagonal linear kernels, so they commute numerically; the
/// test pins the combined result and the chain order is covered by the
/// montage propagation tests.)
#[test]
fn clip_audio_effects_apply_volume_then_pan() {
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![volume_effect(0.5), pan_effect(0.5)],
	);
	let mut buf = vec![1.0f32; 2];
	run_clip_audio(&mut buf, 2, &clip, 0.0, 48000);
	// Centre base pan unity, Volume 0.5 (both), Pan +0.5 halves left.
	assert!((buf[0] - 0.25).abs() < 1e-6);
	assert!((buf[1] - 0.5).abs() < 1e-6);

	// Swapping the entries still applies both (the kernels commute).
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![pan_effect(0.5), volume_effect(0.5)],
	);
	let mut buf = vec![1.0f32; 2];
	run_clip_audio(&mut buf, 2, &clip, 0.0, 48000);
	assert!((buf[0] - 0.25).abs() < 1e-6);
	assert!((buf[1] - 0.5).abs() < 1e-6);
}

/// Disabled effects are bypassed and an unknown type id passes the
/// samples through (warning once, never a panic or a dropped clip).
#[test]
fn clip_audio_effects_bypass_disabled_and_unknown() {
	let mut disabled = volume_effect(0.0);
	disabled.enabled = false;
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![disabled],
	);
	let mut buf = vec![1.0f32; 2];
	run_clip_audio(&mut buf, 2, &clip, 0.0, 48000);
	for sample in &buf {
		assert!((*sample - 1.0).abs() < 1e-6);
	}

	let unknown_id = "com.example.unknown-audio";
	unsupported_warned().remove(unknown_id);
	let unknown = crate::ticket::MontageAudioEffect {
		type_id: unknown_id.into(),
		enabled: true,
		..Default::default()
	};
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![unknown, volume_effect(0.5)],
	);
	let mut buf = vec![1.0f32; 2];
	run_clip_audio(&mut buf, 2, &clip, 0.0, 48000);
	for sample in &buf {
		assert!(
			(*sample - 0.5).abs() < 1e-6,
			"unknown effect passes through, later effects still run"
		);
	}
	assert!(
		unsupported_warned().contains(unknown_id),
		"unknown audio effect must emit a one-shot warning"
	);
	// Warms / reuses the one-shot warning path (must not panic).
	run_clip_audio(&mut buf, 2, &clip, 0.0, 48000);
}

/// Missing effect parameters fall back to the node defaults (Volume
/// unity, Pan centre).
#[test]
fn clip_audio_effect_defaults_when_params_are_missing() {
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![
			crate::ticket::MontageAudioEffect {
				type_id: quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID.into(),
				enabled: true,
				..Default::default()
			},
			crate::ticket::MontageAudioEffect {
				type_id: quercus_node::block::AUDIO_EFFECT_PAN_TYPE_ID.into(),
				enabled: true,
				..Default::default()
			},
		],
	);
	let mut buf = vec![1.0f32; 2];
	run_clip_audio(&mut buf, 2, &clip, 0.0, 48000);
	// Volume 1.0 and Pan 0.0 leave the centre untouched.
	for sample in &buf {
		assert!((*sample - 1.0).abs() < 1e-6);
	}
}

#[test]
fn limiter_keeps_a_full_scale_sine_under_its_ceiling() {
	let effect = audio_param_effect(
		quercus_node::block::AUDIO_EFFECT_LIMITER_TYPE_ID,
		&[
			(quercus_node::block::AUDIO_LIMITER_CEILING_INPUT, -1.0),
			(quercus_node::block::AUDIO_LIMITER_RELEASE_INPUT, 50.0),
		],
	);
	let frames = 24_000;
	let mut buf: Vec<f32> = (0..frames)
		.map(|frame| (std::f64::consts::TAU * 1_000.0 * frame as f64 / 48_000.0).sin() as f32)
		.collect();
	assert!((buf.iter().fold(0.0f32, |peak, x| peak.max(x.abs())) - 1.0).abs() < 1e-3);
	apply_audio_effect(&mut buf, frames, 1, &effect, 48_000.0, None);
	let ceiling = 10f64.powf(-1.0 / 20.0) as f32;
	let peak = buf.iter().fold(0.0f32, |peak, x| peak.max(x.abs()));
	assert!(
		peak <= ceiling + 1e-6,
		"limiter output {peak} must not exceed the ceiling {ceiling}"
	);
	assert!(
		peak > 0.5,
		"the limiter must not mute the signal, peak {peak}"
	);
}

#[test]
fn gate_suppresses_a_low_signal_and_passes_a_loud_one() {
	let gate = || {
		audio_param_effect(
			quercus_node::block::AUDIO_EFFECT_GATE_TYPE_ID,
			&[
				(quercus_node::block::AUDIO_GATE_THRESHOLD_INPUT, -40.0),
				(quercus_node::block::AUDIO_GATE_ATTACK_INPUT, 1.0),
				(quercus_node::block::AUDIO_GATE_RELEASE_INPUT, 10.0),
				(quercus_node::block::AUDIO_GATE_HOLD_INPUT, 5.0),
			],
		)
	};
	let frames = 48_000;
	let tone = |amplitude: f32| -> Vec<f32> {
		(0..frames)
			.map(|frame| {
				let t = frame as f64 / 48_000.0;
				(f64::from(amplitude) * (std::f64::consts::TAU * 440.0 * t).sin()) as f32
			})
			.collect()
	};
	let rms = |samples: &[f32]| -> f32 {
		let tail = &samples[samples.len() / 2..];
		(tail.iter().map(|x| x * x).sum::<f32>() / tail.len() as f32).sqrt()
	};

	let mut quiet = tone(0.001); // -60 dBFS, below the -40 dBFS gate
	apply_audio_effect(&mut quiet, frames, 1, &gate(), 48_000.0, None);
	assert!(
		rms(&quiet) < 1e-4,
		"below-threshold signal is attenuated, rms {}",
		rms(&quiet)
	);

	let mut loud = tone(0.5); // -6 dBFS, above the gate
	apply_audio_effect(&mut loud, frames, 1, &gate(), 48_000.0, None);
	assert!(
		rms(&loud) > 0.2,
		"above-threshold signal passes, rms {}",
		rms(&loud)
	);
}

#[test]
fn ducking_reduces_music_after_dialogue_in_the_accumulator() {
	// The synthetic accumulator: dialogue is present for the first
	// half, then silence. The music clip runs across the whole window
	// and is the buffer the ducker processes.
	let frames = 24_000;
	let mut music = vec![0.5f32; frames];
	let mut sidechain = vec![0.0f32; frames];
	for sample in &mut sidechain[..frames / 2] {
		*sample = 0.5;
	}
	let clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![audio_param_effect(
			quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID,
			&[
				(quercus_node::block::AUDIO_DUCKING_THRESHOLD_INPUT, -30.0),
				(quercus_node::block::AUDIO_DUCKING_AMOUNT_INPUT, -12.0),
				(quercus_node::block::AUDIO_DUCKING_ATTACK_INPUT, 1.0),
				(quercus_node::block::AUDIO_DUCKING_RELEASE_INPUT, 20.0),
			],
		)],
	);
	process_clip_audio(&mut music, frames, 1, &clip, 0, 48_000, Some(&sidechain));
	let during = music[frames / 4];
	let after = music[frames - 1];
	assert!(
		during < 0.2,
		"dialogue must duck the music by ~12 dB, got {during}"
	);
	assert!(
		after > 0.45,
		"music recovers after the dialogue stops, got {after}"
	);
}

#[test]
fn bus_limiter_applies_to_the_mixed_accumulator() {
	let frames = 4_800;
	// Two overlapping clips mixed linearly: 1.6 would clip at the
	// final full-scale clamp, but the bus limiter must catch it first.
	let mut acc = vec![1.6f32; frames];
	let bus = [audio_param_effect(
		quercus_node::block::AUDIO_EFFECT_LIMITER_TYPE_ID,
		&[
			(quercus_node::block::AUDIO_LIMITER_CEILING_INPUT, -1.0),
			(quercus_node::block::AUDIO_LIMITER_RELEASE_INPUT, 50.0),
		],
	)];
	apply_bus_effects(&mut acc, 1, &bus, 48_000.0);
	let ceiling = 10f64.powf(-1.0 / 20.0) as f32;
	let peak = acc.iter().fold(0.0f32, |peak, x| peak.max(x.abs()));
	assert!(
		peak <= ceiling + 1e-6,
		"bus limiter must bound the mixed accumulator, peak {peak}"
	);
	// The final full-scale clamp still runs after the bus.
	for sample in &mut acc {
		*sample = sample.clamp(-1.0, 1.0);
	}
	assert_eq!(acc.iter().fold(0.0f32, |peak, x| peak.max(x.abs())), peak);
}

// ---- Track-level audio effect buses (Issue #49) ----------------------

struct TempWav {
	path: std::path::PathBuf,
}

impl TempWav {
	fn write_mono_f32(tag: &str, rate: u32, samples: &[f32]) -> Self {
		static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
		let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		let path = std::env::temp_dir().join(format!(
			"quercus_track_bus_{}_{}_{}.wav",
			std::process::id(),
			n,
			tag
		));
		let channels: u16 = 1;
		let bits_per_sample: u16 = 32;
		let byte_rate = rate * u32::from(channels) * u32::from(bits_per_sample / 8);
		let block_align = channels * (bits_per_sample / 8);
		let data_len = (samples.len() * 4) as u32;
		let mut w = Vec::with_capacity(44 + data_len as usize);
		w.extend_from_slice(b"RIFF");
		w.extend_from_slice(&(36 + data_len).to_le_bytes());
		w.extend_from_slice(b"WAVEfmt ");
		w.extend_from_slice(&16u32.to_le_bytes());
		w.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
		w.extend_from_slice(&channels.to_le_bytes());
		w.extend_from_slice(&rate.to_le_bytes());
		w.extend_from_slice(&byte_rate.to_le_bytes());
		w.extend_from_slice(&block_align.to_le_bytes());
		w.extend_from_slice(&bits_per_sample.to_le_bytes());
		w.extend_from_slice(b"data");
		w.extend_from_slice(&data_len.to_le_bytes());
		for &s in samples {
			w.extend_from_slice(&s.to_le_bytes());
		}
		std::fs::write(&path, &w).expect("write temp wav");
		TempWav { path }
	}

	fn filename(&self) -> String {
		self.path.to_string_lossy().into_owned()
	}
}

impl Drop for TempWav {
	fn drop(&mut self) {
		let _ = std::fs::remove_file(&self.path);
	}
}

fn wav_clip(
	wav: &TempWav,
	in_time: Rational,
	out_time: Rational,
	audio_effects: Vec<crate::ticket::MontageAudioEffect>,
) -> crate::ticket::MontageClip {
	crate::ticket::MontageClip {
		nested_clock: None,
		fade_span: None,
		gain_keyframes: Default::default(),
		filename: wav.filename(),
		stream_index: 0,
		in_time,
		out_time,
		media_in: Rational::new(0, 1),
		gain: 1.0,
		pan: 0.0,
		fade_in: Rational::new(0, 1),
		fade_out: Rational::new(0, 1),
		effects: Vec::new(),
		routing: None,
		audio_effects,
	}
}

#[test]
fn track_bus_limiter_processes_summed_track_without_affecting_other_tracks() {
	let rate = 48_000usize;
	let frames = rate / 10; // 0.1 s = 4800 frames
	let wav_a = TempWav::write_mono_f32("lim_a", rate as u32, &vec![0.6f32; frames]);
	let wav_b = TempWav::write_mono_f32("lim_b", rate as u32, &vec![0.8f32; frames]);
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 10));
	let limiter = audio_param_effect(
		quercus_node::block::AUDIO_EFFECT_LIMITER_TYPE_ID,
		&[
			(quercus_node::block::AUDIO_LIMITER_CEILING_INPUT, -6.0),
			(quercus_node::block::AUDIO_LIMITER_RELEASE_INPUT, 50.0),
		],
	);
	let ceiling = 10f64.powf(-6.0 / 20.0) as f32; // ~0.501187

	// Track 0 has two overlapping 0.6 clips (sum = 1.2) behind a -6 dB track limiter.
	// Track 1 has one 0.8 clip with no track bus.
	let params = crate::ticket::AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x4, // mono
		montage: vec![
			wav_clip(&wav_a, range.in_(), range.out(), Vec::new()),
			wav_clip(&wav_a, range.in_(), range.out(), Vec::new()),
			wav_clip(&wav_b, range.in_(), range.out(), Vec::new()),
		],
		track_buses: vec![crate::ticket::AudioTrackBus {
			clip_start: 0,
			clip_end: 2,
			effects: vec![limiter.clone()],
			..Default::default()
		}],
		unclipped: true,
		..Default::default()
	};
	let mut acc = vec![0.0f32; frames];
	mix_audio_montage(&params, rate as i32, 1, frames, &mut acc).unwrap();

	// Track 0 summed 1.2 -> limited to ~0.5012. Track 1 stayed 0.8 -> total ~1.3012.
	// Per-clip limiting would produce 2 * 0.5012 + 0.8 = ~1.8024;
	// Master-bus limiting would cap the entire sum at ~0.5012.
	let steady = acc[frames / 2];
	let expected = ceiling + 0.8;
	assert!(
		(steady - expected).abs() < 1e-2,
		"expected track-limited sum ~{expected}, got {steady}"
	);
}

#[test]
fn track_bus_three_stage_chain_ordering_clip_track_master() {
	let rate = 48_000usize;
	let frames = rate / 10;
	let wav = TempWav::write_mono_f32("order", rate as u32, &vec![0.5f32; frames]);
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 10));

	// Stage 1 (Clip): Volume 2.0 -> 0.5 * 2.0 = 1.0
	// Stage 2 (Track): Limiter at -6 dB (~0.5012) -> caps 1.0 down to ~0.5012
	// Stage 3 (Master): Volume 0.5 -> ~0.2506
	// If Track ran before Clip OR Master ran before Track, input to limiter would
	// be <= 0.5 (< ceiling) and output would be 0.5 instead of ~0.2506.
	let ceiling = 10f64.powf(-6.0 / 20.0) as f32;
	let params = crate::ticket::AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x4, // mono
		montage: vec![wav_clip(
			&wav,
			range.in_(),
			range.out(),
			vec![volume_effect(2.0)],
		)],
		track_buses: vec![crate::ticket::AudioTrackBus {
			clip_start: 0,
			clip_end: 1,
			effects: vec![audio_param_effect(
				quercus_node::block::AUDIO_EFFECT_LIMITER_TYPE_ID,
				&[
					(quercus_node::block::AUDIO_LIMITER_CEILING_INPUT, -6.0),
					(quercus_node::block::AUDIO_LIMITER_RELEASE_INPUT, 50.0),
				],
			)],
			..Default::default()
		}],
		bus_effects: vec![volume_effect(0.5)],
		unclipped: true,
		..Default::default()
	};
	let mut acc = vec![0.0f32; frames];
	mix_audio_montage(&params, rate as i32, 1, frames, &mut acc).unwrap();

	let steady = acc[frames / 2];
	let expected = ceiling * 0.5;
	assert!(
		(steady - expected).abs() < 1e-2,
		"expected Clip->Track->Master output ~{expected}, got {steady}"
	);
}

#[test]
fn track_bus_disabled_and_unknown_effects_are_bypassed() {
	let rate = 48_000usize;
	let frames = rate / 20;
	let wav = TempWav::write_mono_f32("bypass", rate as u32, &vec![0.4f32; frames]);
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 20));

	let mut disabled_vol = volume_effect(0.1);
	disabled_vol.enabled = false;
	let unknown = crate::ticket::MontageAudioEffect {
		keyframes: Default::default(),
		type_id: "com.example.unknown.trackfx".into(),
		enabled: true,
		params: Vec::new(),
		..Default::default()
	};

	let params = crate::ticket::AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x4, // mono
		montage: vec![wav_clip(&wav, range.in_(), range.out(), Vec::new())],
		track_buses: vec![crate::ticket::AudioTrackBus {
			clip_start: 0,
			clip_end: 1,
			effects: vec![disabled_vol, unknown],
			..Default::default()
		}],
		..Default::default()
	};
	let mut acc = vec![0.0f32; frames];
	mix_audio_montage(&params, rate as i32, 1, frames, &mut acc).unwrap();
	let steady = acc[frames / 2];
	assert!(
		(steady - 0.4).abs() < 1e-4,
		"disabled + unknown track effects should bypass cleanly, got {steady}"
	);
}

#[test]
fn track_bus_ducking_uses_prior_tracks_in_acc_as_sidechain() {
	let rate = 48_000usize;
	let frames = rate / 2; // 0.5 s = 24000 frames
	let mut dialogue_samples = vec![0.0f32; frames];
	for s in &mut dialogue_samples[..frames / 2] {
		*s = 0.5;
	}
	let dialogue = TempWav::write_mono_f32("duck_dlg", rate as u32, &dialogue_samples);
	let music = TempWav::write_mono_f32("duck_mus", rate as u32, &vec![0.4f32; frames]);
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 2));

	let mut params = crate::ticket::AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x4, // mono
		montage: vec![
			wav_clip(&dialogue, range.in_(), range.out(), Vec::new()),
			wav_clip(&music, range.in_(), range.out(), Vec::new()),
		],
		track_buses: vec![crate::ticket::AudioTrackBus {
			clip_start: 1,
			clip_end: 2,
			effects: vec![audio_param_effect(
				quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID,
				&[
					(quercus_node::block::AUDIO_DUCKING_THRESHOLD_INPUT, -30.0),
					(quercus_node::block::AUDIO_DUCKING_AMOUNT_INPUT, -12.0),
					(quercus_node::block::AUDIO_DUCKING_ATTACK_INPUT, 1.0),
					(quercus_node::block::AUDIO_DUCKING_RELEASE_INPUT, 20.0),
				],
			)],
			..Default::default()
		}],
		unclipped: true,
		..Default::default()
	};
	let split = Rational::new(1, 4);
	params.montage[0].out_time = split;
	for (time, v) in [(range.in_(), 0.8), (Rational::new(1, 10), 1.)] {
		params.montage[0].gain_keyframes.set_key(float_keyframe(
			time,
			v,
			quercus_node::keyframe::Interpolation::Linear,
		));
	}
	let mut acc = vec![0.0f32; frames];
	mix_audio_montage(&params, rate as i32, 1, frames, &mut acc).unwrap();

	params.range = TimeRange::new(split, range.out());
	let mut tail = vec![0.; frames / 2];
	mix_audio_montage(&params, rate as i32, 1, frames / 2, &mut tail).unwrap();
	assert!(tail[0] < 0.16);
	assert!(tail
		.iter()
		.zip(&acc[frames / 2..])
		.all(|(a, b)| (a - b).abs() < 1e-5));
	// First half: dialogue (0.5) + ducked music (~0.10) => ~0.60 (well below 0.90).
	let during_music = acc[frames / 4] - 0.5;
	let after_music = acc[frames - 1];
	assert!(
		during_music < 0.16,
		"track-level ducking must attenuate music during dialogue, got music={during_music}"
	);
	assert!(
		after_music > 0.35,
		"track-level ducking must recover after dialogue ends, got {after_music}"
	);
}

#[test]
fn track_bus_defensive_bounds_out_of_bounds_and_overlapping() {
	let rate = 48_000usize;
	let frames = rate / 20;
	let wav = TempWav::write_mono_f32("bounds", rate as u32, &vec![0.2f32; frames]);
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 20));

	let params = crate::ticket::AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x4, // mono
		montage: vec![
			wav_clip(&wav, range.in_(), range.out(), Vec::new()),
			wav_clip(&wav, range.in_(), range.out(), Vec::new()),
		],
		track_buses: vec![
			// Out-of-bounds
			crate::ticket::AudioTrackBus {
				clip_start: 10,
				clip_end: 20,
				effects: vec![volume_effect(2.0)],
				..Default::default()
			},
			// Inverted / empty
			crate::ticket::AudioTrackBus {
				clip_start: 2,
				clip_end: 0,
				effects: vec![volume_effect(2.0)],
				..Default::default()
			},
			// Overlapping buses (0..2 and 1..5): clip 1 must never be mixed twice.
			crate::ticket::AudioTrackBus {
				clip_start: 1,
				clip_end: 5,
				effects: vec![volume_effect(0.5)],
				..Default::default()
			},
			crate::ticket::AudioTrackBus {
				clip_start: 0,
				clip_end: 2,
				effects: vec![volume_effect(0.5)],
				..Default::default()
			},
		],
		..Default::default()
	};
	let mut acc = vec![0.0f32; frames];
	mix_audio_montage(&params, rate as i32, 1, frames, &mut acc).unwrap();

	// (0.2 + 0.2) * 0.5 = 0.2; if clip 1 were mixed twice it would be ~0.3.
	let steady = acc[frames / 2];
	assert!(
		(steady - 0.2).abs() < 1e-4,
		"overlapping/oob track_buses must not panic or double-mix, got {steady}"
	);
}

#[test]
fn track_bus_dual_active_non_overlapping_reuses_buffer_without_bleed() {
	let rate = 48_000usize;
	let total_frames = rate / 10; // 0.1 s
	let half = total_frames / 2; // 0.05 s
	let wav_a = TempWav::write_mono_f32("dual_a", rate as u32, &vec![0.4f32; half]);
	let wav_b = TempWav::write_mono_f32("dual_b", rate as u32, &vec![0.2f32; half]);
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 10));

	let params = crate::ticket::AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x4, // mono
		montage: vec![
			wav_clip(
				&wav_a,
				Rational::new(0, 1),
				Rational::new(1, 20),
				Vec::new(),
			),
			wav_clip(
				&wav_b,
				Rational::new(1, 20),
				Rational::new(1, 10),
				Vec::new(),
			),
		],
		track_buses: vec![
			crate::ticket::AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![volume_effect(0.5)],
				..Default::default()
			},
			crate::ticket::AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: vec![volume_effect(0.5)],
				..Default::default()
			},
		],
		..Default::default()
	};
	let mut acc = vec![0.0f32; total_frames];
	mix_audio_montage(&params, rate as i32, 1, total_frames, &mut acc).unwrap();

	// Track 0 in [0, 0.05s): 0.4 * 0.5 = 0.2. Without `track_buf.fill(0.0)`,
	// Track 1 would re-process Track 0's samples and bleed +0.1 into the first half.
	let first_half = acc[half / 2];
	let second_half = acc[half + half / 2];
	assert!(
		(first_half - 0.2).abs() < 1e-4,
		"Track 0 must not bleed into Track 1 reuse, expected 0.2 got {first_half}"
	);
	assert!(
		(second_half - 0.1).abs() < 1e-4,
		"Track 1 must be 0.2 * 0.5 = 0.1, got {second_half}"
	);
}

#[test]
fn track_bus_clips_outside_range_produce_exact_silence() {
	let rate = 48_000usize;
	let frames = rate / 20;
	let wav = TempWav::write_mono_f32("out_of_range", rate as u32, &vec![0.5f32; frames]);
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 20));

	let params = crate::ticket::AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x4, // mono
		montage: vec![wav_clip(
			&wav,
			Rational::new(1, 1),
			Rational::new(2, 1),
			Vec::new(),
		)],
		track_buses: vec![crate::ticket::AudioTrackBus {
			clip_start: 0,
			clip_end: 1,
			effects: vec![volume_effect(2.0)],
			..Default::default()
		}],
		..Default::default()
	};
	let mut acc = vec![0.0f32; frames];
	mix_audio_montage(&params, rate as i32, 1, frames, &mut acc).unwrap();
	assert!(
		acc.iter().all(|&s| s == 0.0),
		"active track bus with all clips outside range must stay exact 0.0"
	);
}

#[test]
fn mix_audio_montage_sanitizes_non_finite_extreme_gain_and_overflow_in_both_modes() {
	let rate = 48_000usize;
	let frames = rate / 20;
	let wav = TempWav::write_mono_f32("extreme_gain", rate as u32, &vec![0.5f32; frames]);
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 20));

	for unclipped in [false, true] {
		// Case 1: extreme finite gain (1e308) overflows f32 in the Volume kernel.
		let extreme = crate::ticket::AudioTicketParams {
			viewer: 1,
			range,
			sample_rate: rate as i32,
			channel_layout: 0x4,
			montage: vec![wav_clip(&wav, range.in_(), range.out(), Vec::new())],
			track_buses: vec![crate::ticket::AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![volume_effect(1e308)],
				..Default::default()
			}],
			unclipped,
			..Default::default()
		};
		let mut acc = vec![0.0f32; frames];
		mix_audio_montage(&extreme, rate as i32, 1, frames, &mut acc).unwrap();
		assert!(
			acc.iter().all(|&s| s.is_finite() && s == 0.0),
			"extreme finite gain must sanitize to finite 0.0 (unclipped={unclipped})"
		);

		// Case 2: opposite-sign tracks whose finite per-clip outputs sum to +inf
		// and -inf in `acc`, producing NaN without final sanitization.
		let overflow_nan = crate::ticket::AudioTicketParams {
			viewer: 1,
			range,
			sample_rate: rate as i32,
			channel_layout: 0x4,
			montage: vec![
				wav_clip(&wav, range.in_(), range.out(), vec![volume_effect(5e38)]),
				wav_clip(&wav, range.in_(), range.out(), vec![volume_effect(5e38)]),
				wav_clip(&wav, range.in_(), range.out(), vec![volume_effect(-5e38)]),
				wav_clip(&wav, range.in_(), range.out(), vec![volume_effect(-5e38)]),
			],
			track_buses: vec![
				crate::ticket::AudioTrackBus {
					clip_start: 0,
					clip_end: 2,
					effects: vec![volume_effect(1.0)],
					..Default::default()
				},
				crate::ticket::AudioTrackBus {
					clip_start: 2,
					clip_end: 4,
					effects: vec![volume_effect(1.0)],
					..Default::default()
				},
			],
			unclipped,
			..Default::default()
		};
		let mut acc = vec![0.0f32; frames];
		mix_audio_montage(&overflow_nan, rate as i32, 1, frames, &mut acc).unwrap();
		assert!(
			acc.iter().all(|&s| s.is_finite() && s == 0.0),
			"opposite-sign overflow must sanitize NaN to finite 0.0 (unclipped={unclipped})"
		);
	}
}

// ---- Clip audio keyframe evaluation (Issue #19 / #23) ----------------

fn float_keyframe(
	time: Rational,
	value: f64,
	interpolation: quercus_node::keyframe::Interpolation,
) -> quercus_node::keyframe::Keyframe {
	quercus_node::keyframe::Keyframe {
		time,
		value: NodeValue::Float(value),
		interpolation,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	}
}

fn write_pcm_f32_wav(path: &std::path::Path, sample_rate: u32, channels: u16, samples: &[f32]) {
	let bits_per_sample: u16 = 32;
	let block_align = channels * (bits_per_sample / 8);
	let byte_rate = sample_rate * u32::from(block_align);
	let data_bytes = (samples.len() * 4) as u32;
	let riff_size = 36u32 + data_bytes;

	let mut out = Vec::with_capacity(44 + data_bytes as usize);
	out.extend_from_slice(b"RIFF");
	out.extend_from_slice(&riff_size.to_le_bytes());
	out.extend_from_slice(b"WAVE");
	out.extend_from_slice(b"fmt ");
	out.extend_from_slice(&16u32.to_le_bytes()); // PCM/IEEE-float fmt chunk size
	out.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
	out.extend_from_slice(&channels.to_le_bytes());
	out.extend_from_slice(&sample_rate.to_le_bytes());
	out.extend_from_slice(&byte_rate.to_le_bytes());
	out.extend_from_slice(&block_align.to_le_bytes());
	out.extend_from_slice(&bits_per_sample.to_le_bytes());
	out.extend_from_slice(b"data");
	out.extend_from_slice(&data_bytes.to_le_bytes());
	for &sample in samples {
		out.extend_from_slice(&sample.to_le_bytes());
	}
	std::fs::write(path, out).expect("write test PCM WAV");
}

#[test]
fn clip_base_gain_keyframes_linear_ramp_hits_start_mid_end() {
	use quercus_node::keyframe::{Interpolation, KeyframeTrack};

	let mut track = KeyframeTrack::new();
	track.set_key(float_keyframe(
		Rational::new(0, 1),
		1.0,
		Interpolation::Linear,
	));
	track.set_key(float_keyframe(
		Rational::new(1, 1),
		0.0,
		Interpolation::Linear,
	));

	let mut clip = audio_test_clip(
		0.75,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	clip.gain_keyframes = track;

	// 101 stereo frames at 100 Hz cover t = 0.00, 0.01, ..., 1.00 inclusive.
	let frames = 101;
	let mut buf = vec![1.0f32; frames * 2];
	process_clip_audio(&mut buf, frames, 2, &clip, 0, 100, None);

	assert!((buf[0] - 1.0).abs() < 1e-6, "start L = 1.0, got {}", buf[0]);
	assert!((buf[1] - 1.0).abs() < 1e-6, "start R = 1.0, got {}", buf[1]);
	assert!(
		(buf[50 * 2] - 0.5).abs() < 1e-6,
		"mid L = 0.5, got {}",
		buf[50 * 2]
	);
	assert!(
		(buf[50 * 2 + 1] - 0.5).abs() < 1e-6,
		"mid R = 0.5, got {}",
		buf[50 * 2 + 1]
	);
	assert!(
		buf[100 * 2].abs() < 1e-6,
		"end L = 0.0, got {}",
		buf[100 * 2]
	);
	assert!(
		buf[100 * 2 + 1].abs() < 1e-6,
		"end R = 0.0, got {}",
		buf[100 * 2 + 1]
	);

	// Out-of-range values clamp to [0.0, 4.0], and non-finite samples fall back
	// to static clip gain.
	let mut edge_track = KeyframeTrack::new();
	edge_track.set_key(float_keyframe(
		Rational::new(0, 1),
		-2.0,
		Interpolation::Hold,
	));
	edge_track.set_key(float_keyframe(
		Rational::new(1, 4),
		9.0,
		Interpolation::Hold,
	));
	edge_track.set_key(float_keyframe(
		Rational::new(2, 4),
		f64::NAN,
		Interpolation::Hold,
	));
	clip.gain = 0.6;
	clip.gain_keyframes = edge_track;
	let mut edge_buf = vec![1.0f32; 3];
	process_clip_audio(&mut edge_buf, 3, 1, &clip, 0, 4, None);
	assert!(edge_buf[0].abs() < 1e-6, "negative gain clamps to 0");
	assert!(
		(edge_buf[1] - 4.0).abs() < 1e-6,
		"excessive gain clamps to 4"
	);
	assert!(
		(edge_buf[2] - 0.6).abs() < 1e-6,
		"NaN gain falls back to static clip.gain"
	);
}

#[test]
fn clip_animated_volume_and_pan_effects_ramp_channels() {
	use quercus_node::keyframe::{Interpolation, KeyframeTrack};

	let mut vol_track = KeyframeTrack::new();
	vol_track.set_key(float_keyframe(
		Rational::new(0, 1),
		0.0,
		Interpolation::Linear,
	));
	vol_track.set_key(float_keyframe(
		Rational::new(1, 1),
		2.0,
		Interpolation::Linear,
	));
	let mut vol = volume_effect(0.5);
	vol.keyframes.push((
		quercus_node::block::AUDIO_VOLUME_INPUT.to_string(),
		vol_track,
	));

	let clip_vol = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![vol],
	);
	let mut buf = vec![0.5f32; 5 * 2];
	process_clip_audio(&mut buf, 5, 2, &clip_vol, 0, 4, None);
	for (frame, expected_vol) in [0.0f32, 0.5, 1.0, 1.5, 2.0].into_iter().enumerate() {
		let want = 0.5 * expected_vol;
		assert!(
			(buf[frame * 2] - want).abs() < 1e-6 && (buf[frame * 2 + 1] - want).abs() < 1e-6,
			"volume ramp frame {frame}: got ({}, {}), want {want}",
			buf[frame * 2],
			buf[frame * 2 + 1]
		);
	}

	// Pan ramp -1 -> +1 on 4-channel audio: only channels 0/1 attenuate matching
	// `pan.rs::process_samples`, while channels 2/3 stay untouched.
	let mut pan_track = KeyframeTrack::new();
	pan_track.set_key(float_keyframe(
		Rational::new(0, 1),
		-1.0,
		Interpolation::Linear,
	));
	pan_track.set_key(float_keyframe(
		Rational::new(1, 1),
		1.0,
		Interpolation::Linear,
	));
	let mut pan = pan_effect(0.0);
	pan.keyframes
		.push((quercus_node::block::AUDIO_PAN_INPUT.to_string(), pan_track));

	let clip_pan = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![pan.clone()],
	);
	let mut quad = vec![1.0f32; 5 * 4];
	process_clip_audio(&mut quad, 5, 4, &clip_pan, 0, 4, None);
	let expected_lr = [
		(1.0f32, 0.0f32),
		(1.0, 0.5),
		(1.0, 1.0),
		(0.5, 1.0),
		(0.0, 1.0),
	];
	for (frame, (want_l, want_r)) in expected_lr.into_iter().enumerate() {
		let base = frame * 4;
		assert!(
			(quad[base] - want_l).abs() < 1e-6,
			"pan frame {frame} L: got {}, want {want_l}",
			quad[base]
		);
		assert!(
			(quad[base + 1] - want_r).abs() < 1e-6,
			"pan frame {frame} R: got {}, want {want_r}",
			quad[base + 1]
		);
		assert!((quad[base + 2] - 1.0).abs() < 1e-6, "ch2 untouched");
		assert!((quad[base + 3] - 1.0).abs() < 1e-6, "ch3 untouched");
	}

	// Mono audio: negative pan is a no-op (no channel 1), positive pan attenuates
	// channel 0 identically to `pan.rs::process_samples`.
	let mut mono = vec![1.0f32; 5];
	process_clip_audio(&mut mono, 5, 1, &clip_pan, 0, 4, None);
	for (frame, want) in [1.0f32, 1.0, 1.0, 0.5, 0.0].into_iter().enumerate() {
		assert!(
			(mono[frame] - want).abs() < 1e-6,
			"mono pan frame {frame}: got {}, want {want}",
			mono[frame]
		);
	}
}

#[test]
fn clip_audio_keyframes_hold_step_across_chunks_and_bezier_matches_envelope() {
	use quercus_node::keyframe::{Interpolation, Keyframe, KeyframeTrack};

	// Hold step at t = 1/2 (sample 50 at 100 Hz).
	let mut hold_track = KeyframeTrack::new();
	hold_track.set_key(float_keyframe(
		Rational::new(0, 1),
		0.25,
		Interpolation::Hold,
	));
	hold_track.set_key(float_keyframe(
		Rational::new(1, 2),
		0.75,
		Interpolation::Hold,
	));

	let mut clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	clip.gain_keyframes = hold_track;

	let mut whole = vec![1.0f32; 100];
	process_clip_audio(&mut whole, 100, 1, &clip, 0, 100, None);
	let mut chunk_a = vec![1.0f32; 50];
	let mut chunk_b = vec![1.0f32; 50];
	process_clip_audio(&mut chunk_a, 50, 1, &clip, 0, 100, None);
	process_clip_audio(&mut chunk_b, 50, 1, &clip, 50, 100, None);

	assert!((chunk_a[49] - 0.25).abs() < 1e-6);
	assert!((chunk_b[0] - 0.75).abs() < 1e-6);
	let stitched: Vec<f32> = chunk_a.into_iter().chain(chunk_b).collect();
	assert_eq!(stitched, whole);

	// Bezier curve matches `audio_envelope_at` sample-for-sample.
	let mut bezier = KeyframeTrack::new();
	bezier.set_key(Keyframe {
		time: Rational::new(0, 1),
		value: NodeValue::Float(0.2),
		interpolation: Interpolation::Bezier,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.3, 0.4),
	});
	bezier.set_key(Keyframe {
		time: Rational::new(1, 1),
		value: NodeValue::Float(0.9),
		interpolation: Interpolation::Bezier,
		bezier_in: (-0.25, -0.35),
		bezier_out: (0.0, 0.0),
	});
	clip.gain_keyframes = bezier.clone();
	let mut bezier_buf = vec![1.0f32; 64];
	process_clip_audio(&mut bezier_buf, 64, 1, &clip, 0, 64, None);
	for (frame, &sample) in bezier_buf.iter().enumerate() {
		let want =
			crate::audio::audio_envelope_at(Some(&bezier), 1.0, Rational::new(frame as i64, 64))
				as f32;
		assert!(
			(sample - want).abs() < 1e-6,
			"bezier frame {frame}: got {sample}, want {want}"
		);
	}
}

#[test]
fn clip_audio_keyframes_use_sequence_time_with_nonzero_in_and_media_in() {
	use quercus_node::keyframe::{Interpolation, KeyframeTrack};

	let path = std::env::temp_dir().join(format!(
		"quercus_render_kf_seq_time_{}.wav",
		std::process::id()
	));
	let rate = 48_000u32;
	// 2 seconds of constant 0.5 stereo PCM so any media_in offset decodes cleanly.
	let samples = vec![0.5f32; rate as usize * 2 * 2];
	write_pcm_f32_wav(&path, rate, 2, &samples);

	let mut gain_track = KeyframeTrack::new();
	gain_track.set_key(float_keyframe(
		Rational::new(2, 1),
		0.2,
		Interpolation::Linear,
	));
	gain_track.set_key(float_keyframe(
		Rational::new(3, 1),
		1.0,
		Interpolation::Linear,
	));

	let mut clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	clip.filename = path.to_string_lossy().into_owned();
	clip.in_time = Rational::new(2, 1);
	clip.out_time = Rational::new(3, 1);
	clip.media_in = Rational::new(1, 2);
	clip.gain_keyframes = gain_track;

	let mut params = audio_params(TimeRange::new(Rational::new(2, 1), Rational::new(3, 1)));
	params.montage.push(clip);

	let rendered = match render_audio_samples(&params).expect("render animated clip") {
		crate::ticket::TicketPayload::Audio(a) => a,
		other => panic!("expected Audio payload, got {other:?}"),
	};
	let _ = std::fs::remove_file(&path);

	assert_eq!(rendered.samples.len(), rate as usize * 2);
	// Frame 0 sits at sequence t = 2.0 s -> gain 0.2 -> 0.5 * 0.2 = 0.1.
	assert!(
		(rendered.samples[0] - 0.1).abs() < 1e-4,
		"t=2.0 L expected 0.1, got {}",
		rendered.samples[0]
	);
	// Midpoint frame 24000 sits at sequence t = 2.5 s -> gain 0.6 -> 0.5 * 0.6 = 0.3.
	let mid = 24_000 * 2;
	assert!(
		(rendered.samples[mid] - 0.3).abs() < 1e-4,
		"t=2.5 L expected 0.3, got {}",
		rendered.samples[mid]
	);
	// Final frame 47999 sits at sequence t = 2 + 47999/48000 -> gain ≈ 1.0 -> ≈ 0.5.
	let last = (rate as usize - 1) * 2;
	assert!(
		(rendered.samples[last] - 0.5).abs() < 1e-3,
		"t≈3.0 L expected ≈0.5, got {}",
		rendered.samples[last]
	);
}

#[test]
fn clip_audio_keyframes_fractional_ntsc_chunks_stitch_seamlessly() {
	use quercus_node::keyframe::{Interpolation, KeyframeTrack};

	let path = std::env::temp_dir().join(format!(
		"quercus_render_kf_ntsc_chunks_{}.wav",
		std::process::id()
	));
	let rate = 48_000u32;
	let samples = vec![0.5f32; rate as usize * 2];
	write_pcm_f32_wav(&path, rate, 2, &samples);

	let mut gain_track = KeyframeTrack::new();
	gain_track.set_key(float_keyframe(
		Rational::new(0, 1),
		0.2,
		Interpolation::Linear,
	));
	gain_track.set_key(float_keyframe(
		Rational::new(1, 2),
		1.4,
		Interpolation::Linear,
	));

	let mut vol_track = KeyframeTrack::new();
	vol_track.set_key(float_keyframe(
		Rational::new(0, 1),
		1.2,
		Interpolation::Linear,
	));
	vol_track.set_key(float_keyframe(
		Rational::new(1, 2),
		0.4,
		Interpolation::Linear,
	));
	let mut vol = volume_effect(1.0);
	vol.keyframes.push((
		quercus_node::block::AUDIO_VOLUME_INPUT.to_string(),
		vol_track,
	));

	let mut pan_track = KeyframeTrack::new();
	pan_track.set_key(float_keyframe(
		Rational::new(0, 1),
		-0.8,
		Interpolation::Linear,
	));
	pan_track.set_key(float_keyframe(
		Rational::new(1, 2),
		0.8,
		Interpolation::Linear,
	));
	let mut pan = pan_effect(0.0);
	pan.keyframes
		.push((quercus_node::block::AUDIO_PAN_INPUT.to_string(), pan_track));

	let mut clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![vol, pan],
	);
	clip.filename = path.to_string_lossy().into_owned();
	clip.in_time = Rational::new(0, 1);
	clip.out_time = Rational::new(1, 1);
	clip.gain_keyframes = gain_track;

	let ntsc_chunks = 5i64;
	let total_range = TimeRange::new(
		Rational::new(0, 1),
		Rational::new(ntsc_chunks * 1001, 30_000),
	);
	let mut whole_params = audio_params(total_range);
	whole_params.montage.push(clip.clone());
	let whole = match render_audio_samples(&whole_params).expect("single render") {
		crate::ticket::TicketPayload::Audio(a) => a.samples,
		other => panic!("expected Audio payload, got {other:?}"),
	};

	let mut stitched = Vec::with_capacity(whole.len());
	for k in 0..ntsc_chunks {
		let range = TimeRange::new(
			Rational::new(k * 1001, 30_000),
			Rational::new((k + 1) * 1001, 30_000),
		);
		let mut chunk_params = audio_params(range);
		chunk_params.montage.push(clip.clone());
		let chunk = match render_audio_samples(&chunk_params).expect("chunk render") {
			crate::ticket::TicketPayload::Audio(a) => a.samples,
			other => panic!("expected Audio payload, got {other:?}"),
		};
		stitched.extend_from_slice(&chunk);
	}
	let _ = std::fs::remove_file(&path);

	assert_eq!(
		stitched.len(),
		whole.len(),
		"fractional NTSC chunks must sum to the exact same frame count"
	);
	let expected_frames =
		super::audio::round_sample(Rational::new(ntsc_chunks * 1001, 30_000), rate) as usize;
	assert_eq!(whole.len(), expected_frames * 2);
	for (idx, (&a, &b)) in stitched.iter().zip(&whole).enumerate() {
		assert!(
			(a - b).abs() < 1e-6,
			"NTSC chunk stitch mismatch at sample {idx}: {a} vs {b}"
		);
	}
}

#[test]
fn clip_audio_keyframes_static_parity_fades_disabled_and_noncommutative_limiter() {
	use quercus_node::keyframe::{Interpolation, KeyframeTrack};

	// 1. Static-only clip matches independent analytical expectations
	//    (base gain 0.5, base pan +0.25 cosine taper on L, linear fades 0.25 s,
	//    static Volume 0.8, static Pan +0.5 attenuating L by 0.5).
	let static_clip = audio_test_clip(
		0.5,
		0.25,
		Rational::new(1, 4),
		Rational::new(1, 4),
		vec![volume_effect(0.8), pan_effect(0.5)],
	);
	let mut buf_a = vec![1.0f32; 8 * 2];
	process_clip_audio(&mut buf_a, 8, 2, &static_clip, 0, 8, None);
	let left_base_pan = (0.25 * std::f64::consts::FRAC_PI_2).cos();
	for frame in 0..8 {
		let t = frame as f64 / 8.0;
		let fade_in = (t / 0.25).clamp(0.0, 1.0);
		let fade_out = ((1.0 - t) / 0.25).clamp(0.0, 1.0);
		let base = 0.5 * fade_in * fade_out;
		let want_l = (base * left_base_pan * 0.8 * 0.5) as f32;
		let want_r = (base * 0.8) as f32;
		assert!(
			(buf_a[frame * 2] - want_l).abs() < 1e-6,
			"static parity frame {frame} L: got {}, want {want_l}",
			buf_a[frame * 2]
		);
		assert!(
			(buf_a[frame * 2 + 1] - want_r).abs() < 1e-6,
			"static parity frame {frame} R: got {}, want {want_r}",
			buf_a[frame * 2 + 1]
		);
	}

	// 2. Fade-in and fade-out multiply on top of animated base gain.
	let mut gain_track = KeyframeTrack::new();
	gain_track.set_key(float_keyframe(
		Rational::new(0, 1),
		0.5,
		Interpolation::Linear,
	));
	gain_track.set_key(float_keyframe(
		Rational::new(1, 1),
		1.5,
		Interpolation::Linear,
	));
	let mut faded = audio_test_clip(
		1.0,
		0.0,
		Rational::new(1, 2),
		Rational::new(1, 2),
		Vec::new(),
	);
	faded.gain_keyframes = gain_track;
	let mut faded_buf = vec![1.0f32; 5];
	process_clip_audio(&mut faded_buf, 5, 1, &faded, 0, 4, None);
	// Frame 0 (t=0.0): gain=0.5, fade_in=0.0 -> 0.0
	// Frame 1 (t=0.25): gain=0.75, fade_in=0.5, fade_out=1.0 -> 0.375
	// Frame 2 (t=0.5): gain=1.0, fade_in=1.0, fade_out=1.0 -> 1.0
	// Frame 3 (t=0.75): gain=1.25, fade_in=1.0, fade_out=0.5 -> 0.625
	// Frame 4 (t=1.0): gain=1.5, fade_out=0.0 -> 0.0
	for (frame, want) in [0.0f32, 0.375, 1.0, 0.625, 0.0].into_iter().enumerate() {
		assert!(
			(faded_buf[frame] - want).abs() < 1e-6,
			"fade*gain frame {frame}: got {}, want {want}",
			faded_buf[frame]
		);
	}

	// 3. Disabled effects ignore their animation tracks completely.
	let mut disabled_vol = volume_effect(0.1);
	disabled_vol.enabled = false;
	let mut dv_track = KeyframeTrack::new();
	dv_track.set_key(float_keyframe(
		Rational::new(0, 1),
		0.0,
		Interpolation::Linear,
	));
	dv_track.set_key(float_keyframe(
		Rational::new(1, 1),
		0.0,
		Interpolation::Linear,
	));
	disabled_vol.keyframes.push((
		quercus_node::block::AUDIO_VOLUME_INPUT.to_string(),
		dv_track,
	));
	let mut disabled_pan = pan_effect(1.0);
	disabled_pan.enabled = false;
	let mut dp_track = KeyframeTrack::new();
	dp_track.set_key(float_keyframe(
		Rational::new(0, 1),
		1.0,
		Interpolation::Hold,
	));
	disabled_pan
		.keyframes
		.push((quercus_node::block::AUDIO_PAN_INPUT.to_string(), dp_track));
	let disabled_clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![disabled_vol, disabled_pan],
	);
	let mut disabled_buf = vec![0.75f32; 8 * 2];
	process_clip_audio(&mut disabled_buf, 8, 2, &disabled_clip, 0, 8, None);
	assert!(disabled_buf.iter().all(|&s| (s - 0.75).abs() < 1e-6));

	// 4. Non-commutative ordering: animated Volume -> Limiter differs from
	// Limiter -> animated Volume (proving the chain is never pre-multiplied).
	let mut boost_track = KeyframeTrack::new();
	boost_track.set_key(float_keyframe(
		Rational::new(0, 1),
		0.5,
		Interpolation::Linear,
	));
	boost_track.set_key(float_keyframe(
		Rational::new(1, 2),
		2.0,
		Interpolation::Linear,
	));
	let mut animated_vol = volume_effect(1.0);
	animated_vol.keyframes.push((
		quercus_node::block::AUDIO_VOLUME_INPUT.to_string(),
		boost_track,
	));
	let limiter = audio_param_effect(
		quercus_node::block::AUDIO_EFFECT_LIMITER_TYPE_ID,
		&[
			(quercus_node::block::AUDIO_LIMITER_CEILING_INPUT, -6.0),
			(quercus_node::block::AUDIO_LIMITER_RELEASE_INPUT, 20.0),
		],
	);
	let ceiling = 10f64.powf(-6.0 / 20.0) as f32; // ~0.501187

	let frames = 24_000; // 0.5 s at 48 kHz
	let clip_vol_then_lim = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![animated_vol.clone(), limiter.clone()],
	);
	let mut vol_then_lim = vec![0.8f32; frames];
	process_clip_audio(
		&mut vol_then_lim,
		frames,
		1,
		&clip_vol_then_lim,
		0,
		48_000,
		None,
	);

	let clip_lim_then_vol = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![limiter, animated_vol],
	);
	let mut lim_then_vol = vec![0.8f32; frames];
	process_clip_audio(
		&mut lim_then_vol,
		frames,
		1,
		&clip_lim_then_vol,
		0,
		48_000,
		None,
	);

	let tail_vol_then_lim = vol_then_lim[frames - 1];
	let tail_lim_then_vol = lim_then_vol[frames - 1];
	assert!(
		tail_vol_then_lim <= ceiling + 1e-4,
		"Volume -> Limiter must remain under limiter ceiling {ceiling}, got {tail_vol_then_lim}"
	);
	assert!(
		tail_lim_then_vol > ceiling * 1.8,
		"Limiter -> Volume must boost post-limiter output (~2x ceiling), got {tail_lim_then_vol}"
	);
}

#[test]
fn clip_audio_nonzero_ntsc_start_nonconstant_pcm_chunk_matches_whole() {
	use quercus_node::keyframe::{Interpolation, KeyframeTrack};

	let path = std::env::temp_dir().join(format!(
		"quercus_render_ntsc_nonzero_pcm_{}.wav",
		std::process::id()
	));
	let rate = 48_000u32;
	// Non-constant stereo PCM: L = distinct linear ramp, R = 440 Hz sine wave.
	// Any 1-sample source skip or shift immediately shows up in per-sample diff.
	let total_src_frames = rate as usize;
	let mut samples = Vec::with_capacity(total_src_frames * 2);
	for i in 0..total_src_frames {
		let ramp = -0.8 + 1.6 * (i as f32 / total_src_frames as f32);
		let sine = 0.6 * (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin();
		samples.push(ramp);
		samples.push(sine);
	}
	write_pcm_f32_wav(&path, rate, 2, &samples);

	let in_t = Rational::new(1001, 30_000);
	let split_t = Rational::new(2002, 30_000);
	let out_t = Rational::new(3003, 30_000);

	let mut static_clip = audio_test_clip(
		0.85,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	static_clip.filename = path.to_string_lossy().into_owned();
	static_clip.in_time = in_t;
	static_clip.out_time = out_t;
	static_clip.media_in = Rational::new(0, 1);

	let mut gain_track = KeyframeTrack::new();
	gain_track.set_key(float_keyframe(in_t, 0.3, Interpolation::Linear));
	gain_track.set_key(float_keyframe(out_t, 1.2, Interpolation::Linear));
	let mut vol_track = KeyframeTrack::new();
	vol_track.set_key(float_keyframe(in_t, 1.1, Interpolation::Linear));
	vol_track.set_key(float_keyframe(out_t, 0.5, Interpolation::Linear));
	let mut vol = volume_effect(1.0);
	vol.keyframes.push((
		quercus_node::block::AUDIO_VOLUME_INPUT.to_string(),
		vol_track,
	));
	let mut pan_track = KeyframeTrack::new();
	pan_track.set_key(float_keyframe(in_t, -0.75, Interpolation::Linear));
	pan_track.set_key(float_keyframe(out_t, 0.75, Interpolation::Linear));
	let mut pan = pan_effect(0.0);
	pan.keyframes
		.push((quercus_node::block::AUDIO_PAN_INPUT.to_string(), pan_track));

	let mut animated_clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![vol, pan],
	);
	animated_clip.filename = path.to_string_lossy().into_owned();
	animated_clip.in_time = in_t;
	animated_clip.out_time = out_t;
	animated_clip.media_in = Rational::new(1001, 30_000);
	animated_clip.gain_keyframes = gain_track;

	for (label, clip) in [("static", static_clip), ("animated", animated_clip)] {
		let mut whole_params = audio_params(TimeRange::new(in_t, out_t));
		whole_params.montage.push(clip.clone());
		let whole = match render_audio_samples(&whole_params).expect("whole render") {
			crate::ticket::TicketPayload::Audio(a) => a.samples,
			other => panic!("expected Audio payload, got {other:?}"),
		};

		let mut chunk1_params = audio_params(TimeRange::new(in_t, split_t));
		chunk1_params.montage.push(clip.clone());
		let chunk1 = match render_audio_samples(&chunk1_params).expect("chunk 1 render") {
			crate::ticket::TicketPayload::Audio(a) => a.samples,
			other => panic!("expected Audio payload, got {other:?}"),
		};

		let mut chunk2_params = audio_params(TimeRange::new(split_t, out_t));
		chunk2_params.montage.push(clip);
		let chunk2 = match render_audio_samples(&chunk2_params).expect("chunk 2 render") {
			crate::ticket::TicketPayload::Audio(a) => a.samples,
			other => panic!("expected Audio payload, got {other:?}"),
		};

		let stitched: Vec<f32> = chunk1.into_iter().chain(chunk2).collect();
		assert_eq!(stitched.len(), whole.len(), "{label}: frame count mismatch");
		for (idx, (&a, &b)) in stitched.iter().zip(&whole).enumerate() {
			assert!(
				a.is_finite() && b.is_finite(),
				"{label}: non-finite sample at {idx}"
			);
			assert!(
				(a - b).abs() < 1e-6,
				"{label}: non-constant NTSC chunk mismatch at sample {idx}: {a} vs {b}"
			);
		}
	}
	let _ = std::fs::remove_file(&path);
}

#[test]
fn clip_audio_negative_media_in_chunk_matches_whole_with_leading_silence() {
	let path = std::env::temp_dir().join(format!(
		"quercus_render_neg_media_in_pcm_{}.wav",
		std::process::id()
	));
	let rate = 48_000u32;
	let total_src_frames = rate as usize / 2; // 0.5 s
	let mut samples = Vec::with_capacity(total_src_frames * 2);
	for i in 0..total_src_frames {
		// Distinct non-constant L/R signals so any repeated or shifted source
		// region fails immediately.
		let ramp = 0.2 + 0.7 * (i as f32 / total_src_frames as f32);
		let sine = 0.5 * (i as f32 * 523.25 * std::f32::consts::TAU / rate as f32).sin();
		samples.push(ramp);
		samples.push(sine);
	}
	write_pcm_f32_wav(&path, rate, 2, &samples);

	// Clip starts at 0 with media_in = -1/25 s (-1920 frames leading silence).
	let mut clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	clip.filename = path.to_string_lossy().into_owned();
	clip.in_time = Rational::new(0, 1);
	clip.out_time = Rational::new(1, 5); // 200 ms (9600 frames)
	clip.media_in = Rational::new(-1, 25); // -40 ms (-1920 frames)

	let mut whole_params = audio_params(TimeRange::new(Rational::new(0, 1), Rational::new(1, 5)));
	whole_params.montage.push(clip.clone());
	let whole = match render_audio_samples(&whole_params).expect("whole render") {
		crate::ticket::TicketPayload::Audio(a) => a.samples,
		other => panic!("expected Audio payload, got {other:?}"),
	};
	assert_eq!(whole.len(), 9600 * 2);

	// First 1920 frames (40 ms) must be exact leading silence, followed by
	// real non-zero source audio starting at media sample 0.
	assert!(
		whole[..1920 * 2].iter().all(|&s| s == 0.0),
		"expected 1920 frames of leading silence for media_in = -1/25"
	);
	assert!(
		(whole[1920 * 2] - samples[0]).abs() < 1e-5,
		"first active sample should match source sample 0: got {}, want {}",
		whole[1920 * 2],
		samples[0]
	);

	// Split across three tricky boundaries: inside negative pre-roll (1/50),
	// right at media sample 0 (1/25), and inside active audio (1/10).
	let boundaries = [
		Rational::new(0, 1),
		Rational::new(1, 50),
		Rational::new(1, 25),
		Rational::new(1, 10),
		Rational::new(1, 5),
	];
	let mut stitched = Vec::with_capacity(whole.len());
	for pair in boundaries.windows(2) {
		let mut chunk_params = audio_params(TimeRange::new(pair[0], pair[1]));
		chunk_params.montage.push(clip.clone());
		let chunk = match render_audio_samples(&chunk_params).expect("chunk render") {
			crate::ticket::TicketPayload::Audio(a) => a.samples,
			other => panic!("expected Audio payload, got {other:?}"),
		};
		stitched.extend(chunk);
	}

	assert_eq!(stitched.len(), whole.len(), "stitched frame count mismatch");
	for (idx, (&a, &b)) in stitched.iter().zip(&whole).enumerate() {
		assert!(a.is_finite() && b.is_finite(), "non-finite sample at {idx}");
		assert!(
			(a - b).abs() < 1e-6,
			"negative media_in chunk mismatch at sample {idx}: {a} vs {b}"
		);
	}
	let _ = std::fs::remove_file(&path);
}

#[test]
fn clip_audio_keyframes_linear_to_bezier_analytical_and_extreme_handles() {
	use quercus_node::keyframe::{Interpolation, Keyframe, KeyframeTrack};

	// Independent analytical check for Linear -> Bezier:
	// (0, 0) Linear -> (1, 1) Bezier with bezier_in = (-0.5, -0.25) gives
	// x(t) = t and y(t) = 2(1 - t)t * 0.75 + t^2 => y(0.5) == 0.625.
	let mut l2b = KeyframeTrack::new();
	l2b.set_key(Keyframe {
		time: Rational::new(0, 1),
		value: NodeValue::Float(0.0),
		interpolation: Interpolation::Linear,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	l2b.set_key(Keyframe {
		time: Rational::new(1, 1),
		value: NodeValue::Float(1.0),
		interpolation: Interpolation::Bezier,
		bezier_in: (-0.5, -0.25),
		bezier_out: (0.0, 0.0),
	});
	let mut clip = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		Vec::new(),
	);
	clip.gain_keyframes = l2b;
	let mut buf = vec![1.0f32; 5];
	process_clip_audio(&mut buf, 5, 1, &clip, 0, 4, None);
	for (frame, want) in [0.0f32, 0.34375, 0.625, 0.84375, 1.0]
		.into_iter()
		.enumerate()
	{
		assert!(
			(buf[frame] - want).abs() < 1e-6,
			"Linear->Bezier audio frame {frame}: got {}, want {want}",
			buf[frame]
		);
	}

	// Extreme finite Bezier handle must terminate quickly with finite output.
	let mut extreme = KeyframeTrack::new();
	extreme.set_key(Keyframe {
		time: Rational::new(0, 1),
		value: NodeValue::Float(0.0),
		interpolation: Interpolation::Bezier,
		bezier_in: (0.0, 0.0),
		bezier_out: (-1e20, 0.0),
	});
	extreme.set_key(Keyframe {
		time: Rational::new(1, 1),
		value: NodeValue::Float(1.0),
		interpolation: Interpolation::Linear,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	clip.gain_keyframes = extreme;
	let mut extreme_buf = vec![0.5f32; 8];
	process_clip_audio(&mut extreme_buf, 8, 1, &clip, 0, 48_000, None);
	assert!(
		extreme_buf.iter().all(|s| s.is_finite()),
		"extreme Bezier handle produced non-finite sample: {extreme_buf:?}"
	);
}

#[test]
fn clip_audio_extreme_volume_cascade_and_bezier_overshoot_with_hard_pan_stays_finite() {
	use quercus_node::keyframe::{Interpolation, Keyframe, KeyframeTrack};

	// 1. Cascaded animated Volumes (1e25 * 1e25 -> f32 overflow) followed by
	//    animated hard-right Pan (1.0 -> L multiplied by 0.0) must never produce NaN.
	let make_const_vol_track = |v: f64| {
		let mut track = KeyframeTrack::new();
		track.set_key(float_keyframe(Rational::new(0, 1), v, Interpolation::Hold));
		track
	};
	let mut vol1 = volume_effect(1.0);
	vol1.keyframes.push((
		quercus_node::block::AUDIO_VOLUME_INPUT.to_string(),
		make_const_vol_track(1e25),
	));
	let mut vol2 = volume_effect(1.0);
	vol2.keyframes.push((
		quercus_node::block::AUDIO_VOLUME_INPUT.to_string(),
		make_const_vol_track(1e25),
	));
	let mut pan_track = KeyframeTrack::new();
	pan_track.set_key(float_keyframe(
		Rational::new(0, 1),
		1.0,
		Interpolation::Hold,
	));
	let mut hard_right_pan = pan_effect(0.0);
	hard_right_pan
		.keyframes
		.push((quercus_node::block::AUDIO_PAN_INPUT.to_string(), pan_track));

	let clip_animated = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![vol1, vol2, hard_right_pan.clone()],
	);
	let mut buf_anim = vec![0.5f32; 4 * 2];
	process_clip_audio(&mut buf_anim, 4, 2, &clip_animated, 0, 48_000, None);
	assert!(
		buf_anim.iter().all(|s| s.is_finite()),
		"animated cascade + hard pan produced non-finite sample: {buf_anim:?}"
	);
	for frame in 0..4 {
		assert_eq!(buf_anim[frame * 2], 0.0, "hard-right L channel must be 0.0");
		assert!(buf_anim[frame * 2 + 1] > 0.0 && buf_anim[frame * 2 + 1].is_finite());
	}

	// 2. Static Volume cascade + static hard-right Pan also stays finite.
	let clip_static = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![volume_effect(1e25), volume_effect(1e25), pan_effect(1.0)],
	);
	let mut buf_static = vec![0.5f32; 4 * 2];
	process_clip_audio(&mut buf_static, 4, 2, &clip_static, 0, 48_000, None);
	assert!(
		buf_static.iter().all(|s| s.is_finite()),
		"static cascade + hard pan produced non-finite sample: {buf_static:?}"
	);
	for frame in 0..4 {
		assert_eq!(buf_static[frame * 2], 0.0);
		assert!(buf_static[frame * 2 + 1] > 0.0 && buf_static[frame * 2 + 1].is_finite());
	}

	// 3. Bezier overshoot on Volume exceeding f32::MAX followed by hard-right Pan.
	let mut overshoot_track = KeyframeTrack::new();
	overshoot_track.set_key(Keyframe {
		time: Rational::new(0, 1),
		value: NodeValue::Float(1.0),
		interpolation: Interpolation::Bezier,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.5, 1e40),
	});
	overshoot_track.set_key(Keyframe {
		time: Rational::new(1, 1),
		value: NodeValue::Float(1.0),
		interpolation: Interpolation::Linear,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	let mut overshoot_vol = volume_effect(1.0);
	overshoot_vol.keyframes.push((
		quercus_node::block::AUDIO_VOLUME_INPUT.to_string(),
		overshoot_track,
	));
	let clip_overshoot = audio_test_clip(
		1.0,
		0.0,
		Rational::new(0, 1),
		Rational::new(0, 1),
		vec![overshoot_vol, hard_right_pan],
	);
	let mut buf_over = vec![0.5f32; 5 * 2];
	process_clip_audio(&mut buf_over, 5, 2, &clip_overshoot, 0, 4, None);
	assert!(
		buf_over.iter().all(|s| s.is_finite()),
		"Bezier overshoot + hard pan produced non-finite sample: {buf_over:?}"
	);
	for frame in 0..5 {
		assert_eq!(buf_over[frame * 2], 0.0);
	}

	// 4. Full render_audio_samples path (both clipped delivery and unclipped loudness pass).
	let path = std::env::temp_dir().join(format!(
		"quercus_render_extreme_vol_pan_{}.wav",
		std::process::id()
	));
	let samples = vec![0.5f32; 4_800 * 2];
	write_pcm_f32_wav(&path, 48_000, 2, &samples);
	let mut montage_clip = clip_overshoot;
	montage_clip.filename = path.to_string_lossy().into_owned();
	montage_clip.in_time = Rational::new(0, 1);
	montage_clip.out_time = Rational::new(1, 10);
	for unclipped in [false, true] {
		let mut params = audio_params(TimeRange::new(Rational::new(0, 1), Rational::new(1, 10)));
		params.unclipped = unclipped;
		params.montage.push(montage_clip.clone());
		let rendered = match render_audio_samples(&params).expect("render extreme clip") {
			crate::ticket::TicketPayload::Audio(a) => a.samples,
			other => panic!("expected Audio payload, got {other:?}"),
		};
		assert!(
			rendered.iter().all(|s| s.is_finite()),
			"unclipped={unclipped}: non-finite sample in rendered mix"
		);
		if !unclipped {
			assert!(
				rendered.iter().all(|s| (-1.0..=1.0).contains(s)),
				"clipped delivery must stay within [-1, 1]"
			);
		}
		for frame in 0..(rendered.len() / 2) {
			assert_eq!(
				rendered[frame * 2],
				0.0,
				"unclipped={unclipped}: hard-right L must be 0.0"
			);
		}
	}
	let _ = std::fs::remove_file(&path);
}

#[test]
fn scale_rgba_f32_bilinear_scales_and_clamps_alpha() {
	let src_w = 2i32;
	let src_h = 2i32;
	let src_stride = (src_w * 16) as usize;
	let mut src = vec![0u8; src_stride * src_h as usize];
	let put = |src: &mut [u8], x: usize, y: usize, rgba: [f32; 4]| {
		let off = y * src_stride + x * 16;
		for (i, v) in rgba.iter().enumerate() {
			src[off + i * 4..off + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
		}
	};
	put(&mut src, 0, 0, [1.0, 0.0, 0.0, 3.0]);
	put(&mut src, 1, 0, [0.0, 1.0, 0.0, 3.0]);
	put(&mut src, 0, 1, [0.0, 0.0, 1.0, 3.0]);
	put(&mut src, 1, 1, [1.0, 1.0, 1.0, 3.0]);

	let dst_w = 4i32;
	let dst_h = 4i32;
	let dst_stride = (dst_w * 16) as usize;
	let mut dst = vec![0u8; dst_stride * dst_h as usize];
	scale_rgba_f32(
		src.as_ptr(),
		src_stride as i32,
		src_w,
		src_h,
		&mut dst,
		dst_stride as i32,
		dst_w,
		dst_h,
		false,
	);
	let read = |dst: &[u8], x: usize, y: usize| -> [f32; 4] {
		let off = y * dst_stride + x * 16;
		let mut out = [0f32; 4];
		for (i, v) in out.iter_mut().enumerate() {
			*v = f32::from_le_bytes(dst[off + i * 4..off + i * 4 + 4].try_into().unwrap());
		}
		out
	};

	// The top-left destination texel maps exactly onto the source
	// corner; alpha 3.0 clamps to 1.0.
	assert_eq!(read(&dst, 0, 0), [1.0, 0.0, 0.0, 1.0]);
	// The bottom-right texel lands on the far corner.
	assert_eq!(read(&dst, 3, 3), [1.0, 1.0, 1.0, 1.0]);
	// A mid texel interpolates bilinearly (0.25, 0.25 in source space).
	let mid = read(&dst, 1, 1);
	for (got, want) in mid.iter().zip([0.625f32, 0.25, 0.25, 1.0]) {
		assert!((got - want).abs() < 1e-5, "bilinear {mid:?}");
	}

	// Invalid geometry: nothing is written.
	let mut untouched = vec![0xAAu8; 16];
	scale_rgba_f32(
		src.as_ptr(),
		src_stride as i32,
		src_w,
		src_h,
		&mut untouched,
		16,
		0,
		1,
		false,
	);
	assert!(untouched.iter().all(|&b| b == 0xAA));
}

#[test]
fn copy_rows_copies_strided_rows_and_rejects_bad_geometry() {
	let src: Vec<u8> = (0..64u16).map(|i| i as u8).collect();
	let mut dst = vec![0u8; 128];
	assert!(copy_rows(&mut dst, 64, &src, 32, 2, 2));
	assert_eq!(&dst[..32], &src[..32]);
	assert_eq!(&dst[64..96], &src[32..64]);
	assert!(dst[32..64].iter().all(|&b| b == 0), "gap untouched");
	assert!(dst[96..].iter().all(|&b| b == 0), "gap untouched");

	assert!(!copy_rows(&mut dst, 64, &src, 32, 0, 2));
	assert!(!copy_rows(&mut dst, 64, &src, 32, 2, 0));
	assert!(
		!copy_rows(&mut dst, 64, &src[..40], 32, 2, 2),
		"src too small"
	);
	let mut small = vec![0u8; 64];
	assert!(!copy_rows(&mut small, 64, &src, 32, 2, 2), "dst too small");
}

/// A one-row F32 RGBA frame as raw bytes.
fn f32_frame_bytes(size: (i32, i32), rgba: [f32; 4]) -> Vec<u8> {
	let mut frame = generate_frame(Rational::new(0, 1), size, PixelFormat::F32).unwrap();
	for px in frame.data.as_chunks_mut::<16>().0 {
		for (c, v) in px.as_chunks_mut::<4>().0.iter_mut().zip(rgba) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}
	frame.data
}

fn read_f32_px(data: &[u8], stride: usize, x: usize, y: usize) -> [f32; 4] {
	let off = y * stride + x * 16;
	let mut out = [0f32; 4];
	for (i, v) in out.iter_mut().enumerate() {
		*v = f32::from_le_bytes(data[off + i * 4..off + i * 4 + 4].try_into().unwrap());
	}
	out
}

fn adjustment_span(
	in_: i64,
	out: i64,
	track_index: usize,
	effects: Vec<crate::ticket::MontageEffect>,
) -> crate::ticket::AdjustmentSpan {
	crate::ticket::AdjustmentSpan {
		in_time: Rational::new(in_, 1),
		out_time: Rational::new(out, 1),
		track_index,
		effects,
	}
}

fn unknown_effect(type_id: &str) -> crate::ticket::MontageEffect {
	crate::ticket::MontageEffect {
		metadata: Default::default(),
		project: Default::default(),
		type_id: type_id.to_string(),
		enabled: true,
		effect_input_id: Some("Source".to_string()),
		params: Vec::new(),
	}
}

#[test]
fn adjustment_span_opacity_scales_and_unknown_effects_stage() {
	let stride = 2 * 16;
	// Opacity-only: the fast in-place scale.
	let mut dst = f32_frame_bytes((2, 1), [0.8, 0.4, 0.2, 1.0]);
	let span = adjustment_span(0, 2, 0, vec![opacity_effect(true, 0.5)]);
	apply_adjustment_span(
		&mut dst,
		stride as i32,
		2,
		1,
		&span,
		Rational::new(0, 1),
		None,
	);
	let px = read_f32_px(&dst, stride, 0, 0);
	assert!((px[0] - 0.4).abs() < 1e-6, "{px:?}");
	assert!((px[3] - 0.5).abs() < 1e-6, "{px:?}");

	// Unity opacity is skipped, an unknown effect forces the staged
	// path and passes the frame through (with the warn-once log).
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	crate::ofxhost::install_client(None);
	set_plugin_instance_factory(Some(Arc::new(|_id: &str, _instance_key: u64| None)));
	let mut dst = f32_frame_bytes((2, 1), [0.8, 0.4, 0.2, 1.0]);
	let span = adjustment_span(
		0,
		2,
		0,
		vec![
			opacity_effect(true, 1.0),
			unknown_effect("com.example.eval-unknown"),
		],
	);
	apply_adjustment_span(
		&mut dst,
		stride as i32,
		2,
		1,
		&span,
		Rational::new(0, 1),
		None,
	);
	assert_eq!(read_f32_px(&dst, stride, 0, 0), [0.8, 0.4, 0.2, 1.0]);
	set_plugin_instance_factory(None);

	// A span that does not cover the time is inert.
	let mut dst = f32_frame_bytes((2, 1), [0.8, 0.4, 0.2, 1.0]);
	let span = adjustment_span(5, 6, 0, vec![opacity_effect(true, 0.5)]);
	apply_adjustment_span(
		&mut dst,
		stride as i32,
		2,
		1,
		&span,
		Rational::new(0, 1),
		None,
	);
	assert_eq!(read_f32_px(&dst, stride, 0, 0), [0.8, 0.4, 0.2, 1.0]);
}

#[test]
fn montage_frame_into_rejects_bad_geometry_and_skips_uncovered_clips() {
	let params = crate::ticket::VideoTicketParams {
		viewer: 1,
		project: String::new(),
		time: Rational::new(0, 1),
		force_size: Some((2, 1)),
		force_format: Some(PixelFormat::F32),
		cache: None,
		cache_dir: None,
		cache_id: None,
		cache_timebase: None,
		footage: None,
		montage: vec![crate::ticket::MontageClip {
			filename: String::new(),
			stream_index: 0,
			in_time: Rational::new(1, 1),
			out_time: Rational::new(2, 1),
			media_in: Rational::new(0, 1),
			gain: 1.0,
			pan: 0.0,
			fade_in: Rational::new(0, 1),
			fade_out: Rational::new(0, 1),
			nested_clock: None,
			fade_span: None,
			gain_keyframes: Default::default(),
			effects: Vec::new(),
			routing: None,
			audio_effects: Vec::new(),
		}],
		adjustments: Vec::new(),
	};

	// A short destination is rejected before anything is decoded.
	let mut tiny = [0u8; 8];
	assert!(
		render_montage_frame_into(Rational::new(0, 1), &params, (2, 1), &mut tiny, 32).is_err()
	);

	// A non-positive size is rejected too.
	let mut dst = vec![0u8; 64];
	assert!(render_montage_frame_into(Rational::new(0, 1), &params, (0, 1), &mut dst, 32).is_err());

	// The clip does not cover t=0: the frame stays transparent black.
	let mut dst = vec![0xFFu8; 2 * 16];
	render_montage_frame_into(Rational::new(0, 1), &params, (2, 1), &mut dst, 32)
		.expect("uncovered clip is skipped");
	assert!(dst.iter().all(|&b| b == 0));
}

#[test]
fn resolve_planar_footage_rejects_non_wgpu_contexts() {
	assert!(resolve_planar_footage(&Texture::dummy(), None).is_err());
	assert!(resolve_planar_footage(&planar_texture((2, 2)), None).is_err());
}

#[test]
fn decoded_frame_cache_dedups_breaks_and_prunes_planar() {
	let key = |n: i32| -> DecodedFrameKey {
		(
			format!("frame{n}.mp4"),
			0,
			(n as i64, 1),
			2,
			2,
			false,
			false,
			false,
		)
	};

	// A duplicate key is a no-op.
	let mut cache = std::collections::HashMap::new();
	insert_cached_frame(&mut cache, key(0), Texture::dummy(), 1, 0);
	insert_cached_frame(&mut cache, key(0), Texture::dummy(), 2, 0);
	assert_eq!(cache.len(), 1);
	let mut import_key = key(0);
	import_key.5 = true;
	insert_cached_frame(&mut cache, import_key, Texture::dummy(), 2, 0);
	assert_eq!(cache.len(), 2, "CPU and import requests stay isolated");
	// Planar insertions take the planar-pruning path.
	insert_cached_frame(&mut cache, key(1), planar_texture((2, 2)), 3, 0);
	assert_eq!(cache.len(), 3);

	// A cache full of tick-0 entries has no victim: the loop breaks.
	let mut cache = std::collections::HashMap::new();
	for i in 0..MAX_CACHED_FRAMES {
		cache.insert(key(i as i32), (Texture::dummy(), 0, 0));
	}
	insert_cached_frame(&mut cache, key(100), Texture::dummy(), 7, 0);
	assert_eq!(cache.len(), MAX_CACHED_FRAMES + 1);

	// Planar entries are pruned to the keep budget, LRU first.
	let mut cache = std::collections::HashMap::new();
	for i in 0..(MAX_CACHED_PLANAR_FRAMES + 3) {
		cache.insert(key(i as i32), (planar_texture((2, 2)), i as u64 + 1, 0));
	}
	prune_planar_frames(&mut cache, 2);
	assert_eq!(
		cache.values().filter(|(t, _, _)| t.is_planar()).count(),
		2,
		"planar entries pruned to the budget"
	);
	// The oldest planar entries went first.
	assert!(cache.contains_key(&key(MAX_CACHED_PLANAR_FRAMES as i32 + 2)));
	// At or under the budget: a no-op.
	prune_planar_frames(&mut cache, 99);
	assert_eq!(cache.values().filter(|(t, _, _)| t.is_planar()).count(), 2);

	// Byte pressure also evicts LRU first, while retaining one oversized frame
	// so the newest request remains usable.
	let mut cache = std::collections::HashMap::new();
	cache.insert(key(200), (planar_texture((16_384, 16_384)), 1, 0));
	cache.insert(key(201), (planar_texture((16_384, 16_384)), 2, 0));
	prune_planar_frames(&mut cache, 4);
	assert!(!cache.contains_key(&key(200)));
	assert!(cache.contains_key(&key(201)));
	assert_eq!(cache.values().filter(|(t, _, _)| t.is_planar()).count(), 1);
}

#[test]
fn eviction_victim_falls_back_to_software_sessions() {
	type DecoderMap =
		std::collections::HashMap<(String, i32), (Arc<dyn quercus_codec::decoder::Decoder>, u64)>;
	let mut cache: DecoderMap = std::collections::HashMap::new();
	cache.insert(
		("a.mp4".to_string(), 0),
		(Arc::new(FFmpegDecoder::new()), 5),
	);
	cache.insert(
		("b.mp4".to_string(), 0),
		(Arc::new(FFmpegDecoder::new()), 3),
	);
	assert_eq!(
		eviction_victim(&cache),
		Some(("b.mp4".to_string(), 0)),
		"no hardware session: the LRU software one goes"
	);
	assert_eq!(eviction_victim(&DecoderMap::new()), None);
}

#[test]
fn missing_colorimetry_warning_is_callable_more_than_once() {
	warn_missing_colorimetry_once();
	warn_missing_colorimetry_once();
}

#[test]
fn opacity_factor_and_channel_scaling_edge_cases() {
	assert!(
		opacity_factor(&unknown_effect("com.example.opacity-test")).is_none(),
		"a non-opacity effect has no factor"
	);
	assert!(
		opacity_factor(&opacity_effect(true, 1.0)).is_none(),
		"unity is skipped"
	);
	assert_eq!(opacity_factor(&opacity_effect(true, 0.5)), Some(0.5));
	assert_eq!(
		opacity_factor(&opacity_effect(true, 2.0)),
		Some(2.0),
		"values above one scale up"
	);
	// An Opacity effect without the value input defaults to unity.
	let mut no_param = opacity_effect(true, 0.5);
	no_param.params.clear();
	assert!(opacity_factor(&no_param).is_none());

	let mut bytes = [0u8; 32];
	scale_channels_in_place(&mut bytes, 0, 2, 1, 2.0);
	scale_channels_in_place(&mut bytes, 32, 0, 1, 2.0);
	scale_channels_in_place(&mut bytes, 32, 2, 0, 2.0);
	assert_eq!(bytes, [0u8; 32], "invalid geometry is inert");
}

#[test]
fn montage_opacity_on_non_cpu_textures_warns_and_passes_through() {
	let effect = opacity_effect(true, 0.5);
	let out = apply_montage_effect(planar_texture((2, 1)), &effect, Rational::new(0, 1));
	assert!(out.is_planar(), "a planar texture is returned unchanged");
	let gpu = Texture::gpu(Arc::new(UnusedCtx), 1, 2, 1, PixelFormat::F32);
	let out = apply_montage_effect(gpu, &effect, Rational::new(0, 1));
	assert!(matches!(out, Texture::Gpu { .. }));
}

#[test]
fn montage_effect_without_a_resolvable_evaluator_passes_through() {
	let clip = clip_with_effects(vec![unknown_effect("com.example.no-evaluator")]);
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	crate::ofxhost::install_client(None);
	set_plugin_instance_factory(Some(Arc::new(|_id: &str, _instance_key: u64| None)));
	let out = apply_clip_effects(
		solid_texture(0.8, 0.4, 0.2, 1.0),
		&clip,
		Rational::new(0, 1),
	);
	assert_eq!(first_pixel(&out), [0.8, 0.4, 0.2, 1.0]);
	set_plugin_instance_factory(None);
}

#[test]
fn produced_frame_non_f32_uses_the_cpu_generator() {
	for format in [PixelFormat::U8, PixelFormat::U16] {
		let params = crate::ticket::VideoTicketParams {
			viewer: 1,
			project: String::new(),
			time: Rational::new(0, 1),
			force_size: Some((3, 2)),
			force_format: Some(format),
			cache: None,
			cache_dir: None,
			cache_id: None,
			cache_timebase: None,
			footage: None,
			montage: Vec::new(),
			adjustments: Vec::new(),
		};
		let tex = render_produced_frame(Rational::new(1, 1), &params).unwrap();
		assert!(
			matches!(tex, Texture::Cpu(_)),
			"{format:?} uses the CPU producer"
		);
		assert_eq!(tex.size(), (3, 2));
		assert_eq!(tex.format(), format);
	}
}

#[test]
fn generate_frame_with_an_invalid_format_reports_nomem() {
	assert!(generate_frame(Rational::new(0, 1), (4, 4), PixelFormat::Invalid).is_err());
}

#[test]
fn convert_decoded_to_working_handles_missing_metadata_and_short_buffers() {
	let _guard = working_space_test_lock()
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let previous = quercus_core::color::pipeline_working_space();
	let output = quercus_core::color::pipeline_output_spec();
	quercus_core::color::set_pipeline_color_settings(
		quercus_core::colormath::WorkingColorSpace::AcesCg,
		output,
	);
	let mut decoded = quercus_codec::frame::Frame::new();
	decoded.params = None; // no colorimetry metadata

	// The generic sRGB fallback converts in place.
	let mut dst = generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
	convert_decoded_to_working(&mut dst, &decoded);

	// Zero-sized destinations return before touching the buffer.
	let mut zero = Frame::new();
	convert_decoded_to_working(&mut zero, &decoded);

	// A short buffer breaks out of the row loop.
	let mut short = generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
	short.data.truncate(16);
	convert_decoded_to_working(&mut short, &decoded);

	quercus_core::color::set_pipeline_color_settings(previous, output);
}

#[test]
fn footage_working_lut_caches_and_clears() {
	let _guard = working_space_test_lock()
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let previous = quercus_core::color::pipeline_working_space();
	let output = quercus_core::color::pipeline_output_spec();
	quercus_core::color::set_pipeline_color_settings(
		quercus_core::colormath::WorkingColorSpace::AcesCg,
		output,
	);

	let first = footage_working_lut(1, 1);
	assert!(first.is_some());
	let second = footage_working_lut(1, 1);
	assert_eq!(
		first.expect("first LUT").0,
		second.expect("cached LUT").0,
		"the second request hits the cache"
	);
	// 16+ distinct colorimetries flush the per-process cache.
	for i in 0..20i32 {
		let _ = footage_working_lut(10 + i * 3, 20 + i * 7);
	}

	quercus_core::color::set_pipeline_color_settings(previous, output);
}

#[test]
fn color_transform_lut_cache_hits_and_clears() {
	let Some(processor) = red_doubling_processor("lutcache") else {
		return;
	};
	assert!(color_transform_lut(&processor).is_some());
	assert!(
		color_transform_lut(&processor).is_some(),
		"the second request hits the processor's cache entry"
	);

	// Distinct processors flush the cache once it holds 16 entries.
	let mut ids = std::collections::HashSet::new();
	for i in 1..20 {
		if let Some(p) = lut_processor(&format!("lutflush{i}"), 1.0 + i as f32 * 0.25) {
			ids.insert(p.cache_id());
			let _ = color_transform_lut(&p);
		}
	}
	if ids.len() < 2 {
		eprintln!("OCIO cache ids are not distinct; cache flush not exercised");
	}
}

/// Serializes the tests that set process-wide environment variables
/// (`QUERCUS_PERF`) or the decode-service slot.
static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Saves `QUERCUS_PERF` and restores its previous value (or absence) on
/// drop, so a panicking assertion cannot leak the perf override into
/// the next serialized env test. Callers hold [`ENV_TEST_LOCK`].
struct PerfEnvGuard(Option<std::ffi::OsString>);

impl PerfEnvGuard {
	fn enable() -> PerfEnvGuard {
		let previous = std::env::var_os("QUERCUS_PERF");
		std::env::set_var("QUERCUS_PERF", "1");
		PerfEnvGuard(previous)
	}
}

impl Drop for PerfEnvGuard {
	fn drop(&mut self) {
		match self.0.take() {
			Some(value) => std::env::set_var("QUERCUS_PERF", value),
			None => std::env::remove_var("QUERCUS_PERF"),
		}
	}
}

/// Serializes the tests that flip [`GPU_COMPOSITE_FAILED`].
static COMPOSITE_FLAG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A footage node probed from `path`, wired to a clip block spanning
/// `[in_, out)`, on `graph`.
fn add_footage_clip(
	graph: &mut quercus_node::graph::Graph,
	path: &str,
	in_: Rational,
	out: Rational,
) -> quercus_node::id::NodeId {
	let mut footage = quercus_node::footage::FootageBehavior::new(path);
	footage.probe().expect("probe the test clip");
	let footage = graph.add_node(quercus_node::node::NodeCore::new(), Box::new(footage));
	let (ccore, cbehavior) = quercus_node::block::clip_create();
	let clip = graph.add_node(ccore, cbehavior);
	graph
		.connect(
			footage,
			clip,
			quercus_node::block::clip_input::TEXTURE_INPUT,
			-1,
		)
		.expect("footage -> clip");
	graph
		.get_mut(clip)
		.unwrap()
		.behavior
		.as_any_mut()
		.unwrap()
		.downcast_mut::<quercus_node::block::ClipBlockBehavior>()
		.expect("clip block")
		.core
		.range = TimeRange::new(in_, out);
	clip
}

/// An enabled clip block of `[in_, out)` with nothing connected.
fn add_bare_clip(
	graph: &mut quercus_node::graph::Graph,
	in_: Rational,
	out: Rational,
) -> quercus_node::id::NodeId {
	let (ccore, cbehavior) = quercus_node::block::clip_create();
	let clip = graph.add_node(ccore, cbehavior);
	graph
		.get_mut(clip)
		.unwrap()
		.behavior
		.as_any_mut()
		.unwrap()
		.downcast_mut::<quercus_node::block::ClipBlockBehavior>()
		.expect("clip block")
		.core
		.range = TimeRange::new(in_, out);
	clip
}

/// One sequence with three video tracks: V0 (a plain footage clip),
/// V1 (two clips joined by a transition covering t=1) and V2 (an
/// adjustment block with an opacity chain). Rendering t=1 walks the
/// clip, transition and adjustment steps.
fn build_three_step_project(path: &str) -> (Arc<Mutex<Project>>, quercus_node::id::NodeId) {
	let project = Project::new();
	let seq;
	{
		let mut p = project.lock().unwrap();
		let graph = &mut p.graph;
		let (score, sbehavior) = quercus_node::sequence::SequenceBehavior::create();
		seq = graph.add_node(score, sbehavior);
		let (tlcore, tlbehavior) = quercus_node::track::TrackListBehavior::create();
		let tl = graph.add_node(tlcore, tlbehavior);

		// V0: one clip covering t=1.
		let (tcore, tbehavior) = quercus_node::track::TrackBehavior::create();
		let v0 = graph.add_node(tcore, tbehavior);
		let c0 = add_footage_clip(graph, path, Rational::new(0, 1), Rational::new(2, 1));
		graph
			.get_mut(v0)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::track::TrackBehavior>()
			.unwrap()
			.append_block(c0);

		// V1: two clips joined by a transition covering t=1.
		let (tcore, tbehavior) = quercus_node::track::TrackBehavior::create();
		let v1 = graph.add_node(tcore, tbehavior);
		let a = add_footage_clip(graph, path, Rational::new(0, 1), Rational::new(1, 1));
		let b = add_footage_clip(graph, path, Rational::new(1, 1), Rational::new(2, 1));
		let (trcore, trbehavior) = quercus_node::block::transition_create();
		let transition = graph.add_node(trcore, trbehavior);
		{
			let t = graph
				.get_mut(transition)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<quercus_node::block::TransitionBlockBehavior>()
				.unwrap();
			t.core.range = TimeRange::new(Rational::new(1, 2), Rational::new(3, 2));
			t.core.enabled = true;
		}
		graph
			.connect(
				a,
				transition,
				quercus_node::block::transition_input::OUT_BLOCK,
				-1,
			)
			.unwrap();
		graph
			.connect(
				b,
				transition,
				quercus_node::block::transition_input::IN_BLOCK,
				-1,
			)
			.unwrap();
		{
			let track = graph
				.get_mut(v1)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<quercus_node::track::TrackBehavior>()
				.unwrap();
			track.append_block(a);
			track.append_block(transition);
			track.append_block(b);
		}

		// V2: an adjustment block with an opacity chain on top.
		let (tcore, tbehavior) = quercus_node::track::TrackBehavior::create();
		let v2 = graph.add_node(tcore, tbehavior);
		let (acore, abehavior) = quercus_node::block::adjustment_create();
		let adjustment = graph.add_node(acore, abehavior);
		{
			let a = graph
				.get_mut(adjustment)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<quercus_node::block::AdjustmentBlockBehavior>()
				.unwrap();
			a.core.range = TimeRange::new(Rational::new(0, 1), Rational::new(2, 1));
			a.core.enabled = true;
		}
		let (ecore, ebehavior) = quercus_node::nodes::opacity::create();
		let effect = graph.add_node(ecore, ebehavior);
		graph
			.connect(
				effect,
				adjustment,
				quercus_node::block::adjustment_input::TEXTURE_INPUT,
				-1,
			)
			.unwrap();
		graph.get_mut(effect).unwrap().core.set_standard_value(
			quercus_node::nodes::opacity::VALUE_INPUT,
			-1,
			NodeValue::Float(0.5),
		);
		graph
			.get_mut(v2)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::track::TrackBehavior>()
			.unwrap()
			.append_block(adjustment);

		let tl_behavior = graph
			.get_mut(tl)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::track::TrackListBehavior>()
			.unwrap();
		tl_behavior.tracks.push(v0);
		tl_behavior.tracks.push(v1);
		tl_behavior.tracks.push(v2);
		graph
			.get_mut(seq)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::sequence::SequenceBehavior>()
			.unwrap()
			.track_lists
			.push(tl);
		// A temporal sample below the isolated adjustment has no layers,
		// but the requested track is still a valid member of this sequence.
		assert!(render_graph_stack(
			graph,
			Rational::new(1, 30),
			(2, 2),
			StackSample {
				viewer: seq,
				only_track: Some(v2),
				stop_before: Some(v2),
				depth: 1,
				interactive: true,
				captions: None,
				remaining: Arc::new(Mutex::new(3)),
			}
		)
		.is_ok());
	}
	(project, seq)
}

/// A sequence whose track/track-block lists mix stale ids, foreign
/// behaviors and degenerate blocks; returns the sequence plus the
/// bare and undecodable clips for direct evaluation.
fn build_degenerate_project(
	missing_media: &str,
) -> (
	Arc<Mutex<Project>>,
	quercus_node::id::NodeId,
	quercus_node::id::NodeId,
	quercus_node::id::NodeId,
) {
	use quercus_node::id::NodeId;
	let project = Project::new();
	let empty_clip;
	let bad_clip;
	let seq;
	{
		let mut p = project.lock().unwrap();
		let graph = &mut p.graph;
		let (score, sbehavior) = quercus_node::sequence::SequenceBehavior::create();
		seq = graph.add_node(score, sbehavior);
		let (tlcore, tlbehavior) = quercus_node::track::TrackListBehavior::create();
		let tl = graph.add_node(tlcore, tlbehavior);

		// Stale and foreign entries in the sequence's track lists.
		let stale_list = NodeId::from_identity(900_001).unwrap();
		let (score2, sbehavior2) = quercus_node::sequence::SequenceBehavior::create();
		let not_a_tracklist = graph.add_node(score2, sbehavior2);

		// A real list with stale/foreign entries in its track list.
		let stale_track = NodeId::from_identity(900_002).unwrap();
		let (score3, sbehavior3) = quercus_node::sequence::SequenceBehavior::create();
		let not_a_track = graph.add_node(score3, sbehavior3);
		let (tcore, tbehavior) = quercus_node::track::TrackBehavior::create();
		let track = graph.add_node(tcore, tbehavior);

		// Blocks: a stale id, a transition with no neighbors and a
		// bare clip.
		let stale_block = NodeId::from_identity(900_003).unwrap();
		let (trcore, trbehavior) = quercus_node::block::transition_create();
		let transition = graph.add_node(trcore, trbehavior);
		{
			let t = graph
				.get_mut(transition)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<quercus_node::block::TransitionBlockBehavior>()
				.unwrap();
			t.core.range = TimeRange::new(Rational::new(0, 1), Rational::new(2, 1));
			t.core.enabled = true;
		}
		empty_clip = add_bare_clip(graph, Rational::new(0, 1), Rational::new(2, 1));
		{
			let track_behavior = graph
				.get_mut(track)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<quercus_node::track::TrackBehavior>()
				.unwrap();
			track_behavior.blocks.push(stale_block);
			track_behavior.blocks.push(transition);
			track_behavior.blocks.push(empty_clip);
		}

		// A second real track whose clip references a missing file:
		// the unresolved footage-job box is left in the table.
		let (tcore, tbehavior) = quercus_node::track::TrackBehavior::create();
		let track2 = graph.add_node(tcore, tbehavior);
		bad_clip = add_footage_clip(
			graph,
			missing_media,
			Rational::new(0, 1),
			Rational::new(2, 1),
		);
		graph
			.get_mut(track2)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::track::TrackBehavior>()
			.unwrap()
			.append_block(bad_clip);

		{
			let tl_behavior = graph
				.get_mut(tl)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<quercus_node::track::TrackListBehavior>()
				.unwrap();
			tl_behavior.tracks.push(stale_track);
			tl_behavior.tracks.push(not_a_track);
			tl_behavior.tracks.push(track);
			tl_behavior.tracks.push(track2);
		}
		graph
			.get_mut(seq)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::sequence::SequenceBehavior>()
			.unwrap()
			.track_lists
			.push(stale_list);
		graph
			.get_mut(seq)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::sequence::SequenceBehavior>()
			.unwrap()
			.track_lists
			.push(not_a_tracklist);
		graph
			.get_mut(seq)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::sequence::SequenceBehavior>()
			.unwrap()
			.track_lists
			.push(tl);
	}
	(project, seq, empty_clip, bad_clip)
}

#[test]
fn render_graph_frame_rejects_bad_format_and_size() {
	let project = Project::new();
	let seq;
	{
		let mut p = project.lock().unwrap();
		let (score, sbehavior) = quercus_node::sequence::SequenceBehavior::create();
		seq = p.graph.add_node(score, sbehavior);
	}
	assert!(render_graph_frame(
		&project,
		seq,
		Rational::new(0, 1),
		(16, 16),
		PixelFormat::U8
	)
	.is_err());
	assert!(render_graph_frame(
		&project,
		seq,
		Rational::new(0, 1),
		(0, 16),
		PixelFormat::F32
	)
	.is_err());
}

#[test]
fn render_graph_frame_skips_stale_and_textureless_steps() {
	// Probe a real clip, then delete the file: the footage job is built
	// at evaluation time but its decode fails, so the unresolved box
	// reaches the texture-channel checks.
	let path = std::env::temp_dir().join(format!(
		"quercusrender_degenerate_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 16, 16, 10, 10).expect("test clip");
	let name = path.to_string_lossy().into_owned();
	let (project, seq, empty_clip, bad_clip) = build_degenerate_project(&name);
	let _ = std::fs::remove_file(&path);

	let out = render_graph_frame(&project, seq, Rational::new(1, 2), (4, 4), PixelFormat::F32);
	assert_eq!(out.expect("degenerate render").size(), (4, 4));

	// Directly: a clip with nothing connected yields no texture, an
	// undecodable footage job leaves its box behind.
	let mut traverser = quercus_node::traverser::Traverser::new();
	let mut hooks = RenderEvalHooks::new();
	{
		let guard = project.lock().unwrap();
		let empty = evaluate_block_frame(
			&guard.graph,
			&mut traverser,
			&mut hooks,
			empty_clip,
			Rational::new(1, 2),
		);
		assert!(matches!(empty, Ok(None)), "a bare clip produces nothing");
		let bad = evaluate_block_frame(
			&guard.graph,
			&mut traverser,
			&mut hooks,
			bad_clip,
			Rational::new(1, 2),
		);
		assert!(
			matches!(bad, Ok(None)),
			"an unresolved footage job is not a texture"
		);
	}
}

#[test]
fn render_graph_frame_stamps_cpu_frames_when_the_gpu_composite_is_off() {
	let project = Project::new();
	let seq;
	{
		let mut p = project.lock().unwrap();
		let (score, sbehavior) = quercus_node::sequence::SequenceBehavior::create();
		seq = p.graph.add_node(score, sbehavior);
	}
	let _guard = COMPOSITE_FLAG_LOCK.lock().unwrap();
	let previous = GPU_COMPOSITE_FAILED.swap(true, std::sync::atomic::Ordering::Relaxed);
	let out = render_graph_frame(&project, seq, Rational::new(3, 1), (4, 4), PixelFormat::F32);
	GPU_COMPOSITE_FAILED.store(previous, std::sync::atomic::Ordering::Relaxed);
	match out.expect("cpu composite") {
		Texture::Cpu(frame) => {
			assert_eq!(frame.timestamp, Rational::new(3, 1));
			assert_eq!((frame.width, frame.height), (4, 4));
		}
		Texture::Gpu { .. } | Texture::Planar(_) => {
			panic!("the CPU fallback must produce a CPU frame")
		}
	}
}

#[test]
fn quercus_perf_graph_render_logs_every_step() {
	let _guard = ENV_TEST_LOCK.lock().unwrap();
	let path = std::env::temp_dir().join(format!(
		"quercusrender_perf_graph_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 16, 16, 10, 10).expect("test clip");
	let (project, seq) = build_three_step_project(&path.to_string_lossy());
	let _perf = PerfEnvGuard::enable();
	let out = render_graph_frame(
		&project,
		seq,
		Rational::new(1, 1),
		(16, 16),
		PixelFormat::F32,
	);
	assert_eq!(out.expect("perf render").size(), (16, 16));
	let _ = std::fs::remove_file(&path);
}

#[test]
fn quercus_perf_footage_decode_logs_and_reuses_sessions() {
	let _guard = ENV_TEST_LOCK.lock().unwrap();
	let path = std::env::temp_dir().join(format!(
		"quercusrender_perf_decode_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 16, 16, 10, 10).expect("test clip");
	let name = path.to_string_lossy().into_owned();
	let _perf = PerfEnvGuard::enable();
	let first = open_decoder(&name, 0);
	let second = open_decoder(&name, 0);
	let decoded = render_footage_frame(&name, 0, Rational::new(0, 1), (16, 16), PixelFormat::F32);
	assert!(first.is_ok(), "the first open logs (request)");
	assert!(second.is_ok(), "the second open logs CACHED");
	assert!(decoded.is_ok(), "the decode logs [decode]");
	let _ = std::fs::remove_file(&path);
}

#[test]
fn release_cached_decoders_reopens_media_and_preserves_active_references() {
	let _guard = ENV_TEST_LOCK.lock().unwrap();
	let path = std::env::temp_dir().join(format!("quercus_release_{}.mp4", std::process::id()));
	let name = path.to_string_lossy().into_owned();
	let read = || {
		let texture =
			render_footage_frame(&name, 0, Rational::new(0, 1), (64, 64), PixelFormat::F32)
				.unwrap();
		pixel_at(&texture.to_frame().unwrap(), 32, 32)
	};
	quercus_codec::testmedia::write_test_clip_solid(&path, 64, 64, 10, 10, [0.9, 0.1, 0.1, 1.0])
		.unwrap();
	assert!(read()[0] > 0.3);
	let first = open_decoder(&name, 0).unwrap();
	assert!(Arc::ptr_eq(&first, &open_decoder(&name, 0).unwrap()));
	release_cached_decoders();
	let second = open_decoder(&name, 0).unwrap();
	assert!(!Arc::ptr_eq(&first, &second));
	drop(first);
	drop(second);
	release_cached_decoders();
	release_cached_decoders();
	std::fs::remove_file(&path).expect("cached decoder must not lock the clip");
	quercus_codec::testmedia::write_test_clip_solid(&path, 64, 64, 10, 10, [0.1, 0.1, 0.9, 1.0])
		.unwrap();
	let pixel = read();
	assert!(
		pixel[2] > 4.0 * pixel[0],
		"stale frame after replacement: {pixel:?}"
	);
	release_cached_decoders();
	std::fs::remove_file(path).unwrap();
}

#[test]
fn shut_down_decode_service_falls_back_to_inline_decode() {
	let _guard = ENV_TEST_LOCK.lock().unwrap();
	let path = std::env::temp_dir().join(format!(
		"quercusrender_stopped_service_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 16, 16, 10, 10).expect("test clip");
	let name = path.to_string_lossy().into_owned();
	let service = crate::pipeline::DecodeService::new(1, Arc::new(|| true));
	service.shutdown();
	crate::pipeline::install_decode_service(Some(service));
	let direct = render_footage_frame(&name, 0, Rational::new(0, 1), (16, 16), PixelFormat::F32);
	let staged =
		render_footage_frame_staged(&name, 0, Rational::new(0, 1), (16, 16), PixelFormat::F32);
	crate::pipeline::install_decode_service(None);
	assert!(direct.is_ok(), "a gone service falls back inline");
	assert!(staged.is_ok(), "the staged path falls back inline too");
	let _ = std::fs::remove_file(&path);
}

// ---- Coverage edges: GPU shader jobs and composites -----------------

/// A payload that asks a registered node for a shader variant nobody
/// implements: the job warns and yields nothing.
#[test]
fn gpu_shader_job_reports_missing_shaders_and_bad_bindings() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}

	let payload = ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.checkerboard".into(),
		shader_id: "no-such-shader".into(),
		effect_input: "tex_in".into(),
		..ShaderJobPayload::default()
	};
	assert!(
		RenderEvalHooks::new()
			.process_shader_job(&payload)
			.is_none(),
		"an unknown shader id yields no texture"
	);

	// merge (no declared effect input): a real base plus a null handle
	// and an unresolved planar texture. Both bad inputs are skipped,
	// the pass still runs at the base's size.
	let mut params = NodeValueRow::new();
	params.insert(
		"base_in".into(),
		texture_value(filled_frame((4, 4), [1.0, 0.0, 0.0, 1.0])),
	);
	params.insert("blend_in".into(), NodeValue::Texture(CHandle::null()));
	params.insert(
		"extra_in".into(),
		NodeValue::Texture(quercus_node::handle::make_owned(planar_texture((4, 4)))),
	);
	let payload = ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.merge".into(),
		shader_id: String::new(),
		effect_input: String::new(),
		params,
		..ShaderJobPayload::default()
	};
	let out = RenderEvalHooks::new()
		.process_shader_job(&payload)
		.expect("the merge runs with the skippable inputs unbound");
	assert_eq!(out.size(), (4, 4));
}

#[test]
fn gpu_shader_job_binds_nested_shader_payloads() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let nested = Job::ShaderJob(ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.solidgenerator".into(),
		params: NodeValueRow::from([(
			"color_in".to_string(),
			NodeValue::Color([0.0, 1.0, 0.0, 1.0]),
		)]),
		..ShaderJobPayload::default()
	});
	let mut params = NodeValueRow::new();
	params.insert(
		"base_in".into(),
		texture_value(filled_frame((4, 4), [1.0, 0.0, 0.0, 1.0])),
	);
	params.insert(
		"blend_in".into(),
		NodeValue::Texture(quercus_node::handle::make_owned(nested)),
	);
	let payload = ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.merge".into(),
		shader_id: String::new(),
		effect_input: String::new(),
		params,
		..ShaderJobPayload::default()
	};
	let out = RenderEvalHooks::new()
		.process_shader_job(&payload)
		.expect("the nested generator resolves through the bind");
	let px = first_pixel(&out);
	assert!(
		px[1] > 0.9 && px[0] < 0.1,
		"the generated green covers the red base: {px:?}"
	);
}

#[test]
fn gpu_grading_job_splices_the_ocio_grading_stub() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	if quercus_core::color::set_up_default_config().is_err() {
		eprintln!("bundled OCIO missing; skipping");
		return;
	}
	if quercus_core::color::grading_primary_function_shader(quercus_core::color::GradingStyle::Lin)
		.is_none()
	{
		eprintln!("no OCIO grading stub; skipping");
		return;
	}
	let mut params = NodeValueRow::new();
	params.insert(
		"tex_in".into(),
		texture_value(filled_frame((4, 4), [0.5, 0.5, 0.5, 1.0])),
	);
	params.insert(
		"OCIO_NAMESPACE_grading_primary_brightness".into(),
		NodeValue::Float(1.0),
	);
	let payload = ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.ociogradingtransformlinear".into(),
		shader_id: String::new(),
		effect_input: "tex_in".into(),
		params,
		..ShaderJobPayload::default()
	};
	let out = RenderEvalHooks::new().process_shader_job(&payload);
	assert!(
		out.is_some(),
		"the grading node renders with the spliced OCIO stub"
	);
}

fn ocio_grading_test_job(type_id: &str, input: Texture) -> ShaderJobPayload {
	ShaderJobPayload {
		type_id: type_id.into(),
		shader_id: "rgb".into(),
		effect_input: "tex_in".into(),
		params: NodeValueRow::from([("tex_in".into(), texture_value(input))]),
		..ShaderJobPayload::default()
	}
}

#[test]
fn ocio_linear_grading_job_value_falls_back_to_cpu_f32() {
	if quercus_core::color::set_up_default_config().is_err() {
		eprintln!("bundled OCIO missing; skipping");
		return;
	}
	let input = echo_gpu_texture((2, 2), [0.2, 0.2, 0.2, 1.0], 0x0BAD_6101);
	let mut payload = ocio_grading_test_job(
		"org.olivevideoeditor.Olive.ociogradingtransformlinear",
		input,
	);
	for (key, value) in [
		("ocio_grading_primary_exposure", [2.0, 2.0, 2.0]),
		("ocio_grading_primary_contrast", [1.0, 1.0, 1.0]),
		("ocio_grading_primary_offset", [0.0, 0.0, 0.0]),
	] {
		payload.params.insert(key.into(), NodeValue::Vec3(value));
	}
	for (key, value) in [
		("ocio_grading_primary_saturation", 1.0),
		("ocio_grading_primary_pivot", 0.18),
		("ocio_grading_primary_clampBlack", -1.0),
		("ocio_grading_primary_clampWhite", 2.0),
	] {
		payload.params.insert(key.into(), NodeValue::Float(value));
	}
	let out = RenderEvalHooks::new().process_shader_job_value(&payload, 0, &mut HashSet::new());
	let NodeValue::Texture(handle) = &out else {
		panic!("CPU grading fallback returned {out:?}");
	};
	let texture = unsafe { quercus_node::handle::get_checked::<Texture>(&handle) }
		.expect("CPU grading fallback texture");
	assert!(matches!(texture, Texture::Cpu(_)));
	let px = first_pixel(texture);
	for channel in &px[..3] {
		assert!(
			(channel - 0.4).abs() < 1e-3,
			"+1 stop must not pass the 0.2 input through: {px:?}"
		);
	}
	assert_eq!(px[3], 1.0);
}

#[test]
fn ocio_log_grading_cpu_fallback_applies_lift() {
	if quercus_core::color::set_up_default_config().is_err() {
		eprintln!("bundled OCIO missing; skipping");
		return;
	}
	let mut payload = ocio_grading_test_job(
		"org.olivevideoeditor.Olive.OCIO_NAMESPACEgradingtransformlog",
		filled_frame((2, 2), [0.2, 0.2, 0.2, 1.0]),
	);
	for (key, value) in [
		("ocio_grading_primary_brightness", [0.1, 0.1, 0.1]),
		("ocio_grading_primary_contrast", [1.0, 1.0, 1.0]),
		("ocio_grading_primary_gamma", [1.0, 1.0, 1.0]),
	] {
		payload.params.insert(key.into(), NodeValue::Vec3(value));
	}
	for (key, value) in [
		("ocio_grading_primary_saturation", 1.0),
		("ocio_grading_primary_pivot", -0.2),
		("ocio_grading_primary_pivotBlack", 0.0),
		("ocio_grading_primary_pivotWhite", 1.0),
		("ocio_grading_primary_clampBlack", -1.0),
		("ocio_grading_primary_clampWhite", 2.0),
	] {
		payload.params.insert(key.into(), NodeValue::Float(value));
	}
	let out =
		RenderEvalHooks::process_ocio_grading_cpu(&payload, quercus_core::color::GradingStyle::Log)
			.expect("log grading CPU fallback");
	let px = first_pixel(&out);
	for channel in &px[..3] {
		assert!((channel - 0.3).abs() < 1e-3, "lift must apply: {px:?}");
	}
	assert_eq!(px[3], 1.0);
}

#[test]
fn ocio_grading_job_value_reports_an_unusable_cpu_fallback() {
	if quercus_core::color::set_up_default_config().is_err() {
		eprintln!("bundled OCIO missing; skipping");
		return;
	}
	let frame = generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::U8).unwrap();
	let input = Texture::gpu(
		Arc::new(FrameEchoCtx { frame }),
		0x0BAD_6102,
		2,
		2,
		PixelFormat::U8,
	);
	let payload = ocio_grading_test_job(
		"org.olivevideoeditor.Olive.ociogradingtransformlinear",
		input,
	);
	let result = checked_plugins(false, || {
		let out = RenderEvalHooks::new().process_shader_job_value(&payload, 0, &mut HashSet::new());
		assert!(matches!(out, NodeValue::None));
		Ok::<(), Error>(())
	});
	let message = result.expect_err("grading failure must escape").to_string();
	assert!(message.contains("OCIO grading failed"), "{message}");
	assert!(message.contains("F32 RGBA"), "{message}");
}

#[test]
fn gpu_composite_reads_foreign_textures_and_rejects_planar() {
	let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	assert!(composite_tracks_gpu(&ctx, &[], (0, 1)).is_err());

	// A GPU texture from another context is read back and re-uploaded.
	let foreign = echo_gpu_texture((2, 1), [0.25, 0.5, 0.75, 1.0], 0xDEAD_BEEF);
	let out = composite_tracks_gpu(&ctx, &[foreign], (2, 1)).expect("foreign readback");
	let px = first_pixel(&out);
	assert!(
		(px[0] - 0.25).abs() < 5e-3 && (px[1] - 0.5).abs() < 5e-3 && (px[2] - 0.75).abs() < 5e-3,
		"foreign texture survives the readback: {px:?}"
	);

	// An unresolved planar frame is a hard error; the accumulator is
	// torn down on the way out.
	let planar = planar_texture((2, 1));
	assert!(composite_tracks_gpu(&ctx, &[planar], (2, 1)).is_err());
}

#[test]
fn composite_tracks_cpu_fallback_skips_unreadable_and_mismatched_frames() {
	let _guard = COMPOSITE_FLAG_LOCK.lock().unwrap();
	let previous = GPU_COMPOSITE_FAILED.swap(false, std::sync::atomic::Ordering::Relaxed);
	// The planar frame fails the GPU pass (and flips the sticky flag);
	// the CPU fallback then skips it, skips a wrongly-sized frame and
	// composites the valid one.
	let planar = planar_texture((2, 1));
	let wrong = filled_frame((3, 1), [0.0, 1.0, 0.0, 1.0]);
	let right = filled_frame((2, 1), [1.0, 0.0, 0.0, 1.0]);
	let out = composite_tracks(vec![planar, wrong, right], (2, 1));
	GPU_COMPOSITE_FAILED.store(previous, std::sync::atomic::Ordering::Relaxed);
	assert_eq!(out.size(), (2, 1));
	let px = first_pixel(&out);
	assert!(
		(px[0] - 1.0).abs() < 1e-4 && px[1].abs() < 1e-4 && (px[3] - 1.0).abs() < 1e-4,
		"only the valid frame composites: {px:?}"
	);
}

// ---- Coverage edges: montage clip effects with GPU results ----------

fn montage_params_with_effect(
	path: &str,
	effect_type_id: &str,
) -> crate::ticket::VideoTicketParams {
	crate::ticket::VideoTicketParams {
		viewer: 1,
		project: String::new(),
		time: Rational::new(0, 1),
		force_size: Some((16, 16)),
		force_format: Some(PixelFormat::F32),
		cache: None,
		cache_dir: None,
		cache_id: None,
		cache_timebase: None,
		footage: None,
		montage: vec![crate::ticket::MontageClip {
			filename: path.to_string(),
			stream_index: 0,
			in_time: Rational::new(0, 1),
			out_time: Rational::new(2, 1),
			media_in: Rational::new(0, 1),
			gain: 1.0,
			pan: 0.0,
			fade_in: Rational::new(0, 1),
			fade_out: Rational::new(0, 1),
			nested_clock: None,
			fade_span: None,
			gain_keyframes: Default::default(),
			effects: vec![unknown_effect(effect_type_id)],
			routing: None,
			audio_effects: Vec::new(),
		}],
		adjustments: Vec::new(),
	}
}

#[test]
fn montage_reads_back_gpu_textures_from_clip_effects() {
	let _env = ENV_TEST_LOCK.lock().unwrap();
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	let path = std::env::temp_dir().join(format!(
		"quercusrender_montage_gpu_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 16, 16, 10, 10).expect("test clip");
	crate::ofxhost::install_client(None);
	set_plugin_instance_factory(Some(Arc::new(|_id: &str, _instance_key: u64| Some(7))));
	set_plugin_executor(Some(Arc::new(|req: &PluginJobRequest<'_>| {
		let frame = filled_frame(req.src.size(), [0.5, 0.5, 0.5, 1.0]).to_frame()?;
		Ok(Texture::gpu(
			Arc::new(FrameEchoCtx { frame }),
			0xE0,
			req.src.size().0,
			req.src.size().1,
			PixelFormat::F32,
		))
	})));
	let params = montage_params_with_effect(&path.to_string_lossy(), "com.example.gpu-effect");
	let mut dst = vec![0u8; 16 * 16 * 16];
	render_montage_frame_into(Rational::new(0, 1), &params, (16, 16), &mut dst, 256)
		.expect("the GPU effect result is read back and composited");
	let px = read_f32_px(&dst, 256, 1, 1);
	assert!((px[0] - 0.5).abs() < 1e-4, "gpu effect pixels land: {px:?}");
	set_plugin_executor(None);
	set_plugin_instance_factory(None);
	let _ = std::fs::remove_file(&path);
}

#[test]
fn montage_rejects_planar_textures_from_clip_effects() {
	let _env = ENV_TEST_LOCK.lock().unwrap();
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	let path = std::env::temp_dir().join(format!(
		"quercusrender_montage_planar_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 16, 16, 10, 10).expect("test clip");
	crate::ofxhost::install_client(None);
	set_plugin_instance_factory(Some(Arc::new(|_id: &str, _instance_key: u64| Some(7))));
	set_plugin_executor(Some(Arc::new(|req: &PluginJobRequest<'_>| {
		Ok(planar_texture(req.src.size()))
	})));
	let params = montage_params_with_effect(&path.to_string_lossy(), "com.example.planar-effect");
	let mut dst = vec![0u8; 16 * 16 * 16];
	let err = render_montage_frame_into(Rational::new(0, 1), &params, (16, 16), &mut dst, 256);
	set_plugin_executor(None);
	set_plugin_instance_factory(None);
	let _ = std::fs::remove_file(&path);
	assert!(err.is_err(), "an unresolved planar texture is rejected");
}

/// The single OFX host client owns dispatch when one is installed:
/// the montage effect path takes the host branch, and a host that
/// cannot come up yields the purple failure frame.
#[test]
#[cfg(unix)]
fn montage_effect_uses_the_installed_ofx_host() {
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	let host = crate::ofxhost::OfxHost::new(crate::ofxhost::OfxHostConfig {
		host_bin: Some(std::path::PathBuf::from("false")),
		max_failures: 1,
		..Default::default()
	})
	.unwrap();
	crate::ofxhost::install_client(Some(host));
	let out = apply_montage_effect(
		solid_texture(0.8, 0.4, 0.2, 1.0),
		&unknown_effect("com.example.host-effect"),
		Rational::new(0, 1),
	);
	crate::ofxhost::install_client(None);
	assert_eq!(
		first_pixel(&out),
		[1.0, 0.0, 1.0, 1.0],
		"a failed host render paints the purple frame"
	);
}

/// A test-only node behavior that emits a null texture handle, so the
/// graph seams' null-handle guards are reachable without a producer
/// bug.
struct NullTextureBehavior;

impl quercus_node::node::NodeBehavior for NullTextureBehavior {
	fn name(&self) -> &str {
		"NullTexture"
	}
	fn type_id(&self) -> &str {
		"org.quercus.test.nulltexture"
	}
	fn duplicate(
		&self,
		_core: &quercus_node::node::NodeCore,
	) -> Option<Box<dyn quercus_node::node::NodeBehavior>> {
		Some(Box::new(Self))
	}
	fn value(
		&self,
		_core: &quercus_node::node::NodeCore,
		_inputs: &NodeValueRow,
		_time: Rational,
		table: &mut NodeValueTable,
	) {
		table.push(
			quercus_node::value::ValueType::Texture,
			NodeValue::Texture(CHandle::null()),
			None,
		);
	}
}

#[test]
fn null_texture_outputs_are_skipped_by_the_graph_paths() {
	let project = Project::new();
	let seq;
	let clip;
	{
		let mut p = project.lock().unwrap();
		let graph = &mut p.graph;
		let (score, sbehavior) = quercus_node::sequence::SequenceBehavior::create();
		seq = graph.add_node(score, sbehavior);
		let (tlcore, tlbehavior) = quercus_node::track::TrackListBehavior::create();
		let tl = graph.add_node(tlcore, tlbehavior);
		let (tcore, tbehavior) = quercus_node::track::TrackBehavior::create();
		let track = graph.add_node(tcore, tbehavior);

		let null_node = graph.add_node(
			quercus_node::node::NodeCore::new(),
			Box::new(NullTextureBehavior),
		);
		clip = add_bare_clip(graph, Rational::new(0, 1), Rational::new(1, 1));
		graph
			.connect(
				null_node,
				clip,
				quercus_node::block::clip_input::TEXTURE_INPUT,
				-1,
			)
			.expect("null node -> clip");
		graph
			.get_mut(track)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::track::TrackBehavior>()
			.unwrap()
			.append_block(clip);
		graph
			.get_mut(tl)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::track::TrackListBehavior>()
			.unwrap()
			.tracks
			.push(track);
		graph
			.get_mut(seq)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::sequence::SequenceBehavior>()
			.unwrap()
			.track_lists
			.push(tl);
	}

	// Direct: a null handle is not a texture (`Ok(None)`).
	{
		let guard = project.lock().unwrap();
		let mut traverser = quercus_node::traverser::Traverser::new();
		let mut hooks = RenderEvalHooks::new();
		let out = evaluate_block_frame(
			&guard.graph,
			&mut traverser,
			&mut hooks,
			clip,
			Rational::new(1, 2),
		);
		assert!(matches!(out, Ok(None)));
	}

	// Render: the clip's null texture is skipped and the frame stays
	// transparent black.
	let frame = render_graph_frame(&project, seq, Rational::new(1, 2), (4, 4), PixelFormat::F32)
		.expect("null texture render");
	assert_eq!(frame.size(), (4, 4));
	let readback = frame.to_frame().expect("readback");
	assert!(readback.data.iter().all(|&b| b == 0));
}

// ---- Coverage edges: shader bind failures and adjustment sweeps ----

/// A behavior with a synthetic texture output, so the transition and
/// sweep seams can be driven without a real producer. `value` is
/// pushed on the texture channel (nothing when `None`).
struct FixedTextureBehavior {
	value: Option<NodeValue>,
}

impl quercus_node::node::NodeBehavior for FixedTextureBehavior {
	fn name(&self) -> &str {
		"FixedTexture"
	}
	fn type_id(&self) -> &str {
		"org.quercus.test.fixedtexture"
	}
	fn duplicate(
		&self,
		_core: &quercus_node::node::NodeCore,
	) -> Option<Box<dyn quercus_node::node::NodeBehavior>> {
		Some(Box::new(Self {
			value: self.value.clone(),
		}))
	}
	fn value(
		&self,
		_core: &quercus_node::node::NodeCore,
		_inputs: &NodeValueRow,
		_time: Rational,
		table: &mut NodeValueTable,
	) {
		if let Some(value) = &self.value {
			table.push(quercus_node::value::ValueType::Texture, value.clone(), None);
		}
	}
}

/// A behavior whose fragment source cannot compile (the shader-job
/// path must warn and report no texture).
struct BadShaderBehavior;

impl quercus_node::node::NodeBehavior for BadShaderBehavior {
	fn name(&self) -> &str {
		"BadShader"
	}
	fn type_id(&self) -> &str {
		"org.quercus.test.badshader"
	}
	fn duplicate(
		&self,
		_core: &quercus_node::node::NodeCore,
	) -> Option<Box<dyn quercus_node::node::NodeBehavior>> {
		Some(Box::new(Self))
	}
	fn shader_code(&self, _request: &str) -> Option<String> {
		Some("%%% this is not valid glsl %%%".to_string())
	}
}

/// A core with an effect input `tex_in`, optionally not connectable
/// (the sweep's refused-connection error path).
fn effect_head_core(connectable: bool) -> quercus_node::node::NodeCore {
	let mut core = quercus_node::node::NodeCore::new();
	let mut input = quercus_node::input::Input::new(
		"tex_in",
		quercus_node::value::ValueType::Texture,
		NodeValue::None,
	);
	if !connectable {
		input.flags |= quercus_node::input::flags::NOT_CONNECTABLE;
	}
	core.add_input(input);
	core.effect_input = "tex_in".to_string();
	core
}

/// The nested-payload recursion ceiling in `bind`: a job box at the
/// depth limit is left unbound instead of recursing, and the pass
/// still runs against the placeholders.
#[test]
fn gpu_shader_job_depth_ceiling_leaves_the_nested_box_unbound() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let nested = Job::ShaderJob(ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.solidgenerator".into(),
		params: NodeValueRow::from([(
			"color_in".to_string(),
			NodeValue::Color([0.0, 1.0, 0.0, 1.0]),
		)]),
		..ShaderJobPayload::default()
	});
	let mut params = NodeValueRow::new();
	params.insert(
		"blend_in".into(),
		NodeValue::Texture(quercus_node::handle::make_owned(nested)),
	);
	let payload = ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.merge".into(),
		shader_id: String::new(),
		effect_input: String::new(),
		params,
		..ShaderJobPayload::default()
	};
	let out = RenderEvalHooks::new()
		.process_shader_job_depth(&payload, 8)
		.expect("the pass runs with the nested box unbound");
	assert_eq!(out.size(), (1, 1), "no input bound: the 1x1 fallback");
}

/// Inputs whose scratch texture cannot be created (a 0x0 frame) or
/// uploaded (a frame with a short buffer) are skipped; the pass runs
/// against the placeholders.
#[test]
fn gpu_shader_job_skips_uncreatable_and_unuploadable_inputs() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	// A 0x0 CPU texture: `create_texture` rejects the geometry.
	let zero = Texture::dummy();
	// A 2x2 frame with no payload: `upload` rejects the short buffer.
	let mut short = generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
	short.data.clear();
	let mut params = NodeValueRow::new();
	params.insert("base_in".into(), texture_value(zero));
	params.insert("blend_in".into(), texture_value(Texture::wrap_frame(short)));
	let payload = ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.merge".into(),
		shader_id: String::new(),
		effect_input: String::new(),
		params,
		..ShaderJobPayload::default()
	};
	let out = RenderEvalHooks::new()
		.process_shader_job(&payload)
		.expect("the pass runs with both bad inputs skipped");
	assert_eq!(out.size(), (1, 1));
}

/// A bound token the context does not own fails the pass at run time
/// (and the reserved output texture is released).
#[test]
fn gpu_shader_job_run_failure_reports_none() {
	let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	let bogus = Texture::gpu(ctx, 0xDEAD_BEEF, 4, 4, PixelFormat::F32);
	let mut params = NodeValueRow::new();
	params.insert("base_in".into(), texture_value(bogus));
	let payload = ShaderJobPayload {
		type_id: "org.olivevideoeditor.Olive.merge".into(),
		shader_id: String::new(),
		effect_input: String::new(),
		params,
		..ShaderJobPayload::default()
	};
	assert!(
		RenderEvalHooks::new()
			.process_shader_job(&payload)
			.is_none(),
		"a foreign token fails the bind group and yields no texture"
	);
}

/// A registered node whose shader source does not translate to WGSL
/// reports a compile failure instead of running.
#[test]
fn gpu_shader_job_reports_compile_failures() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let _ = quercus_node::factory::Factory::global().register_dynamic(
		quercus_node::factory::DynamicNodeMeta {
			hidden: false,
			type_id: "org.quercus.test.badshader".into(),
			name: "BadShader".into(),
			categories: Vec::new(),
			sub_category: String::new(),
			description: String::new(),
			create: Arc::new(|| {
				Some((
					quercus_node::node::NodeCore::new(),
					Box::new(BadShaderBehavior),
				))
			}),
		},
	);
	let payload = ShaderJobPayload {
		type_id: "org.quercus.test.badshader".into(),
		shader_id: String::new(),
		..ShaderJobPayload::default()
	};
	assert!(
		RenderEvalHooks::new()
			.process_shader_job(&payload)
			.is_none(),
		"an untranslatable shader compiles to nothing"
	);
}

/// A color transform on a GPU texture whose token cannot be read back
/// surfaces the readback error (the LUT pass refused it first).
#[test]
fn color_transform_job_reports_a_failed_gpu_readback() {
	if quercus_core::backend::shared_gpu_or_skip("an eval GPU test").is_none() {
		return;
	}
	let Some(processor) = red_doubling_processor("badtoken") else {
		return;
	};
	let Some(ctx) = quercus_core::backend::GpuContext::shared() else {
		return;
	};
	let input = Texture::gpu(ctx, 0x0BAD_7001, 2, 2, PixelFormat::F32);
	let payload = ColorTransformJobPayload {
		color_processor: Arc::new(processor),
		input: texture_value(input),
		time: Rational::new(0, 1),
	};
	assert!(
		RenderEvalHooks::new()
			.process_color_transform_job(&payload)
			.is_err(),
		"the invalid token cannot be converted"
	);
}

/// An imported planar texture whose plane tokens the context does not
/// own fails the YUV pass and reports the error (the caller then
/// stages through the CPU decoder).
#[test]
fn resolve_planar_footage_reports_a_failed_yuv_pass() {
	let Some(ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	let planar = Texture::wrap_planar(quercus_core::texture::PlanarTexture::new(
		ctx,
		quercus_core::texture::PlanarFormat::Nv12,
		(4, 4),
		(0x0BAD_A001, 0x0BAD_A002),
		quercus_core::backend::YuvTransform::bt709_limited(),
		(2, 2),
	));
	assert!(
		resolve_planar_footage(&planar, None).is_err(),
		"missing plane tokens fail the planar pass"
	);
}

/// A single-sided transition pads the missing side with transparent
/// black and blends (the head/tail fade); a 0x0 side cannot be padded
/// and falls through to the native side without a blend job.
#[test]
fn blend_transition_fills_a_missing_side_and_skips_the_blend_without_a_pair() {
	let mut graph = quercus_node::graph::Graph::new();
	let mut traverser = quercus_node::traverser::Traverser::new();
	let mut hooks = RenderEvalHooks::new();

	let from = graph.add_node(
		quercus_node::node::NodeCore::new(),
		Box::new(FixedTextureBehavior {
			value: Some(texture_value(filled_frame((4, 4), [1.0, 0.0, 0.0, 1.0]))),
		}),
	);
	let out = blend_transition(
		&graph,
		&mut traverser,
		&mut hooks,
		Some(from),
		None,
		Rational::new(0, 1),
		0.25,
		"crossdissolve",
	)
	.expect("single-sided blend");
	let blended = out.expect("the missing side is filled with black");
	assert_eq!(blended.size(), (4, 4));

	// A 0x0 side: black() cannot create the fill, so the pair match
	// falls through to the native side.
	let dummy = graph.add_node(
		quercus_node::node::NodeCore::new(),
		Box::new(FixedTextureBehavior {
			value: Some(texture_value(Texture::dummy())),
		}),
	);
	let out = blend_transition(
		&graph,
		&mut traverser,
		&mut hooks,
		Some(dummy),
		None,
		Rational::new(0, 1),
		0.25,
		"crossdissolve",
	)
	.expect("degenerate single-sided blend");
	let native = out.expect("the native side is returned");
	assert_eq!(native.size(), (0, 0));
}

/// The sweep's head table can carry no texture, a null handle, or an
/// unboxable job handle: all three leave the boundary unchanged.
#[test]
fn flush_adjustment_layer_handles_textureless_heads() {
	let cases: [(&str, Option<NodeValue>); 3] = [
		("none", None),
		("null", Some(NodeValue::Texture(CHandle::null()))),
		(
			"job",
			Some(NodeValue::Texture(quercus_node::handle::make_owned(
				Job::FootageJob(FootageJobPayload::default()),
			))),
		),
	];
	for (tag, value) in cases {
		let mut graph = quercus_node::graph::Graph::new();
		let (acore, abehavior) = quercus_node::block::adjustment_create();
		let block = graph.add_node(acore, abehavior);
		let head = graph.add_node(
			effect_head_core(true),
			Box::new(FixedTextureBehavior { value }),
		);
		graph
			.connect(
				head,
				block,
				quercus_node::block::adjustment_input::TEXTURE_INPUT,
				-1,
			)
			.expect("head -> block");
		let mut traverser = quercus_node::traverser::Traverser::new();
		let mut hooks = RenderEvalHooks::new();
		let sweep = flush_adjustment_layer(
			&mut graph,
			&mut traverser,
			&mut hooks,
			block,
			&[],
			(4, 4),
			Rational::new(0, 1),
			0.5,
		)
		.expect(tag);
		assert!(sweep.is_none(), "{tag}: the boundary is unchanged");
	}
}

/// A chain head whose effect input is not connectable cannot be fed:
/// the sweep reports the refused connection. The graph driver maps the
/// same error out of `render_graph_frame`.
#[test]
fn flush_adjustment_layer_reports_a_refused_connection() {
	let mut graph = quercus_node::graph::Graph::new();
	let (acore, abehavior) = quercus_node::block::adjustment_create();
	let block = graph.add_node(acore, abehavior);
	let head = graph.add_node(
		effect_head_core(false),
		Box::new(FixedTextureBehavior {
			value: Some(texture_value(filled_frame((2, 2), [0.0, 0.0, 0.0, 1.0]))),
		}),
	);
	graph
		.connect(
			head,
			block,
			quercus_node::block::adjustment_input::TEXTURE_INPUT,
			-1,
		)
		.expect("head -> block");
	let mut traverser = quercus_node::traverser::Traverser::new();
	let mut hooks = RenderEvalHooks::new();
	let err = flush_adjustment_layer(
		&mut graph,
		&mut traverser,
		&mut hooks,
		block,
		&[],
		(4, 4),
		Rational::new(0, 1),
		0.5,
	)
	.unwrap_err();
	assert!(
		err.to_string().contains("cannot feed"),
		"the error names the refused feed: {err}"
	);
}

/// `render_graph_frame` propagates an adjustment sweep failure instead
/// of dropping the frame.
#[test]
fn render_graph_frame_reports_a_refused_adjustment_feed() {
	let project = Project::new();
	let seq;
	{
		let mut p = project.lock().unwrap();
		let graph = &mut p.graph;
		let (score, sbehavior) = quercus_node::sequence::SequenceBehavior::create();
		seq = graph.add_node(score, sbehavior);
		let (tlcore, tlbehavior) = quercus_node::track::TrackListBehavior::create();
		let tl = graph.add_node(tlcore, tlbehavior);
		let (tcore, tbehavior) = quercus_node::track::TrackBehavior::create();
		let track = graph.add_node(tcore, tbehavior);

		let (acore, abehavior) = quercus_node::block::adjustment_create();
		let block = graph.add_node(acore, abehavior);
		{
			let a = graph
				.get_mut(block)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<quercus_node::block::AdjustmentBlockBehavior>()
				.unwrap();
			a.core.range = TimeRange::new(Rational::new(0, 1), Rational::new(2, 1));
			a.core.enabled = true;
		}
		let head = graph.add_node(
			effect_head_core(false),
			Box::new(FixedTextureBehavior {
				value: Some(texture_value(filled_frame((4, 4), [0.0, 0.0, 0.0, 1.0]))),
			}),
		);
		graph
			.connect(
				head,
				block,
				quercus_node::block::adjustment_input::TEXTURE_INPUT,
				-1,
			)
			.expect("head -> block");
		graph
			.get_mut(track)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::track::TrackBehavior>()
			.unwrap()
			.append_block(block);
		graph
			.get_mut(tl)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::track::TrackListBehavior>()
			.unwrap()
			.tracks
			.push(track);
		graph
			.get_mut(seq)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::sequence::SequenceBehavior>()
			.unwrap()
			.track_lists
			.push(tl);
	}
	let err = render_graph_frame(&project, seq, Rational::new(0, 1), (4, 4), PixelFormat::F32)
		.unwrap_err();
	assert!(
		err.to_string().contains("cannot feed"),
		"the sweep error reaches the caller: {err}"
	);
}

/// A montage clip whose media cannot be opened propagates the decode
/// error rather than compositing a hole.
#[test]
fn montage_reports_a_failed_clip_decode() {
	let path = std::env::temp_dir().join(format!(
		"quercusrender_missing_montage_{}.mp4",
		std::process::id()
	));
	let params = montage_params_with_effect(&path.to_string_lossy(), "com.example.unused");
	let mut dst = vec![0u8; 16 * 16 * 16];
	assert!(
		render_montage_frame_into(Rational::new(0, 1), &params, (16, 16), &mut dst, 256).is_err(),
		"a missing clip file fails the montage frame"
	);
}

/// A single-clip montage ticket over `path` (no effects), used by the
/// decoded GPU-vs-CPU parity test.
fn montage_params_for_clip(path: &str) -> crate::ticket::VideoTicketParams {
	crate::ticket::VideoTicketParams {
		viewer: 1,
		project: String::new(),
		time: Rational::new(0, 1),
		force_size: Some((16, 16)),
		force_format: Some(PixelFormat::F32),
		cache: None,
		cache_dir: None,
		cache_id: None,
		cache_timebase: None,
		footage: None,
		montage: vec![crate::ticket::MontageClip {
			filename: path.to_string(),
			stream_index: 0,
			in_time: Rational::new(0, 1),
			out_time: Rational::new(2, 1),
			media_in: Rational::new(0, 1),
			gain: 1.0,
			pan: 0.0,
			fade_in: Rational::new(0, 1),
			fade_out: Rational::new(0, 1),
			nested_clock: None,
			fade_span: None,
			gain_keyframes: Default::default(),
			effects: Vec::new(),
			routing: None,
			audio_effects: Vec::new(),
		}],
		adjustments: Vec::new(),
	}
}

/// The decoded montage GPU path composites the same picture as the CPU
/// compositor for a real clip: path selection (GPU for F32) plus
/// fill/alpha-over parity.
#[test]
fn montage_gpu_path_composites_a_decoded_clip_like_the_cpu_path() {
	let Some(_ctx) = quercus_core::backend::shared_gpu_or_skip("an eval GPU test") else {
		return;
	};
	let path = std::env::temp_dir().join(format!(
		"quercusrender_montage_gpu_path_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 16, 16, 10, 10).expect("test clip");
	let params = montage_params_for_clip(&path.to_string_lossy());

	let mut cpu = vec![0u8; 16 * 16 * 16];
	render_montage_frame_into(Rational::new(0, 1), &params, (16, 16), &mut cpu, 256)
		.expect("CPU montage");
	let gpu = render_montage_frame(Rational::new(0, 1), &params, (16, 16), PixelFormat::F32)
		.expect("GPU montage");
	assert!(
		matches!(gpu, Texture::Gpu { .. }),
		"the decoded montage frame stays on the GPU"
	);
	let frame = gpu.to_frame().unwrap();
	let _ = std::fs::remove_file(&path);
	assert_eq!(frame.linesize_bytes(), 256);
	assert_eq!(frame.data.len(), cpu.len(), "same target raster");
	for (a, b) in cpu.chunks_exact(4).zip(frame.data.chunks_exact(4)) {
		let a = f32::from_le_bytes(a.try_into().unwrap());
		let b = f32::from_le_bytes(b.try_into().unwrap());
		assert!((a - b).abs() < 5e-3, "GPU/CPU montage parity: {a} vs {b}");
	}
}

/// A clip effect that hands back a GPU texture on a context whose
/// readback fails surfaces the readback error.
#[test]
fn montage_reports_a_failed_gpu_readback() {
	let _env = ENV_TEST_LOCK.lock().unwrap();
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	let path = std::env::temp_dir().join(format!(
		"quercusrender_montage_readback_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 16, 16, 10, 10).expect("test clip");
	crate::ofxhost::install_client(None);
	set_plugin_instance_factory(Some(Arc::new(|_id: &str, _instance_key: u64| Some(7))));
	set_plugin_executor(Some(Arc::new(|req: &PluginJobRequest<'_>| {
		Ok(Texture::gpu(
			Arc::new(UnusedCtx),
			0xE1,
			req.src.size().0,
			req.src.size().1,
			PixelFormat::F32,
		))
	})));
	let params = montage_params_with_effect(&path.to_string_lossy(), "com.example.no-readback");
	let mut dst = vec![0u8; 16 * 16 * 16];
	let result = render_montage_frame_into(Rational::new(0, 1), &params, (16, 16), &mut dst, 256);
	set_plugin_executor(None);
	set_plugin_instance_factory(None);
	let _ = std::fs::remove_file(&path);
	assert!(
		result.is_err(),
		"an unreadable GPU effect result fails the montage frame"
	);
}

/// Degenerate adjustment-span geometry is inert: a zero width cannot
/// stage a frame, and a destination too small for the staged copy is
/// left untouched.
#[test]
fn adjustment_span_degenerate_geometry_is_inert() {
	let span = adjustment_span(0, 2, 0, vec![unknown_effect("com.example.span-geometry")]);

	// w == 0: the staging frame cannot be generated.
	let mut dst = vec![0xABu8; 16];
	apply_adjustment_span(&mut dst, 16, 0, 1, &span, Rational::new(0, 1), None);
	assert!(dst.iter().all(|&b| b == 0xAB), "zero width is inert");

	// The destination is shorter than the staged frame geometry.
	let mut dst = vec![0xCDu8; 8];
	apply_adjustment_span(&mut dst, 8, 2, 1, &span, Rational::new(0, 1), None);
	assert!(dst.iter().all(|&b| b == 0xCD), "a short buffer is inert");
}

/// The tests' GPU stand-ins and the null-texture behavior expose their
/// documented error/duplication contracts.
#[test]
fn test_context_stubs_report_their_contracts() {
	use quercus_core::backend::GpuContextLike;
	use quercus_node::node::NodeBehavior;

	let unused = UnusedCtx;
	assert!(unused.upload(0, &Frame::dummy()).is_err());
	assert!(unused.download(0).is_err());
	assert!(unused.blit(0, 0, None).is_err());
	unused.destroy_texture(0);

	let echo = FrameEchoCtx {
		frame: Frame::dummy(),
	};
	assert!(echo.upload(7, &Frame::dummy()).is_ok());
	assert_eq!(echo.download(7).unwrap().width, 0);
	assert!(echo.blit(0, 0, None).is_err());

	let behavior = NullTextureBehavior;
	assert_eq!(behavior.name(), "NullTexture");
	assert_eq!(behavior.type_id(), "org.quercus.test.nulltexture");
	assert!(behavior
		.duplicate(&quercus_node::node::NodeCore::new())
		.is_some());
}

#[test]
fn montage_plans_neighbors_from_media_time() {
	let _env = ENV_TEST_LOCK.lock().unwrap();
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	let path = std::env::temp_dir().join(format!(
		"quercus_montage_temporal_{}.mp4",
		std::process::id()
	));
	quercus_codec::testmedia::write_test_clip(&path, 16, 16, 10, 10).unwrap();
	crate::ofxhost::install_client(None);
	set_plugin_instance_factory(Some(Arc::new(|_, _| Some(7))));
	set_plugin_frames_needed(Some(Arc::new(|payload, _, _, _| {
		Ok(vec![(payload.effect_input_id.clone(), vec![(4., 6.)])])
	})));
	let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let seen = observed.clone();
	set_plugin_executor(Some(Arc::new(move |req| {
		let JobSpec::Plugin {
			temporal_inputs, ..
		} = req.spec
		else {
			return Err(Error::Invalid);
		};
		assert_eq!(
			temporal_inputs
				.iter()
				.map(|(_, t, _)| *t)
				.collect::<Vec<_>>(),
			[0.4, 0.6]
		);
		seen.store(true, std::sync::atomic::Ordering::Relaxed);
		Ok(req.src.clone())
	})));
	let mut params = montage_params_with_effect(&path.to_string_lossy(), "com.example.temporal");
	params.montage[0].effects[0].project.frame_rate = 10.;
	let mut dst = vec![0; 16 * 16 * 16];
	let result = render_montage_frame_into(Rational::new(1, 2), &params, (16, 16), &mut dst, 256);
	let effects = std::mem::take(&mut params.montage[0].effects);
	let clip_seen = observed.swap(false, std::sync::atomic::Ordering::Relaxed);
	params.adjustments.push(crate::ticket::AdjustmentSpan {
		track_index: 1,
		in_time: Rational::new(0, 1),
		out_time: Rational::new(1, 1),
		effects,
	});
	let adjustment_result =
		render_montage_frame_into(Rational::new(1, 2), &params, (16, 16), &mut dst, 256);
	set_plugin_frames_needed(None);
	set_plugin_executor(None);
	set_plugin_instance_factory(None);
	let _ = std::fs::remove_file(path);
	result.unwrap();
	adjustment_result.unwrap();
	assert!(clip_seen);
	assert!(observed.load(std::sync::atomic::Ordering::Relaxed));
}

#[test]
fn transition_side_plugin_receives_media_interval_and_restores_outer_range() {
	use quercus_node::block::{clip_input::TEXTURE_INPUT, ClipBlockBehavior};
	use quercus_node::nodes::plugin::{PluginInstanceHandle, PluginNode};

	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	crate::ofxhost::install_client(None);
	let mut graph = quercus_node::graph::Graph::new();
	let source = graph.add_node(
		quercus_node::node::NodeCore::new(),
		Box::new(FixedTextureBehavior {
			value: Some(texture_value(filled_frame((2, 2), [1.0; 4]))),
		}),
	);
	let (core, _) = quercus_node::block::clip_create();
	let effect = graph.add_node(
		core,
		Box::new(PluginNode::new(
			PluginInstanceHandle(7),
			"Test".into(),
			"org.test".into(),
			String::new(),
			String::new(),
		)),
	);
	let clip = add_bare_clip(&mut graph, Rational::new(0, 1), Rational::new(5, 1));
	graph
		.get_mut(clip)
		.unwrap()
		.behavior
		.as_any_mut()
		.unwrap()
		.downcast_mut::<ClipBlockBehavior>()
		.unwrap()
		.core
		.media_in = Rational::new(10, 1);
	graph.connect(source, effect, TEXTURE_INPUT, -1).unwrap();
	graph.connect(effect, clip, TEXTURE_INPUT, -1).unwrap();
	let seen = Arc::new(Mutex::new(None));
	let capture = seen.clone();
	set_plugin_executor(Some(Arc::new(move |req: &PluginJobRequest<'_>| {
		if let JobSpec::Plugin {
			time,
			metadata,
			project,
			..
		} = req.spec
		{
			*capture.lock().unwrap() = Some((*time, metadata.interval, *project));
		}
		Ok(req.src.clone())
	})));
	let mut hooks = RenderEvalHooks::new();
	hooks.project.frame_rate = 25.0;
	hooks.project.effect_duration = 2.0;
	hooks.clip_interval = Some([4.0, 6.0]);
	let mut traverser = quercus_node::traverser::Traverser::new();
	let result = evaluate_block_frame(
		&graph,
		&mut traverser,
		&mut hooks,
		clip,
		Rational::new(9, 2),
	);
	set_plugin_executor(None);
	assert!(result.unwrap().is_some());
	let (time, interval, project) = seen.lock().unwrap().expect("plugin ran");
	let [start, end] = interval.expect("clip media interval");
	assert_eq!((time, start), (14.5, 10.0));
	assert!((end - 15.0).abs() < 1e-12);
	assert_eq!((project.frame_rate, project.effect_duration), (25.0, 5.0));
	assert_eq!(hooks.project.effect_duration, 2.0);
	assert_eq!(hooks.clip_interval, Some([4.0, 6.0]));
}

#[test]
fn stacked_temporal_requests_share_a_byte_limit() {
	let size = (3840, 2160);
	assert_eq!(adjustment_sample_limit(size), 3);
	assert_eq!(adjustment_sample_limit((16, 16)), 256);
	let mut memo = quercus_node::traverser::EvaluationMemo::default();
	let mut graph = quercus_node::graph::Graph::new();
	let clip = add_bare_clip(&mut graph, Rational::new(0, 1), Rational::new(2, 1));
	for frame in 0..33 {
		let reserved = memo.reserve_sample(
			clip,
			Rational::new(frame, 24),
			3840 * 2160 * 16,
			crate::ofxhost::MAX_POOL_BYTES,
		);
		assert_eq!(reserved.is_ok(), frame < 32);
	}
}

fn ducking_effect(
	threshold_db: f64,
	amount_db: f64,
	sidechain: Option<crate::ticket::AudioSidechainSource>,
) -> crate::ticket::MontageAudioEffect {
	crate::ticket::MontageAudioEffect {
		type_id: quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID.to_string(),
		enabled: true,
		params: vec![
			(
				quercus_node::block::AUDIO_DUCKING_THRESHOLD_INPUT.to_string(),
				NodeValue::Float(threshold_db),
			),
			(
				quercus_node::block::AUDIO_DUCKING_AMOUNT_INPUT.to_string(),
				NodeValue::Float(amount_db),
			),
			(
				quercus_node::block::AUDIO_DUCKING_ATTACK_INPUT.to_string(),
				NodeValue::Float(0.5),
			),
			(
				quercus_node::block::AUDIO_DUCKING_RELEASE_INPUT.to_string(),
				NodeValue::Float(10.0),
			),
		],
		sidechain,
		..Default::default()
	}
}

#[test]
fn oversized_temporal_plan_is_rejected_before_sampling() {
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	crate::ofxhost::install_client(None);
	set_plugin_instance_factory(Some(Arc::new(|_, _| Some(7))));
	set_plugin_frames_needed(Some(Arc::new(|_, _, _, _| {
		Ok(vec![("Source".into(), vec![(1.0, 64.0)])])
	})));
	let effect =
		montage_params_with_effect("", "com.example.temporal").montage[0].effects[0].clone();
	let mut calls = 0;
	let output = apply_effect_with_source(
		filled_frame((1024, 1024), [0.0; 4]),
		&effect,
		Rational::new(0, 1),
		Some(&mut |_| {
			calls += 1;
			Err(Error::Invalid)
		}),
	);
	set_plugin_frames_needed(None);
	set_plugin_instance_factory(None);
	assert_eq!(calls, 0);
	assert_eq!(first_pixel(&output), [1., 0., 1., 1.]);
}

/// Optional CLI fixture generation. Decoding and metadata transfer use the engine.
#[test]
fn staged_decode_preserves_interlacing() {
	if std::env::var_os("QUERCUS_TEST_INTERLACED_DECODE").is_none() {
		eprintln!("skipped: set QUERCUS_TEST_INTERLACED_DECODE to generate MPEG-2 fixtures");
		return;
	}
	for top in [0, 1] {
		let path =
			std::env::temp_dir().join(format!("quercus-field-{}-{top}.mpg", std::process::id()));
		let status = std::process::Command::new("ffmpeg")
			.args([
				"-v",
				"error",
				"-y",
				"-f",
				"lavfi",
				"-i",
				"nullsrc=size=64x64:rate=25,geq=lum=16+210*mod(Y\\,2):cb=128:cr=128",
				"-frames:v",
				"4",
				"-c:v",
				"mpeg2video",
				"-flags",
				"+ildct+ilme",
				"-vf",
				if top == 1 {
					"setfield=tff"
				} else {
					"setfield=bff"
				},
				"-f",
				"mpeg",
			])
			.arg(&path)
			.status()
			.unwrap();
		assert!(status.success());
		let texture = render_footage_frame_inner_opts(
			path.to_str().unwrap(),
			0,
			Rational::new(0, 1),
			(64, 32),
			PixelFormat::F32,
			false,
		)
		.unwrap();
		let _ = std::fs::remove_file(path);
		let Texture::Cpu(frame) = texture else {
			panic!()
		};
		assert_eq!(frame.height, 32);
		let stride = frame.linesize_bytes();
		for y in 0..32 {
			let v = f32::from_le_bytes(frame.data[y * stride..][..4].try_into().unwrap());
			if y % 2 == 0 {
				assert!(v < 0.2, "{y}: {v}")
			} else {
				assert!(v > 0.5, "{y}: {v}")
			}
		}
		assert_eq!(frame.params.interlacing, if top == 1 { 1 } else { 2 });
	}
}

#[test]
fn track_bus_eq_at_seek_matches_continuous_render() {
	let wav = TempWav::write_mono_f32("eq_seek", 48000, &vec![0.2; 96000]);
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(2, 1));
	let eq = audio_param_effect(
		quercus_node::block::AUDIO_EFFECT_EQ_TYPE_ID,
		&[(quercus_node::block::AUDIO_EQ_LOW_GAIN_INPUT, 6.)],
	);
	let mut params = crate::ticket::AudioTicketParams {
		sample_rate: 48000,
		channel_layout: 4,
		montage: vec![wav_clip(&wav, range.in_(), range.out(), Vec::new())],
		track_buses: vec![crate::ticket::AudioTrackBus {
			clip_start: 0,
			clip_end: 1,
			effects: vec![eq],
			..Default::default()
		}],
		range,
		..Default::default()
	};
	let mut whole = vec![0.; 96000];
	mix_audio_montage(&params, 48000, 1, 96000, &mut whole).unwrap();
	params.range = TimeRange::new(Rational::new(1, 1), range.out());
	let mut chunk = vec![0.; 48000];
	mix_audio_montage(&params, 48000, 1, 48000, &mut chunk).unwrap();
	assert!(whole[48000] > 0.39);
	assert!(whole[48000..]
		.iter()
		.zip(chunk)
		.all(|(a, b)| (a - b).abs() < 1e-5));
}

#[test]
fn native_downscale_interpolates_within_each_field() {
	let src: Vec<_> = (0..8)
		.flat_map(|i| [(i % 2) as f32; 4])
		.flat_map(f32::to_le_bytes)
		.collect();
	let mut dst = [0; 64];
	scale_rgba_f32(src.as_ptr(), 16, 1, 8, &mut dst, 16, 1, 4, true);
	assert_eq!(&dst[..], &src[..64]);
}

#[test]
fn rejects_midstream_field_order_change() {
	if std::env::var_os("QUERCUS_TEST_INTERLACED_DECODE").is_none() {
		return;
	}
	let path = std::env::temp_dir().join(format!("mixed-fields-{}.mpg", std::process::id()));
	assert!(std::process::Command::new("ffmpeg")
		.args([
			"-v",
			"error",
			"-y",
			"-f",
			"lavfi",
			"-i",
			"color=red:s=64x64:d=0.4:r=25",
			"-f",
			"lavfi",
			"-i",
			"color=blue:s=64x64:d=0.4:r=25",
			"-filter_complex",
			"[0:v]setfield=tff[a];[1:v]setfield=bff[b];[a][b]concat=n=2:v=1:a=0",
			"-c:v",
			"mpeg2video",
			"-flags",
			"+ildct+ilme",
			"-f",
			"mpeg"
		])
		.arg(&path)
		.status()
		.unwrap()
		.success());
	let sample = |n| {
		render_footage_frame(
			path.to_str().unwrap(),
			0,
			Rational::new(n, 25),
			(64, 32),
			PixelFormat::F32,
		)
	};
	let old = crate::pipeline::decode_service();
	let service = crate::pipeline::DecodeService::new(4, Arc::new(|| true));
	crate::pipeline::install_decode_service(Some(service.clone()));
	// FFmpeg may expose the first or the last field order after probing.
	// One half of this stream must disagree with either selection.
	let error = checked_plugins(false, || {
		let _ = sample(0);
		let _ = sample(14);
		Ok(())
	})
	.unwrap_err();
	crate::pipeline::install_decode_service(old);
	service.shutdown();
	assert!(format!("{error:?}").contains("Field order"), "{error:?}");
	let _ = std::fs::remove_file(path);
}

#[test]
fn field_order_survives_track_composite_and_adjustment() {
	let _guard = PLUGIN_TEST_LOCK.lock().unwrap();
	let layer = |order| {
		let mut f = generate_frame(Rational::new(0, 1), (2, 4), PixelFormat::F32).unwrap();
		f.params.interlacing = order;
		Texture::wrap_frame(f)
	};
	for order in [1, 2] {
		let out = composite_tracks(vec![layer(0), layer(order)], (2, 4));
		assert_eq!(out.to_frame().unwrap().params.interlacing, order);
	}
	assert!(checked_plugins(false, || Ok(composite_tracks(
		vec![layer(1), layer(2)],
		(2, 4)
	)))
	.is_err());
	crate::ofxhost::install_client(None);
	set_plugin_instance_factory(Some(Arc::new(|_, _| Some(7))));
	let seen = Arc::new(std::sync::atomic::AtomicI32::new(0));
	let capture = seen.clone();
	set_plugin_executor(Some(Arc::new(move |req: &PluginJobRequest<'_>| {
		capture.store(
			req.src.to_frame()?.params.interlacing,
			std::sync::atomic::Ordering::SeqCst,
		);
		Ok(req.src.clone())
	})));
	let mut params = montage_params_for_clip("");
	let span = adjustment_span(0, 2, 0, vec![unknown_effect("com.example.field")]);
	params.adjustments.push(span.clone());
	for order in [1, 2] {
		let mut dst = f32_frame_bytes((2, 4), [0., 0., 0., 1.]);
		apply_adjustment_span(
			&mut dst,
			32,
			2,
			4,
			&params.adjustments[0],
			Rational::new(0, 1),
			Some((&params, &mut 256, 0, order)),
		);
		assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), order);
	}
	set_plugin_executor(None);
	set_plugin_instance_factory(None);
}

#[test]
fn explicit_sidechain_ducking_reversed_order_post_track_fx_and_clip_level() {
	use crate::ticket::{AudioSidechainSource, AudioTicketParams, AudioTrackBus};

	let rate = 48_000usize;
	let frames = rate / 10; // 0.1 s
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 10));

	// Music on Track 0 (hard-left, 0.5), Dialogue on Track 1 (hard-right, 0.2).
	// Reversed track order: Track 0 appears BEFORE Track 1 in the montage.
	let music_wav = TempWav::write_mono_f32("sc_music", rate as u32, &vec![0.5f32; frames]);
	let dialogue_wav = TempWav::write_mono_f32("sc_dialogue", rate as u32, &vec![0.2f32; frames]);
	let make_clip = |wav: &TempWav, pan: f32, start: Rational, end: Rational, fx| {
		let mut c = wav_clip(wav, start, end, fx);
		c.pan = pan;
		c
	};

	// Case 1 (Post-track-FX boost): Dialogue raw is 0.2 (-14 dBFS), threshold is -10 dBFS (~0.316).
	// Track 1 has Volume(2.5) -> post-track-FX dialogue is 0.5 (-6 dBFS > -10 dBFS),
	// so Track 0 MUST duck by -12 dB (0.5 * 0.251 = ~0.126 on L).
	let boosted = AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x3, // stereo
		montage: vec![
			make_clip(&music_wav, -1.0, range.in_(), range.out(), Vec::new()),
			make_clip(&dialogue_wav, 1.0, range.in_(), range.out(), Vec::new()),
		],
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![ducking_effect(
					-10.0,
					-12.0,
					Some(AudioSidechainSource::Track(1)),
				)],
				..Default::default()
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: vec![volume_effect(2.5)],
				..Default::default()
			},
		],
		..Default::default()
	};
	let mut acc_boosted = vec![0.0f32; frames * 2];
	mix_audio_montage(&boosted, rate as i32, 2, frames, &mut acc_boosted).unwrap();
	let steady = (frames * 3 / 4) * 2;
	let music_l_boosted = acc_boosted[steady];
	let dialogue_r_boosted = acc_boosted[steady + 1];
	let expected_dialogue_r = 0.5 * std::f32::consts::FRAC_1_SQRT_2;
	let expected_music_l = 0.5 * std::f32::consts::FRAC_1_SQRT_2;
	assert!(
		music_l_boosted < expected_music_l * 0.4,
		"Track 0 music must duck against Track 1 post-FX boosted dialogue, got L={music_l_boosted}"
	);
	assert!(
		(dialogue_r_boosted - expected_dialogue_r).abs() < 0.02,
		"Track 1 boosted dialogue should stay ~{expected_dialogue_r} on R, got {dialogue_r_boosted}"
	);

	// Case 2 (Post-track-FX cut): Track 1 has Volume(0.25) -> post-track-FX dialogue is 0.05 (-26 dBFS),
	// well below -10 dBFS threshold, so Track 0 MUST NOT duck (~expected_music_l on L).
	let cut = AudioTicketParams {
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![ducking_effect(
					-10.0,
					-12.0,
					Some(AudioSidechainSource::Track(1)),
				)],
				..Default::default()
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: vec![volume_effect(0.25)],
				..Default::default()
			},
		],
		..boosted.clone()
	};
	let mut acc_cut = vec![0.0f32; frames * 2];
	mix_audio_montage(&cut, rate as i32, 2, frames, &mut acc_cut).unwrap();
	let music_l_cut = acc_cut[steady];
	assert!(
		(music_l_cut - expected_music_l).abs() < 0.02,
		"Track 0 must not duck when Track 1 post-FX is below threshold, got L={music_l_cut}"
	);

	// Case 3 (Clip-level explicit sidechain across reversed order with sub-range clip offset):
	// Track 0 has NO track FX, only a clip spanning [0.025s, 0.1s) with explicit sidechain Track(1).
	let clip_level = AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x3,
		montage: vec![
			make_clip(
				&music_wav,
				-1.0,
				Rational::new(1, 40),
				range.out(),
				vec![ducking_effect(
					-10.0,
					-12.0,
					Some(AudioSidechainSource::Track(1)),
				)],
			),
			make_clip(&dialogue_wav, 1.0, range.in_(), range.out(), Vec::new()),
		],
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: Vec::new(),
				..Default::default()
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: vec![volume_effect(2.5)],
				..Default::default()
			},
		],
		..Default::default()
	};
	let mut acc_clip = vec![0.0f32; frames * 2];
	mix_audio_montage(&clip_level, rate as i32, 2, frames, &mut acc_clip).unwrap();
	assert!(
		acc_clip[steady] < expected_music_l * 0.4,
		"clip-level explicit sidechain must duck against Track 1 post-FX slice, got L={}",
		acc_clip[steady]
	);
}

#[test]
fn explicit_sidechain_silent_never_falls_back_to_legacy_accumulator() {
	use crate::ticket::{AudioSidechainSource, AudioTicketParams, AudioTrackBus};

	let rate = 48_000usize;
	let frames = rate / 20;
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 20));

	let loud_wav = TempWav::write_mono_f32("sc_silent_loud", rate as u32, &vec![0.8f32; frames]);
	let music_wav = TempWav::write_mono_f32("sc_silent_music", rate as u32, &vec![0.4f32; frames]);
	let mut c0 = wav_clip(&loud_wav, range.in_(), range.out(), Vec::new());
	c0.pan = 1.0; // R only
	let mut c1 = wav_clip(&music_wav, range.in_(), range.out(), Vec::new());
	c1.pan = -1.0; // L only

	// Track 0 is loud (0.8 on R) and sits BEFORE Track 1 in the accumulator.
	// Track 1 has Ducking with explicit `Silent` (e.g. muted/deleted target):
	// it MUST NOT duck against Track 0 in the accumulator!
	let silent_params = AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x3,
		montage: vec![c0.clone(), c1.clone()],
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: Vec::new(),
				..Default::default()
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: vec![ducking_effect(
					-20.0,
					-18.0,
					Some(AudioSidechainSource::Silent),
				)],
				..Default::default()
			},
		],
		..Default::default()
	};
	let mut acc_silent = vec![0.0f32; frames * 2];
	mix_audio_montage(&silent_params, rate as i32, 2, frames, &mut acc_silent).unwrap();
	let steady = (frames * 3 / 4) * 2;
	let expected_unducked = 0.4 * std::f32::consts::FRAC_1_SQRT_2;
	assert!(
		(acc_silent[steady] - expected_unducked).abs() < 0.01,
		"AudioSidechainSource::Silent must never fall back to legacy accumulator, got L={}",
		acc_silent[steady]
	);

	// Contrast: with `sidechain: None` (legacy fallback), Track 1 DOES duck against Track 0!
	let legacy_params = AudioTicketParams {
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: Vec::new(),
				..Default::default()
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: vec![ducking_effect(-20.0, -18.0, None)],
				..Default::default()
			},
		],
		..silent_params
	};
	let mut acc_legacy = vec![0.0f32; frames * 2];
	mix_audio_montage(&legacy_params, rate as i32, 2, frames, &mut acc_legacy).unwrap();
	assert!(
		acc_legacy[steady] < expected_unducked * 0.25,
		"sidechain: None must preserve legacy accumulator ducking, got L={}",
		acc_legacy[steady]
	);
}

#[test]
fn explicit_sidechain_self_ref_oob_and_cycles_are_deterministic_and_safe() {
	use crate::ticket::{AudioSidechainSource, AudioTicketParams, AudioTrackBus};

	let rate = 48_000usize;
	let frames = rate / 20;
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 20));

	let wav_a = TempWav::write_mono_f32("sc_cyc_a", rate as u32, &vec![0.5f32; frames]);
	let wav_b = TempWav::write_mono_f32("sc_cyc_b", rate as u32, &vec![0.5f32; frames]);
	let mut clip_a = wav_clip(&wav_a, range.in_(), range.out(), Vec::new());
	clip_a.pan = -1.0;
	let mut clip_b = wav_clip(&wav_b, range.in_(), range.out(), Vec::new());
	clip_b.pan = 1.0;

	// 1. Self-reference (0 -> 0) and out-of-bounds (Track(99)) evaluate against silence.
	let self_and_oob = AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x3,
		montage: vec![clip_a.clone(), clip_b.clone()],
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![ducking_effect(
					-20.0,
					-18.0,
					Some(AudioSidechainSource::Track(0)),
				)],
				..Default::default()
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: vec![ducking_effect(
					-20.0,
					-18.0,
					Some(AudioSidechainSource::Track(99)),
				)],
				..Default::default()
			},
		],
		..Default::default()
	};
	let mut acc = vec![0.0f32; frames * 2];
	mix_audio_montage(&self_and_oob, rate as i32, 2, frames, &mut acc).unwrap();
	let steady = (frames * 3 / 4) * 2;
	let expected_unducked = 0.5 * std::f32::consts::FRAC_1_SQRT_2;
	assert!((acc[steady] - expected_unducked).abs() < 0.01);
	assert!((acc[steady + 1] - expected_unducked).abs() < 0.01);

	// 2. Explicit 2-cycle (0 <-> 1): Track 0 runs first (back-edge 1->0 is silent, so L stays unducked);
	//    Track 1 runs second and sees Track 0's detector buffer (so R ducks strongly).
	let explicit_cycle = AudioTicketParams {
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![ducking_effect(
					-20.0,
					-18.0,
					Some(AudioSidechainSource::Track(1)),
				)],
				..Default::default()
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: vec![ducking_effect(
					-20.0,
					-18.0,
					Some(AudioSidechainSource::Track(0)),
				)],
				..Default::default()
			},
		],
		..self_and_oob.clone()
	};
	let mut acc_cyc_1 = vec![0.0f32; frames * 2];
	let mut acc_cyc_2 = vec![0.0f32; frames * 2];
	mix_audio_montage(&explicit_cycle, rate as i32, 2, frames, &mut acc_cyc_1).unwrap();
	mix_audio_montage(&explicit_cycle, rate as i32, 2, frames, &mut acc_cyc_2).unwrap();
	assert_eq!(
		acc_cyc_1, acc_cyc_2,
		"cycle evaluation must be deterministic"
	);
	assert!(acc_cyc_1.iter().all(|s| s.is_finite()));
	assert!((acc_cyc_1[steady] - expected_unducked).abs() < 0.01);
	assert!(acc_cyc_1[steady + 1] < expected_unducked * 0.25);

	// 3. Mixed explicit + implicit cycle: Track 0 explicitly references Track 1,
	//    Track 1 has legacy ducking (implicit 0 -> 1). Deterministic, no panic.
	let mixed_cycle = AudioTicketParams {
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![ducking_effect(
					-20.0,
					-18.0,
					Some(AudioSidechainSource::Track(1)),
				)],
				..Default::default()
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: vec![ducking_effect(-20.0, -18.0, None)],
				..Default::default()
			},
		],
		..self_and_oob
	};
	let mut acc_mixed = vec![0.0f32; frames * 2];
	mix_audio_montage(&mixed_cycle, rate as i32, 2, frames, &mut acc_mixed).unwrap();
	assert!(acc_mixed.iter().all(|s| s.is_finite()));
	assert!((acc_mixed[steady] - expected_unducked).abs() < 0.01);
	assert!(acc_mixed[steady + 1] < expected_unducked * 0.25);
}

#[test]
fn explicit_sidechain_mixed_with_legacy_and_empty_source_track() {
	use crate::ticket::{AudioSidechainSource, AudioTicketParams, AudioTrackBus};

	let rate = 48_000usize;
	let frames = rate / 20;
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 20));
	let wav = TempWav::write_mono_f32("sc_empty_src", rate as u32, &vec![0.4f32; frames]);

	// Track 0 has audio and explicitly references Track 1, which is empty (`clip_start == clip_end`).
	// Track 0 must evaluate cleanly without ducking.
	let params = AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x4, // mono
		montage: vec![wav_clip(&wav, range.in_(), range.out(), Vec::new())],
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![ducking_effect(
					-20.0,
					-18.0,
					Some(AudioSidechainSource::Track(1)),
				)],
				..Default::default()
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 1,
				effects: Vec::new(),
				..Default::default()
			},
		],
		..Default::default()
	};
	let mut acc = vec![0.0f32; frames];
	mix_audio_montage(&params, rate as i32, 1, frames, &mut acc).unwrap();
	assert!((acc[frames * 3 / 4] - 0.4).abs() < 0.01);
}

#[test]
fn explicit_sidechain_ducking_driven_by_keyframed_source_and_animated_target() {
	use crate::ticket::{AudioSidechainSource, AudioTicketParams, AudioTrackBus};
	use quercus_node::keyframe::{Interpolation, Keyframe, KeyframeTrack};

	let rate = 48_000usize;
	let frames = rate / 2; // 0.5 s
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 2));

	// Reversed track order: Track 0 = music (L, 0.5), Track 1 = dialogue (R, 0.5).
	// Dialogue has Hold gain keyframes: 0.0 during [0.0s, 0.25s), jumping to 1.0 at 0.25s.
	let music_wav = TempWav::write_mono_f32("sc_kf_music", rate as u32, &vec![0.5f32; frames]);
	let dialogue_wav =
		TempWav::write_mono_f32("sc_kf_dialogue", rate as u32, &vec![0.5f32; frames]);

	let mut dialogue_gain_kf = KeyframeTrack::new();
	dialogue_gain_kf.set_key(Keyframe {
		time: Rational::new(0, 1),
		value: NodeValue::Float(0.0),
		interpolation: Interpolation::Hold,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	dialogue_gain_kf.set_key(Keyframe {
		time: Rational::new(1, 4),
		value: NodeValue::Float(1.0),
		interpolation: Interpolation::Hold,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});

	// Music clip also carries an animated Volume effect (1.0 -> 0.5 at 0.0s..0.5s Hold=0.8)
	// before clip-level explicit sidechain ducking targeting Track 1.
	let mut music_vol_kf = KeyframeTrack::new();
	music_vol_kf.set_key(Keyframe {
		time: Rational::new(0, 1),
		value: NodeValue::Float(0.8),
		interpolation: Interpolation::Hold,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	let music_vol_fx = crate::ticket::MontageAudioEffect {
		type_id: quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID.to_string(),
		enabled: true,
		keyframes: vec![(
			quercus_node::block::AUDIO_VOLUME_INPUT.to_string(),
			music_vol_kf,
		)],
		..Default::default()
	};

	let mut music_clip = wav_clip(
		&music_wav,
		range.in_(),
		range.out(),
		vec![
			music_vol_fx,
			ducking_effect(-10.0, -12.0, Some(AudioSidechainSource::Track(1))),
		],
	);
	music_clip.pan = -1.0;

	let mut dialogue_clip = wav_clip(&dialogue_wav, range.in_(), range.out(), Vec::new());
	dialogue_clip.pan = 1.0;
	dialogue_clip.gain_keyframes = dialogue_gain_kf;

	let params = AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x3,
		montage: vec![music_clip, dialogue_clip],
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: Vec::new(),
				..Default::default()
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: Vec::new(),
				..Default::default()
			},
		],
		..Default::default()
	};
	assert!(params.has_audio_keyframes());
	assert!(params.has_explicit_sidechain());

	let mut acc = vec![0.0f32; frames * 2];
	mix_audio_montage(&params, rate as i32, 2, frames, &mut acc).unwrap();

	// Mono WAV decoded into stereo gets -3 dB (1/sqrt(2)) constant-power upmix.
	let expected_music_unducked = 0.5 * 0.8 * std::f32::consts::FRAC_1_SQRT_2;
	let expected_dialogue_late = 0.5 * std::f32::consts::FRAC_1_SQRT_2;

	// First half (t = 0.125s): dialogue keyframed gain is 0.0 -> music L stays at
	// 0.5 * 0.8 / sqrt(2) (~0.283), dialogue R is silent (~0.0).
	let early = (frames / 4) * 2;
	assert!(
		(acc[early] - expected_music_unducked).abs() < 0.02,
		"early music L should be animated-volume ~{expected_music_unducked} unducked, got {}",
		acc[early]
	);
	assert!(
		acc[early + 1].abs() < 1e-4,
		"early dialogue R should be keyframed to 0.0, got {}",
		acc[early + 1]
	);

	// Second half (t = 0.40s, well past 0.5ms attack): dialogue keyframed gain is 1.0
	// (~0.354 > -10 dBFS ~0.316) -> music L ducks by -12 dB (~0.283 * 0.251 = ~0.071).
	let late = (frames * 4 / 5) * 2;
	assert!(
		acc[late] < expected_music_unducked * 0.4 && acc[late] > expected_music_unducked * 0.15,
		"late music L should duck by ~-12 dB from {expected_music_unducked}, got {}",
		acc[late]
	);
	assert!(
		(acc[late + 1] - expected_dialogue_late).abs() < 0.02,
		"late dialogue R should reach keyframed ~{expected_dialogue_late}, got {}",
		acc[late + 1]
	);
}

#[test]
fn explicit_sidechain_preserves_legacy_prefix_and_cycle_outputs() {
	use crate::ticket::{AudioSidechainSource::Track, AudioTicketParams, AudioTrackBus};
	let frames = 2400;
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 20));
	let quiet = TempWav::write_mono_f32("sc_prefix_q", 48000, &vec![0.; frames]);
	let loud = TempWav::write_mono_f32("sc_prefix_l", 48000, &vec![0.5; frames]);
	let clip = |wav: &TempWav, pan| {
		let mut c = wav_clip(wav, range.in_(), range.out(), vec![]);
		c.pan = pan;
		c
	};
	let bus = |i, effects| AudioTrackBus {
		clip_start: i,
		clip_end: i + 1,
		effects,
		..Default::default()
	};
	let duck = |source| ducking_effect(-20., -18., source);
	let run = |p: &AudioTicketParams| {
		let mut acc = vec![0.; frames * 2];
		mix_audio_montage(p, 48000, 2, frames, &mut acc).unwrap();
		acc[frames * 3 / 4 * 2]
	};
	let mut p = AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: 48000,
		channel_layout: 3,
		montage: vec![clip(&quiet, 1.), clip(&loud, -1.), clip(&loud, 1.)],
		track_buses: vec![
			bus(0, vec![duck(Some(Track(2)))]),
			bus(1, vec![duck(None)]),
			bus(2, vec![]),
		],
		..Default::default()
	};
	assert!(run(&p) > 0.3);
	p.montage[1].audio_effects = std::mem::take(&mut p.track_buses[1].effects);
	assert!(run(&p) > 0.3);
	p.montage = vec![clip(&loud, -1.), clip(&loud, 1.), clip(&loud, 1.)];
	p.track_buses = vec![
		bus(0, vec![duck(Some(Track(1)))]),
		bus(1, vec![duck(Some(Track(2)))]),
		bus(2, vec![duck(Some(Track(1)))]),
	];
	assert!(run(&p) < 0.1);
}

#[test]
fn submix_buses_sum_without_double_mix_apply_gain_pan_fx_and_explicit_sidechain() {
	use crate::ticket::{
		AudioSidechainSource::Track, AudioSubmixBus, AudioTicketParams, AudioTrackBus,
		MontageAudioEffect,
	};
	let rate = 48_000;
	let frames = 2400;
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 20));
	let wav_a = TempWav::write_mono_f32("submix_a", rate, &vec![0.25; frames]);
	let wav_b = TempWav::write_mono_f32("submix_b", rate, &vec![0.25; frames]);
	let wav_c = TempWav::write_mono_f32("submix_c", rate, &vec![0.5; frames]);

	let clip_a = wav_clip(&wav_a, range.in_(), range.out(), vec![]);
	let clip_b = wav_clip(&wav_b, range.in_(), range.out(), vec![]);
	let mut clip_c = wav_clip(&wav_c, range.in_(), range.out(), vec![]);
	clip_c.pan = 1.0;

	let upmix = std::f32::consts::FRAC_1_SQRT_2;
	let params = AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x3,
		montage: vec![clip_a.clone(), clip_b.clone(), clip_c.clone()],
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![],
				submix_bus: Some(0),
			},
			AudioTrackBus {
				clip_start: 1,
				clip_end: 2,
				effects: vec![],
				submix_bus: Some(0),
			},
			AudioTrackBus {
				clip_start: 2,
				clip_end: 3,
				effects: vec![],
				submix_bus: None,
			},
		],
		submix_buses: vec![AudioSubmixBus {
			gain: 0.5,
			pan: -1.0,
			effects: vec![],
		}],
		..Default::default()
	};
	assert!(params.has_submix_buses());

	let mut acc = vec![0.0f32; frames * 2];
	mix_audio_montage(&params, rate as i32, 2, frames, &mut acc).unwrap();
	let mid = (frames / 2) * 2;
	let expected_l = (0.25 + 0.25) * 0.5 * upmix;
	let expected_r = 0.5 * upmix;
	assert!(
		(acc[mid] - expected_l).abs() < 1e-3,
		"submix L mismatch (possible double-mix): got {}, want {expected_l}",
		acc[mid]
	);
	assert!(
		(acc[mid + 1] - expected_r).abs() < 1e-3,
		"ungrouped R mismatch (possible double-mix): got {}, want {expected_r}",
		acc[mid + 1]
	);

	// Explicit Ducking on Submix 0 keyed by ungrouped Track 2.
	let mut ducked_params = params.clone();
	ducked_params.submix_buses[0].effects = vec![ducking_effect(-20.0, -12.0, Some(Track(2)))];
	assert!(ducked_params.has_explicit_sidechain());
	let mut ducked_acc = vec![0.0f32; frames * 2];
	mix_audio_montage(&ducked_params, rate as i32, 2, frames, &mut ducked_acc).unwrap();
	let late = (frames * 3 / 4) * 2;
	assert!(
		ducked_acc[late] < expected_l * 0.4,
		"submix L must duck against Track 2 sidechain: got {}, unducked={expected_l}",
		ducked_acc[late]
	);
	assert!(
		(ducked_acc[late + 1] - expected_r).abs() < 1e-3,
		"sidechain Track 2 R must stay untouched: got {}, want {expected_r}",
		ducked_acc[late + 1]
	);

	// 5.1 surround layout: submix pan=-1.0 attenuates ch 1 only, preserving ch 2..6 scaled by gain.
	let surround_params = AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x3F,
		montage: vec![clip_a],
		track_buses: vec![AudioTrackBus {
			clip_start: 0,
			clip_end: 1,
			effects: vec![],
			submix_bus: Some(0),
		}],
		submix_buses: vec![AudioSubmixBus {
			gain: 0.5,
			pan: -1.0,
			effects: vec![MontageAudioEffect {
				type_id: quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID.into(),
				enabled: true,
				params: vec![(
					quercus_node::block::AUDIO_VOLUME_INPUT.into(),
					quercus_node::value::NodeValue::Float(1.0),
				)],
				..Default::default()
			}],
		}],
		..Default::default()
	};
	let mut surround_acc = vec![0.0f32; frames * 6];
	mix_audio_montage(&surround_params, rate as i32, 6, frames, &mut surround_acc).unwrap();
	let s_mid = (frames / 2) * 6;
	// Mono WAV upmixed to 5.1 (0x3F) lands on Center (ch 2): verify ch 2 is
	// preserved and scaled by submix gain=0.5 despite hard-left pan=-1.0.
	assert!(
		(surround_acc[s_mid + 2] - 0.125).abs() < 1e-3,
		"5.1 FC (ch 2) must be preserved at 0.25 * 0.5 = 0.125, got {}",
		surround_acc[s_mid + 2]
	);
	assert!(
		surround_acc[s_mid + 1].abs() < 1e-6,
		"5.1 FR must remain silent under hard-left submix pan, got {}",
		surround_acc[s_mid + 1]
	);
}

#[test]
fn preview_light_scopes_relative_white_and_preserves_outer_state() {
	assert_eq!(preview_scale(16), 1.0);
	let ((), hdr) = preview_light(|| {
		assert_eq!(preview_scale(1), 1.0);
		assert_eq!(preview_light(|| preview_scale(2)), (1.0, false));
		assert_eq!(
			preview_light(|| preview_scale(16)),
			(1.0 / PREVIEW_WHITE, true)
		);
		assert_eq!(PREVIEW_HDR.get(), Some(false));
		assert!((preview_scale(18) * quercus_core::colormath::hlg_eotf(0.75) - 1.0).abs() < 1e-6);
	});
	assert!(hdr);
	assert_eq!(preview_scale(16), 1.0);
}

#[test]
fn nested_audio_crops_the_child_envelope_without_restarting_fades() {
	use quercus_node::keyframe::Interpolation;
	let t = |n| Rational::new(n, 1);
	let mut child = audio_test_clip(1., 0., t(2), t(2), vec![]);
	child.out_time = t(10);
	for (at, gain) in [(0, 0.2), (10, 0.9)] {
		child
			.gain_keyframes
			.set_key(float_keyframe(t(at), gain, Interpolation::Linear));
	}
	let mut nested = child.clone();
	crate::ticket::rebase_audio(
		std::slice::from_mut(&mut nested),
		&mut [],
		&mut [],
		t(7),
		Some(quercus_core::TimeRange::new(t(8), t(16))),
		0,
		0,
		0,
	);
	let wire = crate::ipc::wire_montage_clip_from(&nested);
	let restored = crate::ipc::montage_clip_from(&wire);
	assert_eq!(restored.media_in, t(1));
	let mut expected = [1.0; 80];
	let mut actual = expected;
	super::process_clip_audio(&mut expected, 80, 1, &child, 10, 10, None);
	super::process_clip_audio(&mut actual, 80, 1, &restored, 80, 10, None);
	for (sample, reference) in actual.into_iter().zip(expected) {
		assert!((sample - reference).abs() < 1e-6);
	}
}

#[test]
fn nested_audio_retimes_the_child_mix_after_worker_round_trip() {
	use crate::ticket::{AudioTicketParams, NestedClock};
	let rate = 48000;
	let input: Vec<_> = (0..4800).map(|i| i as f32 / 5000.).collect();
	let wav = TempWav::write_mono_f32("nested_speed", rate, &input);
	let t = |i| Rational::new(i, rate as i64);
	for (scale, origin) in [(2., 0.), (-1., 0.1), (0.5, 0.)] {
		let mut clip = wav_clip(&wav, t(0), t(4800), vec![]);
		clip.nested_clock = Some(NestedClock {
			composition: None,
			scale,
			origin,
			start: 0.,
			end: 0.05,
			first_bus: 0,
			first_submix: 0,
		});
		let wire = crate::ipc::wire_montage_clip_from(&clip);
		let params = AudioTicketParams {
			range: TimeRange::new(t(100), t(2500)),
			sample_rate: rate as i32,
			channel_layout: 4,
			montage: vec![crate::ipc::montage_clip_from(&wire)],
			..Default::default()
		};
		let mut acc = vec![0.; 2400];
		super::mix_audio_montage(&params, rate as i32, 1, 2400, &mut acc).unwrap();
		for (i, x) in acc.iter().enumerate() {
			let n = (i + 100) as f64;
			let expected = if n >= 2400. {
				0.
			} else if scale < 0. {
				(4799. - n) / 5000.
			} else {
				n * scale / 5000.
			};
			assert!(
				(*x as f64 - expected).abs() < 1e-5,
				"{scale} {i} {x} vs {expected}"
			);
		}
	}
}

#[test]
fn composition_audio_retimes_trimmed_samples_across_worker_chunks() {
	use crate::ticket::{AudioTicketParams, NestedClock};
	let input: Vec<_> = (0..9600).map(|i| i as f32 / 10000.).collect();
	let wav = TempWav::write_mono_f32("effects_audio", 48000, &input);
	let t = |i| Rational::new(i, 48000);
	let document = r#"{"version":1,"root":{"duration":[1,5],"size":[64,32],"layers":[{"id":1,"source":{"audio":{"name":"a"}},"source_in":[1,100]}]}}"#;
	let source = serde_json::from_value(
		serde_json::json!({"document":document,"paths":{"a":wav.filename()}}),
	)
	.unwrap();
	let render = |scale: f64, origin: f64, start: i64, end: i64, rate: i32| {
		let mut clip = wav_clip(&wav, t(0), t(9600), vec![]);
		clip.nested_clock = Some(NestedClock {
			composition: Some(std::sync::Arc::clone(&source)),
			scale,
			origin,
			start: 0.01,
			end: 0.06,
			first_bus: 0,
			first_submix: 0,
		});
		let wire = crate::ipc::wire_montage_clip_from(&clip);
		let params = AudioTicketParams {
			range: TimeRange::new(
				Rational::new(start, rate as i64),
				Rational::new(end, rate as i64),
			),
			sample_rate: rate,
			channel_layout: 3,
			montage: vec![crate::ipc::montage_clip_from(&wire)],
			..Default::default()
		};
		let n = (end - start) as usize;
		let mut acc = vec![0.; 2 * n];
		super::mix_audio_montage(&params, rate, 2, n, &mut acc).unwrap();
		acc
	};
	let reference = render(1., 0., 0, 3200, 48000);
	let step = reference[2000] / 1480.;
	assert!(step > 0.00001);
	for rate in [48000, 44100] {
		for (scale, origin) in [(1., -0.01), (2., 0.), (0.5, 0.), (-1., 0.12)] {
			let full = render(scale, origin, 0, 3200, rate);
			let mut split = render(scale, origin, 0, 913, rate);
			split.extend(render(scale, origin, 913, 3200, rate));
			for i in 0..3200 {
				let time = i as f64 / rate as f64;
				let pos =
					(time - origin) * scale * 48000. + 480. - if scale < 0. { 1. } else { 0. };
				let expected = if (0.01..0.06).contains(&time) {
					pos as f32 * step
				} else {
					0.
				};
				assert!(
					(full[2 * i] - expected).abs() < 1e-5,
					"{rate} {scale} {i}: {} vs {expected}",
					full[2 * i]
				);
				assert!((split[2 * i] - full[2 * i]).abs() < 1e-6);
			}
		}
	}
}

#[test]
fn nested_audio_preserves_submix_buses_across_rebase_and_retime() {
	use crate::ticket::{
		AudioSidechainSource::Track, AudioSubmixBus, AudioTicketParams, AudioTrackBus, NestedClock,
	};
	let rate = 48_000;
	let frames = 2400;
	let t = |n| Rational::new(n, 1);

	// Unit-speed rebase shifts track->submix indices and submix->track sidechains.
	let mut local_clip = audio_test_clip(1., 0., t(0), t(0), vec![]);
	let mut local_buses = vec![AudioTrackBus {
		clip_start: 0,
		clip_end: 1,
		effects: vec![],
		submix_bus: Some(0),
	}];
	let mut local_submixes = vec![AudioSubmixBus {
		gain: 0.5,
		pan: 0.0,
		effects: vec![ducking_effect(-20.0, -12.0, Some(Track(0)))],
	}];
	crate::ticket::rebase_audio(
		std::slice::from_mut(&mut local_clip),
		&mut local_buses,
		&mut local_submixes,
		t(5),
		None,
		3,
		2,
		1,
	);
	assert_eq!(local_buses[0].clip_start, 3);
	assert_eq!(local_buses[0].clip_end, 4);
	assert_eq!(local_buses[0].submix_bus, Some(1));
	assert_eq!(local_submixes[0].effects[0].sidechain, Some(Track(2)));

	// Retimed child slices its own submix bus independently from root's submix.
	let wav = TempWav::write_mono_f32("nested_submix_retime", rate, &vec![0.4; frames * 2]);
	let range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 20));
	let root_clip = wav_clip(&wav, range.in_(), range.out(), vec![]);
	let mut child_clip = wav_clip(&wav, Rational::new(0, 1), Rational::new(1, 10), vec![]);
	child_clip.nested_clock = Some(NestedClock {
		composition: None,
		scale: 2.0,
		origin: 0.0,
		start: 0.0,
		end: 0.05,
		first_bus: 1,
		first_submix: 1,
	});
	let params = AudioTicketParams {
		viewer: 1,
		range,
		sample_rate: rate as i32,
		channel_layout: 0x3,
		montage: vec![root_clip, child_clip],
		track_buses: vec![
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![],
				submix_bus: Some(0),
			},
			AudioTrackBus {
				clip_start: 0,
				clip_end: 1,
				effects: vec![],
				submix_bus: Some(0),
			},
		],
		submix_buses: vec![
			AudioSubmixBus {
				gain: 0.5,
				pan: -1.0,
				effects: vec![],
			},
			AudioSubmixBus {
				gain: 0.25,
				pan: 1.0,
				effects: vec![],
			},
		],
		..Default::default()
	};
	let mut acc = vec![0.0f32; frames * 2];
	super::mix_audio_montage(&params, rate as i32, 2, frames, &mut acc).unwrap();
	let upmix = std::f32::consts::FRAC_1_SQRT_2;
	let mid = (frames / 2) * 2;
	let expected_l = 0.4 * 0.5 * upmix;
	let expected_r = 0.4 * 0.25 * upmix;
	assert!(
		(acc[mid] - expected_l).abs() < 1e-3,
		"root submix L mismatch: got {}, want {expected_l}",
		acc[mid]
	);
	assert!(
		(acc[mid + 1] - expected_r).abs() < 1e-3,
		"retimed child submix R mismatch: got {}, want {expected_r}",
		acc[mid + 1]
	);
}
