use super::*;

#[test]
fn f16_to_f32_covers_special_values() {
	// Regular values: 1.0 = 0x3C00, -2.0 = 0xC000, 0.5 = 0x3800.
	assert_eq!(f16_to_f32(0x3C00), 1.0);
	assert_eq!(f16_to_f32(0xC000), -2.0);
	assert_eq!(f16_to_f32(0x3800), 0.5);
	// Zero and negative zero.
	assert_eq!(f16_to_f32(0x0000), 0.0);
	assert_eq!(f16_to_f32(0x8000).to_bits(), (0.0f32).to_bits() | (1 << 31));
	// Subnormals: smallest positive normal is 2^-14 ≈ 0.00006104; 2^-24 is one of the
	// smallest subnormals.
	assert!((f16_to_f32(0x0400) - 2f32.powi(-14)).abs() < 1e-12);
	assert!((f16_to_f32(0x0001) - 2f32.powi(-24)).abs() < 1e-12);
	// Inf/NaN.
	assert!(f16_to_f32(0x7C00).is_infinite() && f16_to_f32(0x7C00) > 0.0);
	assert!(f16_to_f32(0xFC00).is_infinite() && f16_to_f32(0xFC00) < 0.0);
	assert!(f16_to_f32(0x7E00).is_nan());
}

// ---- fetch_image / store_output_image / negotiation matrix ----------------------

fn cs(s: &str) -> std::ffi::CString {
	std::ffi::CString::new(s).unwrap()
}

fn test_clip(name: &str) -> ClipInstance {
	ClipInstance::from_descriptor(&crate::descriptor::ClipDescriptor::new(name))
}

fn video_params(w: i32, h: i32, format: i32) -> crate::render::VideoParams {
	crate::render::VideoParams {
		width: w,
		height: h,
		format,
		..Default::default()
	}
}

fn frame_with(
	w: i32,
	h: i32,
	format: quercus_core::PixelFormat,
	bytes: &[u8],
) -> crate::render::Frame {
	let mut frame = crate::render::Frame::new();
	frame.set_video_params(video_params(w, h, format as i32));
	assert!(frame.allocate(), "test frame should be allocatable");
	assert_eq!(frame.data.len(), bytes.len(), "test byte length");
	frame.data.copy_from_slice(bytes);
	frame
}

fn f32_frame(w: i32, h: i32, fill: f32) -> crate::render::Frame {
	let mut frame = crate::render::Frame::new();
	frame.set_video_params(video_params(w, h, crate::render::PIXEL_FORMAT_F32));
	assert!(frame.allocate());
	for c in frame.data.as_chunks_mut::<4>().0 {
		c.copy_from_slice(&fill.to_le_bytes());
	}
	frame
}

fn f32_image(w: i32, h: i32, fill: f32) -> crate::image::Image {
	let mut img = crate::image::Image::allocate(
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

fn connect(clip: &ClipInstance, frame: crate::render::Frame) {
	clip.set_input_texture(Some(crate::render::Texture::wrap_frame(frame)), 0.0);
}

fn samples(image: &crate::image::Image) -> Vec<f32> {
	image
		.data
		.as_slice()
		.as_chunks::<4>()
		.0
		.iter()
		.map(|c| f32::from_le_bytes(*c))
		.collect()
}

/// components_from_props: all three OFX component strings hit; unknown strings
/// and non-string values return None.
#[test]
fn components_from_props_matrix() {
	use crate::property::Value;
	for (s, want) in [
		(
			"OfxImageComponentRGBA",
			Some(crate::image::Components::Rgba),
		),
		("OfxImageComponentRGB", Some(crate::image::Components::Rgb)),
		(
			"OfxImageComponentAlpha",
			Some(crate::image::Components::Alpha),
		),
		("OfxImageComponentBogus", None),
	] {
		let set = PropertySet::new();
		set.set_one(
			crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS,
			Value::String(cs(s)),
		);
		assert_eq!(components_from_props(&set), want, "{s}");
	}
	let set = PropertySet::new();
	set.set_one(crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS, Value::Int(1));
	assert_eq!(components_from_props(&set), None);
}

/// set_video_params: every bit-depth number and component-count branch is
/// written back into the clip props (0/2/3 official mapping + Float fallback;
/// 1/3 components + RGBA fallback).
#[test]
fn set_video_params_depth_and_component_matrix() {
	use crate::property::Value;
	for (fmt, want) in [
		(0, "OfxBitDepthByte"),
		(2, "OfxBitDepthShort"),
		(3, "OfxBitDepthHalf"),
		(4, "OfxBitDepthFloat"),
		(99, "OfxBitDepthFloat"),
	] {
		let c = test_clip("Source");
		c.set_video_params(fmt, 4);
		let got = c
			.props
			.get(crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH, 0);
		assert!(
			matches!(got, Some(Value::String(s)) if s.to_string_lossy() == want),
			"format {fmt}"
		);
	}
	for (ch, want) in [
		(1, "OfxImageComponentAlpha"),
		(3, "OfxImageComponentRGB"),
		(4, "OfxImageComponentRGBA"),
		(0, "OfxImageComponentRGBA"),
	] {
		let c = test_clip("Source");
		c.set_video_params(4, ch);
		let got = c.props.get(crate::image::K_IMAGE_EFFECT_PROP_COMPONENTS, 0);
		assert!(
			matches!(got, Some(Value::String(s)) if s.to_string_lossy() == want),
			"channels {ch}"
		);
	}
}

/// fetch_image: sub-region requests, missing input and dummy placeholders all
/// fail per contract.
#[test]
fn fetch_image_rejects_region_and_unusable_input() {
	let c = test_clip("Source");
	assert!(matches!(
		c.fetch_image(
			0.0,
			RenderScale { x: 1.0, y: 1.0 },
			Some(OfxRectD::default())
		),
		Err(crate::error::Error::Failed(_))
	));
	assert!(matches!(
		c.fetch_image(0.0, RenderScale { x: 1.0, y: 1.0 }, None),
		Err(crate::error::Error::NotFound)
	));
	c.set_input_texture(Some(crate::render::Texture::dummy()), 0.0);
	assert!(matches!(
		c.fetch_image(0.0, RenderScale { x: 1.0, y: 1.0 }, None),
		Err(crate::error::Error::NotFound)
	));
}

#[test]
fn fetch_image_uses_time_keyed_frames() {
	let c = test_clip("Source");
	c.set_input_frames(
		[
			(
				1.0,
				crate::render::Texture::wrap_frame(f32_frame(1, 1, 0.25)),
			),
			(
				1.25,
				crate::render::Texture::wrap_frame(f32_frame(1, 1, 0.5)),
			),
			(
				1.5,
				crate::render::Texture::wrap_frame(f32_frame(1, 1, 0.75)),
			),
		],
		24.0,
		1.25,
	);
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		let _clock = crate::suites::FrameClock::enter(24.).unwrap();
		assert!(c.is_current_sample(crate::suites::seconds(30.)));
		assert!(!c.is_current_sample(crate::suites::seconds(24.)));
	}
	let previous = c
		.fetch_image(
			1.0,
			RenderScale { x: 1.0, y: 1.0 },
			Some(OfxRectD {
				x1: 0.,
				y1: 0.,
				x2: 1.,
				y2: 1.,
			}),
		)
		.unwrap();
	assert_eq!(samples(&previous)[0], 0.25);
	let next = c
		.fetch_image(1.5, RenderScale { x: 1.0, y: 1.0 }, None)
		.unwrap();
	assert_eq!(samples(&next)[0], 0.75);
	assert!(matches!(
		c.fetch_image(2.0, RenderScale { x: 1.0, y: 1.0 }, None),
		Err(crate::error::Error::NotFound)
	));
	let range = c.frame_range().unwrap();
	assert_eq!((range.min, range.max), (0., 0.));
	c.clear_input_frames();
	assert_eq!(c.frame_range().unwrap().max, 0.);
}

/// fetch_image: all four input conversion paths U8/U16/F16/F32 plus NaN/Inf
/// scrubbing.
#[test]
fn fetch_image_converts_all_input_depths() {
	// U8: normalized to [0,1].
	let c = test_clip("Source");
	connect(
		&c,
		frame_with(1, 1, quercus_core::PixelFormat::U8, &[0, 255, 128, 64]),
	);
	let got = samples(
		&c.fetch_image(0.0, RenderScale { x: 1.0, y: 1.0 }, None)
			.unwrap(),
	);
	assert_eq!(got[0], 0.0);
	assert_eq!(got[1], 1.0);
	assert!((got[2] - 128.0 / 255.0).abs() < 1e-7);
	assert!((got[3] - 64.0 / 255.0).abs() < 1e-7);

	// U16.
	let c = test_clip("Source");
	let mut bytes = Vec::new();
	for v in [0u16, 65535, 32768, 1] {
		bytes.extend_from_slice(&v.to_le_bytes());
	}
	connect(&c, frame_with(1, 1, quercus_core::PixelFormat::U16, &bytes));
	let got = samples(
		&c.fetch_image(0.0, RenderScale { x: 1.0, y: 1.0 }, None)
			.unwrap(),
	);
	assert_eq!(got[0], 0.0);
	assert_eq!(got[1], 1.0);
	assert!((got[2] - 32768.0 / 65535.0).abs() < 1e-7);
	assert!((got[3] - 1.0 / 65535.0).abs() < 1e-7);

	// F16: NaN/Inf scrubbed to 0, ordinary values and -0 preserved.
	let c = test_clip("Source");
	let mut bytes = Vec::new();
	for v in [0x3C00u16, 0x7E00, 0x7C00, 0x8000] {
		bytes.extend_from_slice(&v.to_le_bytes());
	}
	connect(&c, frame_with(1, 1, quercus_core::PixelFormat::F16, &bytes));
	let got = samples(
		&c.fetch_image(0.0, RenderScale { x: 1.0, y: 1.0 }, None)
			.unwrap(),
	);
	assert_eq!(got[0], 1.0);
	assert_eq!(got[1], 0.0, "F16 NaN should be scrubbed to 0");
	assert_eq!(got[2], 0.0, "F16 Inf should be scrubbed to 0");
	assert_eq!(got[3].to_bits(), 0x8000_0000, "-0 should be preserved");

	// F32: NaN/Inf scrubbed to 0.
	let c = test_clip("Source");
	let mut bytes = Vec::new();
	for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1.5] {
		bytes.extend_from_slice(&v.to_le_bytes());
	}
	connect(&c, frame_with(1, 1, quercus_core::PixelFormat::F32, &bytes));
	let got = samples(
		&c.fetch_image(0.0, RenderScale { x: 1.0, y: 1.0 }, None)
			.unwrap(),
	);
	assert_eq!(got[0], 0.0);
	assert_eq!(got[1], 0.0);
	assert_eq!(got[2], 0.0);
	assert_eq!(got[3], 1.5);
}

/// fetch_image: an unsupported input format (U10) fails explicitly.
#[test]
fn fetch_image_rejects_unsupported_format() {
	let c = test_clip("Source");
	// U10 = packed 4 bytes/channel format; the pipeline supports only U8/U16/F16/F32.
	connect(
		&c,
		frame_with(1, 1, quercus_core::PixelFormat::U10, &[0u8; 16]),
	);
	let res = c.fetch_image(0.0, RenderScale { x: 1.0, y: 1.0 }, None);
	assert!(matches!(res, Err(crate::error::Error::Failed(_))));
}

/// fetch_image: the negotiated bit depth is read from the clip props — Byte
/// lowers the depth; unknown strings and non-string values fall back to F32.
#[test]
fn fetch_image_negotiated_depth() {
	use crate::property::Value;

	let c = test_clip("Source");
	connect(&c, f32_frame(1, 1, 0.5));
	c.props.set_one(
		crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH,
		Value::String(cs("OfxBitDepthByte")),
	);
	let img = c
		.fetch_image(0.0, RenderScale { x: 1.0, y: 1.0 }, None)
		.unwrap();
	assert_eq!(img.depth(), crate::image::BitDepth::Byte);

	let c = test_clip("Source");
	connect(&c, f32_frame(1, 1, 0.5));
	c.props.set_one(
		crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH,
		Value::String(cs("OfxBitDepthBogus")),
	);
	let img = c
		.fetch_image(0.0, RenderScale { x: 1.0, y: 1.0 }, None)
		.unwrap();
	assert_eq!(img.depth(), crate::image::BitDepth::Float);

	let c = test_clip("Source");
	connect(&c, f32_frame(1, 1, 0.5));
	c.props
		.set_one(crate::image::K_IMAGE_EFFECT_PROP_PIXEL_DEPTH, Value::Int(4));
	let img = c
		.fetch_image(0.0, RenderScale { x: 1.0, y: 1.0 }, None)
		.unwrap();
	assert_eq!(img.depth(), crate::image::BitDepth::Float);
}

/// store_output_image: the no-output/dummy/non-F32/size-mismatch error branches
/// plus the CPU whole-frame copy.
#[test]
fn store_output_image_cpu_paths() {
	let image = f32_image(2, 2, 0.25);

	// No output texture attached → NotFound.
	let c = test_clip("Output");
	assert!(matches!(
		c.store_output_image(&image),
		Err(crate::error::Error::NotFound)
	));

	// dummy output texture → NotFound.
	c.set_output_texture(Some(crate::render::Texture::dummy()), 0.0);
	assert!(matches!(
		c.store_output_image(&image),
		Err(crate::error::Error::NotFound)
	));

	// Non-F32 output frame → Failed.
	let c = test_clip("Output");
	c.set_output_texture(
		Some(crate::render::Texture::wrap_frame(frame_with(
			2,
			2,
			quercus_core::PixelFormat::U8,
			&[0u8; 16],
		))),
		0.0,
	);
	assert!(matches!(
		c.store_output_image(&image),
		Err(crate::error::Error::Failed(_))
	));

	// Size mismatch → Failed.
	let c = test_clip("Output");
	c.set_output_texture(
		Some(crate::render::Texture::wrap_frame(f32_frame(3, 1, 0.0))),
		0.0,
	);
	assert!(matches!(
		c.store_output_image(&image),
		Err(crate::error::Error::Failed(_))
	));

	// Success: the whole frame is copied back into the output texture.
	let c = test_clip("Output");
	c.set_output_texture(
		Some(crate::render::Texture::wrap_frame(f32_frame(2, 2, 0.0))),
		0.0,
	);
	let stored = c.store_output_image(&image).unwrap();
	let frame = crate::render::texture_get_frame(&stored).unwrap();
	assert_eq!(frame.data.as_slice(), image.data.as_slice());
}

struct FakeGpu {
	downloads: std::sync::atomic::AtomicUsize,
	uploads: std::sync::Mutex<Vec<(u64, crate::render::Frame)>>,
	fail_upload: bool,
}

impl quercus_core::backend::GpuContextLike for FakeGpu {
	fn kind(&self) -> quercus_core::backend::BackendKind {
		quercus_core::backend::BackendKind::Cpu
	}
	fn destroy_texture(&self, _token: u64) {}
	fn upload(
		&self,
		token: u64,
		frame: &crate::render::Frame,
	) -> quercus_render::error::Result<()> {
		if self.fail_upload {
			return Err(quercus_render::error::Error::State);
		}
		self.uploads
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.push((token, frame.clone()));
		Ok(())
	}
	fn download(&self, _token: u64) -> quercus_render::error::Result<crate::render::Frame> {
		self.downloads
			.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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

/// store_output_image: a GPU output texture is written back through the backend
/// upload; an upload failure is propagated.
#[test]
fn store_output_image_gpu_upload() {
	let image = f32_image(2, 2, 0.5);

	let ctx = std::sync::Arc::new(FakeGpu {
		downloads: Default::default(),
		uploads: std::sync::Mutex::new(Vec::new()),
		fail_upload: false,
	});
	let c = test_clip("Output");
	let tex = crate::render::Texture::gpu(ctx.clone(), 7, 2, 2, quercus_core::PixelFormat::F32);
	c.set_output_texture(Some(tex), 0.0);
	c.store_output_image(&image).unwrap();
	{
		let uploads = ctx.uploads.lock().unwrap();
		assert_eq!(uploads.len(), 1);
		assert_eq!(uploads[0].0, 7);
		assert_eq!(uploads[0].1.data.as_slice(), image.data.as_slice());
	}

	// Upload failure → Failed.
	let ctx = std::sync::Arc::new(FakeGpu {
		downloads: Default::default(),
		uploads: std::sync::Mutex::new(Vec::new()),
		fail_upload: true,
	});
	let c = test_clip("Output");
	c.set_output_texture(
		Some(crate::render::Texture::gpu(
			ctx,
			8,
			2,
			2,
			quercus_core::PixelFormat::F32,
		)),
		0.0,
	);
	assert!(matches!(
		c.store_output_image(&image),
		Err(crate::error::Error::Failed(_))
	));
}

#[test]
fn frame_range_defaults_to_a_single_frame() {
	let c = test_clip("Source");
	let range = c.frame_range().unwrap();
	assert_eq!((range.min, range.max), (0.0, 0.0));
}

#[test]
fn odd_raster_clips_before_rounding_and_respects_tile_opt_out() {
	let clip = test_clip("Source");
	connect(&clip, f32_frame(3, 3, 1.));
	let scale = RenderScale { x: 0.5, y: 0.5 };
	let outside = OfxRectD {
		x1: 3.,
		x2: 4.,
		y1: 0.,
		y2: 2.,
	};
	assert!(clip.fetch_image(0., scale, Some(outside)).is_err());
	let part = OfxRectD { x1: 2., ..outside };
	assert_eq!(
		clip.fetch_image(0., scale, Some(part)).unwrap().bounds().x1,
		1.
	);
	clip.props.set_one(
		crate::host::PROP_SUPPORTS_TILES,
		crate::property::Value::Int(0),
	);
	let full = clip.fetch_image(0., scale, Some(part)).unwrap().bounds();
	assert_eq!((full.x1, full.y1, full.x2, full.y2), (0., 0., 2., 2.));
}

#[test]
fn native_rgba_tile_preserves_hdr_and_scrubs_nonfinite_channels() {
	let c = test_clip("Source");
	let mut frame = f32_frame(3, 1, 0.125);
	for (channel, value) in
		frame.data[16..32]
			.chunks_exact_mut(4)
			.zip([-0.75_f32, 3.5, f32::NAN, f32::INFINITY])
	{
		channel.copy_from_slice(&value.to_le_bytes());
	}
	connect(&c, frame);
	let tile = OfxRectD {
		x1: 1.,
		y1: 0.,
		x2: 2.,
		y2: 1.,
	};
	let image = c
		.fetch_image(0., RenderScale { x: 1., y: 1. }, Some(tile))
		.unwrap();
	assert_eq!(samples(&image), vec![-0.75, 3.5, 0., 0.]);
}

#[test]
fn repeated_fetch_downloads_once_but_same_time_replacement_downloads_again() {
	use std::sync::atomic::Ordering;
	let ctx = std::sync::Arc::new(FakeGpu {
		downloads: Default::default(),
		uploads: Default::default(),
		fail_upload: false,
	});
	let gpu = |token| {
		crate::render::Texture::gpu(ctx.clone(), token, 2, 2, quercus_core::PixelFormat::F32)
	};
	let c = test_clip("Source");
	let fetch = |time| {
		c.fetch_image(time, RenderScale { x: 1., y: 1. }, None)
			.unwrap()
	};
	c.set_input_frames([(1., gpu(1)), (2., gpu(2))], 30., 1.);
	let mut first = fetch(1.);
	first.data[0] = 42;
	assert_eq!(fetch(1.).data[0], 0);
	assert_eq!(ctx.downloads.load(Ordering::Relaxed), 1);
	fetch(2.);
	fetch(1.);
	assert_eq!(ctx.downloads.load(Ordering::Relaxed), 2);
	c.set_input_texture(Some(gpu(3)), 1.);
	fetch(1.);
	assert_eq!(ctx.downloads.load(Ordering::Relaxed), 3);
	c.clear_input_frames();
	assert!(!c.has_input_time(1.));
}
