use super::*;

impl RenderEvalHooks {
	/// A hook set with every optional hook unset (`use_cache` off).
	pub fn new() -> Self {
		Self {
			clip_interval: None,
			project: ProjectMetadata::default(),
			use_cache: false,
			ticket: None,
			frame_size: None,
			sequence_size: None,
			still_extent: None,
			still_path: HashSet::new(),
			layer_progress: None,
			adjustment: None,
			stack: None,
			sequence_stack: None,
			nested_frame: None,
		}
	}

	/// C++ process_color_transform: apply the job's OCIO processor to the
	/// input texture. A CPU frame converts in place (the real OCIO
	/// `convert_frame`); a GPU input gets the same transform baked into a
	/// 3D LUT and applied by the GPU LUT pass (M2: color management is
	/// never skipped), with a readback+convert+re-upload fallback for
	/// exotic processors. An invalid processor passes the input through
	/// unchanged (C++ creates processors non-fatally); a non-texture input
	/// is `Error::Invalid`.
	pub(crate) fn process_color_transform_job(
		&mut self,
		payload: &ColorTransformJobPayload,
	) -> Result<Texture> {
		let NodeValue::Texture(handle) = &payload.input else {
			return Err(Error::Invalid);
		};
		if handle.ctx.is_null() {
			return Err(Error::Invalid);
		}
		let tex = (unsafe { quercus_node::handle::get_checked::<Texture>(handle) })
			.cloned()
			.ok_or(Error::Invalid)?;
		if !payload.color_processor.is_valid() {
			// No valid processor (no default config, LUT load failure):
			// pass the input through, mirroring the C++ non-fatal
			// processor creation.
			return Ok(tex);
		}
		let mut tex = tex;
		if let Texture::Cpu(frame) = &mut tex {
			// The CPU leg converts in place (real OCIO `convert_frame`).
			payload
				.color_processor
				.convert_frame(std::sync::Arc::make_mut(frame))?;
			return Ok(tex);
		}
		// GPU leg: bake the processor into a 3D LUT and run the GPU color
		// pass (no readback). Fall back to an explicit readback + CPU
		// conversion + re-upload when the processor cannot be baked or the
		// texture's context is not a real GPU context.
		let (token, ctx, width, height) = match &tex {
			Texture::Gpu {
				token,
				ctx,
				width,
				height,
				..
			} => (*token, ctx.clone(), *width, *height),
			// Imported planar frames never reach node processing (the
			// footage path resolves them first); pass through defensively.
			Texture::Cpu(_) | Texture::Planar(_) => return Ok(tex),
		};
		let concrete = ctx
			.as_any()
			.and_then(|a| a.downcast_ref::<quercus_core::backend::GpuContext>());
		if let Some(concrete) = concrete {
			if let Some(lut) = color_transform_lut(&payload.color_processor) {
				if let Ok(dst) =
					concrete.apply_color_lut(token, &payload.color_processor.cache_id(), &lut)
				{
					return Ok(Texture::gpu(ctx, dst, width, height, PixelFormat::F32));
				}
			}
			let mut frame = tex.to_frame()?;
			payload.color_processor.convert_frame(&mut frame)?;
			let dst = concrete.create_texture(frame.width, frame.height)?;
			concrete.upload(dst, &frame)?;
			return Ok(Texture::gpu(
				ctx,
				dst,
				frame.width,
				frame.height,
				PixelFormat::F32,
			));
		}
		let mut frame = tex.to_frame()?;
		payload.color_processor.convert_frame(&mut frame)?;
		Ok(Texture::wrap_frame(frame))
	}

	/// C++ process_frame_generation: fill the destination with a generated
	/// F32 frame (transparent black for now).
	///
	/// Only the `generation_fills_cpu_texture` unit test drives this today;
	/// the live eval path uses the shader/graph hooks instead.
	#[allow(dead_code)]
	pub(crate) fn process_frame_generation(
		&mut self,
		destination: &mut Texture,
		time: Rational,
	) -> Result<()> {
		let Texture::Cpu(frame) = destination else {
			return Err(Error::Failed(
				"frame generation on GPU deferred: CPU path only this pass".into(),
			));
		};
		let generated = generate_frame(time, (frame.width, frame.height), frame.format)?;
		*frame = std::sync::Arc::new(Frame {
			data: generated.data,
			timestamp: time,
			..**frame
		});
		Ok(())
	}

	/// C++ process_plugin_job: dispatch through the single OFX host
	/// process when one is installed (M3), else through the in-process
	/// plugin executor (the quercusplugin render driver; dependency
	/// inversion). A missing host/executor or a failed render yields a
	/// purple failure frame instead of aborting the graph, matching
	/// pluginjob.cpp's fallback.
	///
	/// `src` is the texture the plugin renders against (the caller picks
	/// the job's effect input, else the first clip texture, else a dummy
	/// 1×1); `spec` must be a [`JobSpec::Plugin`] — any other variant
	/// returns `Error::Invalid`. The job's `size` comes from `src`.
	/// Missing connected masks and non-plugin specs are errors. Other failures
	/// supply a diagnostic texture and are tracked by the frame evaluator.
	pub(crate) fn process_plugin_job(&mut self, src: Texture, spec: &JobSpec) -> Result<Texture> {
		let JobSpec::Plugin {
			instance,
			type_id,
			time,
			effect_input_id,
			inputs,
			temporal_inputs: _,
			metadata,
			values,
			animations: _,
			project: _,
		} = spec
		else {
			return Err(Error::Invalid);
		};
		if !metadata.mask_aspects.is_empty() {
			if let Some(missing) = metadata
				.mask_aspects
				.keys()
				.find(|name| !inputs.iter().any(|(key, t)| key == *name && !t.is_dummy()))
			{
				let reason = format!("Missing frame for connected mask {missing}");
				plugin_failure(type_id, &reason);
				return Err(Error::Failed(reason));
			}
		}
		note_context(type_id);
		let size = src.size();
		if let Some(host) = crate::ofxhost::client() {
			// Graph evaluation derives src from the named input or the first
			// input. The worker already resolves those slots in the same order.
			// Keep explicit sources for standalone jobs with no named inputs.
			let wire_src = if inputs.is_empty() {
				&src
			} else {
				&Texture::dummy()
			};
			return match host.submit(spec, wire_src) {
				Ok(frame) => Ok(Texture::wrap_frame(frame)),
				Err(err) => {
					plugin_failure(type_id, &err);
					eprintln!(
						"OFX host job {type_id} (instance {instance}) at t={time}s failed: {err:#}"
					);
					Ok(purple_frame(Rational::from_double(*time), size))
				}
			};
		}
		let Some(executor) = plugin_executor() else {
			plugin_failure(type_id, "OFX executor unavailable");
			return Ok(purple_frame(Rational::from_double(*time), size));
		};
		let _ = (instance, type_id, effect_input_id, inputs, values);
		match executor(&PluginJobRequest { spec, src }) {
			Ok(texture) => Ok(texture),
			Err(err) => {
				plugin_failure(type_id, &err);
				eprintln!("plugin instance {instance} render at t={time}s failed: {err:#}");
				Ok(purple_frame(Rational::from_double(*time), size))
			}
		}
	}

	/// C++ process_video_cache_job: read the frame the cache wrote at
	/// `payload.path` through the disk frame-cache container
	/// ([`crate::frameio`]). A missing or unreadable file is an `Err` —
	/// the caller then substitutes the job's fallback value. The
	/// payload's request time is already spelled into `path` (the cache
	/// writes one file per frame), so the read itself ignores it.
	fn process_cache_job(&mut self, payload: &CacheJobPayload) -> Result<Texture> {
		let frame = crate::frameio::load_cache_frame(&payload.path)?;
		Ok(Texture::wrap_frame(frame))
	}

	/// Resolve one texture-channel value in place (the C++ JobEngine's
	/// per-value walk): a boxed [`Job`] recurses into its own inputs and
	/// runs, then the box is replaced by the resulting texture; a genuine
	/// texture — or any non-texture value — passes through untouched.
	/// `depth` bounds the nesting; `in_flight` holds the job boxes on the
	/// current walk so a job reachable from itself stops instead of
	/// recursing forever (the C++ `resolved_texture_cache_`
	/// de-duplication, kept as a path set so the same handle reached from
	/// two rows still resolves per row).
	pub(crate) fn resolve_value(
		&mut self,
		value: &mut NodeValue,
		depth: usize,
		in_flight: &mut HashSet<usize>,
	) {
		self.resolve_value_in_graph(value, depth, in_flight, None);
	}

	pub(crate) fn resolve_value_in_graph(
		&mut self,
		value: &mut NodeValue,
		depth: usize,
		in_flight: &mut HashSet<usize>,
		context: Option<(
			&quercus_node::graph::Graph,
			quercus_node::id::NodeId,
			&mut quercus_node::traverser::EvaluationMemo,
		)>,
	) {
		/// Job-nesting recursion ceiling (defensive; real graphs nest a
		/// generator job inside a merge job and stop there).
		const MAX_JOB_DEPTH: usize = 64;
		if depth >= MAX_JOB_DEPTH {
			return;
		}
		let NodeValue::Texture(handle) = value else {
			return;
		};
		if handle.ctx.is_null() {
			return;
		}
		let key = handle.ctx as usize;
		if !in_flight.insert(key) {
			return;
		}
		let job = (unsafe { quercus_node::jobs::job_ref(handle) }).cloned();
		if let Some(job) = job {
			if let Some(resolved) = self.process_job(&job, depth + 1, in_flight, context) {
				*value = resolved;
			}
		}
		in_flight.remove(&key);
	}

	/// Run one resolved [`Job`] (the C++ `process_*` virtual, dispatched on
	/// the payload type). `None` when the job produced no replacement
	/// value — the row then keeps its box.
	fn process_job(
		&mut self,
		job: &Job,
		depth: usize,
		in_flight: &mut HashSet<usize>,
		context: Option<(
			&quercus_node::graph::Graph,
			quercus_node::id::NodeId,
			&mut quercus_node::traverser::EvaluationMemo,
		)>,
	) -> Option<NodeValue> {
		match job {
			Job::FootageJob(payload) => self.process_footage_job_value(payload),
			Job::ShaderJob(payload) => {
				Some(self.process_shader_job_value(payload, depth, in_flight))
			}
			Job::PluginJob(payload) => {
				self.process_plugin_job_value_in_graph(payload, depth, in_flight, context)
			}
			Job::ColorTransformJob(payload) => {
				Some(self.process_color_transform_job_value(payload, depth, in_flight))
			}
			Job::CacheJob(payload) => Some(self.process_cache_job_value(payload, depth, in_flight)),
		}
	}

	/// Resolve one footage job (C++ FootageJob processing in
	/// jobmanager.cpp): decode the frame at the job's request time and
	/// replace the box with the resulting texture. `None` on a decode
	/// failure — the row keeps its box, so the failure stays visible and
	/// is retried rather than cached as a hole.
	pub(crate) fn process_footage_job_value(
		&mut self,
		payload: &FootageJobPayload,
	) -> Option<NodeValue> {
		// Keep the entire source, including pixels outside the sequence, until
		// the first transform. Reuse the single decoded texture at every time.
		let (size, time) = if self.still_extent.is_some() {
			((0, 0), Rational::new(0, 1))
		} else {
			(self.frame_size.unwrap_or((0, 0)), payload.time)
		};
		match render_footage_frame(
			&payload.filename,
			payload.stream_index,
			time,
			size,
			PixelFormat::F32,
		) {
			Ok(texture) => Some(texture_value(texture)),
			Err(err) => {
				eprintln!("footage job decode failed: {err:#}");
				None
			}
		}
	}

	/// Resolve one shader job (C++ ShaderJob processing in jobmanager.cpp):
	/// recurse into the param row's job boxes (the generator layer of an
	/// `mrg` chain), execute the pass, and replace the box with the result
	/// texture. A failed or un-runnable job falls back to the effect input
	/// texture from the now-resolved param row (a pass-through — C++ leaves
	/// the failed shader's output as its input). OCIO grading jobs instead
	/// retry through the real CPU F32 processor and report a frame error if
	/// that also fails; a row without the effect input resolves to
	/// `NodeValue::None`.
	///
	/// `payload` is the shader job whose `params` row is resolved in place;
	/// `depth`/`in_flight` are the recursion state, and each param value is
	/// resolved at the same `depth` (nested payload recursion happens inside
	/// [`Self::resolve_value`]/[`Self::process_shader_job`]). Returns the
	/// rendered texture, a CPU grading result, the effect-input value, or
	/// `NodeValue::None`.
	pub(super) fn process_shader_job_value(
		&mut self,
		payload: &ShaderJobPayload,
		depth: usize,
		in_flight: &mut HashSet<usize>,
	) -> NodeValue {
		let mut payload = payload.clone();
		for value in payload.params.values_mut() {
			self.resolve_value(value, depth, in_flight);
		}
		if payload.type_id == "org.olivevideoeditor.Olive.text3"
			&& payload.shader_id == "cpu_present"
		{
			return self
				.process_text_presentation_job(&payload)
				.map(texture_value)
				.unwrap_or(NodeValue::None);
		}
		let placement = self.still_extent.filter(|_| payload.type_id == "org.olivevideoeditor.Olive.transform");
		if let Some(extent) = placement {
			self.map_still(&mut payload, extent);
		}
		match self.process_shader_job(&payload) {
			Some(texture) => {
				if placement.is_some() {
					self.still_extent = None;
				}
				texture_value(texture)
			}
			None => {
				if let Some((_, style)) = OCIO_GRADING_STUBS
					.iter()
					.find(|(id, _)| *id == payload.type_id)
					.copied()
				{
					return match Self::process_ocio_grading_cpu(&payload, style) {
						Ok(texture) => texture_value(texture),
						Err(err) => {
							eprintln!("OCIO grading shader and CPU fallback failed: {err:#}");
							plugin_failure(&payload.type_id, format!("OCIO grading failed: {err}"));
							NodeValue::None
						}
					};
				}
				payload
					.params
					.get(&payload.effect_input)
					.cloned()
					.unwrap_or(NodeValue::None)
			}
		}
	}

	pub(super) fn process_ocio_grading_cpu(
		payload: &ShaderJobPayload,
		style: quercus_core::color::GradingStyle,
	) -> Result<Texture> {
		let Some(NodeValue::Texture(handle)) = payload.params.get(&payload.effect_input) else {
			return Err(Error::Invalid);
		};
		let texture = (unsafe { quercus_node::handle::get_checked::<Texture>(handle) })
			.cloned()
			.ok_or(Error::Invalid)?;
		let mut frame = texture.to_frame()?;
		if grading_scalar(payload, "ocio_grading_primary_localBypass")?.unwrap_or(0.0) != 0.0 {
			return Ok(Texture::wrap_frame(frame));
		}
		if frame.format != PixelFormat::F32 || frame.channels != 4 {
			return Err(Error::Failed(
				"OCIO grading CPU fallback requires an F32 RGBA frame".into(),
			));
		}
		let processor = quercus_core::color::ColorProcessor::create_grading_primary(style)
			.filter(|p| p.is_valid())
			.ok_or_else(|| Error::Failed("OCIO grading processor is unavailable".into()))?;
		let cpu = processor
			.processor()
			.and_then(|p| p.default_cpu_processor().ok())
			.ok_or_else(|| Error::Failed("OCIO grading CPU processor is unavailable".into()))?;
		#[allow(deprecated)]
		let property = cpu.get_dynamic_property(3).ok_or_else(|| {
			Error::Failed("OCIO grading CPU dynamic property is unavailable".into())
		})?;
		let mut values = property
			.grading_primary_value()
			.map_err(|err| Error::Failed(format!("OCIO grading values: {err}")))?;
		// The payload holds shader uniforms. Undo OCIO's precomputation
		// before setting the dynamic CPU property.
		for (target, key, master) in [
			(&mut values.brightness, "ocio_grading_primary_brightness", 0.0),
			(&mut values.contrast, "ocio_grading_primary_contrast", 1.0),
			(&mut values.gamma, "ocio_grading_primary_gamma", 1.0),
			(&mut values.offset, "ocio_grading_primary_offset", 0.0),
			(&mut values.exposure, "ocio_grading_primary_exposure", 0.0),
		] {
			let Some(rgb) = grading_vec3(payload, key)? else { continue };
			let positive = matches!(key, "ocio_grading_primary_exposure" | "ocio_grading_primary_gamma");
			if rgb.iter().any(|v| !v.is_finite() || (positive && *v <= 0.0)) {
				return Err(Error::Failed(format!("Invalid OCIO parameter {key}")));
			}
			let map = |v: f64| match key {
				"ocio_grading_primary_exposure" => v.log2(),
				"ocio_grading_primary_brightness" => v * 1023.0 / 6.25,
				"ocio_grading_primary_gamma" => v.recip(),
				_ => v,
			};
			target.red = map(rgb[0]);
			target.green = map(rgb[1]);
			target.blue = map(rgb[2]);
			target.master = master;
		}
		for (key, target) in [
			("ocio_grading_primary_saturation", &mut values.saturation),
			("ocio_grading_primary_pivotBlack", &mut values.pivot_black),
			("ocio_grading_primary_pivotWhite", &mut values.pivot_white),
		] {
			if let Some(value) = grading_scalar(payload, key)? {
				*target = value;
			}
		}
		if let Some(pivot) = grading_scalar(payload, "ocio_grading_primary_pivot")? {
			values.pivot = match style {
				quercus_core::color::GradingStyle::Log => 2.0 * pivot - 1.0,
				quercus_core::color::GradingStyle::Lin if pivot > 0.0 => (pivot / 0.18).log2(),
				_ => values.pivot,
			};
		}
		if let Some(value) = grading_scalar(payload, "ocio_grading_primary_clampBlack")? {
			if value != -1.0 {
				values.clamp_black = value;
			}
		}
		if let Some(value) = grading_scalar(payload, "ocio_grading_primary_clampWhite")? {
			if value != 2.0 {
				values.clamp_white = value;
			}
		}
		property
			.set_grading_primary_value(&values)
			.map_err(|err| Error::Failed(format!("OCIO grading values: {err}")))?;
		if frame.data.len() % 4 != 0 {
			return Err(Error::Failed("OCIO grading pixel buffer is not F32".into()));
		}
		let pixels = i64::try_from(frame.pixel_count())
			.map_err(|_| Error::Failed("OCIO grading frame is too large".into()))?;
		// Every bit pattern is valid for f32. Reject unaligned byte buffers.
		let (head, samples, tail) = unsafe { frame.data.align_to_mut::<f32>() };
		if !head.is_empty() || !tail.is_empty() {
			return Err(Error::Invalid);
		}
		cpu.try_apply_rgba_pixels(samples, pixels, 4)
			.map_err(|err| Error::Failed(format!("OCIO grading CPU apply: {err}")))?;
		Ok(Texture::wrap_frame(frame))
	}

	// The transform shader maps sequence-centred coordinates back to source
	// pixels. Normalize the inverse by the image dimensions, not the viewport.
	fn map_still(&self, payload: &mut ShaderJobPayload, extent: (i32, i32)) {
		let canvas = self.sequence_size.or(self.frame_size).unwrap_or(extent);
		if let Some(NodeValue::Matrix(m)) = payload.params.get_mut("transform_in") {
			for (row, (size, src)) in [(canvas.0, extent.0), (canvas.1, extent.1)]
				.into_iter()
				.enumerate()
			{
				for value in &mut m[4 * row..4 * row + 4] {
					*value *= size as f64 / src as f64;
				}
			}
		}
		payload
			.params
			.insert("still_canvas".into(), NodeValue::Boolean(true));
	}

	pub(super) fn place_still(
		&self,
		texture: Texture,
		time: Rational,
		extent: (i32, i32),
	) -> Result<Texture> {
		if self.sequence_size == Some(extent) && self.frame_size == Some(texture.size()) {
			return Ok(texture);
		}
		let mut identity = [0.; 16];
		for i in [0, 5, 10, 15] {
			identity[i] = 1.;
		}
		let mut payload = ShaderJobPayload {
			time,
			type_id: "org.olivevideoeditor.Olive.transform".into(),
			effect_input: "tex_in".into(),
			params: NodeValueRow::from([
				("tex_in".into(), texture_value(texture)),
				("transform_in".into(), NodeValue::Matrix(identity)),
			]),
			..Default::default()
		};
		self.map_still(&mut payload, extent);
		if let Some(rendered) = self.process_shader_job(&payload) {
			return Ok(rendered);
		}
		payload.params.insert(
			"size_in".into(),
			NodeValue::Vec2([extent.0 as f64, extent.1 as f64]),
		);
		self.present_raster(&payload, false).ok_or(Error::State)
	}

	/// Place a shape-sized text raster on the actual output frame. Text is
	/// positioned in the sequence's native pixel coordinates, so proxy and
	/// full-resolution renders keep the same layout. Without this boundary,
	/// the track compositor rejects the raster's different size and the
	/// text disappears.
	fn process_text_presentation_job(&mut self, payload: &ShaderJobPayload) -> Option<Texture> {
		if let (Some(NodeValue::Text(design)), Some(NodeValue::Text(text))) = (
			payload.params.get("caption_design_v1"),
			payload.params.get("plain_text_in"),
		) {
			if !design.is_empty() {
				return super::captions::graphic(
					design,
					text,
					payload.time,
					self.frame_size.or(self.sequence_size)?,
					self.project,
				)
				.unwrap_or_else(|err| {
					plugin_failure("Caption graphic", err);
					None
				});
			}
		}
		self.present_raster(payload, true)
	}

	fn present_raster(&self, payload: &ShaderJobPayload, premultiplied: bool) -> Option<Texture> {
		let NodeValue::Texture(handle) = payload.params.get(&payload.effect_input)? else {
			return None;
		};
		// The job owns its input for this entire call. Borrow a CPU raster
		// directly instead of copying the full floating-point frame twice.
		let texture = unsafe { quercus_node::handle::get_checked::<Texture>(handle) }?;
		let downloaded;
		let source = match texture {
			Texture::Cpu(frame) => frame,
			_ => {
				downloaded = texture.to_frame().ok()?;
				&downloaded
			}
		};
		let (src_w, src_h) = (source.width.max(1), source.height.max(1));
		let native = self
			.sequence_size
			.or(self.frame_size)
			.unwrap_or((src_w, src_h));
		let output = self.frame_size.unwrap_or(native);
		if output.0 <= 0 || output.1 <= 0 || native.0 <= 0 || native.1 <= 0 {
			return None;
		}
		let vec2 = |name: &str, fallback: [f64; 2]| match payload.params.get(name) {
			Some(NodeValue::Vec2(v)) if v.iter().all(|c| c.is_finite()) => *v,
			_ => fallback,
		};
		let pos = vec2("pos_in", [0.0, 0.0]);
		let size = vec2("size_in", [src_w as f64, src_h as f64]);
		let shape_w = size[0].abs().max(1.0);
		let shape_h = size[1].abs().max(1.0);
		let base_x = pos[0] - shape_w * 0.5 + native.0 as f64 * 0.5;
		let base_y = pos[1] - shape_h * 0.5 + native.1 as f64 * 0.5;
		let src_stride = source.linesize_bytes();
		let sample = |x: f64, y: f64| {
			let x = x.clamp(0.0, (src_w - 1) as f64);
			let x0 = x.floor() as i32;
			let y = y.clamp(0.0, (src_h - 1) as f64);
			let y0 = y.floor() as i32;
			let x1 = (x0 + 1).min(src_w - 1);
			let y1 = (y0 + 1).min(src_h - 1);
			let fx = (x - x0 as f64) as f32;
			let fy = (y - y0 as f64) as f32;
			let read = |px: i32, py: i32| {
				let at = py as usize * src_stride + px as usize * 16;
				let mut out = [0.0f32; 4];
				for (channel, value) in out.iter_mut().enumerate() {
					let at = at + channel * 4;
					*value = f32::from_le_bytes(source.data[at..at + 4].try_into().unwrap());
				}
				out
			};
			let top_left = read(x0, y0);
			let top_right = read(x1, y0);
			let bottom_left = read(x0, y1);
			let bottom_right = read(x1, y1);
			let mut out = [0.0f32; 4];
			for channel in 0..4 {
				let top = top_left[channel] * (1.0 - fx) + top_right[channel] * fx;
				let bottom = bottom_left[channel] * (1.0 - fx) + bottom_right[channel] * fx;
				out[channel] = top * (1.0 - fy) + bottom * fy;
			}
			out
		};

		let mut frame = generate_frame(payload.time, output, PixelFormat::F32).ok()?;
		let dst_stride = frame.linesize_bytes();
		for y in 0..output.1 {
			let native_y = (y as f64 + 0.5) * native.1 as f64 / output.1 as f64;
			let local_y = native_y - base_y;
			if !(0.0..shape_h).contains(&local_y) {
				continue;
			}
			// A cleared destination needs no work where both source rows
			// contributing to bilinear sampling contain only zero bytes.
			let src_y = local_y / shape_h * src_h as f64 - 0.5;
			if blank_text_rows(&source.data, src_stride, src_h, src_y) {
				continue;
			}
			for x in 0..output.0 {
				let native_x = (x as f64 + 0.5) * native.0 as f64 / output.0 as f64;
				let local_x = native_x - base_x;
				if !(0.0..shape_w).contains(&local_x) {
					continue;
				}
				let src_x = local_x / shape_w * src_w as f64 - 0.5;

				// Filter glyph edges in premultiplied space. The track compositor
				// expects straight RGB and applies alpha itself, including fades.
				let mut pixel = sample(src_x, src_y);
				let alpha = pixel[3];
				if premultiplied && alpha > 0.0 && alpha < 1.0 {
					for channel in &mut pixel[..3] {
						*channel /= alpha;
					}
				}
				let at = y as usize * dst_stride + x as usize * 16;
				for channel in 0..4 {
					let value = if channel == 3 {
						pixel[channel].clamp(0.0, 1.0)
					} else {
						pixel[channel]
					};
					frame.data[at + channel * 4..at + channel * 4 + 4]
						.copy_from_slice(&value.to_le_bytes());
				}
			}
		}
		Some(Texture::wrap_frame(frame))
	}

	/// Plan with the same backend that will execute the job.
	fn expand_temporal_inputs(
		&mut self,
		payload: &PluginJobPayload,
		spec: &JobSpec,
		src: &Texture,
		graph: &quercus_node::graph::Graph,
		node: quercus_node::id::NodeId,
		memo: &mut quercus_node::traverser::EvaluationMemo,
	) -> Result<Vec<(String, f64, Texture)>> {
		let JobSpec::Plugin {
			inputs,
			metadata,
			project,
			..
		} = spec
		else {
			return Err(Error::Invalid);
		};
		if super::TEMPORAL_QUERY
			.get()
			.is_some_and(|query| !query(payload.instance.0, &payload.type_id))
		{
			return Ok(Vec::new());
		}
		let needed = if let Some(host) = crate::ofxhost::client() {
			host.plan(spec, src)?
		} else if let Some(planner) = plugin_frames_needed() {
			planner(payload, *project, metadata, inputs)?
		} else {
			return Ok(Vec::new());
		};
		let connections = graph.input_connections(node);
		let mut requests = Vec::new();
		let mut seen = HashSet::new();
		let rate = project.sanitized().frame_rate;
		for (clip, ranges) in needed {
			let source = connections
				.iter()
				.find(|(_, input, _)| input == &clip)
				.map(|(id, _, _)| *id);
			if source.is_none()
				&& !self
					.adjustment
					.as_ref()
					.is_some_and(|input| input.head == node && input.name == clip)
			{
				continue;
			}
			for frame in temporal_samples(ranges)? {
				let time = frame / rate;
				if (time - payload.time.to_f64()).abs() * rate < 1e-9 {
					continue;
				}
				let at = Rational::from_double(time);
				if seen.insert((clip.clone(), at)) {
					requests.push((clip.clone(), source, time, at));
				}
			}
		}
		crate::ofxhost::check_temporal_capacity(src, inputs, requests.len())?;
		let mut frames = Vec::with_capacity(requests.len());
		for (clip, source, time, at) in requests {
			let Some(source) = source else {
				let input = self.adjustment.as_mut().ok_or(Error::NotFound)?;
				frames.push((clip, time, input.sample(graph, at)?));
				continue;
			};
			let current = inputs
				.iter()
				.find(|(name, _)| name == &clip)
				.map(|(_, texture)| texture)
				.unwrap_or(src);
			memo.reserve_sample(
				source,
				at,
				(crate::ofxhost::texture_bytes(current) as u64)
					.saturating_mul(crate::ofxhost::TEMPORAL_COPIES - 1),
				crate::ofxhost::MAX_POOL_BYTES,
			)
			.map_err(|_| Error::NoMem)?;
			let table = memo
				.sample(graph, source, at, self)
				.map_err(|error| Error::Failed(error.to_string()))?;
			let Some(NodeValue::Texture(handle)) =
				table.get(quercus_node::value::ValueType::Texture)
			else {
				return Err(Error::Failed(format!(
					"upstream of clip {clip} produced no texture at {time}"
				)));
			};
			let texture = unsafe { quercus_node::handle::get_checked::<Texture>(handle) }
				.cloned()
				.ok_or_else(|| {
					Error::Failed(format!(
						"upstream of clip {clip} produced an invalid texture at {time}"
					))
				})?;
			frames.push((clip, time, texture));
		}
		Ok(frames)
	}

	/// Resolve a standalone plugin job without graph traversal.
	#[cfg(test)]
	pub(crate) fn process_plugin_job_value(
		&mut self,
		payload: &PluginJobPayload,
		depth: usize,
		in_flight: &mut HashSet<usize>,
	) -> Option<NodeValue> {
		self.process_plugin_job_value_in_graph(payload, depth, in_flight, None)
	}

	fn process_plugin_job_value_in_graph(
		&mut self,
		payload: &PluginJobPayload,
		depth: usize,
		in_flight: &mut HashSet<usize>,
		context: Option<(
			&quercus_node::graph::Graph,
			quercus_node::id::NodeId,
			&mut quercus_node::traverser::EvaluationMemo,
		)>,
	) -> Option<NodeValue> {
		let mut payload = payload.clone();
		for value in payload.values.values_mut() {
			self.resolve_value(value, depth, in_flight);
		}

		let mut inputs: Vec<(String, Texture)> = Vec::new();
		let mut values: Vec<(String, NodeValue)> = Vec::new();
		for (key, v) in payload.values.iter() {
			match v {
				NodeValue::Texture(h) if !h.ctx.is_null() => {
					match unsafe { quercus_node::handle::get_checked::<Texture>(h) }.cloned() {
						Some(texture) => inputs.push((key.clone(), texture)),
						None => eprintln!("plugin job input '{key}' is not a texture box"),
					}
				}
				NodeValue::Texture(_) | NodeValue::None => {}
				other => values.push((key.clone(), other.clone())),
			}
		}

		// Fallback order mirrors pluginrenderer.cpp's effect input
		// resolution: the declared effect input, else the first
		// available clip texture.
		let effect_src = if payload.effect_input_id.is_empty() {
			None
		} else {
			inputs
				.iter()
				.find(|(key, _)| key == &payload.effect_input_id)
				.map(|(_, t)| t.clone())
		};
		let src = effect_src
			.or_else(|| inputs.first().map(|(_, t)| t.clone()))
			.unwrap_or_else(Texture::dummy);
		let metadata = ClipMetadata::for_graph(
			self.clip_interval,
			context.as_ref().map(|(g, n, _)| (*g, *n)),
		);
		note_masks(&metadata);
		let mut spec = JobSpec::Plugin {
			instance: payload.instance.0,
			type_id: payload.type_id.clone(),
			time: payload.time.to_f64(),
			effect_input_id: if payload.effect_input_id.is_empty() {
				None
			} else {
				Some(payload.effect_input_id.clone())
			},
			inputs,
			temporal_inputs: Vec::new(),
			metadata,
			values,
			animations: payload.animations.clone(),
			project: self.project.sanitized(),
		};
		if let Some((graph, node, memo)) = context {
			match self.expand_temporal_inputs(&payload, &spec, &src, graph, node, memo) {
				Ok(frames) => {
					if let JobSpec::Plugin {
						temporal_inputs, ..
					} = &mut spec
					{
						*temporal_inputs = frames;
					}
				}
				Err(error) => {
					plugin_failure(&payload.type_id, &error);
					eprintln!("temporal input evaluation failed: {error:#}");
					return Some(texture_value(purple_frame(payload.time, src.size())));
				}
			}
		}
		match self.process_plugin_job(src, &spec) {
			Ok(texture) => Some(texture_value(texture)),
			Err(err) => {
				eprintln!("plugin job resolve failed: {err:#}");
				None
			}
		}
	}

	/// Resolve one color transform job (C++ ColorTransformJob processing in
	/// jobmanager.cpp): recurse into the input value, apply the processor,
	/// and replace the box with the result. A failure falls back to the
	/// job's resolved input texture (a pass-through — the C++ renderer
	/// leaves the failed transform's output as its input).
	///
	/// `payload` is the color-transform job (input value plus processor);
	/// `depth`/`in_flight` are forwarded to the recursion walk that
	/// resolves the input first. Always returns a value: the transformed
	/// texture, or the resolved input when the transform fails (logged).
	pub(crate) fn process_color_transform_job_value(
		&mut self,
		payload: &ColorTransformJobPayload,
		depth: usize,
		in_flight: &mut HashSet<usize>,
	) -> NodeValue {
		let mut payload = payload.clone();
		self.resolve_value(&mut payload.input, depth, in_flight);
		match self.process_color_transform_job(&payload) {
			Ok(texture) => texture_value(texture),
			Err(err) => {
				eprintln!("color transform job failed: {err:#}");
				payload.input.clone()
			}
		}
	}

	/// Resolve one cache job (C++ CacheJob processing in jobmanager.cpp):
	/// recurse into the fallback value first, then read the frame the cache
	/// wrote at the job's path. A missing or unreadable file substitutes
	/// the fallback — a real texture by then, not another job box — and is
	/// logged once per path (a cache miss repeats every frame).
	///
	/// `payload` is the cache job (path plus fallback value); `depth` and
	/// `in_flight` are the recursion state shared with
	/// [`Self::resolve_value`], which resolves the fallback at the same
	/// `depth` and uses `in_flight` to stop a job reachable from itself.
	/// Always returns a value: the cached frame on success, else the
	/// resolved fallback.
	fn process_cache_job_value(
		&mut self,
		payload: &CacheJobPayload,
		depth: usize,
		in_flight: &mut HashSet<usize>,
	) -> NodeValue {
		let mut payload = payload.clone();
		self.resolve_value(&mut payload.fallback, depth, in_flight);
		match self.process_cache_job(&payload) {
			Ok(texture) => texture_value(texture),
			Err(err) => {
				let key = format!("cache:{}", payload.path);
				if unsupported_warned().insert(key) {
					eprintln!(
						"cache job \"{}\" failed, using the cache node's input: {err:#}",
						payload.path
					);
				}
				(*payload.fallback).clone()
			}
		}
	}

	/// Execute one shader payload (C++ process_shader run by the render
	/// worker): compile the emitting behavior's fragment shader on the
	/// shared GPU context and run the requested iterations. **Every**
	/// texture-typed param is bound by its input id (C++ binds all
	/// sampler inputs — merge's base/blend, the keyers' garbage/core
	/// mattes, opacity's texture modulation); a param boxing a nested
	/// shader payload resolves recursively first (the C++
	/// AcceleratedJob chain — generator-over-base `mrg` jobs). CPU
	/// frames upload into scratch textures; the pass size comes from
	/// the effect input's texture (else the first bound texture, else
	/// the hook's frame size, else 1x1). `None` when the job cannot run
	/// (no GPU context, unknown node type, missing shader, or a
	/// compile/upload/run failure) — the caller then falls back to the
	/// effect input texture.
	pub(crate) fn process_shader_job(&self, payload: &ShaderJobPayload) -> Option<Texture> {
		self.process_shader_job_depth(payload, 0)
	}

	/// [`Self::process_shader_job`] with a recursion guard for nested
	/// payloads (generator-over-base chains nest at most 2 deep).
	///
	/// `payload` is the shader job to execute — its `params` row holds
	/// texture boxes, scalar params and nested shader payloads; `depth` is
	/// the current nesting level, 0 for the top-level job. A texture param
	/// boxing another shader payload is resolved by a recursive call with
	/// `depth + 1`; once `depth` reaches 8 (defensive ceiling; real chains
	/// nest at most 2) the nested box is treated as unresolved and that
	/// sampler is left unbound. Returns `None` when the job cannot run, for
	/// the reasons listed on [`Self::process_shader_job`].
	pub(crate) fn process_shader_job_depth(
		&self,
		payload: &ShaderJobPayload,
		depth: u32,
	) -> Option<Texture> {
		/// Nested-payload recursion ceiling (defensive; real graphs nest
		/// a generator job inside a merge job and stop there).
		const MAX_JOB_DEPTH: u32 = 8;

		// One log line per shader per process instead of one per frame.
		let warn = |reason: &str| {
			let key = format!("shader:{}:{}", payload.type_id, payload.shader_id);
			if unsupported_warned().insert(key) {
				eprintln!(
					"shader job \"{}\" (shader \"{}\") failed: {reason}",
					payload.type_id, payload.shader_id
				);
			}
		};

		let Some(ctx) = quercus_core::backend::GpuContext::shared() else {
			warn("no GPU context");
			return None;
		};

		// The emitting node behavior: the type id selects the fragment
		// source (C++ `node->get_shader_code(shader_id)`).
		let Some((core, behavior)) =
			quercus_node::factory::Factory::global().create_any(&payload.type_id)
		else {
			warn("unknown node type");
			return None;
		};

		// Missing chroma-key params use the constructor defaults instead of
		// zero-filled uniforms. Values already present in the job always win.
		let mut default_params;
		let params = if payload.type_id == "org.olivevideoeditor.Olive.chromakey" {
			default_params = payload.params.clone();
			for input in &core.inputs {
				default_params
					.entry(input.id.clone())
					.or_insert_with(|| input.default.clone());
			}
			&default_params
		} else {
			&payload.params
		};

		// OCIO-based nodes splice the auto-generated OCIO function into
		// their `%1` marker (C++ `GetShaderCode({shader_id, stub})`, the
		// stub built in colormanagement.cpp `GetColorContext`). A stub
		// that cannot be generated — no default config, or a LUT
		// processor with no upload path — falls back to the effect input
		// pass-through.
		let ocio_entry = OCIO_SHADER_STUBS
			.iter()
			.find(|(id, ..)| *id == payload.type_id)
			.copied();
		let grading_entry = OCIO_GRADING_STUBS
			.iter()
			.find(|(id, _)| *id == payload.type_id)
			.copied();
		let glsl = match (grading_entry, ocio_entry) {
			(Some((_, style)), _) => {
				let Some(stub) = quercus_core::color::grading_primary_function_shader(style) else {
					return None;
				};
				match behavior.shader_code(&stub) {
					Some(glsl) => glsl,
					None => {
						warn("shader not found");
						return None;
					}
				}
			}
			(None, Some((_, fn_name, from, to))) => {
				let Some(stub) = quercus_core::color::ocio_function_shader(fn_name, from, to)
				else {
					return None;
				};
				match behavior.shader_code(&stub) {
					Some(glsl) => glsl,
					None => {
						warn("shader not found");
						return None;
					}
				}
			}
			(None, None) => match behavior.shader_code(&payload.shader_id) {
				Some(glsl) => glsl,
				None => {
					warn("shader not found");
					return None;
				}
			},
		};

		// Pipeline cache key: the type id plus the shader-variant id (the
		// OCIO stub text folds in too, so a config change recompiles
		// instead of reusing a stale variant).
		let spliced_ocio = grading_entry.is_some() || ocio_entry.is_some();
		let key = if spliced_ocio {
			let mut h = std::collections::hash_map::DefaultHasher::new();
			std::hash::Hash::hash(&glsl, &mut h);
			format!(
				"{}:{}:ocio:{}",
				payload.type_id,
				payload.shader_id,
				std::hash::Hasher::finish(&h)
			)
		} else {
			format!("{}:{}", payload.type_id, payload.shader_id)
		};
		let compiled = match compile_effect(&ctx, &key, &glsl, ctx.is_filterable()) {
			Ok(effect) => effect,
			Err(err) => {
				warn(&format!("compile failed: {err:#}"));
				return None;
			}
		};

		// Bind every texture-typed param by name: genuine texture boxes
		// bind directly (CPU frames upload into scratch first); nested
		// shader payloads (the generator layer of an `mrg` job) resolve
		// recursively. `scratch` holds the upload tokens created here;
		// `keepalive` holds the cloned `Texture`s — a `Texture::Gpu`
		// clone destroys its token on drop, so the clones must outlive
		// the pass. Both are released when the job finishes (input-token
		// destruction at job end matches the historical semantics).
		let mut inputs: Vec<(String, u64)> = Vec::new();
		let mut scratch: Vec<u64> = Vec::new();
		let mut keepalive: Vec<Texture> = Vec::new();
		let mut size: Option<(i32, i32)> = None;
		let bind = |key: &str,
		            value: &NodeValue,
		            inputs: &mut Vec<(String, u64)>,
		            scratch: &mut Vec<u64>,
		            keepalive: &mut Vec<Texture>,
		            size: &mut Option<(i32, i32)>|
		 -> Option<()> {
			let NodeValue::Texture(handle) = value else {
				return None;
			};
			if handle.ctx.is_null() {
				return None;
			}
			let tex = (unsafe { quercus_node::handle::get_checked::<Texture>(handle) })
				.cloned()
				.or_else(|| {
					if depth >= MAX_JOB_DEPTH {
						return None;
					}
					let nested = (unsafe { quercus_node::jobs::shader_job(handle) }).cloned()?;
					self.process_shader_job_depth(&nested, depth + 1)
				});
			let tex = tex?;
			let (token, tex_size) = match &tex {
				Texture::Gpu {
					token,
					width,
					height,
					..
				} => (*token, (*width, *height)),
				Texture::Cpu(frame) => {
					let token = match ctx.create_texture(frame.width, frame.height) {
						Ok(t) => t,
						Err(err) => {
							warn(&format!("input texture: {err:#}"));
							return None;
						}
					};
					if let Err(err) = ctx.upload(token, frame) {
						ctx.destroy_texture(token);
						warn(&format!("input upload failed: {err:#}"));
						return None;
					}
					scratch.push(token);
					(token, (frame.width, frame.height))
				}
				// Resolved by the footage path; never a shader input.
				Texture::Planar(_) => {
					warn("planar texture reached a shader job input (unresolved)");
					return None;
				}
			};
			// The pass size follows the effect input's texture (C++ the
			// job's video params = the main input size); any other bound
			// texture sets it only when no effect input was seen.
			if size.is_none() || key == payload.effect_input {
				*size = Some(tex_size);
			}
			inputs.push((key.to_string(), token));
			keepalive.push(tex);
			Some(())
		};

		// The effect input binds first: `run_effect` falls back to
		// `inputs.first()` for the shader's first declared sampler.
		let effect_value = params.get(&payload.effect_input).cloned();
		if let Some(value) = &effect_value {
			bind(
				&payload.effect_input,
				value,
				&mut inputs,
				&mut scratch,
				&mut keepalive,
				&mut size,
			);
		}
		for (key, value) in params {
			if key == &payload.effect_input {
				continue;
			}
			bind(
				key,
				value,
				&mut inputs,
				&mut scratch,
				&mut keepalive,
				&mut size,
			);
		}
		// Generators bind no texture: render at the requested frame size
		// (the graph driver sets it to the sequence size); 1x1 only when
		// nobody knows better.
		let size = if params.contains_key("still_canvas") {
			self.frame_size
		} else {
			size
		}
		.or(self.frame_size)
		.unwrap_or((1, 1));

		// `resolution_in` anchors to the sequence square resolution, not
		// the render target (C++ inserts the NodeGlobals square
		// resolution into the job at build time): the node params it
		// denormalizes (shape size/pos, transform offsets, corner pin
		// points, drop shadow distance) are all sequence-pixel values,
		// so a proxy-size playback render must resolve them against the
		// same resolution as a paused full-res frame, or the effect
		// visibly changes size whenever the transport stops. Pre-filling
		// the row wins over `run_effect`'s frame-size auto-fill; a node
		// that inserted its own `resolution_in` keeps it.
		//
		// `progress_in` is the same pre-fill for the adjustment-layer
		// sweep: a shader declaring the uniform receives the layer
		// progress the graph driver recorded for this evaluation. The
		// row is only cloned when something actually needs inserting.
		let mut anchored_row;
		let needs_resolution = self.sequence_size.is_some()
			&& !params.contains_key("resolution_in")
			&& compiled
				.translated
				.uniforms
				.iter()
				.any(|u| u.name == "resolution_in");
		let needs_progress = self.layer_progress.is_some()
			&& !params.contains_key("progress_in")
			&& compiled
				.translated
				.uniforms
				.iter()
				.any(|u| u.name == "progress_in");
		let params = if needs_resolution || needs_progress {
			anchored_row = params.clone();
			if needs_resolution {
				let (w, h) = self.sequence_size.unwrap();
				anchored_row.insert(
					"resolution_in".to_string(),
					NodeValue::Vec2([w as f64, h as f64]),
				);
			}
			if needs_progress {
				anchored_row.insert(
					"progress_in".to_string(),
					NodeValue::Float(
						self.adjustment
							.as_ref()
							.map(|a| layer_progress(a.span.in_(), a.span.out(), payload.time))
							.unwrap_or_else(|| self.layer_progress.unwrap()),
					),
				);
			}
			&anchored_row
		} else {
			params
		};

		let dst = match ctx.create_texture(size.0.max(1), size.1.max(1)) {
			Ok(t) => t,
			Err(err) => {
				for t in &scratch {
					ctx.destroy_texture(*t);
				}
				warn(&format!("output texture: {err:#}"));
				return None;
			}
		};

		let result = run_effect(
			&ctx,
			&compiled,
			params,
			&inputs,
			dst,
			size,
			payload.iterations.max(1) as u32,
			if payload.iterative_input.is_empty() {
				None
			} else {
				Some(payload.iterative_input.as_str())
			},
		);
		for t in &scratch {
			ctx.destroy_texture(*t);
		}
		match result {
			Ok(()) => Some(Texture::gpu(
				ctx.clone(),
				dst,
				size.0.max(1),
				size.1.max(1),
				PixelFormat::F32,
			)),
			Err(err) => {
				ctx.destroy_texture(dst);
				warn(&format!("run failed: {err:#}"));
				None
			}
		}
	}
}

fn grading_vec3(payload: &ShaderJobPayload, key: &str) -> Result<Option<[f64; 3]>> {
	match payload.params.get(key) {
		None => Ok(None),
		Some(NodeValue::Vec3(value)) => Ok(Some(*value)),
		Some(NodeValue::Color(value)) => Ok(Some(value[..3].try_into().unwrap())),
		Some(_) => Err(Error::Failed(format!(
			"OCIO grading parameter {key} must be a vec3"
		))),
	}
}

fn grading_scalar(payload: &ShaderJobPayload, key: &str) -> Result<Option<f64>> {
	let value = match payload.params.get(key) {
		None => return Ok(None),
		Some(NodeValue::Float(value)) => *value,
		Some(NodeValue::Int(value) | NodeValue::Combo(value)) => *value as f64,
		Some(NodeValue::Boolean(value)) => f64::from(u8::from(*value)),
		Some(_) => {
			return Err(Error::Failed(format!(
				"OCIO grading parameter {key} must be scalar"
			)))
		}
	};
	if !value.is_finite() {
		return Err(Error::Failed(format!(
			"OCIO grading parameter {key} must be finite"
		)));
	}
	Ok(Some(value))
}

fn blank_text_rows(data: &[u8], stride: usize, height: i32, y: f64) -> bool {
	let top = y.clamp(0., (height - 1) as f64) as usize;
	let rows = &data[top * stride..(top + 2).min(height as usize) * stride];
	let mut chunks = rows.chunks_exact(64);
	chunks.all(|bytes| bytes == [0; 64]) && chunks.remainder().iter().all(|&v| v == 0)
}

#[test]
fn text_row_culling_keeps_both_filter_taps_and_partial_chunks() {
	let mut data = [0u8; 80 * 4];
	assert!(blank_text_rows(&data, 80, 4, 2.5));
	data[159] = 1;
	assert!(!blank_text_rows(&data, 80, 4, -0.25));
	assert!(!blank_text_rows(&data, 80, 4, 1.9));
	assert!(blank_text_rows(&data, 80, 4, 2.0));
	data[319] = 1;
	assert!(!blank_text_rows(&data, 80, 4, 3.5));
}
