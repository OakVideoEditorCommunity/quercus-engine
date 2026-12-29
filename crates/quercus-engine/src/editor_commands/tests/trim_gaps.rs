//! Non-ripple trim regression tests.

use super::*;

/// Explicit gaps must not obscure newly exposed media after trim or redo.
#[test]
fn trim_consumes_explicit_gaps_and_restores_them() {
	let _guard = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, seq, footage, media) = project_with_footage("trim_gaps");
	let track = video_track_of(&project, seq);
	let clip = place_footage_clips_linked(
		&project,
		seq,
		footage,
		&[(TrackType::Video, 0), (TrackType::Audio, 0)],
		10,
		20,
		10,
	)
	.unwrap()[0];
	let next = place_clip(&project, seq, footage, 30, 40);
	let spans = || {
		let g = lock(&project);
		let tb = sequence_time_base(&g.graph, seq).unwrap();
		track_behavior(&g.graph, track)
			.unwrap()
			.blocks
			.iter()
			.map(|&id| {
				let (a, b, _) = clip_range(&g.graph, id).unwrap();
				assert_eq!(clip_track(&g.graph, id), Some(track));
				(id, rational_to_ts(a, tb), rational_to_ts(b, tb))
			})
			.collect::<Vec<_>>()
	};
	let original = spans();
	assert_eq!(original.len(), 4);
	let left = original[0].0;
	let right = original[2].0;
	assert!(trim_clip(&project, left, 0, 11).is_err());
	assert!(trim_clip(&project, right, 21, 29).is_err());
	assert_eq!(spans(), original);
	for (a, b, expected) in [
		(
			5,
			25,
			vec![(left, 0, 5), (clip, 5, 25), (right, 25, 30), (next, 30, 40)],
		),
		(0, 30, vec![(clip, 0, 30), (next, 30, 40)]),
	] {
		trim_clip(&project, clip, a, b).unwrap();
		assert_eq!(spans(), expected);
		quercus_undo::global::undo().unwrap();
		assert_eq!(spans(), original);
		quercus_undo::global::redo().unwrap();
		assert_eq!(spans(), expected);
		quercus_undo::global::undo().unwrap();
		assert_eq!(spans(), original);
	}
	let _ = std::fs::remove_file(media);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn trim_and_split_keep_retimed_source_and_fractional_edge() {
	let _guard = test_lock();
	quercus_undo::global::clear().unwrap();
	let (project, seq, footage, media) = project_with_footage("trim_retime");
	let clip = place_clip(&project, seq, footage, 0, 24);
	let tb = sequence_time_base(&lock(&project).graph, seq).unwrap();
	let t = |n| ts_to_rational(n, tb);
	let end = t(24) + Rational::new(1, 48000);
	let sample = |id, at| {
		block_core_of(&lock(&project).graph, id)
			.unwrap()
			.media_time(t(at))
	};
	for (speed, reverse) in [(2., false), (0.5, false), (1., true), (2., true)] {
		with_block_core_mut(&mut lock(&project).graph, clip, |c| {
			c.set_out(end);
			c.speed = speed;
			c.reversed = reverse;
			c.media_in = t(50);
		});
		let expected = sample(clip, 12);
		trim_clip(&project, clip, 4, 24).unwrap();
		assert_eq!(clip_range(&lock(&project).graph, clip).unwrap().1, end);
		assert!((expected.to_f64() - sample(clip, 12).to_f64()).abs() < 1e-6);
		quercus_undo::global::undo().unwrap();
		assert_eq!(
			clip_range(&lock(&project).graph, clip).unwrap(),
			(t(0), end, t(50))
		);
		let left = sample(clip, 3);
		let rear = split_clip(&project, clip, 8).unwrap();
		assert!((left.to_f64() - sample(clip, 3).to_f64()).abs() < 1e-6);
		assert!((expected.to_f64() - sample(rear, 12).to_f64()).abs() < 1e-6);
		quercus_undo::global::undo().unwrap();
		assert_eq!(
			clip_range(&lock(&project).graph, clip).unwrap(),
			(t(0), end, t(50))
		);
	}
	let _ = std::fs::remove_file(media);
	quercus_undo::global::clear().unwrap();
}
