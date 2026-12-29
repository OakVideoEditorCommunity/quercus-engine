//! Verify proxy routing by sampling decoded frames through the live graph.

use super::*;

#[test]
fn viewer_uses_proxy_but_export_frame_uses_original() {
	let _guard = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let seq = create_sequence(&project, "Preview");
	let dir = std::env::temp_dir().join(format!("oak-preview-{}", std::process::id()));
	std::fs::create_dir(&dir).unwrap();
	let original = dir.join("original.mp4");
	let proxy = dir.join("proxy.mp4");
	for (file, color) in [(&original, [1., 0., 0., 1.]), (&proxy, [0., 0., 1., 1.])] {
		quercus_codec::testmedia::write_test_clip_solid(file, 64, 64, 4, 10, color).unwrap();
	}
	let source = import_footage(&project, &original).unwrap();
	place_clip(&project, seq, source, 0, 8);
	{
		let mut g = lock(&project);
		let f = g
			.graph
			.get_mut(source)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<quercus_node::footage::FootageBehavior>()
			.unwrap();
		f.set_proxy(proxy.to_str().unwrap(), 2, 0, 1, true);
	}
	let time = Rational::new(0, 1);
	let preview = |id| {
		let rgba = crate::render::render_frame_f32_data(project.clone(), id, time, 64, 64).unwrap();
		let i = 4 * (32 * 64 + 32);
		rgba[i + 2] > rgba[i] + 0.1
	};
	assert!(preview(source));
	assert!(preview(seq));
	let frame = quercus_render::eval::render_export_frame(&project, seq, time, (64, 64), None)
		.unwrap()
		.to_frame()
		.unwrap();
	let i = 32 * frame.linesize_bytes().max(64 * 16) + 32 * 16;
	let channel = |offset: usize| {
		f32::from_ne_bytes(frame.data[i + offset..i + offset + 4].try_into().unwrap())
	};
	assert!(channel(0) > channel(8) + 0.1);
	assert!(preview(seq));
	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_dir_all(dir);
}
