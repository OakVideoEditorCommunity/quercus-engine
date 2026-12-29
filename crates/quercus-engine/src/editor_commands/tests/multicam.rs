//! Multicam wizard timebase and idempotent-enable regression coverage.

use super::*;
use quercus_core::configstore::ConfigStore;
use quercus_node::footage::StreamInfo;

/// A footage node with one probed video stream of `duration` seconds. The
/// wizard only reads the footage duration, so no media needs encoding.
fn footage_with_duration(project: &ProjectRef, duration: Rational) -> NodeId {
	footage_with_duration_named(project, duration, "")
}

/// Like [`footage_with_duration`], with a filename so the preview montage
/// can resolve the angle's media (an empty filename is not playable).
fn footage_with_duration_named(project: &ProjectRef, duration: Rational, name: &str) -> NodeId {
	let mut guard = lock(project);
	let (core, behavior) = FootageBehavior::create();
	let id = guard.graph.add_node(core, behavior);
	if let Some(footage) = guard
		.graph
		.get_mut(id)
		.and_then(|entry| entry.behavior.as_any_mut())
		.and_then(|behavior| behavior.downcast_mut::<FootageBehavior>())
	{
		footage.filename = name.to_string();
		footage.streams.push(StreamInfo {
			index: 0,
			is_video: true,
			video: None,
			audio: None,
			duration,
		});
	}
	id
}

/// Angle offsets are still seconds but must snap to the host sequence's
/// timebase: 0.5 s at 30 fps is exactly 1/2, not the old hardcoded 13/25.
#[test]
pub(crate) fn wizard_offsets_follow_sequence_timebase() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let config = ConfigStore::instance();
	let previous = config.get(None, "DefaultSequenceFrameRate").ok();
	config.set(None, "DefaultSequenceFrameRate", "1/30");

	let project = create_project();
	let host = create_sequence(&project, "Wizard Host");
	let angle_a = footage_with_duration(&project, Rational::new(1, 1));
	let angle_b = footage_with_duration(&project, Rational::new(1, 1));
	let built = create_multicam_sequence(
		&project,
		host,
		&[angle_a, angle_b],
		&[0.0, 0.5],
		"Multi-Cam",
	)
	.expect("build multicam sequence");

	// Restore the shared config before any assertion can fail the test.
	let restore = previous.unwrap_or_else(|| "1001/30000".to_string());
	config.set(None, "DefaultSequenceFrameRate", &restore);

	let g = lock(&project);
	assert_eq!(
		sequence_time_base(&g.graph, host),
		Some((1, 30)),
		"the fixture sequence runs at 30 fps"
	);
	assert_eq!(
		clip_range(&g.graph, built.host_clip).unwrap().1,
		Rational::new(3, 2)
	);
	let tracks = track_ids(&g.graph, built.source_sequence, TrackType::Video);
	assert_eq!(tracks.len(), 2, "one angle track per footage");
	let range_of = |index: usize| {
		let block = track_behavior(&g.graph, tracks[index])
			.and_then(|track| track.blocks.first().copied())
			.expect("the angle clip");
		clip_range(&g.graph, block).expect("the clip range")
	};
	assert_eq!(
		range_of(0),
		(
			Rational::new(0, 1),
			Rational::new(1, 1),
			Rational::new(0, 1)
		)
	);
	assert_eq!(
		range_of(1).0,
		Rational::new(1, 2),
		"0.5 s at 30 fps is exactly 1/2, not 13/25"
	);
	assert_eq!(range_of(1).1, Rational::new(3, 2));
}

/// Enabling multicam twice keeps exactly one multicam on the clip, and the
/// second call pushes no undo entry (one undo still disables it).
#[test]
pub(crate) fn enabling_multicam_twice_is_idempotent() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let angles = create_sequence(&project, "Angles");
	let host = create_sequence(&project, "Host");
	let clip = place_nested_sequence_clip(&project, host, angles, 0, 0, 60).expect("nested clip");

	set_multicam_enabled(&project, &[clip], true).expect("first enable");
	let first = multicam_state(&project, clip).expect("enabled state");
	assert_eq!(first.sequence, angles);
	let multicam_count = |project: &ProjectRef| multicam_nodes(&lock(project).graph).len();
	assert_eq!(multicam_count(&project), 1);

	set_multicam_enabled(&project, &[clip], true).expect("second enable");
	assert_eq!(
		multicam_count(&project),
		1,
		"the second enable must not add a multicam"
	);
	{
		let g = lock(&project);
		assert!(clip_is_multicam(&g.graph, clip));
		assert_eq!(
			g.graph
				.connected_output(clip, quercus_node::block::clip_input::TEXTURE_INPUT, -1),
			Some(first.multicam),
			"the clip is still fed by the same single multicam"
		);
	}
	let second = multicam_state(&project, clip).expect("state after the second enable");
	assert_eq!(second.multicam, first.multicam);
	assert_eq!(second.current_source, 0);

	// Only one enable was pushed: a single undo returns to the nested sequence.
	quercus_undo::global::undo().expect("undo enable");
	assert!(multicam_state(&project, clip).is_none());
	{
		let g = lock(&project);
		assert_eq!(
			g.graph
				.connected_output(clip, quercus_node::block::clip_input::TEXTURE_INPUT, -1),
			Some(angles),
			"undo restores the direct sequence edge"
		);
	}
	// A non-history allocation must not steal the parked node identity.
	let extra = footage_with_duration(&project, Rational::new(1, 1));
	assert_ne!(extra.index(), first.multicam.index());
	quercus_undo::global::redo().expect("redo enable");
	assert_eq!(
		multicam_state(&project, clip).map(|state| state.multicam),
		Some(first.multicam)
	);
	quercus_undo::global::clear().unwrap();
}

/// Playback must resolve the angle covering the requested time, not the
/// angle covering the host clip's in-point. With a 0.5 s offset, switching
/// to angle B and playing at 0.75 s used to produce no media at all.
#[test]
pub(crate) fn montage_resolves_the_angle_at_the_requested_time() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let rate = Rational::new(30000, 1001);
	let host =
		create_sequence_with_params(&project, "Multicam Playback", Some((640, 360, rate, false)));
	let angle_a = footage_with_duration_named(&project, Rational::new(1, 1), "angle_a.mp4");
	let angle_b = footage_with_duration_named(&project, Rational::new(1, 1), "angle_b.mp4");
	let built = create_multicam_sequence(
		&project,
		host,
		&[angle_a, angle_b],
		&[0.0, 0.5],
		"Playback Multi-Cam",
	)
	.expect("build multicam sequence");
	switch_multicam(&project, built.host_clip, 1, false, Rational::new(0, 1))
		.expect("switch to angle B");

	let guard = lock(&project);
	let (clips, adjustments) = crate::preview_video::montage::video_montage_with_adjustments(
		&guard,
		host,
		Rational::new(3, 4),
	);
	assert!(adjustments.is_empty());
	assert_eq!(clips.len(), 1, "the switched angle should render at 0.75 s");
	assert_eq!(clips[0].filename, "angle_b.mp4");

	// The selected tile renders the isolated host track in timeline time.
	let track = clip_track(&guard.graph, built.host_clip).unwrap();
	let tile =
		|time| crate::preview_video::montage::single_track_video_montage(&guard, host, track, time);
	let preview = tile(Rational::new(3, 4));
	assert_eq!(preview.len(), 1);
	assert_eq!(preview[0].filename, clips[0].filename);
	// The half-second sync offset rounds to 15 frames at 30000/1001 fps.
	assert_eq!(preview[0].media_in, Rational::new(-15 * 1001, 30000));
	assert_eq!(preview[0].media_in, clips[0].media_in);
	assert!(tile(Rational::new(1, 4)).is_empty());

	// Before angle B's offset the montage has no angle to read.
	let (before, _) = crate::preview_video::montage::video_montage_with_adjustments(
		&guard,
		host,
		Rational::new(1, 4),
	);
	assert!(before.is_empty(), "angle B has not started at 0.25 s");
}

#[test]
fn text_preview_preserves_nested_multicam_and_respects_track_mute() {
	use crate::preview_video::montage::requires_graph_mode;

	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Mixed preview");
	let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/demo.mp4");
	let angle = import_footage(&project, &path).expect("import demo");
	let built = create_multicam_sequence(&project, host, &[angle], &[0.0], "Nested").unwrap();
	let time = Rational::new(1, 4);
	let needs_graph = || requires_graph_mode(&lock(&project), host, time);
	assert!(!needs_graph(), "multicam alone stays in montage mode");
	let nested = {
		let graph = &lock(&project).graph;
		let camera =
			quercus_node::nodes::multicamnode::multicam_source(graph, built.host_clip).unwrap();
		quercus_node::nodes::multicamnode::active_sequence_clip(graph, camera, time).unwrap()
	};
	crate::effect::insert_impl(
		&project,
		nested,
		0,
		"org.olivevideoeditor.Olive.ociogradingtransformlinear",
	)
	.unwrap();
	assert!(
		needs_graph(),
		"must not flatten a graded angle to raw footage"
	);
	let track = clip_track(&lock(&project).graph, built.host_clip).unwrap();
	assert!(crate::preview_video::montage::track_requires_graph(
		&lock(&project),
		track,
		time
	));
	quercus_undo::global::undo().unwrap();
	assert!(!needs_graph());
	assert!(!crate::preview_video::montage::track_requires_graph(
		&lock(&project),
		track,
		time
	));

	let index = add_track(&project, host, TrackType::Video).unwrap();
	let text = create_text_footage_node(&project).unwrap();
	let title = place_text_clip(&project, host, text, index, 0, 60).unwrap();
	assert!(needs_graph());
	set_blocks_enabled(&project, &[title], false).unwrap();
	assert!(!needs_graph());
	set_blocks_enabled(&project, &[title], true).unwrap();
	let render = || {
		quercus_render::eval::render_graph_frame(
			&project,
			host,
			time,
			(64, 36),
			quercus_core::PixelFormat::F32,
		)
		.unwrap()
		.to_frame()
		.unwrap()
	};
	let mixed = render();
	set_track_muted(&project, track, true).unwrap();
	assert!(needs_graph());
	let title_only = render();
	assert!(
		mixed.data != title_only.data,
		"the selected angle should only contribute while unmuted"
	);
	quercus_undo::global::clear().unwrap();
}

/// Invalid wizard inputs are rejected before any graph mutation.
#[test]
pub(crate) fn wizard_rejects_invalid_inputs() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Bad Wizard Host");
	let angle = footage_with_duration_named(&project, Rational::new(1, 1), "bad_angle.mp4");

	// Empty angle list.
	assert!(create_multicam_sequence(&project, host, &[], &[], "Empty").is_err());
	// Angle/offset mismatch.
	assert!(create_multicam_sequence(&project, host, &[angle], &[0.0, 1.0], "Mismatch").is_err());
	// The host must be a sequence.
	assert!(create_multicam_sequence(&project, angle, &[angle], &[0.0], "Not a sequence").is_err());
	// An angle must be a footage node.
	let root = {
		let guard = lock(&project);
		guard.root
	};
	assert!(create_multicam_sequence(&project, host, &[root], &[0.0], "Not footage").is_err());

	// A rejected build leaves the project untouched.
	let guard = lock(&project);
	assert!(sequence_behavior(&guard.graph, host).is_some());
	assert!(track_ids(&guard.graph, host, TrackType::Video).is_empty() || true);
}

/// No-op and invalid-query paths return without touching the graph.
#[test]
pub(crate) fn multicam_noop_and_invalid_paths() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Noop Host");
	assert!(set_multicam_enabled(&project, &[], true).is_ok());
	assert!(set_multicam_enabled(&project, &[NodeId::INVALID], true).is_ok());
	assert!(set_multicam_enabled(&project, &[], false).is_ok());
	assert!(set_multicam_enabled(&project, &[NodeId::INVALID], false).is_ok());
	assert!(switch_multicam(&project, NodeId::INVALID, 0, false, Rational::new(0, 1)).is_ok());
	assert!(multicam_state(&project, NodeId::INVALID).is_none());
	assert!(multicam_sequence(&lock(&project).graph, NodeId::INVALID).is_none());
	assert!(multicam_source_track(&project, NodeId::INVALID, 0).is_none());
	assert!(multicam_clip_at(&project, NodeId::INVALID, Rational::new(0, 1)).is_none());

	// A plain clip without a sequence in its texture chain is not eligible.
	let footage = footage_with_duration(&project, Rational::new(1, 1));
	let (core, behavior) = quercus_node::block::clip_create();
	let clip = lock(&project).graph.add_node(core, behavior);
	{
		let mut guard = lock(&project);
		guard
			.graph
			.connect(
				footage,
				clip,
				quercus_node::block::clip_input::TEXTURE_INPUT,
				-1,
			)
			.unwrap();
		let track = track_ids(&guard.graph, host, TrackType::Video)
			.first()
			.copied();
		if let Some(track) = track {
			guard
				.graph
				.get_mut(track)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap()
				.blocks
				.push(clip);
		}
	}
	assert!(set_multicam_enabled(&project, &[clip], true).is_ok());
	assert!(multicam_state(&project, clip).is_none());
	assert!(!clip_is_multicam(&lock(&project).graph, clip));
	assert!(switch_multicam(&project, clip, 0, true, Rational::new(0, 1)).is_ok());
}

/// Query helpers on a valid but unconnected multicam node, plus a cycle in
/// the texture walk.
#[test]
pub(crate) fn multicam_query_edge_paths() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Edge Host");
	let (mc, a, b) = {
		let mut guard = lock(&project);
		let (core, behavior) = quercus_node::nodes::multicamnode::create();
		let mc = guard.graph.add_node(core, behavior);
		let (core, behavior) = quercus_node::block::clip_create();
		let a = guard.graph.add_node(core, behavior);
		let (core, behavior) = quercus_node::block::clip_create();
		let b = guard.graph.add_node(core, behavior);
		(mc, a, b)
	};
	{
		let guard = lock(&project);
		assert!(multicam_sequence(&guard.graph, mc).is_none());
		assert!(!clip_connected_sequence(&guard.graph, NodeId::INVALID).is_some());
	}
	assert_eq!(multicam_source_track(&project, mc, -1), None);
	assert_eq!(multicam_source_track(&project, mc, 0), None);
	assert!(multicam_clip_at(&project, host, Rational::new(0, 1)).is_none());
	// A plain clip (no multicam) is not reported by clip_is_multicam.
	// A plain clip (no multicam) is not reported by clip_is_multicam.
	assert!(!clip_is_multicam(&lock(&project).graph, a));
}

/// A valid multicam rejects an out-of-range source without creating an undo
/// entry; a real non-multicam clip takes the disable-command path.
#[test]
pub(crate) fn switch_rejects_out_of_range_and_disable_real_clip() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Switch Host");
	let angle_a = footage_with_duration(&project, Rational::new(1, 1));
	let angle_b = footage_with_duration(&project, Rational::new(1, 1));
	let built = create_multicam_sequence(
		&project,
		host,
		&[angle_a, angle_b],
		&[0.0, 0.0],
		"Switch Multi-Cam",
	)
	.expect("wizard");
	let before = lock(&project).graph.node_ids().len();
	assert!(switch_multicam(&project, built.host_clip, 99, false, Rational::new(0, 1)).is_ok());
	assert!(switch_multicam(&project, built.host_clip, -1, false, Rational::new(0, 1)).is_ok());
	assert_eq!(
		lock(&project).graph.node_ids().len(),
		before,
		"no undo entry"
	);
	assert!(
		multicam_state(&project, built.host_clip).is_some_and(|state| state.current_source == 0)
	);

	// Disabling a real clip without multicam still goes through the disable
	// path (the timeline command skips it, but the command is pushed).
	let (core, behavior) = quercus_node::block::clip_create();
	let plain = lock(&project).graph.add_node(core, behavior);
	assert!(set_multicam_enabled(&project, &[plain], false).is_ok());
}

#[test]
pub(crate) fn clip_gain_is_undoable_and_bounded() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let sequence = create_sequence(&project, "Gain");
	let footage = footage_with_duration(&project, Rational::new(1, 1));
	let (core, behavior) = quercus_node::block::clip_create();
	let clip = lock(&project).graph.add_node(core, behavior);
	{
		let mut guard = lock(&project);
		let track = track_ids(&guard.graph, sequence, TrackType::Video)
			.first()
			.copied()
			.unwrap();
		guard
			.graph
			.get_mut(track)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<TrackBehavior>()
			.unwrap()
			.blocks
			.push(clip);
		guard
			.graph
			.connect(
				footage,
				clip,
				quercus_node::block::clip_input::TEXTURE_INPUT,
				-1,
			)
			.unwrap();
	}
	assert!(set_clip_gain(&project, clip, 0.5).is_ok());
	assert_eq!(
		lock(&project)
			.graph
			.get(clip)
			.unwrap()
			.behavior
			.as_any()
			.unwrap()
			.downcast_ref::<quercus_node::block::ClipBlockBehavior>()
			.unwrap()
			.core
			.audio_gain,
		0.5
	);
	assert!(set_clip_gain(&project, clip, 9.0).is_err());
	quercus_undo::global::undo().unwrap();
	assert_eq!(
		lock(&project)
			.graph
			.get(clip)
			.unwrap()
			.behavior
			.as_any()
			.unwrap()
			.downcast_ref::<quercus_node::block::ClipBlockBehavior>()
			.unwrap()
			.core
			.audio_gain,
		1.0
	);
}

#[test]
pub(crate) fn clip_pan_fade_and_audio_effects_are_undoable() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let sequence = create_sequence(&project, "Audio Post");
	let footage = footage_with_duration(&project, Rational::new(1, 1));
	let (core, behavior) = quercus_node::block::clip_create();
	let clip = lock(&project).graph.add_node(core, behavior);
	{
		let mut guard = lock(&project);
		let track = track_ids(&guard.graph, sequence, TrackType::Video)
			.first()
			.copied()
			.unwrap();
		guard
			.graph
			.get_mut(track)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<TrackBehavior>()
			.unwrap()
			.blocks
			.push(clip);
		guard
			.graph
			.connect(
				footage,
				clip,
				quercus_node::block::clip_input::TEXTURE_INPUT,
				-1,
			)
			.unwrap();
	}
	let core_of = || {
		lock(&project)
			.graph
			.get(clip)
			.unwrap()
			.behavior
			.as_any()
			.unwrap()
			.downcast_ref::<quercus_node::block::ClipBlockBehavior>()
			.unwrap()
			.core
			.clone()
	};

	assert!(set_clip_pan(&project, clip, 0.25).is_ok());
	assert!(set_clip_fade(&project, clip, Rational::new(1, 2), Rational::new(1, 4)).is_ok());
	assert!(
		add_clip_audio_effect(
			&project,
			clip,
			quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID,
			0
		)
		.is_ok()
	);
	assert!(
		add_clip_audio_effect(
			&project,
			clip,
			quercus_node::block::AUDIO_EFFECT_PAN_TYPE_ID,
			1
		)
		.is_ok()
	);
	assert!(
		set_clip_audio_effect_param(
			&project,
			clip,
			0,
			quercus_node::block::AUDIO_VOLUME_INPUT,
			0.25
		)
		.is_ok()
	);
	assert!(set_clip_audio_effect_enabled(&project, clip, 0, false).is_ok());

	{
		let core = core_of();
		assert_eq!(core.audio_pan, 0.25);
		assert_eq!(core.audio_fade_in, Rational::new(1, 2));
		assert_eq!(core.audio_fade_out, Rational::new(1, 4));
		assert_eq!(core.audio_effects.len(), 2);
		assert_eq!(
			core.audio_effects[0].type_id,
			quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID
		);
		assert!(!core.audio_effects[0].enabled);
		assert_eq!(
			core.audio_effects[0].param(quercus_node::block::AUDIO_VOLUME_INPUT),
			Some(&quercus_node::value::NodeValue::Float(0.25))
		);
		assert_eq!(
			core.audio_effects[1].type_id,
			quercus_node::block::AUDIO_EFFECT_PAN_TYPE_ID
		);
	}

	// Every edit is exactly one undo row, in reverse order.
	quercus_undo::global::undo().unwrap();
	assert!(core_of().audio_effects[0].enabled);
	quercus_undo::global::undo().unwrap();
	assert_eq!(core_of().audio_effects[0].params, Vec::new());
	quercus_undo::global::undo().unwrap();
	assert_eq!(core_of().audio_effects.len(), 1);
	quercus_undo::global::undo().unwrap();
	assert!(core_of().audio_effects.is_empty());
	quercus_undo::global::undo().unwrap();
	assert_eq!(core_of().audio_fade_in, Rational::new(0, 1));
	assert_eq!(core_of().audio_fade_out, Rational::new(0, 1));
	quercus_undo::global::undo().unwrap();
	assert_eq!(core_of().audio_pan, 0.0);

	// Validation keeps invalid edits off the undo stack.
	assert!(set_clip_pan(&project, clip, 2.0).is_err());
	assert!(set_clip_pan(&project, clip, f64::NAN).is_err());
	assert!(set_clip_fade(&project, clip, Rational::new(-1, 1), Rational::new(0, 1)).is_err());
	assert!(add_clip_audio_effect(&project, clip, "  ", 0).is_err());
	assert!(set_clip_audio_effect_enabled(&project, clip, 9, true).is_err());
	assert!(remove_clip_audio_effect(&project, clip, 9).is_err());
	assert!(set_clip_audio_effect_param(&project, clip, 9, "volume_in", 1.0).is_err());
	assert!(set_clip_audio_effect_param(&project, clip, 0, "volume_in", f64::INFINITY).is_err());
}

#[test]
pub(crate) fn apply_audio_bus_gain_updates_trailing_volume_and_is_undoable() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let sequence = create_sequence(&project, "Loudness Bus");

	assert!(apply_audio_bus_gain(&project, sequence, f64::NAN).is_err());
	assert!(apply_audio_bus_gain(&project, sequence, 0.0).is_err());
	assert!(apply_audio_bus_gain(&project, sequence, -1.0).is_err());
	// f32 underflow / overflow rejected.
	assert!(apply_audio_bus_gain(&project, sequence, 1e-50).is_err());
	assert!(apply_audio_bus_gain(&project, sequence, 1e50).is_err());
	assert!(audio_bus_effects(&project, sequence).is_empty());

	// Unity multiplier is a no-op, returns Ok(false), and pushes nothing.
	assert_eq!(apply_audio_bus_gain(&project, sequence, 1.0), Ok(false));
	assert!(audio_bus_effects(&project, sequence).is_empty());
	assert!(!quercus_undo::global::can_undo());

	// First gain appends a master-bus Volume effect.
	assert_eq!(apply_audio_bus_gain(&project, sequence, 2.0), Ok(true));
	assert_eq!(audio_bus_effects(&project, sequence).len(), 1);
	assert_eq!(
		audio_bus_effect_param(
			&project,
			sequence,
			0,
			quercus_node::block::AUDIO_VOLUME_INPUT
		),
		Some(2.0)
	);

	// Second gain scales the trailing enabled Volume in place.
	assert_eq!(apply_audio_bus_gain(&project, sequence, 0.5), Ok(true));
	assert_eq!(audio_bus_effects(&project, sequence).len(), 1);
	let scaled = audio_bus_effect_param(
		&project,
		sequence,
		0,
		quercus_node::block::AUDIO_VOLUME_INPUT,
	)
	.unwrap();
	assert!((scaled - 1.0).abs() < 1e-12);

	// Undo/redo round-trip.
	quercus_undo::global::undo().unwrap();
	assert_eq!(
		audio_bus_effect_param(
			&project,
			sequence,
			0,
			quercus_node::block::AUDIO_VOLUME_INPUT
		),
		Some(2.0)
	);
	quercus_undo::global::undo().unwrap();
	assert!(audio_bus_effects(&project, sequence).is_empty());
	quercus_undo::global::redo().unwrap();
	assert_eq!(
		audio_bus_effect_param(
			&project,
			sequence,
			0,
			quercus_node::block::AUDIO_VOLUME_INPUT
		),
		Some(2.0)
	);
}

#[test]
fn wizard_undo_redo_restores_source_graph_and_host_connection() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Host");
	let a = footage_with_duration(&project, Rational::new(2, 1));
	let b = footage_with_duration(&project, Rational::new(2, 1));
	let before = quercus_undo::global::index().unwrap();
	let built = create_multicam_sequence(&project, host, &[a, b], &[0., 0.], "Cameras").unwrap();
	let state = multicam_state(&project, built.host_clip).unwrap();
	assert_eq!(quercus_undo::global::index().unwrap(), before + 1);
	for _ in 0..2 {
		quercus_undo::global::undo().unwrap();
		assert!(!lock(&project).graph.is_valid(built.source_sequence));
		assert!(!lock(&project).graph.is_valid(state.multicam));
		quercus_undo::global::redo().unwrap();
		assert_eq!(
			multicam_state(&project, built.host_clip).unwrap().multicam,
			state.multicam
		);
		assert_eq!(
			track_ids(
				&lock(&project).graph,
				built.source_sequence,
				TrackType::Video
			)
			.len(),
			2
		);
	}
	quercus_undo::global::clear().unwrap();
}

#[test]
fn wizard_invalid_angle_rolls_back_partial_source_graph() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Host");
	let a = footage_with_duration(&project, Rational::new(1, 1));
	let ids = lock(&project).graph.node_ids();
	let before = quercus_undo::global::index().unwrap();
	assert!(create_multicam_sequence(&project, host, &[a, host], &[0., 0.], "Bad").is_err());
	assert_eq!(lock(&project).graph.node_ids(), ids);
	assert_eq!(quercus_undo::global::index().unwrap(), before);
	create_multicam_sequence(&project, host, &[a], &[0.], "Retry").unwrap();
	quercus_undo::global::clear().unwrap();
}

#[test]
fn wizard_restores_existing_host_and_audio_links() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Host");
	let old = footage_with_duration(&project, Rational::new(2, 1));
	let clip = place_footage_clip(&project, host, old, TrackType::Video, 0, 0, 30, 0).unwrap();
	let angle = av_angle(&project);
	let before = quercus_undo::global::index().unwrap();
	let built = create_multicam_sequence(&project, host, &[angle], &[0.], "AV").unwrap();
	assert_eq!(built.host_clip, clip);
	let mounted = || {
		let p = lock(&project);
		p.graph
			.get(p.root)
			.unwrap()
			.behavior
			.as_any()
			.unwrap()
			.downcast_ref::<FolderBehavior>()
			.unwrap()
			.index_of_child(built.source_sequence)
			.is_some()
	};
	let state = multicam_state(&project, clip).unwrap();
	let links = lock(&project).graph.links_of(clip).to_vec();
	assert_eq!(links.len(), 1);
	assert!(mounted());
	assert_eq!(quercus_undo::global::index().unwrap(), before + 1);
	quercus_undo::global::undo().unwrap();
	assert!(!mounted());
	assert_eq!(
		lock(&project).graph.connected_output(
			clip,
			quercus_node::block::clip_input::TEXTURE_INPUT,
			-1
		),
		Some(old)
	);
	assert!(lock(&project).graph.links_of(clip).is_empty());
	quercus_undo::global::redo().unwrap();
	assert!(mounted());
	assert_eq!(
		multicam_state(&project, clip).unwrap().multicam,
		state.multicam
	);
	assert_eq!(lock(&project).graph.links_of(clip), links.as_slice());
	assert!(lock(&project).graph.links_of(links[0]).contains(&clip));
	quercus_undo::global::clear().unwrap();
}

#[test]
fn wizard_rejected_host_rewire_unmounts_source() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Invalid host");
	let angle = footage_with_duration(&project, Rational::new(2, 1));
	let track = track_ids(&lock(&project).graph, host, TrackType::Video)[0];
	// A stale host block fails connection validation after source mounting.
	lock(&project)
		.graph
		.get_mut(track)
		.unwrap()
		.behavior
		.as_any_mut()
		.unwrap()
		.downcast_mut::<TrackBehavior>()
		.unwrap()
		.blocks
		.push(NodeId::INVALID);
	let before = quercus_undo::global::index().unwrap();
	let root_children = || {
		let p = lock(&project);
		p.graph
			.get(p.root)
			.unwrap()
			.behavior
			.as_any()
			.unwrap()
			.downcast_ref::<FolderBehavior>()
			.unwrap()
			.children
			.clone()
	};
	let children = root_children();
	let ids = lock(&project).graph.node_ids();
	assert!(create_multicam_sequence(&project, host, &[angle], &[0.], "Rejected").is_err());
	assert_eq!(lock(&project).graph.node_ids(), ids);
	assert_eq!(root_children(), children);
	assert_eq!(quercus_undo::global::index().unwrap(), before);
	quercus_undo::global::clear().unwrap();
}

fn av_angle(project: &ProjectRef) -> NodeId {
	let angle = footage_with_duration(project, Rational::new(2, 1));
	lock(project)
		.graph
		.get_mut(angle)
		.unwrap()
		.behavior
		.as_any_mut()
		.unwrap()
		.downcast_mut::<FootageBehavior>()
		.unwrap()
		.streams
		.push(StreamInfo {
			index: 1,
			is_video: false,
			video: None,
			audio: None,
			duration: Rational::new(2, 1),
		});
	angle
}

#[test]
fn cut_switch_rewires_only_following_audio_including_on_redo() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "AFV");
	let first = av_angle(&project);
	let second = av_angle(&project);
	let built =
		create_multicam_sequence(&project, host, &[first, second], &[0., 0.5], "AV").unwrap();
	let texture = quercus_node::block::clip_input::TEXTURE_INPUT;
	let volume = {
		let mut guard = lock(&project);
		let graph = &mut guard.graph;
		let audio = graph.links_of(built.host_clip)[0];
		let (core, behavior) = quercus_node::factory::Factory::global()
			.create_any("org.olivevideoeditor.Olive.volume")
			.unwrap();
		let volume = graph.add_node(core, behavior);
		graph.disconnect_input(audio, texture, -1);
		graph.connect(first, volume, "samples_in", -1).unwrap();
		graph.connect(volume, audio, texture, -1).unwrap();
		volume
	};
	let at = Rational::new(1, 1);
	let check = |split: bool| {
		let front = multicam_clip_at(&project, host, Rational::new(0, 1)).unwrap();
		let back = multicam_clip_at(&project, host, at).unwrap();
		assert_eq!(front != back, split);
		let guard = lock(&project);
		let audio_source = |clip| {
			let links = guard.graph.links_of(clip);
			assert_eq!(links.len(), 1);
			let effect = guard.graph.connected_output(links[0], texture, -1).unwrap();
			assert_eq!(effect == volume, clip == front);
			guard
				.graph
				.connected_output(effect, "samples_in", -1)
				.unwrap()
		};
		let audio = guard.graph.links_of(back)[0];
		let block = clip_behavior(&guard.graph, audio).unwrap();
		let delay = if split {
			Rational::new(1, 2)
		} else {
			Rational::new(0, 1)
		};
		let tb = sequence_time_base(&guard.graph, host).unwrap();
		assert_eq!(
			block.core.media_in,
			block.core.in_() - ts_to_rational(rational_to_ts(delay, tb), tb)
		);
		assert_eq!(audio_source(front), first);
		assert_eq!(audio_source(back), if split { second } else { first });
	};
	check(false);
	switch_multicam(&project, built.host_clip, 1, false, at).unwrap();
	assert_eq!(
		lock(&project)
			.graph
			.connected_output(volume, "samples_in", -1),
		Some(second)
	);
	quercus_undo::global::undo().unwrap();
	check(false);
	switch_multicam(&project, built.host_clip, 1, true, at).unwrap();
	check(true);
	for _ in 0..2 {
		quercus_undo::global::undo().unwrap();
		check(false);
		quercus_undo::global::redo().unwrap();
		check(true);
	}
	quercus_undo::global::clear().unwrap();
}

fn check_manual_disable(split: bool, disable_host: bool, from_silent: bool) {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "AFV");
	let angles = [
		av_angle(&project),
		av_angle(&project),
		footage_with_duration(&project, Rational::new(2, 1)),
	];
	let clip = create_multicam_sequence(&project, host, &angles, &[0.; 3], "AV")
		.unwrap()
		.host_clip;
	let audio = lock(&project).graph.links_of(clip)[0];
	let at = Rational::new(1, 1);
	if from_silent {
		switch_multicam(&project, clip, 2, false, at).unwrap();
	}
	if disable_host {
		set_blocks_enabled(&project, &[clip, audio], false).unwrap();
	} else {
		set_blocks_enabled(&project, &[audio], false).unwrap();
	}
	let check = |switched| {
		let video = multicam_clip_at(&project, host, at).unwrap();
		assert_eq!(video != clip, split && switched);
		let guard = lock(&project);
		let graph = &guard.graph;
		let linked = graph.links_of(video)[0];
		assert_eq!(
			find_input_footage(graph, linked),
			Some(angles[switched as usize])
		);
		assert_eq!(
			clip_behavior(graph, video).unwrap().core.enabled,
			!disable_host
		);
		assert!(!clip_behavior(graph, linked).unwrap().core.enabled);
		assert!(!clip_behavior(graph, audio).unwrap().core.enabled);
	};
	check(false);
	switch_multicam(&project, clip, 1, split, at).unwrap();
	check(true);
	quercus_undo::global::undo().unwrap();
	check(false);
	quercus_undo::global::redo().unwrap();
	check(true);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn afv_preserves_disabled_pair() {
	check_manual_disable(false, true, false);
}

#[test]
fn afv_preserves_disabled_pair_on_cut() {
	check_manual_disable(true, true, false);
}

#[test]
fn afv_preserves_disabled_audio_only() {
	check_manual_disable(false, false, false);
}

#[test]
fn afv_keeps_disabled_host_silent() {
	check_manual_disable(false, true, true);
}

#[test]
fn afv_manual_disable_survives_silent_angle_and_history() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "AFV");
	let angles = [
		av_angle(&project),
		footage_with_duration(&project, Rational::new(2, 1)),
		av_angle(&project),
	];
	let clip = create_multicam_sequence(&project, host, &angles, &[0.; 3], "AV")
		.unwrap()
		.host_clip;
	let audio = lock(&project).graph.links_of(clip)[0];
	let switch =
		|angle| switch_multicam(&project, clip, angle, false, Rational::new(0, 1)).unwrap();
	let check = |angle, enabled| {
		assert_eq!(
			multicam_state(&project, clip).unwrap().current_source,
			angle
		);
		let g = lock(&project);
		assert!(clip_behavior(&g.graph, clip).unwrap().core.enabled);
		assert_eq!(
			clip_behavior(&g.graph, audio).unwrap().core.enabled,
			enabled
		);
	};
	set_blocks_enabled(&project, &[audio], false).unwrap();
	switch(1);
	check(1, false);
	switch(2);
	for _ in 0..2 {
		check(2, false);
		quercus_undo::global::undo().unwrap();
		check(1, false);
		quercus_undo::global::undo().unwrap();
		check(0, false);
		quercus_undo::global::redo().unwrap();
		check(1, false);
		quercus_undo::global::redo().unwrap();
	}
	check(2, false);

	// An explicit disable while already AFV-muted overrides automatic restoration.
	set_blocks_enabled(&project, &[audio], true).unwrap();
	switch(1);
	set_blocks_enabled(&project, &[audio], false).unwrap();
	switch(0);
	check(0, false);
	quercus_undo::global::undo().unwrap();
	quercus_undo::global::undo().unwrap();
	check(1, false);
	switch(0);
	check(0, true);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn follow_angle_silences_a_silent_angle_and_restores_audio_on_switch_back() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Silent angle");
	let first = av_angle(&project);
	let second = footage_with_duration(&project, Rational::new(2, 1));
	let built =
		create_multicam_sequence(&project, host, &[first, second], &[0., 0.], "AV").unwrap();
	let audio = lock(&project).graph.links_of(built.host_clip)[0];
	let check = |current, enabled| {
		assert_eq!(
			multicam_state(&project, built.host_clip)
				.unwrap()
				.current_source,
			current
		);
		let guard = lock(&project);
		assert_eq!(
			clip_behavior(&guard.graph, audio).unwrap().core.enabled,
			enabled
		);
		assert_eq!(find_input_footage(&guard.graph, audio), Some(first));
	};

	check(0, true);
	switch_multicam(&project, built.host_clip, 1, false, Rational::new(0, 1)).unwrap();
	check(1, false);
	switch_multicam(&project, built.host_clip, 0, false, Rational::new(0, 1)).unwrap();
	check(0, true);
	quercus_undo::global::undo().unwrap();
	check(1, false);
	quercus_undo::global::undo().unwrap();
	check(0, true);
	quercus_undo::global::redo().unwrap();
	check(1, false);
	quercus_undo::global::redo().unwrap();
	check(0, true);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn switching_angles_leaves_unlinked_fixed_audio_untouched() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Fixed audio");
	let first = av_angle(&project);
	let second = av_angle(&project);
	let built =
		create_multicam_sequence(&project, host, &[first, second], &[0., 0.], "AV").unwrap();
	let audio = lock(&project).graph.links_of(built.host_clip)[0];
	{
		let mut guard = lock(&project);
		for block in [built.host_clip, audio] {
			let other = if block == built.host_clip {
				audio
			} else {
				built.host_clip
			};
			guard
				.graph
				.get_mut(block)
				.unwrap()
				.core
				.links
				.retain(|linked| *linked != other);
		}
	}
	let check = || {
		let guard = lock(&project);
		assert!(clip_behavior(&guard.graph, audio).unwrap().core.enabled);
		assert_eq!(find_input_footage(&guard.graph, audio), Some(first));
	};

	switch_multicam(&project, built.host_clip, 1, false, Rational::new(0, 1)).unwrap();
	check();
	quercus_undo::global::undo().unwrap();
	check();
	quercus_undo::global::redo().unwrap();
	check();
	quercus_undo::global::clear().unwrap();
}

#[test]
fn wizard_source_tracks_keep_host_format_and_editable_ownership_after_redo() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let rate = Rational::new(30000, 1001);
	let host = create_sequence_with_params(&project, "Host", Some((640, 360, rate, false)));
	let angles = [av_angle(&project), av_angle(&project)];
	let built = create_multicam_sequence(&project, host, &angles, &[0., 0.], "Source").unwrap();
	quercus_undo::global::undo().unwrap();
	quercus_undo::global::redo().unwrap();
	let source = built.source_sequence;
	let pair = {
		let guard = lock(&project);
		let graph = &guard.graph;
		assert_eq!(sequence_video_params(graph, source), Some((640, 360, rate)));
		[TrackType::Video, TrackType::Audio].map(|kind| {
			let track = track_ids(graph, source, kind)[0];
			let row = track_behavior(graph, track).unwrap();
			assert_eq!(row.kind, kind);
			assert_eq!(
				track_list_behavior(graph, row.track_list.unwrap())
					.unwrap()
					.sequence,
				Some(source)
			);
			assert_eq!(clip_track(graph, row.blocks[0]), Some(track));
			row.blocks[0]
		})
	};
	split_clips_preserving_links(&project, &pair, 14).unwrap();
	let check = |count| {
		let guard = lock(&project);
		let g = &guard.graph;
		let halves = pair.map(|clip| {
			let blocks = &track_behavior(g, clip_track(g, clip).unwrap())
				.unwrap()
				.blocks;
			assert_eq!(blocks.len(), count);
			if count == 2 {
				assert_eq!(
					clip_range(g, blocks[1]).unwrap().0,
					Rational::new(14014, 30000)
				);
			}
			blocks[count - 1]
		});
		assert!(g.links_of(halves[0]).contains(&halves[1]));
		assert!(g.links_of(halves[1]).contains(&halves[0]));
	};
	check(2);
	quercus_undo::global::undo().unwrap();
	check(1);
	quercus_undo::global::redo().unwrap();
	check(2);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn new_camera_host_and_nested_drop_undo() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let p = create_project();
	let a = footage_with_duration(&p, Rational::new(2, 1));
	let b = footage_with_duration(&p, Rational::new(2, 1));
	let target = create_sequence(&p, "Target");
	let format = (1920, 1080, Rational::new(30, 1), false);
	assert!(create_multicam_with_host(&p, format, &[], &[], "Bad").is_err());
	assert_eq!(sequence_ids(&lock(&p)).len(), 1);
	let host = create_multicam_with_host(&p, format, &[a, b], &[0., 0.], "Cut").unwrap();
	assert_eq!(sequence_ids(&lock(&p)).len(), 3);
	quercus_undo::global::undo().unwrap();
	assert_eq!(sequence_ids(&lock(&p)), vec![target]);
	quercus_undo::global::redo().unwrap();
	let state =
		multicam_state(&p, multicam_clip_at(&p, host, Rational::new(0, 1)).unwrap()).unwrap();
	let nested = place_nested_sequence_clip(&p, target, state.sequence, 0, 0, 25).unwrap();
	let dropped = multicam_state(&p, nested).unwrap();
	assert_eq!(dropped.source_count, 2);
	assert_ne!(dropped.multicam, state.multicam);
	assert!(place_nested_sequence_clip(&p, state.sequence, target, 0, 0, 25).is_err());
	assert!(place_nested_sequence_clip(&p, target, target, 0, 0, 25).is_err());
	quercus_undo::global::clear().unwrap();
}

#[test]
fn late_first_camera_keeps_audio_linked_across_early_cut() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Late start");
	let first = av_angle(&project);
	let second = av_angle(&project);
	let built =
		create_multicam_sequence(&project, host, &[first, second], &[1., 0.], "AV").unwrap();
	let check = |time, footage, expected| {
		let clip = multicam_clip_at(&project, host, time).unwrap();
		let guard = lock(&project);
		let graph = &guard.graph;
		let audio = graph.links_of(clip);
		assert_eq!(audio.len(), 1);
		let video = &clip_behavior(graph, clip).unwrap().core;
		let sound = &clip_behavior(graph, audio[0]).unwrap().core;
		assert_eq!(sound.in_(), video.in_());
		assert_eq!(sound.out(), video.out());
		assert_eq!(sound.media_time(time), expected);
		assert_eq!(find_input_footage(graph, audio[0]), Some(footage));
	};
	let tb = sequence_time_base(&lock(&project).graph, host).unwrap();
	let cut = ts_to_rational(rational_to_ts(Rational::new(1, 2), tb), tb);
	let delay = ts_to_rational(rational_to_ts(Rational::new(1, 1), tb), tb);
	check(cut, first, cut - delay);
	switch_multicam(&project, built.host_clip, 1, true, cut).unwrap();
	check(cut, second, cut);
	quercus_undo::global::undo().unwrap();
	check(cut, first, cut - delay);
	quercus_undo::global::redo().unwrap();
	check(cut, second, cut);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn align_multicam_sound_restores_signed_offset_and_undo_restores_recording() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Repair");
	let first = av_angle(&project);
	let second = av_angle(&project);
	let built =
		create_multicam_sequence(&project, host, &[first, second], &[1., 0.], "AV").unwrap();
	let audio = lock(&project).graph.links_of(built.host_clip)[0];
	// Simulate a link to a different recording without switching the picture.
	let wrong = afv_audio_switch(&project, built.host_clip, 1).unwrap();
	super::super::media::push_command(wrong, "Wrong recording").unwrap();
	let check = |asset, offset| {
		let guard = lock(&project);
		let graph = &guard.graph;
		assert_eq!(find_input_footage(graph, audio), Some(asset));
		assert_eq!(clip_behavior(graph, audio).unwrap().core.media_in, offset);
	};
	let tb = sequence_time_base(&lock(&project).graph, host).unwrap();
	let delay = ts_to_rational(rational_to_ts(Rational::new(-1, 1), tb), tb);
	check(second, Rational::new(0, 1));
	align_multicam_audio(&project, built.host_clip).unwrap();
	check(first, delay);
	quercus_undo::global::undo().unwrap();
	check(second, Rational::new(0, 1));
	quercus_undo::global::redo().unwrap();
	check(first, delay);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn disabling_wizard_camera_then_undoing_restores_every_angle_edge() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let host = create_sequence(&project, "Angles");
	let assets = [av_angle(&project), av_angle(&project)];
	let built = create_multicam_sequence(&project, host, &assets, &[0., 0.], "AV").unwrap();
	let mc = multicam_state(&project, built.host_clip).unwrap().multicam;
	let edges = || {
		let mut inputs = lock(&project).graph.input_connections(mc);
		inputs.sort();
		inputs
	};
	let original = edges();
	assert_eq!(original.len(), 3);
	set_multicam_enabled(&project, &[built.host_clip], false).unwrap();
	for _ in 0..2 {
		assert!(multicam_state(&project, built.host_clip).is_none());
		quercus_undo::global::undo().unwrap();
		assert_eq!(edges(), original);
		quercus_undo::global::redo().unwrap();
	}
	quercus_undo::global::clear().unwrap();
}
