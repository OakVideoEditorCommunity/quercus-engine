//! Clipboard coverage for generator- and multicam-backed timeline clips.

use super::*;

#[test]
fn text_and_generator_paste_preserve_effects_and_undo() {
	let _guard = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let seq = create_sequence(&project, "Generator Clipboard");
	let text = create_text_footage_node(&project).expect("text generator");
	let solid = {
		let mut g = lock(&project);
		let (core, behavior) = quercus_node::factory::Factory::global()
			.create_any("org.olivevideoeditor.Olive.solidgenerator")
			.expect("solid generator");
		g.graph.add_node(core, behavior)
	};
	let sources = [text, solid];
	let texture = quercus_node::block::clip_input::TEXTURE_INPUT;
	let mut originals = Vec::new();
	for (index, source) in sources.into_iter().enumerate() {
		let start = index as i64 * 10;
		let clip = place_generator_clip(&project, seq, source, 0, start, start + 10)
			.expect("generator clip");
		let effect = {
			let mut g = lock(&project);
			let (mut core, behavior) = quercus_node::factory::Factory::global()
				.create_any("org.olivevideoeditor.Olive.opacity")
				.expect("opacity effect");
			core.set_standard_value(
				"opacity_in",
				-1,
				quercus_node::value::NodeValue::Float(0.25 + index as f64 * 0.5),
			);
			let effect = g.graph.add_node(core, behavior);
			g.graph.disconnect_input(clip, texture, -1);
			g.graph.connect(source, effect, texture, -1).unwrap();
			g.graph.connect(effect, clip, texture, -1).unwrap();
			effect
		};
		originals.push((clip, effect));
	}

	let original_ids: Vec<_> = originals.iter().map(|(clip, _)| *clip).collect();
	let items = copy_clips(&project, &original_ids);
	assert_eq!(items.len(), 2);
	assert_eq!(items[0].footage, text);
	assert_eq!(items[1].footage, solid);
	assert!(items.iter().all(|item| item.effects.len() == 1));

	let pasted = paste_clips(&project, seq, &items, 40).expect("paste generators");
	assert_eq!(pasted.len(), 2);
	let pasted_effects = {
		let g = lock(&project);
		let tb = sequence_time_base(&g.graph, seq).unwrap();
		let mut effects = Vec::new();
		for (index, (&clip, &source)) in pasted.iter().zip(&sources).enumerate() {
			let chain = crate::effect::full_chain(&g.graph, clip);
			assert_eq!(chain[0], source);
			let chain = &chain[1..];
			assert_eq!(chain.len(), 1);
			let effect = chain[0];
			assert_ne!(effect, originals[index].1);
			assert_eq!(g.graph.connected_output(effect, texture, -1), Some(source));
			assert_eq!(g.graph.connected_output(clip, texture, -1), Some(effect));
			assert_eq!(
				g.graph
					.get(effect)
					.unwrap()
					.core
					.standard_value("opacity_in", -1),
				quercus_node::value::NodeValue::Float(0.25 + index as f64 * 0.5)
			);
			let (start, end, _) = clip_range(&g.graph, clip).unwrap();
			assert_eq!(rational_to_ts(start, tb), 40 + index as i64 * 10);
			assert_eq!(rational_to_ts(end, tb), 50 + index as i64 * 10);
			effects.push(effect);
		}
		effects
	};

	quercus_undo::global::undo().expect("undo paste");
	{
		let g = lock(&project);
		for (&clip, &effect) in pasted.iter().zip(&pasted_effects) {
			assert_eq!(clip_track(&g.graph, clip), None);
			assert!(!g.graph.is_valid(effect));
		}
	}
	quercus_undo::global::redo().expect("redo paste");
	{
		let g = lock(&project);
		for (index, (&clip, &effect)) in pasted.iter().zip(&pasted_effects).enumerate() {
			assert!(clip_track(&g.graph, clip).is_some());
			assert!(g.graph.is_valid(effect));
			assert_eq!(
				g.graph.connected_output(effect, texture, -1),
				Some(sources[index])
			);
			assert_eq!(g.graph.connected_output(clip, texture, -1), Some(effect));
		}
	}
	quercus_undo::global::clear().unwrap();
}

#[test]
fn graded_multicam_cut_paste_preserves_camera_b_effects_and_undo() {
	let _guard = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, host, footage, media) = project_with_footage("paste_multicam_graded");
	let built = create_multicam_sequence(
		&project,
		host,
		&[footage, footage],
		&[0.0, 0.0],
		"Graded Multi-Cam",
	)
	.expect("multicam sequence");
	switch_multicam(&project, built.host_clip, 1, false, Rational::new(0, 1))
		.expect("switch to camera B");
	let original = multicam_state(&project, built.host_clip).expect("camera B state");
	let original_grade = crate::effect::insert_impl(
		&project,
		built.host_clip,
		0,
		"org.olivevideoeditor.Olive.ociogradingtransformlinear",
	)
	.expect("grade multicam host");

	let items = copy_clips(&project, &[built.host_clip]);
	assert_eq!(items.len(), 1);
	assert!(items[0].multicam.is_some());
	assert_eq!(items[0].effects.len(), 1);
	delete_clip(&project, built.host_clip).expect("cut multicam host");
	let pasted = paste_clips(&project, host, &items, 100).expect("paste multicam host")[0];

	let (pasted_camera, pasted_grade) = {
		let state = multicam_state(&project, pasted).expect("pasted multicam state");
		let g = lock(&project);
		assert_ne!(state.multicam, original.multicam);
		assert_eq!(state.sequence, original.sequence);
		assert_eq!(state.current_source, 1, "camera B remains selected");
		let entry = g.graph.get(state.multicam).unwrap();
		assert_eq!(
			entry
				.behavior
				.as_any()
				.and_then(|behavior| {
					behavior.downcast_ref::<quercus_node::nodes::multicamnode::MultiCamNode>()
				})
				.unwrap()
				.sequence,
			Some(original.sequence),
			"the cached sequence matches the restored reference"
		);
		let chain = crate::effect::full_chain(&g.graph, pasted);
		assert_eq!(chain[0], state.multicam);
		assert_eq!(chain.len(), 2);
		assert_ne!(chain[1], original_grade);
		assert_eq!(
			g.graph.get(chain[1]).unwrap().behavior.type_id(),
			"org.olivevideoeditor.Olive.ociogradingtransformlinear"
		);
		(state.multicam, chain[1])
	};

	quercus_undo::global::undo().expect("undo paste");
	assert!(multicam_state(&project, pasted).is_none());
	{
		let g = lock(&project);
		assert!(!g.graph.is_valid(pasted_camera));
		assert!(!g.graph.is_valid(pasted_grade));
	}
	quercus_undo::global::redo().expect("redo paste");
	{
		let state = multicam_state(&project, pasted).expect("redone multicam state");
		let g = lock(&project);
		assert_eq!(state.multicam, pasted_camera);
		assert_eq!(state.sequence, original.sequence);
		assert_eq!(state.current_source, 1);
		assert!(g.graph.is_valid(pasted_grade));
		assert_eq!(
			crate::effect::full_chain(&g.graph, pasted)[0],
			pasted_camera
		);
	}

	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}
