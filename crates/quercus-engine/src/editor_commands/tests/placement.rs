//! Clipboard, placement, splitting, trimming and linked-move behavior tests.

use super::*;
#[test]

/// `copy_clips` skips non-clips, stale ids, trackless clips, non-track
/// owners and listless tracks; `paste_clips` validates its arguments and
/// installs the pasted group's links.
pub(crate) fn copy_and_paste_cover_skip_and_error_branches() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, seq, footage, media) = project_with_footage("copy_paste");
	let dropped = place_footage_clips_linked(
		&project,
		seq,
		footage,
		&[(TrackType::Video, 0), (TrackType::Audio, 0)],
		0,
		10,
		0,
	)
	.expect("linked drop");
	let (video, audio) = (dropped[0], dropped[1]);
	let tb = {
		let g = lock(&project);
		sequence_time_base(&g.graph, seq).expect("time base")
	};

	rename_blocks(&project, &[video], "Edited").unwrap();
	{
		use quercus_node::keyframe::{Interpolation, Keyframe};
		use quercus_node::value::NodeValue;
		let mut g = lock(&project);
		let entry = g.graph.get_mut(audio).unwrap();
		entry.core.override_color = 3;
		let core = &mut entry
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<ClipBlockBehavior>()
			.unwrap()
			.core;
		core.audio_gain = 0.25;
		core.audio_pan = -0.75;
		core.enabled = false;
		core.audio_gain_keyframes.set_key(Keyframe {
			time: ts_to_rational(3, tb),
			value: NodeValue::Float(0.25),
			interpolation: Interpolation::Linear,
			bezier_in: (0., 0.),
			bezier_out: (0., 0.),
		});
	}
	// The clipboard captures the clip's speed.
	{
		let mut g = lock(&project);
		if let Some(c) = g
			.graph
			.get_mut(video)
			.and_then(|e| e.behavior.as_any_mut())
			.and_then(|a| a.downcast_mut::<ClipBlockBehavior>())
		{
			c.core.speed = 2.0;
		}
	}
	let track = video_track_of(&project, seq);
	let adj = create_adjustment_layer(&project, seq, track, 50, 60).expect("adjustment");
	let bogus = id_of(9_000_010).unwrap();
	let items = copy_clips(&project, &[adj, bogus, video, audio]);
	assert_eq!(items.len(), 2, "only the two real clips are captured");
	assert!(
		items
			.iter()
			.any(|i| i.speed == 2.0 && i.kind == TrackType::Video),
		"the speed travels with the clipboard clip"
	);

	let mut invalid_time_base = items.clone();
	invalid_time_base[0].time_base.1 = 0;
	assert!(paste_clips(&project, seq, &invalid_time_base, 100).is_err());
	assert!(paste_clips_insert(&project, seq, &invalid_time_base, 100).is_err());

	// A trackless clip is skipped.
	let audio_track = {
		let g = lock(&project);
		clip_track(&g.graph, audio).expect("the audio track")
	};
	quercus_timeline::util::track_ripple_remove_block(
		&node_ref(&project, audio_track),
		&node_ref(&project, audio),
	);
	assert!(
		copy_clips(&project, &[audio]).is_empty(),
		"a trackless clip is skipped"
	);

	// A clip whose owner is not a track is skipped.
	let folder = create_folder(&project, "Fake Track").expect("folder");
	set_clip_track(&project, video, Some(folder));
	assert!(
		copy_clips(&project, &[video]).is_empty(),
		"a non-track owner is skipped"
	);
	set_clip_track(&project, video, Some(track));

	// A track without a list, and a dangling list reference, are skipped.
	set_track_list(&project, track, None);
	assert!(
		copy_clips(&project, &[video]).is_empty(),
		"a listless track is skipped"
	);
	set_track_list(&project, track, Some(bogus));
	assert!(
		copy_clips(&project, &[video]).is_empty(),
		"a dangling list is skipped"
	);
	set_track_list(&project, track, Some(video_list_of(&project, seq)));

	// paste argument errors.
	assert!(paste_clips(&project, seq, &[], 0).is_err());
	let zero = create_sequence_with_params(
		&project,
		"Zero Paste",
		Some((10, 10, Rational::new(0, 1), false)),
	);
	assert!(
		paste_clips(&project, zero, &items, 0).is_err(),
		"a sequence without a valid frame rate is rejected"
	);
	let mut subtitle = items[0].clone();
	subtitle.kind = TrackType::Subtitle;
	assert!(
		paste_clips(&project, seq, &[subtitle], 0).is_err(),
		"no subtitle track list"
	);
	let list = video_list_of(&project, seq);
	let saved_tracks = {
		let mut g = lock(&project);
		let l = g
			.graph
			.get_mut(list)
			.and_then(|e| e.behavior.as_any_mut())
			.and_then(|a| a.downcast_mut::<TrackListBehavior>())
			.expect("list behavior");
		let saved = l.tracks.clone();
		l.tracks.clear();
		saved
	};
	let mut video_item = items[0].clone();
	video_item.kind = TrackType::Video;
	assert!(
		paste_clips(&project, seq, &[video_item], 0).is_err(),
		"no track of the clip's kind to paste onto"
	);
	{
		let mut g = lock(&project);
		if let Some(l) = g
			.graph
			.get_mut(list)
			.and_then(|e| e.behavior.as_any_mut())
			.and_then(|a| a.downcast_mut::<TrackListBehavior>())
		{
			l.tracks = saved_tracks;
		}
	}

	// A stale footage id fails the connect step.
	let mut bad = items[0].clone();
	bad.footage = bogus;
	assert!(paste_clips(&project, seq, &[bad], 0).is_err());

	// Success: the group is linked, the speed survives, and an
	// out-of-range track index clamps.
	let mut clamped = items[0].clone();
	clamped.track_index = 99;
	let pasted = paste_clips(&project, seq, &[clamped, items[1].clone()], 100).expect("paste");
	assert_eq!(pasted.len(), 2);
	{
		let g = lock(&project);
		assert_eq!(g.graph.get(pasted[0]).unwrap().core.label, "Edited");
		assert_eq!(g.graph.get(pasted[1]).unwrap().core.override_color, 3);
		let core = &clip_behavior(&g.graph, pasted[1]).unwrap().core;
		assert!(!core.enabled);
		assert_eq!(core.audio_gain, 0.25);
		assert_eq!(core.audio_pan, -0.75);
		assert_eq!(
			core.audio_gain_keyframes.keys()[0].time,
			ts_to_rational(103, tb)
		);
	}
	{
		let g = lock(&project);
		assert!(
			g.graph.links_of(pasted[0]).contains(&pasted[1]),
			"the pasted group is linked"
		);
		assert_eq!(
			clip_behavior(&g.graph, pasted[0]).map(|c| c.core.speed),
			Some(2.0)
		);
		assert_eq!(
			rational_to_ts(clip_range(&g.graph, pasted[0]).unwrap().0, tb),
			100,
			"the paste lands at the playhead"
		);
		let video_tracks = track_ids(&g.graph, seq, TrackType::Video);
		assert_eq!(
			clip_track(&g.graph, pasted[0]),
			Some(*video_tracks.last().unwrap()),
			"the out-of-range track index clamps to the last track"
		);
	}
	quercus_undo::global::undo().unwrap();
	assert!(!lock(&project).graph.are_linked(pasted[0], pasted[1]));
	quercus_undo::global::redo().unwrap();
	assert!(lock(&project).graph.are_linked(pasted[0], pasted[1]));

	let _ = std::fs::remove_file(&media);
	quercus_undo::global::clear().unwrap();
}

/// Split / split-preserving-links, trim, ripple trim, roll, slide, slip
/// and the same- and cross-track moves cover both their validation errors
/// and their no-op clamps.
#[test]
pub(crate) fn split_trim_ripple_roll_slide_slip_and_move_paths() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, seq, footage, media) = project_with_footage("edit_ops");
	let track = video_track_of(&project, seq);
	let a = place_clip(&project, seq, footage, 0, 10);
	let b = place_clip(&project, seq, footage, 10, 20);
	let c = place_clip(&project, seq, footage, 20, 30);
	let tb = {
		let g = lock(&project);
		sequence_time_base(&g.graph, seq).expect("time base")
	};
	let bogus = id_of(9_000_011).unwrap();

	// split: stale / edge frames / success.
	assert!(split_clip(&project, bogus, 5).is_err());
	assert!(split_clip(&project, a, 0).is_err());
	assert!(split_clip(&project, a, 10).is_err());
	split_clip(&project, a, 5).expect("split");
	assert_eq!(clip_ids(&lock(&project).graph, track).len(), 4);
	quercus_undo::global::undo().unwrap();
	assert_eq!(clip_ids(&lock(&project).graph, track).len(), 3);

	// split preserving links: empty input is a no-op, a linked pair
	// splits as one row.
	assert!(split_clips_preserving_links(&project, &[], 5).is_ok());
	let pair = place_footage_clips_linked(
		&project,
		seq,
		footage,
		&[(TrackType::Video, 0), (TrackType::Audio, 0)],
		40,
		50,
		0,
	)
	.expect("linked pair");
	split_clips_preserving_links(&project, &pair, 45).expect("split the pair");
	quercus_undo::global::undo().unwrap();

	// trim: invalid, unchanged, both ends, in-only and out-only.
	assert!(trim_clip(&project, a, -1, 5).is_err());
	assert!(trim_clip(&project, a, 5, 5).is_err());
	assert!(trim_clip(&project, bogus, 0, 5).is_err());
	trim_clip(&project, a, 0, 10).expect("unchanged trim");
	trim_clip(&project, a, 2, 8).expect("trim both ends");
	assert_eq!(
		clip_range(&lock(&project).graph, a),
		Some((
			ts_to_rational(2, tb),
			ts_to_rational(8, tb),
			ts_to_rational(2, tb),
		)),
		"the trim-in shifts the media in-point with the edge"
	);
	quercus_undo::global::undo().unwrap();
	assert_eq!(
		clip_range(&lock(&project).graph, a),
		Some((
			Rational::new(0, 1),
			ts_to_rational(10, tb),
			Rational::new(0, 1)
		))
	);
	trim_clip(&project, a, 2, 10).expect("in-only trim");
	quercus_undo::global::undo().unwrap();
	trim_clip(&project, a, 0, 8).expect("out-only trim");
	quercus_undo::global::undo().unwrap();

	// ripple trim: null delta, trim-in (tail follows right), trim-out
	// (tail follows left).
	assert!(ripple_trim_clip(&project, bogus, true, 5).is_err());
	ripple_trim_clip(&project, b, true, 10).expect("null delta");
	ripple_trim_clip(&project, b, true, 12).expect("ripple in");
	assert_eq!(
		clip_range(&lock(&project).graph, b).unwrap().0,
		ts_to_rational(12, tb)
	);
	assert_eq!(
		clip_range(&lock(&project).graph, c).unwrap().0,
		ts_to_rational(22, tb),
		"the tail shifted right"
	);
	quercus_undo::global::undo().unwrap();
	ripple_trim_clip(&project, b, false, 18).expect("ripple out");
	assert_eq!(
		clip_range(&lock(&project).graph, b).unwrap().1,
		ts_to_rational(18, tb)
	);
	assert_eq!(
		clip_range(&lock(&project).graph, c).unwrap().0,
		ts_to_rational(18, tb),
		"the tail followed the out edge"
	);
	quercus_undo::global::undo().unwrap();

	// roll edit: non-clip, non-adjacent, escaping and unmoved boundaries,
	// then the real roll.
	assert!(roll_edit(&project, track, footage, b, 15).is_err());
	assert!(roll_edit(&project, track, a, c, 15).is_err());
	assert!(roll_edit(&project, track, a, b, 0).is_err());
	assert!(
		roll_edit(&project, track, a, b, 10).is_ok(),
		"unmoved boundary"
	);
	roll_edit(&project, track, a, b, 12).expect("roll");
	{
		// The roll moves the shared seam to 12: the left clip keeps its
		// in point and grows at its out (media window untouched), the
		// follower keeps its out point and its head is consumed (its
		// media in advances by the rolled amount).
		let g = lock(&project);
		assert_eq!(
			clip_range(&g.graph, a).unwrap(),
			(
				Rational::new(0, 1),
				ts_to_rational(12, tb),
				Rational::new(0, 1)
			)
		);
		assert_eq!(
			clip_range(&g.graph, b).unwrap(),
			(
				ts_to_rational(12, tb),
				ts_to_rational(20, tb),
				ts_to_rational(2, tb)
			),
			"the follower's head loses the 2 rolled frames from its media"
		);
	}
	quercus_undo::global::undo().unwrap();

	// slide: unmoved clip and a valid move; requests that exhaust either
	// neighbor are rejected without moving any of the three clips.
	assert!(slide_clip(&project, bogus, 5).is_err());
	slide_clip(&project, b, 10).expect("unmoved slide");
	slide_clip(&project, b, 15).expect("slide right");
	{
		let g = lock(&project);
		assert_eq!(clip_range(&g.graph, b).unwrap().0, ts_to_rational(15, tb));
		assert_eq!(clip_range(&g.graph, a).unwrap().1, ts_to_rational(15, tb));
		assert_eq!(clip_range(&g.graph, c).unwrap().0, ts_to_rational(25, tb));
	}
	quercus_undo::global::undo().unwrap();
	for new_start in [0, 20] {
		assert!(slide_clip(&project, b, new_start).is_err());
		let g = lock(&project);
		assert_eq!(clip_range(&g.graph, a).unwrap().1, ts_to_rational(10, tb));
		assert_eq!(clip_range(&g.graph, b).unwrap().0, ts_to_rational(10, tb));
		assert_eq!(clip_range(&g.graph, c).unwrap().0, ts_to_rational(20, tb));
	}

	// slip: a negative request clamps to the old media in (a no-op),
	// otherwise only the media in-point moves.
	assert!(slip_clip(&project, bogus, 5).is_err());
	slip_clip(&project, b, -5).expect("clamped slip is a no-op");
	slip_clip(&project, b, 7).expect("slip");
	{
		let g = lock(&project);
		let (in_r, _, media_in) = clip_range(&g.graph, b).expect("b is a clip");
		assert_eq!(media_in, ts_to_rational(7, tb));
		assert_eq!(in_r, ts_to_rational(10, tb), "the range stays put");
	}
	quercus_undo::global::undo().unwrap();

	// move: stale id, negative clamp, real move.
	assert!(move_clip(&project, bogus, 3).is_err());
	move_clip(&project, b, -50).expect("move clamps to zero");
	assert_eq!(
		clip_range(&lock(&project).graph, b).unwrap().0,
		Rational::new(0, 1)
	);
	quercus_undo::global::undo().unwrap();
	move_clip(&project, b, 40).expect("move");
	assert_eq!(
		clip_range(&lock(&project).graph, b).unwrap().0,
		ts_to_rational(40, tb)
	);
	quercus_undo::global::undo().unwrap();

	// move to track: stale clip, destination without a list, trackless
	// clip, then the cross-track move and its undo.
	let index = add_track(&project, seq, TrackType::Video).expect("third video track");
	let track2 = {
		let g = lock(&project);
		track_ids(&g.graph, seq, TrackType::Video)[index]
	};
	let folder = create_folder(&project, "Dest Folder").expect("folder");
	assert!(move_clip_to_track(&project, bogus, track2, 0).is_err());
	assert!(move_clip_to_track(&project, b, folder, 0).is_err());
	let d = place_clip(&project, seq, footage, 60, 70);
	let d_track = {
		let g = lock(&project);
		clip_track(&g.graph, d).expect("d on a track")
	};
	quercus_timeline::util::track_ripple_remove_block(
		&node_ref(&project, d_track),
		&node_ref(&project, d),
	);
	assert!(move_clip_to_track(&project, d, track2, 0).is_err());
	move_clip_to_track(&project, b, track2, 30).expect("cross-track move");
	{
		let g = lock(&project);
		assert_eq!(clip_track(&g.graph, b), Some(track2));
		assert_eq!(clip_range(&g.graph, b).unwrap().0, ts_to_rational(30, tb));
	}
	quercus_undo::global::undo().unwrap();

	// move with links: group to another track, the group-wide clamp at
	// zero, and ignoring self / stale / off-track linked ids.
	let pair = place_footage_clips_linked(
		&project,
		seq,
		footage,
		&[(TrackType::Video, 0), (TrackType::Audio, 0)],
		80,
		90,
		0,
	)
	.expect("linked pair");
	let (v2, a2) = (pair[0], pair[1]);
	// A linked audio clip may begin between video frames. Moving the
	// pair must retain that offset, including after reversing the move.
	let audio = clip_track(&lock(&project).graph, a2).unwrap();
	let offset = ts_to_rational(80, tb) + Rational::new(1, 48000);
	push_multi(
		move_clip_to_track_commands(&project, a2, audio, MovePosition::Exact(offset)).unwrap(),
		"Offset audio",
	)
	.unwrap();
	move_clip_with_links(&project, v2, Some(track2), 100, &[a2]).unwrap();
	assert_eq!(
		clip_range(&lock(&project).graph, a2).unwrap().0,
		offset + ts_to_rational(20, tb)
	);
	quercus_undo::global::undo().unwrap();
	assert_eq!(clip_range(&lock(&project).graph, a2).unwrap().0, offset);
	quercus_undo::global::undo().unwrap();
	move_clip_with_links(&project, v2, Some(track2), 100, &[a2, a2]).expect("group move");
	{
		let g = lock(&project);
		assert_eq!(clip_track(&g.graph, v2), Some(track2));
		assert_eq!(clip_range(&g.graph, v2).unwrap().0, ts_to_rational(100, tb));
		assert_eq!(clip_range(&g.graph, a2).unwrap().0, ts_to_rational(100, tb));
	}
	quercus_undo::global::undo().unwrap();
	move_clip_with_links(&project, v2, None, -50, &[a2]).expect("clamped group move");
	{
		let g = lock(&project);
		assert_eq!(clip_range(&g.graph, v2).unwrap().0, Rational::new(0, 1));
		assert_eq!(clip_range(&g.graph, a2).unwrap().0, Rational::new(0, 1));
	}
	quercus_undo::global::undo().unwrap();
	move_clip_with_links(&project, v2, None, 20, &[v2, bogus, d])
		.expect("self, stale and off-track linked ids are ignored");
	quercus_undo::global::undo().unwrap();

	let _ = std::fs::remove_file(&media);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn pasted_effects_keep_main_and_auxiliary_sources_distinct() {
	let _guard = test_lock();
	quercus_undo::global::clear().unwrap();
	let (p, seq, footage, media) = project_with_footage("copy_aux");
	let host = place_footage_clips_linked(
		&p,
		seq,
		footage,
		&[(TrackType::Video, 0), (TrackType::Audio, 0)],
		0,
		10,
		0,
	)
	.unwrap()[0];
	let mask = {
		let mut project = lock(&p);
		let g = &mut project.graph;
		let (core, behavior) = quercus_node::footage::FootageBehavior::create();
		let mask = g.add_node(core, behavior);
		let input = quercus_node::block::clip_input::TEXTURE_INPUT;
		g.disconnect_input(host, input, -1);
		let mut source = footage;
		for i in 0..2 {
			let (mut core, behavior) = quercus_node::factory::Factory::global()
				.create_any("org.olivevideoeditor.Olive.merge")
				.unwrap();
			core.effect_input = "base_in".into();
			let node = g.add_node(core, behavior);
			if i == 1 {
				g.connect(mask, node, "blend_in", -1).unwrap();
			}
			g.connect(source, node, "base_in", -1).unwrap();
			source = node;
		}
		g.connect(source, host, input, -1).unwrap();
		mask
	};
	let items = copy_clips(&p, &[host]);
	assert_eq!(items[0].footage, footage);
	let copies = [
		duplicate_clips(&p, seq, &[host]).unwrap()[0],
		paste_clips(&p, seq, &items, 22).unwrap()[0],
	];
	for copy in copies {
		let project = lock(&p);
		let graph = &project.graph;
		assert_eq!(crate::effect::chain_source(graph, copy), Some(footage));
		let chain = crate::effect::chain(graph, copy);
		assert_eq!(chain.len(), 2);
		assert!(
			graph
				.input_connections(chain[1])
				.contains(&(mask, "blend_in".into(), -1))
		);
	}
	let before_cut = crate::effect::full_chain(&lock(&p).graph, host);
	delete_clip(&p, host).unwrap();
	quercus_undo::global::undo().unwrap();
	assert_eq!(crate::effect::full_chain(&lock(&p).graph, host), before_cut);
	let effect = crate::effect::chain(&lock(&p).graph, host)[1];
	crate::effect::remove_impl(&p, host, effect).unwrap();
	assert!(!lock(&p).graph.is_valid(effect));
	quercus_undo::global::undo().unwrap();
	assert!(
		lock(&p)
			.graph
			.input_connections(effect)
			.contains(&(mask, "blend_in".into(), -1))
	);
	lock(&p).graph.remove_node(footage);
	assert!(copy_clips(&p, &[host]).is_empty());
	let before = lock(&p).graph.node_count();
	assert!(paste_clips(&p, seq, &items, 44).is_err());
	assert_eq!(lock(&p).graph.node_count(), before);
	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}

#[test]
fn native_preview_filters_use_graph_only_while_active() {
	use crate::preview_video::montage::requires_graph_mode;
	let _guard = test_lock();
	quercus_undo::global::clear().unwrap();
	let (p, seq, footage, media) = project_with_footage("native_preview");
	let host = place_footage_clips_linked(
		&p,
		seq,
		footage,
		&[(TrackType::Video, 0), (TrackType::Audio, 0)],
		0,
		10,
		0,
	)
	.unwrap()[0];
	let graph = || requires_graph_mode(&lock(&p), seq, Rational::new(0, 1));
	assert!(!graph());
	crate::effect::insert_impl(&p, host, 0, "org.olivevideoeditor.Olive.opacity").unwrap();
	assert!(!graph());
	for name in ["dissolve", "keymix"] {
		let input = quercus_node::block::clip_input::TEXTURE_INPUT;
		let (mix, opacity) = {
			let mut project = lock(&p);
			let g = &mut project.graph;
			let opacity = g.connected_output(host, input, -1).unwrap();
			let (core, behavior) = quercus_node::factory::Factory::global()
				.create_any(&format!("org.olivevideoeditor.Olive.{name}"))
				.unwrap();
			let mix = g.add_node(core, behavior);
			g.connect(footage, mix, "tex_in", -1).unwrap();
			g.connect(opacity, mix, "blend_in", -1).unwrap();
			(mix, opacity)
		};
		assert!(!graph(), "detached {name}");
		let reconnect = |node| {
			let mut project = lock(&p);
			project.graph.disconnect_input(host, input, -1);
			project.graph.connect(node, host, input, -1).unwrap();
		};
		reconnect(mix);
		assert!(graph(), "{name}");
		if name == "dissolve" {
			use quercus_node::value::NodeValue;
			for (node, param) in [(opacity, "opacity_in"), (mix, "mix_in")] {
				lock(&p)
					.graph
					.get_mut(node)
					.unwrap()
					.core
					.set_standard_value(param, -1, NodeValue::Float(0.5));
			}
			let frame =
				crate::render::render_frame_f32_data(p.clone(), seq, Rational::new(1, 5), 64, 64)
					.unwrap();
			let alpha = frame[4 * (32 * 64 + 32) + 3];
			assert!(
				(alpha - 0.75).abs() < 0.01,
				"shared source dissolve alpha {alpha}"
			);
		}
		reconnect(opacity);
		assert!(!graph(), "restored opacity");
	}
	for name in ["threewaycolor", "whitebalance", "chromakey", "shape"] {
		let effect =
			crate::effect::insert_impl(&p, host, 0, &format!("org.olivevideoeditor.Olive.{name}"))
				.unwrap();
		assert!(graph(), "{name}");
		if name == "whitebalance" {
			let frame = crate::preview_video::render_video(
				std::sync::Arc::new(quercus_core::cancelatom::CancelAtom::new()),
				p.clone(),
				seq,
				None,
				None,
				Rational::new(1, 5),
				64,
				64,
				crate::preview_video::VideoPixelFormat::Bgra8,
				false,
				false,
			)
			.unwrap();
			assert!(
				frame
					.bytes
					.chunks_exact(4)
					.any(|px| px[..3].iter().any(|&v| v > 20)),
				"native preview must contain visible color"
			);
		}
		assert!(!requires_graph_mode(&lock(&p), seq, Rational::new(30, 1)));
		crate::effect::set_enabled_impl(&p, effect, false).unwrap();
		assert!(!graph(), "{name} disabled");
	}
	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}

#[test]
fn clipboard_preserves_fractional_media_and_sequence_scope() {
	use quercus_node::block::ClipAudioEffect;
	use quercus_node::keyframe::{Interpolation, Keyframe};
	use quercus_node::value::NodeValue;
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, _, footage, media) = project_with_footage("paste_scope");
	let params = Some((640, 360, Rational::new(30000, 1001), false));
	let seq = create_sequence_with_params(&project, "Source", params);
	let other = create_sequence_with_params(&project, "Destination", params);
	let tb = sequence_time_base(&lock(&project).graph, seq).unwrap();
	let a = place_footage_clip(&project, seq, footage, TrackType::Audio, 0, 10, 20, 0).unwrap();
	let media_in = Rational::new(1, 48000);
	{
		let mut g = lock(&project);
		let sidechain = track_ids(&g.graph, seq, TrackType::Audio)[1];
		let entry = g.graph.get_mut(a).unwrap();
		let core = &mut entry
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<ClipBlockBehavior>()
			.unwrap()
			.core;
		core.media_in = media_in;
		let mut effect = ClipAudioEffect::new("ducking");
		effect.sidechain_track = Some(sidechain);
		effect.keyframe_track_mut("gain").set_key(Keyframe {
			time: ts_to_rational(13, tb),
			value: NodeValue::Float(0.4),
			interpolation: Interpolation::Linear,
			bezier_in: (0., 0.),
			bezier_out: (0., 0.),
		});
		core.audio_effects.push(effect);
	}
	let items = copy_clips(&project, &[a]);
	let cross_sequence = paste_clips(&project, other, &items, 0).unwrap();
	assert_eq!(cross_sequence.len(), 1);
	assert!(nest_clips(&project, seq, &[a]).is_err());
	let pasted = paste_clips_insert(&project, seq, &items, 0).unwrap()[0];
	let key_time = |id| {
		let g = lock(&project);
		let core = &clip_behavior(&g.graph, id).unwrap().core;
		assert_eq!(core.media_in, media_in);
		core.audio_effects[0].keyframes[0].1.keys()[0].time
	};
	assert_eq!(key_time(pasted), ts_to_rational(3, tb));
	assert_eq!(key_time(a), ts_to_rational(23, tb));
	quercus_undo::global::undo().unwrap();
	assert_eq!(key_time(a), ts_to_rational(13, tb));
	let video = place_clip(&project, seq, footage, 30, 40);
	delete_area(&project, seq, 0, 5, true).unwrap();
	assert_eq!(key_time(a), ts_to_rational(8, tb));
	quercus_undo::global::undo().unwrap();
	assert_eq!(key_time(a), ts_to_rational(13, tb));
	let middle = place_clip(&project, seq, footage, 40, 50);
	let last = place_clip(&project, seq, footage, 50, 60);
	assert!(nest_clips(&project, seq, &[video, last]).is_err());
	assert!(lock(&project).graph.is_valid(middle));
	let top = add_track(&project, seq, TrackType::Video).unwrap();
	let upper =
		place_footage_clip(&project, seq, footage, TrackType::Video, top, 30, 40, 0).unwrap();
	let nested = nest_clips(&project, seq, &[video, upper]).expect("inherit NTSC rate");
	{
		let g = lock(&project);
		let (start, end, _) = clip_range(&g.graph, nested).unwrap();
		assert_eq!(start, ts_to_rational(30, tb));
		assert_eq!(end, ts_to_rational(40, tb));
		let inner = g
			.graph
			.connected_output(nested, quercus_node::block::clip_input::TEXTURE_INPUT, -1)
			.unwrap();
		assert_eq!(sequence_time_base(&g.graph, inner), Some(tb));
		let rows = track_ids(&g.graph, inner, TrackType::Video);
		assert_eq!(track_behavior(&g.graph, rows[top]).unwrap().blocks.len(), 1);
		assert_eq!(track_behavior(&g.graph, rows[0]).unwrap().blocks.len(), 1);
	}
	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}
