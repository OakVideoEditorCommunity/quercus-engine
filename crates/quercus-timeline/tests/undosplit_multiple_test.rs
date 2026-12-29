use std::sync::{Arc, Mutex};

use quercus_core::{Rational, TimeRange};
use quercus_node::project::Project;
use quercus_node::track::TrackListBehavior;
use quercus_timeline::undogeneral::TimelineAddTrackCommand;
use quercus_timeline::undosplit::BlockSplitPreservingLinksCommand;
use quercus_timeline::util::{
	block_clip_create, block_range, block_set_range, clip_media_in, track_append_block,
	track_block_at, track_block_count, NodeRef,
};

fn track_list(project: &Arc<Mutex<Project>>) -> NodeRef {
	let id = {
		let mut p = project.lock().unwrap();
		let (core, behavior) = TrackListBehavior::create();
		p.graph.add_node(core, behavior)
	};
	NodeRef::new(project.clone(), id)
}

fn add_clip(track: &NodeRef, start: i64, end: i64) -> NodeRef {
	let clip = block_clip_create(&track.project);
	block_set_range(
		&clip,
		TimeRange::new(Rational::new(start, 1), Rational::new(end, 1)),
	);
	track_append_block(track, &clip);
	clip
}

fn assert_linked(tracked: &[NodeRef], other: &[NodeRef], expected: &[(i64, i64)]) {
	for (i, (&(start, end), (a, b))) in expected.iter().zip(tracked.iter().zip(other)).enumerate() {
		assert_eq!(block_range(a).unwrap().in_(), Rational::new(start, 1));
		assert_eq!(block_range(a).unwrap().out(), Rational::new(end, 1));
		assert_eq!(block_range(b).unwrap().in_(), Rational::new(start, 1));
		assert_eq!(block_range(b).unwrap().out(), Rational::new(end, 1));
		assert_eq!(clip_media_in(a), Rational::new(start, 1));
		assert_eq!(clip_media_in(b), Rational::new(start, 1));
		assert!(
			a.project.lock().unwrap().graph.are_linked(a.id, b.id),
			"segment {i} lost its link"
		);
	}
}

#[test]
fn multiple_cuts_split_current_segments_and_round_trip_together() {
	let project = Project::new();
	let list = track_list(&project);
	let track_a = TimelineAddTrackCommand::run_immediately(list.clone());
	let track_b = TimelineAddTrackCommand::run_immediately(list);
	let a = add_clip(&track_a, 0, 100);
	let b = add_clip(&track_b, 0, 100);
	project.lock().unwrap().graph.link(a.id, b.id);

	let times = [20, 40, 60, 80].map(|time| Rational::new(time, 1));
	let mut cmd = BlockSplitPreservingLinksCommand::new(vec![a.clone(), b.clone()], times.to_vec());
	cmd.redo();

	assert_eq!(track_block_count(&track_a), 5);
	assert_eq!(track_block_count(&track_b), 5);
	let mut segments_a = vec![a.clone()];
	let mut segments_b = vec![b.clone()];
	for (time_index, _) in times.iter().enumerate() {
		segments_a.push(cmd.get_split(&a, time_index).expect("each cut splits A"));
		segments_b.push(cmd.get_split(&b, time_index).expect("each cut splits B"));
	}
	let expected = [(0, 20), (20, 40), (40, 60), (60, 80), (80, 100)];
	assert_linked(&segments_a, &segments_b, &expected);
	for (track, segments) in [(&track_a, &segments_a), (&track_b, &segments_b)] {
		for (index, segment) in segments.iter().enumerate() {
			assert_eq!(track_block_at(track, index).unwrap().id, segment.id);
		}
	}

	cmd.undo();
	assert_eq!(track_block_count(&track_a), 1);
	assert_eq!(track_block_count(&track_b), 1);
	assert_eq!(block_range(&a).unwrap().in_(), Rational::new(0, 1));
	assert_eq!(block_range(&a).unwrap().out(), Rational::new(100, 1));
	assert_eq!(block_range(&b).unwrap().in_(), Rational::new(0, 1));
	assert_eq!(block_range(&b).unwrap().out(), Rational::new(100, 1));
	assert_eq!(clip_media_in(&a), Rational::new(0, 1));
	assert_eq!(clip_media_in(&b), Rational::new(0, 1));
	assert!(project.lock().unwrap().graph.are_linked(a.id, b.id));
	for segment in segments_a.iter().skip(1).chain(segments_b.iter().skip(1)) {
		assert!(
			block_range(segment).is_none(),
			"undo detaches every copied half"
		);
	}

	cmd.redo();
	assert_eq!(track_block_count(&track_a), 5);
	assert_eq!(track_block_count(&track_b), 5);
	assert_linked(&segments_a, &segments_b, &expected);
	for (track, segments) in [(&track_a, &segments_a), (&track_b, &segments_b)] {
		for (index, segment) in segments.iter().enumerate() {
			assert_eq!(track_block_at(track, index).unwrap().id, segment.id);
		}
	}
}
