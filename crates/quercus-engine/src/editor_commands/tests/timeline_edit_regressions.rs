use super::*;

fn ranges(project: &ProjectRef, clips: &[NodeId]) -> Vec<(Rational, Rational, Rational)> {
	let g = lock(project);
	clips
		.iter()
		.map(|&clip| clip_range(&g.graph, clip).expect("block range"))
		.collect()
}

fn check_retimed_edit(
	edit: impl Fn(&ProjectRef, NodeId, [NodeId; 3]),
	edges: [(i64, i64); 3],
	offsets: impl Fn(i64, i64) -> [i64; 3],
) {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let seq = create_sequence_with_params(
		&project,
		"Retime",
		Some((640, 360, Rational::new(25, 1), false)),
	);
	let track = video_track_of(&project, seq);
	let text = create_text_footage_node(&project).unwrap();
	let clips = [0, 10, 20]
		.map(|start| place_generator_clip(&project, seq, text, 0, start, start + 10).unwrap());
	let time = |n| Rational::new(n, 25);
	let origin = Rational::new(17001, 48000);
	// A four-frame head trim at 2x consumes eight source frames.
	// In reverse the origin also shifts with the length: 4 - 8 = -4.
	// A four-frame tail extension moves only a reversed origin, by -4.
	for (speed, reversed, head, extension) in [
		(2., false, 8, 0),
		(0.5, false, 2, 0),
		(1., true, 0, -4),
		(2., true, -4, -4),
		(0.5, true, 2, -4),
	] {
		for clip in clips {
			with_block_core_mut(&mut lock(&project).graph, clip, |core| {
				core.media_in = origin;
				core.speed = speed;
				core.reversed = reversed;
			});
		}
		let expected = edges
			.into_iter()
			.zip(offsets(head, extension))
			.map(|((a, b), frames)| (time(a), time(b), origin + Rational::new(frames, 25)))
			.collect::<Vec<_>>();
		let sample = |anchors: [i64; 3]| {
			let g = lock(&project);
			std::array::from_fn::<_, 3, _>(|i| {
				block_core_of(&g.graph, clips[i])
					.unwrap()
					.media_time(time(anchors[i]))
			})
		};
		let original = ranges(&project, &clips);
		let anchors = [5, 15, 25];
		let source_times = sample(anchors);
		// Only the center of a slide carries its sample point along with it.
		let after = std::array::from_fn(|i| {
			let (start, end) = edges[i];
			if end - start == 10 {
				start + 5
			} else {
				anchors[i]
			}
		});
		let check = || {
			assert_eq!(
				ranges(&project, &clips),
				expected,
				"speed {speed}, reversed {reversed}"
			);
			assert_eq!(sample(after), source_times);
		};
		edit(&project, track, clips);
		check();
		for _ in 0..2 {
			quercus_undo::global::undo().unwrap();
			assert_eq!(ranges(&project, &clips), original);
			assert_eq!(sample(anchors), source_times);
			quercus_undo::global::redo().unwrap();
			check();
		}
		quercus_undo::global::undo().unwrap();
	}
	quercus_undo::global::clear().unwrap();
}

#[test]
fn retimed_roll_preserves_both_source_clocks() {
	check_retimed_edit(
		|p, track, [a, b, _]| roll_edit(p, track, a, b, 14).unwrap(),
		[(0, 14), (14, 20), (20, 30)],
		|head, extension| [extension, head, 0],
	);
}

#[test]
fn retimed_slide_preserves_neighbor_clocks_and_moves_center() {
	check_retimed_edit(
		|p, _, [_, b, _]| slide_clip(p, b, 14).unwrap(),
		[(0, 14), (14, 24), (24, 30)],
		|head, extension| [extension, 0, head],
	);
}

#[test]
fn retimed_ripple_preserves_source_clock_at_either_edge() {
	check_retimed_edit(
		|p, _, [_, _, c]| ripple_trim_clip(p, c, true, 24).unwrap(),
		[(0, 10), (10, 20), (24, 30)],
		|head, _| [0, 0, head],
	);
	check_retimed_edit(
		|p, _, [_, _, c]| ripple_trim_clip(p, c, false, 26).unwrap(),
		[(0, 10), (10, 20), (20, 26)],
		|_, extension| [0, 0, -extension],
	);
	check_retimed_edit(
		|p, _, [_, _, c]| ripple_trim_clip(p, c, false, 34).unwrap(),
		[(0, 10), (10, 20), (20, 34)],
		|_, extension| [0, 0, extension],
	);
}

fn check_rejected_edit(edit: impl Fn(&ProjectRef, NodeId) -> Result<(), String>) {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let project = create_project();
	let seq = create_sequence(&project, "Implicit gaps");
	let text = create_text_footage_node(&project).unwrap();
	let clips =
		[0, 10, 20].map(|i| place_generator_clip(&project, seq, text, 0, i, i + 10).unwrap());
	// Shorten both neighbors to six frames without inserting gap blocks.
	trim_clip(&project, clips[0], 0, 6).unwrap();
	trim_clip(&project, clips[2], 24, 30).unwrap();
	let original = ranges(&project, &clips);
	let index = quercus_undo::global::index().unwrap();
	assert!(edit(&project, clips[1]).is_err());
	assert_eq!(ranges(&project, &clips), original);
	assert_eq!(quercus_undo::global::index().unwrap(), index);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn slide_rejects_implicit_gap_neighbor_exhaustion() {
	for start in [4, 3, 16, 17] {
		check_rejected_edit(|p, clip| slide_clip(p, clip, start));
	}
}

#[test]
fn ripple_rejects_negative_empty_and_inverted_ranges() {
	for (head, frame) in [(true, -1), (true, 20), (true, 21), (false, 10), (false, 9)] {
		check_rejected_edit(|p, clip| ripple_trim_clip(p, clip, head, frame));
	}
}

#[test]
fn slide_rejects_exhausted_neighbors_atomically_and_round_trips_valid_moves() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, seq, footage, media) = project_with_footage("slide_neighbor_regression");
	let a = place_clip(&project, seq, footage, 0, 10);
	let b = place_clip(&project, seq, footage, 10, 20);
	let c = place_clip(&project, seq, footage, 20, 30);
	let clips = [a, b, c];
	let original = ranges(&project, &clips);
	let original_index = quercus_undo::global::index().unwrap();

	for new_start in [0, 20, 25] {
		assert!(
			slide_clip(&project, b, new_start).is_err(),
			"slide to {new_start} must not partially exhaust a neighbor"
		);
		assert_eq!(ranges(&project, &clips), original);
		assert_eq!(quercus_undo::global::index().unwrap(), original_index);
	}

	slide_clip(&project, b, 15).expect("valid slide");
	let tb = sequence_time_base(&lock(&project).graph, seq).unwrap();
	assert_eq!(
		ranges(&project, &clips),
		vec![
			(
				Rational::new(0, 1),
				ts_to_rational(15, tb),
				Rational::new(0, 1)
			),
			(
				ts_to_rational(15, tb),
				ts_to_rational(25, tb),
				Rational::new(0, 1)
			),
			(
				ts_to_rational(25, tb),
				ts_to_rational(30, tb),
				ts_to_rational(5, tb)
			),
		]
	);
	quercus_undo::global::undo().unwrap();
	assert_eq!(ranges(&project, &clips), original);
	quercus_undo::global::redo().unwrap();
	assert_eq!(
		clip_range(&lock(&project).graph, b).unwrap().0,
		ts_to_rational(15, tb)
	);
	assert_eq!(
		clip_range(&lock(&project).graph, a).unwrap().1,
		ts_to_rational(15, tb)
	);
	assert_eq!(
		clip_range(&lock(&project).graph, c).unwrap().0,
		ts_to_rational(25, tb)
	);

	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}

#[test]
fn roll_edge_rejects_explicit_gaps_without_history_or_graph_changes() {
	let _g = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, seq, footage, media) = project_with_footage("roll_gap_regression");
	let a = place_clip(&project, seq, footage, 0, 10);
	let b = place_clip(&project, seq, footage, 20, 30);
	let track = video_track_of(&project, seq);
	let tb = sequence_time_base(&lock(&project).graph, seq).unwrap();
	let gap = quercus_timeline::util::block_gap_create(&project);
	quercus_timeline::util::block_set_range(
		&gap,
		TimeRange::new(ts_to_rational(10, tb), ts_to_rational(20, tb)),
	);
	quercus_timeline::util::track_insert_block_after(
		&node_ref(&project, track),
		&gap,
		Some(&node_ref(&project, a)),
	);
	let original = ranges(&project, &[a, gap.id, b]);
	let original_index = quercus_undo::global::index().unwrap();

	for (clip, at_in) in [(a, false), (b, true)] {
		let error = roll_clip_edge_to(&project, clip, at_in, 15).expect_err("gap must reject roll");
		assert!(error.contains("gap"));
		assert_eq!(ranges(&project, &[a, gap.id, b]), original);
		assert_eq!(quercus_undo::global::index().unwrap(), original_index);
	}

	quercus_undo::global::clear().unwrap();
	let _ = std::fs::remove_file(media);
}
