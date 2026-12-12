use quercus_core::{PixelFormat, Rational};
use quercus_ofx_plugin::host::Host;
use quercus_ofx_plugin::instance::OfxRangeD;
use quercus_ofx_plugin::node_factory;
use quercus_ofx_plugin::render::Texture;
use quercus_ofx_plugin::render_driver;
use quercus_render::eval;

mod common;

const CUDA_PLUGIN_ID: &str = "org.quercus.test-plugin.cuda";

fn scan_and_register() -> bool {
	let Some(dir) = common::test_plugin_scan_dir() else {
		common::skip("minimal test plugin not built");
		return false;
	};
	if Host::global().cache.scan_path(&dir).is_err() {
		common::skip("test plugin scan failed");
		return false;
	}
	node_factory::register_plugin_nodes();
	true
}

#[test]
fn cuda_plugin_renders_deterministic_device_buffer() {
	common::with_host(|| {
		if std::env::var_os("QUERCUS_CUDA_TESTS").is_none() {
			common::skip("set QUERCUS_CUDA_TESTS=1 to enable CUDA device tests");
			return;
		}
		if !Host::global().cuda_capabilities().render {
			panic!("QUERCUS_CUDA_TESTS=1 requires a usable CUDA runtime, device, and buffer path");
		}
		if !scan_and_register() {
			panic!("QUERCUS_CUDA_TESTS=1 requires the CUDA test plug-in");
		}
		let inst = Host::global()
			.create_instance(CUDA_PLUGIN_ID, None)
			.expect("CUDA test plugin instance");
		let registration = node_factory::register_instance(inst.clone());
		let dst = eval::generate_frame(Rational::new(0, 1), (4, 4), PixelFormat::F32).unwrap();
		let src = eval::generate_frame(Rational::new(0, 1), (4, 4), PixelFormat::F32).unwrap();
		let job = render_driver::RenderJob {
			time: 0.0,
			dst: Texture::wrap_frame(dst),
			src: Some(Texture::wrap_frame(src)),
			effect_input_id: Some("Source".into()),
			inputs: Vec::new(),
			values: Vec::new(),
			animations: Vec::new(),
			renderer: None,
			clear_destination: false,
			interactive: false,
		};
		let range = OfxRangeD { min: 0.0, max: 0.0 };
		render_driver::begin_sequence(&inst.value, range, None).expect("CUDA begin");
		let (output, _) = render_driver::render_frame(&inst.value, &job).expect("CUDA render");
		render_driver::end_sequence(&inst.value, range, None).expect("CUDA end");

		let Texture::Cpu(frame) = output else {
			panic!("CUDA test should return a CPU readback frame");
		};
		assert!(frame
			.data
			.as_slice()
			.chunks_exact(4)
			.all(|component| { f32::from_le_bytes(component.try_into().unwrap()) == 0.375 }));

		node_factory::unregister_instance(registration);
		Host::global().shutdown();
	});
}
