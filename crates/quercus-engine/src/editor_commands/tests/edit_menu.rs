//! Cross-sequence clipboard regression tests.

use super::*;

#[test]
fn clipboard_fractional_frames_round_once_at_destination() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let text = create_text_footage_node(&project).unwrap();
	for (fps, duration, dest_fps, frames) in [
		(24, Rational::new(1, 25), 25, 1),
		(25, Rational::new(13, 30), 60, 11),
	] {
		let sequence = |rate| {
			create_sequence_with_params(
				&project,
				"Fractional",
				Some((640, 360, Rational::new(rate, 1), false)),
			)
		};
		let source = sequence(fps);
		let dest = sequence(dest_fps);
		let clip = place_generator_clip(&project, source, text, 0, 0, 12).unwrap();
		let start = Rational::new(1, 26);
		let block = node_ref(&project, clip);
		quercus_timeline::util::block_set_range(&block, TimeRange::new(start, start + duration));
		quercus_timeline::util::clip_set_media_in(&block, start);
		let items = copy_clips(&project, &[clip]);
		let item = &items[0];
		assert_eq!(
			(item.start_ts, item.length_ts, item.media_in_ts),
			(1, frames, 1)
		);
		let pasted = paste_clips(&project, dest, &items, 0).unwrap()[0];
		assert_eq!(
			clip_range(&lock(&project).graph, pasted).unwrap(),
			(Rational::new(0, 1), duration, start)
		);
		let duplicate = duplicate_clips(&project, source, &[clip]).unwrap()[0];
		let g = lock(&project);
		assert_eq!(clip_range(&g.graph, clip).unwrap().1, start + duration);
		assert!(clip_range(&g.graph, duplicate).unwrap().0 >= start + duration);
	}
	quercus_undo::global::clear().unwrap();
}

#[test]
fn clipboard_rejects_collapsed_or_invalid_durations_before_any_placement() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let sequence = |rate| {
		create_sequence_with_params(
			&project,
			"Paste",
			Some((640, 360, Rational::new(rate, 1), false)),
		)
	};
	let source = sequence(60);
	let dest = sequence(24);
	let text = create_text_footage_node(&project).unwrap();
	let first = place_generator_clip(&project, source, text, 0, 0, 5).unwrap();
	let short = place_generator_clip(&project, source, text, 0, 5, 6).unwrap();
	let tail = place_generator_clip(&project, dest, text, 0, 10, 20).unwrap();
	let mut items = copy_clips(&project, &[first, short]);
	quercus_undo::global::clear().unwrap();
	let snapshot = || {
		let g = lock(&project);
		(
			g.graph.node_count(),
			clip_range(&g.graph, tail),
			quercus_undo::global::index().unwrap(),
			quercus_undo::global::count().unwrap(),
		)
	};
	let before = snapshot();
	// The first clip fits, but both edges of the second round to frame 2.
	for length in [1, 0, -1] {
		items[1].length_ts = length;
		for paste in [paste_clips, paste_clips_insert] {
			let error = paste(&project, dest, &items, 0).unwrap_err();
			assert!(error.contains("duration"), "{error}");
			assert_eq!(snapshot(), before);
		}
	}
	assert!(
		duplicate_clips(&project, dest, &[short])
			.unwrap_err()
			.contains("duration")
	);
	assert_eq!(snapshot(), before);

	// A caller may override the frame fields. A missing destination for
	// the second item must not leave an unplaced copy of the first.
	items[1].time_base = (1, 24);
	items[1].start_ts = 4;
	items[1].length_ts = 2;
	items[1].kind = TrackType::Subtitle;
	for paste in [paste_clips, paste_clips_insert] {
		assert!(
			paste(&project, dest, &items, 0)
				.unwrap_err()
				.contains("track")
		);
		assert_eq!(snapshot(), before);
	}
	items[1].kind = TrackType::Video;
	let pasted = paste_clips(&project, dest, &items, 0).unwrap();
	let (start, end, _) = clip_range(&lock(&project).graph, pasted[1]).unwrap();
	assert_eq!((start, end), (Rational::new(4, 24), Rational::new(6, 24)));
	quercus_undo::global::clear().unwrap();
}

#[test]
fn clipboard_time_base_override_wins_even_when_frame_counts_match() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let sequence = |rate| {
		create_sequence_with_params(
			&project,
			"Override",
			Some((640, 360, Rational::new(rate, 1), false)),
		)
	};
	let source = sequence(30);
	let dest = sequence(120);
	let text = create_text_footage_node(&project).unwrap();
	let clips = [0, 1].map(|i| place_generator_clip(&project, source, text, 0, i, i + 1).unwrap());
	let mut items = copy_clips(&project, &clips);
	// A frame at 30 fps still rounds to one at 24 fps, but takes four
	// destination frames instead of the requested five.
	for item in &mut items {
		item.time_base = (1, 24);
	}
	let pasted = paste_clips(&project, dest, &items, 0).unwrap();
	let (start, end, _) = clip_range(&lock(&project).graph, pasted[1]).unwrap();
	assert_eq!((start, end), (Rational::new(1, 24), Rational::new(2, 24)));
	quercus_undo::global::clear().unwrap();
}

#[test]
fn clipboard_rejects_subframe_nest_before_creating_a_sequence() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let seq = create_sequence_with_params(
		&project,
		"Nest",
		Some((640, 360, Rational::new(24, 1), false)),
	);
	let text = create_text_footage_node(&project).unwrap();
	let clip = place_generator_clip(&project, seq, text, 0, 0, 1).unwrap();
	quercus_timeline::util::block_set_range(
		&node_ref(&project, clip),
		TimeRange::new(Rational::new(0, 1), Rational::new(1, 60)),
	);
	quercus_undo::global::clear().unwrap();
	let before = lock(&project).graph.node_count();
	let history = quercus_undo::global::count().unwrap();
	assert!(
		nest_clips(&project, seq, &[clip])
			.unwrap_err()
			.contains("duration")
	);
	assert_eq!(lock(&project).graph.node_count(), before);
	assert_eq!(quercus_undo::global::count().unwrap(), history);

	// At 24 fps the first range rounds from [0.75, 3.15) to [1, 3).
	// Also exercise either uncovered edge by itself.
	let index = quercus_undo::global::index().unwrap();
	for (a, b) in [(15, 63), (15, 60), (0, 63)] {
		let start = Rational::new(a, 480);
		let end = Rational::new(b, 480);
		quercus_timeline::util::block_set_range(
			&node_ref(&project, clip),
			TimeRange::new(start, end),
		);
		let result = nest_clips(&project, seq, &[clip]);
		assert_eq!(lock(&project).graph.node_count(), before);
		assert!(result.unwrap_err().contains("fractional"));
		assert_eq!(
			clip_range(&lock(&project).graph, clip).unwrap(),
			(start, end, Rational::new(0, 1))
		);
		assert_eq!(quercus_undo::global::index().unwrap(), index);
		assert_eq!(quercus_undo::global::count().unwrap(), history);
	}
}

#[test]
fn paste_converts_linked_av_and_insert_span_to_destination_frames() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, _, footage, media) = project_with_footage("paste_frame_rate");
	let source = create_sequence_with_params(
		&project,
		"25 fps source",
		Some((640, 360, Rational::new(25, 1), false)),
	);
	let destination = create_sequence_with_params(
		&project,
		"50 fps destination",
		Some((640, 360, Rational::new(50, 1), false)),
	);
	let dropped = place_footage_clips_linked(
		&project,
		source,
		footage,
		&[(TrackType::Video, 0), (TrackType::Audio, 0)],
		10,
		22,
		0,
	)
	.unwrap();
	let items = copy_clips(&project, &dropped);
	quercus_undo::global::clear().unwrap();

	let pasted = paste_clips(&project, destination, &items, 7).unwrap();
	let destination_tb = sequence_time_base(&lock(&project).graph, destination).unwrap();
	let range = |clip| {
		let g = lock(&project);
		let (in_, out, _) = clip_range(&g.graph, clip).unwrap();
		(
			rational_to_ts(in_, destination_tb),
			rational_to_ts(out, destination_tb),
		)
	};
	for &clip in &pasted {
		assert_eq!(
			range(clip),
			(7, 31),
			"12 source frames last 24 destination frames"
		);
	}
	assert!(lock(&project).graph.are_linked(pasted[0], pasted[1]));
	quercus_undo::global::undo().unwrap();
	assert!(!lock(&project).graph.are_linked(pasted[0], pasted[1]));
	quercus_undo::global::redo().unwrap();
	assert!(lock(&project).graph.are_linked(pasted[0], pasted[1]));
	for &clip in &pasted {
		assert_eq!(range(clip), (7, 31), "redo preserves the converted range");
	}

	let insert_destination = create_sequence_with_params(
		&project,
		"50 fps insert destination",
		Some((640, 360, Rational::new(50, 1), false)),
	);
	let tail = place_footage_clip(
		&project,
		insert_destination,
		footage,
		TrackType::Video,
		0,
		20,
		30,
		0,
	)
	.unwrap();
	quercus_undo::global::clear().unwrap();
	let inserted = paste_clips_insert(&project, insert_destination, &items, 20).unwrap();
	for &clip in &inserted {
		assert_eq!(range(clip), (20, 44));
	}
	assert_eq!(
		range(tail),
		(44, 54),
		"the tail moves by 24 destination frames"
	);
	quercus_undo::global::undo().unwrap();
	assert_eq!(range(tail), (20, 30), "undo restores the tail");
	quercus_undo::global::redo().unwrap();
	assert_eq!(range(tail), (44, 54), "redo reapplies the converted span");

	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}

#[test]
fn paste_remaps_sidechains_and_rejects_unsafe_targets() {
	use quercus_node::block::ClipAudioEffect;

	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, _, footage, media) = project_with_footage("paste_sidechain");
	let params = Some((640, 360, Rational::new(25, 1), false));
	let source = create_sequence_with_params(&project, "Sidechain source", params);
	let destination = create_sequence_with_params(&project, "Sidechain destination", params);
	let clip =
		place_footage_clip(&project, source, footage, TrackType::Audio, 0, 10, 20, 0).unwrap();
	let source_sidechain = {
		let mut g = lock(&project);
		let source_sidechain = track_ids(&g.graph, source, TrackType::Audio)[1];
		let mut effect = ClipAudioEffect::new("ducking");
		effect.sidechain_track = Some(source_sidechain);
		g.graph
			.get_mut(clip)
			.and_then(|entry| entry.behavior.as_any_mut())
			.and_then(|behavior| behavior.downcast_mut::<ClipBlockBehavior>())
			.unwrap()
			.core
			.audio_effects
			.push(effect);
		source_sidechain
	};
	let items = copy_clips(&project, &[clip]);
	quercus_undo::global::clear().unwrap();

	let pasted = paste_clips(&project, destination, &items, 0).unwrap()[0];
	let destination_sidechain = {
		let g = lock(&project);
		let destination_sidechain = track_ids(&g.graph, destination, TrackType::Audio)[1];
		assert_ne!(destination_sidechain, source_sidechain);
		assert_eq!(
			clip_behavior(&g.graph, pasted).unwrap().core.audio_effects[0].sidechain_track,
			Some(destination_sidechain)
		);
		destination_sidechain
	};
	assert_eq!(
		items[0].state.audio_effects[0].sidechain_track,
		Some(source_sidechain),
		"paste does not overwrite the clipboard's source reference"
	);
	quercus_undo::global::undo().unwrap();
	quercus_undo::global::redo().unwrap();
	assert_eq!(
		clip_behavior(&lock(&project).graph, pasted)
			.unwrap()
			.core
			.audio_effects[0]
			.sidechain_track,
		Some(destination_sidechain),
		"redo keeps the remapped sidechain"
	);

	let narrow = create_sequence_with_params(&project, "Missing sidechain target", params);
	let narrow_sidechain = track_ids(&lock(&project).graph, narrow, TrackType::Audio)[1];
	remove_track(&project, narrow_sidechain).unwrap();
	let before = lock(&project).graph.node_count();
	assert!(paste_clips(&project, narrow, &items, 0).is_err());
	assert_eq!(lock(&project).graph.node_count(), before);

	let mut missing = items.clone();
	missing[0].state.audio_effects[0].sidechain_track = Some(NodeId::INVALID);
	let missing_copy = paste_clips(&project, destination, &missing, 40).unwrap()[0];
	assert_eq!(
		clip_behavior(&lock(&project).graph, missing_copy)
			.unwrap()
			.core
			.audio_effects[0]
			.sidechain_track,
		Some(NodeId::INVALID),
		"an intentionally missing sidechain remains missing"
	);

	let mut self_reference = items.clone();
	self_reference[0].state.audio_effects[0].sidechain_track =
		Some(track_ids(&lock(&project).graph, source, TrackType::Audio)[0]);
	let before = lock(&project).graph.node_count();
	assert!(paste_clips(&project, destination, &self_reference, 60).is_err());
	assert_eq!(lock(&project).graph.node_count(), before);

	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}

#[test]
fn clipboard_retargets_matching_media_without_mutating_the_original() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, _, footage, media) = project_with_footage("paste_target_track");
	let destination = create_sequence(&project, "Paste target");
	add_track(&project, destination, TrackType::Video).unwrap();
	let dropped = place_footage_clips_linked(
		&project,
		destination,
		footage,
		&[(TrackType::Video, 0), (TrackType::Audio, 0)],
		0,
		10,
		0,
	)
	.unwrap();
	let items = copy_clips(&project, &dropped);
	let (video, audio) = {
		let g = lock(&project);
		(
			track_ids(&g.graph, destination, TrackType::Video)[1],
			track_ids(&g.graph, destination, TrackType::Audio)[1],
		)
	};

	let video_items = retarget_clipboard(&project, destination, &items, video).unwrap();
	assert_eq!(video_items[0].track_index, 1);
	assert_eq!(video_items[1].track_index, 0);
	assert_eq!(items[0].track_index, 0);
	assert_eq!(items[1].track_index, 0);
	let audio_items = retarget_clipboard(&project, destination, &items, audio).unwrap();
	assert_eq!(audio_items[0].track_index, 0);
	assert_eq!(audio_items[1].track_index, 1);

	let pasted = paste_clips(&project, destination, &video_items, 20).unwrap();
	assert_eq!(clip_track(&lock(&project).graph, pasted[0]), Some(video));
	set_track_locked(&project, video, true).unwrap();
	assert!(retarget_clipboard(&project, destination, &items, video).is_err());

	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}

fn copy_overlapping_audio(
	project: &ProjectRef,
	seq: NodeId,
	footage: NodeId,
	lanes: [usize; 2],
) -> Vec<ClipboardClip> {
	let clips = lanes.map(|lane| {
		place_footage_clip(project, seq, footage, TrackType::Audio, lane, 0, 10, 0).unwrap()
	});
	copy_clips(project, &clips)
}

fn check_multitrack_paste(insert: bool) {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, seq, footage, media) = project_with_footage("paste_multitrack");
	// Copy A2 first so the anchor must be the lowest lane, not the first item.
	let items = copy_overlapping_audio(&project, seq, footage, [1, 0]);
	let tail = place_clip(&project, seq, footage, 20, 30);
	add_track(&project, seq, TrackType::Audio).unwrap();
	add_track(&project, seq, TrackType::Audio).unwrap();
	let tracks = track_ids(&lock(&project).graph, seq, TrackType::Audio);
	quercus_undo::global::clear().unwrap();
	let before = snapshot(&project, seq).1;
	let shifted = retarget_clipboard(&project, seq, &items, tracks[2]).unwrap();
	let pasted = if insert {
		paste_clips_insert(&project, seq, &shifted, 20)
	} else {
		paste_clips(&project, seq, &shifted, 20)
	}
	.unwrap();
	assert_eq!(pasted.len(), 2);
	let check_placement = || {
		let g = lock(&project);
		let tb = sequence_time_base(&g.graph, seq).unwrap();
		let [a3, a4] = [2, 3].map(|lane| clip_ids(&g.graph, tracks[lane]));
		assert_eq!(a3.len() + a4.len(), 2, "both clips must survive");
		assert_eq!(a3, [pasted[1]]);
		assert_eq!(a4, [pasted[0]]);
		for &clip in &pasted {
			let (start, end, _) = clip_range(&g.graph, clip).unwrap();
			assert_eq!(
				(rational_to_ts(start, tb), rational_to_ts(end, tb)),
				(20, 30)
			);
			assert_eq!(find_input_footage(&g.graph, clip), Some(footage));
		}
		let (start, _, _) = clip_range(&g.graph, tail).unwrap();
		assert_eq!(rational_to_ts(start, tb), if insert { 30 } else { 20 });
	};
	check_placement();
	quercus_undo::global::undo().unwrap();
	assert_eq!(snapshot(&project, seq).1, before);
	quercus_undo::global::redo().unwrap();
	check_placement();
	assert_eq!([items[0].track_index, items[1].track_index], [1, 0]);

	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}

#[test]
fn multitrack_paste_preserves_overlapping_audio_lanes() {
	check_multitrack_paste(false);
}

#[test]
fn multitrack_paste_insert_preserves_overlapping_audio_lanes() {
	check_multitrack_paste(true);
}

#[test]
fn multitrack_paste_rejects_unavailable_lanes_before_editing() {
	use crate::editor_dispatch::{EditCommand, execute};

	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let raw = crate::editor::quercus_editor_new();
	assert!(!raw.is_null());
	// SAFETY: the new editor handle transfers one owned Arc reference to us.
	let editor = unsafe { std::sync::Arc::from_raw(raw) };
	let project = editor.project();
	let seq = create_sequence(&project, "Paste targets");
	let media = media_file("paste_unavailable");
	let footage = import_footage(&project, &media).unwrap();
	let mut session = editor.inner.lock().unwrap();
	session.select_sequence(seq);
	session.clipboard = copy_overlapping_audio(&project, seq, footage, [1, 0]);
	add_track(&project, seq, TrackType::Audio).unwrap();
	let target = track_ids(&lock(&project).graph, seq, TrackType::Audio)[2];
	let mut reject = |target_track, expected: &str| {
		let before = snapshot(&project, seq);
		for command in [
			EditCommand::PasteClips {
				playhead_ts: 0,
				target_track,
			},
			EditCommand::PasteClipsInsert {
				playhead_ts: 0,
				target_track,
			},
		] {
			let outcome = execute(&mut session, command);
			assert_eq!(outcome.result.err().as_deref(), Some(expected));
			assert!(!outcome.committed);
			assert_eq!(snapshot(&project, seq), before);
			assert_eq!(session.clipboard[0].track_index, 1);
			assert_eq!(session.clipboard[1].track_index, 0);
		}
	};
	reject(NodeId::INVALID.identity(), "Missing target track");
	reject(target.identity(), "Not enough target tracks");
	add_track(&project, seq, TrackType::Audio).unwrap();
	let secondary = track_ids(&lock(&project).graph, seq, TrackType::Audio)[3];
	set_track_locked(&project, secondary, true).unwrap();
	reject(target.identity(), "Target track is locked");

	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}

#[test]
fn multitrack_paste_checks_sidechains_on_the_shifted_lane() {
	use quercus_node::block::ClipAudioEffect;

	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, seq, footage, media) = project_with_footage("paste_sparse");
	add_track(&project, seq, TrackType::Audio).unwrap();
	add_track(&project, seq, TrackType::Audio).unwrap();
	let tracks = track_ids(&lock(&project).graph, seq, TrackType::Audio);
	let mut items = copy_overlapping_audio(&project, seq, footage, [1, 3]);
	// A2/A4 -> A1/A3 makes A4's sidechain on A3 a self-reference.
	let mut effect = ClipAudioEffect::new("ducking");
	effect.sidechain_track = Some(tracks[2]);
	items[1].state.audio_effects.push(effect);
	let before = snapshot(&project, seq);
	let shifted = retarget_clipboard(&project, seq, &items, tracks[0]).unwrap();
	assert_eq!([shifted[0].track_index, shifted[1].track_index], [0, 2]);
	assert_eq!(
		paste_clips(&project, seq, &shifted, 20).unwrap_err(),
		"The copied sidechain cannot reference its own track"
	);

	items[1].track_index = usize::MAX;
	assert_eq!(
		retarget_clipboard(&project, seq, &items, tracks[2]).unwrap_err(),
		"Target track index overflow"
	);
	assert_eq!(snapshot(&project, seq), before);

	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}
