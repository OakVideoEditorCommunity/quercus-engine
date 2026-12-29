// Process-wide render lifecycle belongs in a dedicated test executable.
use quercus_engine_rs::{
	edit::EditCommand,
	editor::EditorSession,
	ofx,
	render::{
		self, RenderBackend, manager_init, manager_init_ofx_worker, manager_is_initialized,
		manager_shutdown,
	},
	types::Rational,
};
use std::path::Path;

#[test]
fn invalid_worker_path() {
	assert!(!manager_init_ofx_worker(Path::new("quercus-worker")));
	assert!(!manager_init_ofx_worker(&std::env::temp_dir()));
}

// For crash recovery, use a wrapper that appends --ofx-crash-once and a
// fresh marker path. The first job must complete after worker replacement.
#[test]
#[ignore = "requires QUERCUS_WORKER_BIN and a single test bundle directory as OFX_PLUGIN_PATH"]
fn isolated_plugin_pipeline() {
	let worker = std::env::var_os("QUERCUS_WORKER_BIN").unwrap();
	let plugins = std::env::var("OFX_PLUGIN_PATH").unwrap();
	let marker = std::env::var_os("QUERCUS_TEST_CRASH_MARKER").map(std::path::PathBuf::from);
	if let Some(path) = &marker {
		assert!(!path.exists(), "Use a fresh crash marker");
	}
	assert!(ofx::scan_path(&plugins));
	assert!(ofx::register_plugin_nodes() > 0);
	render::textengine_install();
	for _ in 0..2 {
		assert!(manager_init_ofx_worker(Path::new(&worker)));
		assert!(manager_is_initialized());
		assert!(!manager_init_ofx_worker(Path::new(&worker)));
		assert!(!manager_init(RenderBackend::Threads));
		let s = EditorSession::new().unwrap();
		let sequence = s.create_sequence("OFX").unwrap();
		let text = s
			.execute(EditCommand::CreateTextFootage)
			.unwrap()
			.primary
			.unwrap();
		s.execute(EditCommand::SetNodeTextValue {
			node: text,
			input_id: "plain_text_in".into(),
			element: -1,
			value: "Input".into(),
		})
		.unwrap();
		let clip = s
			.execute(EditCommand::PlaceTextClip {
				text,
				track_index: 0,
				in_ts: 0,
				out_ts: 60,
			})
			.unwrap()
			.primary
			.unwrap();
		s.execute(EditCommand::EffectInsert {
			host: clip,
			index: usize::MAX,
			type_id: "org.quercus.test-plugin".into(),
		})
		.unwrap();
		let frame = render::render_frame_f32(&s.project(), sequence, Rational::new(0, 1), (32, 16))
			.unwrap();
		assert_eq!(frame.len(), 32 * 16 * 4);
		if let Some(path) = &marker {
			assert!(path.is_file(), "The worker crash hook did not run");
		}
		assert!(frame.chunks_exact(4).all(|p| p == [0.5, 0.5, 0.5, 1.0]));
		drop(s);
		manager_shutdown();
		assert!(!manager_is_initialized());
	}
	ofx::shutdown();
}
