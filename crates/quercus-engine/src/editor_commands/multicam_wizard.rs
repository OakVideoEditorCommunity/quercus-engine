//! Multicam wizard source-graph and host-clip construction.

use super::prelude::*;
use super::{
	media::{connect_command, push_command},
	moving::set_clips_linked,
	project::{lock, sequence_behavior, track_behavior},
	sequence::{
		clip_range, footage_duration_seconds, rational_to_ts, sequence_playhead,
		sequence_time_base, track_ids,
	},
	tracks::{add_track, place_footage_clip},
};
use quercus_node::block::clip_input;
use quercus_node::nodes::multicamnode::{SEQUENCE_INPUT, SOURCES_INPUT};
use quercus_undo::{
	global,
	undocommand::{Command, UndoCommand},
};

/// IDs produced by wizard construction. The host remains on its original
/// sequence; only its texture source changes to the new multicam node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MulticamCreateResult {
	pub source_sequence: NodeId,
	pub host_clip: NodeId,
}

/// Converts seconds to a frame timestamp on the `(num, den)` frame-duration
/// timebase, rounding to the nearest frame. A degenerate pair keeps the
/// historical 25 fps fallback.
fn ts_for_seconds(seconds: f64, time_base: (i64, i64)) -> i64 {
	let fps = if time_base.0 > 0 && time_base.1 > 0 {
		time_base.1 as f64 / time_base.0 as f64
	} else {
		25.0
	};
	(seconds.max(0.0) * fps).round() as i64
}

/// Builds a non-negative range from a second-based offset/duration, snapped
/// to the sequence timebase and at least one frame long.
fn range_for_seconds(offset: f64, duration: f64, time_base: (i64, i64)) -> TimeRange {
	let (num, den) = if time_base.0 > 0 && time_base.1 > 0 {
		time_base
	} else {
		(1, 25)
	};
	let in_ts = ts_for_seconds(offset, time_base).max(0);
	let length_ts = ts_for_seconds(duration, time_base).max(1);
	TimeRange::new(
		Rational::new(in_ts * num, den),
		Rational::new((in_ts + length_ts) * num, den),
	)
}

/// Builds a multicam source sequence from the selected angle footages.
///
/// Creates a sequence labelled `name` with one video track per angle, each
/// holding one clip of that angle's footage, and — when at least one angle
/// has audio — one audio track per angle. A clip's range starts at that
/// angle's offset and lasts the footage duration (non-finite/zero durations
/// fall back to 10 s), snapped to `time_base` and at least one frame long.
/// The footage texture feeds each clip, the sequence feeds a multicam node,
/// and the angle clips are connected as the multicam's source inputs in
/// array order.
///
/// # Arguments
///
/// * `project` - Project whose graph is edited (locked for the edit).
/// * `host` - Sequence providing the source format.
/// * `angles` - Footage node ids in angle order; must not be empty.
/// * `offsets` - Per-angle start offsets in seconds; same length as `angles`.
/// * `name` - Label for the new sequence.
/// * `time_base` - Frame duration as `(num, den)`; degenerate values use a
///   25 fps fallback.
///
/// # Returns
///
/// `(source_sequence, multicam_node)` on success.
///
/// # Errors
///
/// Returns a message when no angles are given, the angle/offset lengths
/// differ, an angle id is not a footage node, or the graph rejects a
/// connection or source-input insertion.
fn build_multicam_sequence(
	project: &ProjectRef,
	host: NodeId,
	angles: &[NodeId],
	offsets: &[f64],
	name: &str,
	time_base: (i64, i64),
) -> Result<(NodeId, NodeId), String> {
	if angles.is_empty() {
		return Err("no angles selected".into());
	}
	if offsets
		.iter()
		.any(|v| !v.is_finite() || *v < 0.0 || *v > 86400.0 * 365.0)
	{
		return Err("invalid multicam start offset".into());
	}
	if angles.len() != offsets.len() {
		return Err("angle/offset count mismatch".into());
	}
	// Diff under the same project lock as construction so a concurrent import
	// cannot accidentally become part of this command.
	let mut guard = lock(project);
	let graph = &mut guard.graph;
	let before: std::collections::HashSet<_> = graph.node_ids().into_iter().collect();
	let built = build_source_graph(graph, host, angles, offsets, name, time_base);
	let mut remove = UndoCommand::multi();
	for id in graph
		.node_ids()
		.into_iter()
		.filter(|id| !before.contains(id))
	{
		remove.multi_add_child(quercus_task::nodeops::remove_node_command(
			project.clone(),
			id,
		));
	}
	drop(guard);
	if built.is_err() {
		remove.redo_now();
		return built;
	}
	push_command(UndoCommand::new(SourceGraph(remove)), "Add Camera Sources")?;
	built
}

// The wizard eagerly built the source nodes. Reverse a batch of removals
// to reserve their identities and restore the edges and links on redo.
struct SourceGraph(UndoCommand);

impl Command for SourceGraph {
	fn redo(&mut self) {
		self.0.undo_now();
	}

	fn undo(&mut self) {
		self.0.redo_now();
	}
}

fn build_source_graph(
	graph: &mut Graph,
	host: NodeId,
	angles: &[NodeId],
	offsets: &[f64],
	name: &str,
	time_base: (i64, i64),
) -> Result<(NodeId, NodeId), String> {
	let (mut core, mut behavior) = SequenceBehavior::create();
	core.label = name.to_string();
	let source = behavior
		.as_any_mut()
		.and_then(|b| b.downcast_mut::<SequenceBehavior>())
		.ok_or("invalid source sequence")?;
	let format = sequence_behavior(graph, host).ok_or("missing host sequence")?;
	if !format.video_params.is_empty() {
		source.video_params.clone_from(&format.video_params);
	}
	source
		.video_params
		.first_mut()
		.ok_or("missing video format")?
		.frame_rate = Rational::new(time_base.1, time_base.0);
	source.audio_params.clone_from(&format.audio_params);
	let sequence = graph.add_node(core, behavior);

	// Editing walks the reverse path from a block to its sequence timebase.
	// Maintain it alongside the ordered child lists used for playback.
	let make_tracks = |graph: &mut Graph, kind: TrackType| -> Result<Vec<NodeId>, String> {
		let mut list = TrackListBehavior::new(kind);
		list.sequence = Some(sequence);
		list.array_base = sequence_behavior(graph, sequence)
			.ok_or("missing source")?
			.track_lists
			.len() as i32;
		let id = graph.add_node(quercus_node::node::NodeCore::new(), Box::new(list));
		graph
			.get_mut(sequence)
			.and_then(|e| e.behavior.as_any_mut())
			.and_then(|b| b.downcast_mut::<SequenceBehavior>())
			.ok_or("missing source")?
			.track_lists
			.push(id);
		let mut tracks = Vec::with_capacity(angles.len());
		for index in 0..angles.len() {
			let mut track = TrackBehavior::new(kind);
			track.track_list = Some(id);
			track.index = index as i32;
			tracks.push(graph.add_node(quercus_node::node::NodeCore::new(), Box::new(track)));
		}
		graph
			.get_mut(id)
			.and_then(|e| e.behavior.as_any_mut())
			.and_then(|b| b.downcast_mut::<TrackListBehavior>())
			.ok_or("missing track list")?
			.tracks
			.clone_from(&tracks);
		Ok(tracks)
	};
	let video_tracks = make_tracks(graph, TrackType::Video)?;
	let audio_tracks = if angles
		.iter()
		.any(|&footage| project_footage_has_audio(graph, footage))
	{
		make_tracks(graph, TrackType::Audio)?
	} else {
		Vec::new()
	};

	let mut angle_clips = Vec::new();
	for (index, &footage) in angles.iter().enumerate() {
		let Some(footage_behavior) = graph
			.get(footage)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<FootageBehavior>())
		else {
			return Err(format!("angle {index} is not a footage node"));
		};
		let duration = footage_behavior.duration().to_f64();
		let duration = if duration.is_finite() && duration > 0.0 {
			duration
		} else {
			10.0
		};
		let audio = footage_behavior.audio_stream_count() > 0;
		let range = range_for_seconds(offsets[index], duration, time_base);
		let (core, behavior) = quercus_node::block::clip_create();
		let clip = graph.add_node(core, behavior);
		if let Some(clip_behavior) = graph
			.get_mut(clip)
			.and_then(|entry| entry.behavior.as_any_mut())
			.and_then(|behavior| behavior.downcast_mut::<ClipBlockBehavior>())
		{
			clip_behavior.core.range = range;
			clip_behavior.core.track = Some(video_tracks[index]);
		}
		if let Some(track) = graph
			.get_mut(video_tracks[index])
			.and_then(|entry| entry.behavior.as_any_mut())
			.and_then(|behavior| behavior.downcast_mut::<TrackBehavior>())
		{
			track.blocks.push(clip);
		}
		graph
			.connect(footage, clip, clip_input::TEXTURE_INPUT, -1)
			.map_err(|e| format!("connect angle {index}: {e:?}"))?;

		if audio {
			let (core, behavior) = quercus_node::block::clip_create();
			let audio_clip = graph.add_node(core, behavior);
			if let Some(clip_behavior) = graph
				.get_mut(audio_clip)
				.and_then(|entry| entry.behavior.as_any_mut())
				.and_then(|behavior| behavior.downcast_mut::<ClipBlockBehavior>())
			{
				clip_behavior.core.range = range;
				clip_behavior.core.track = Some(audio_tracks[index]);
			}
			if let Some(track) = graph
				.get_mut(audio_tracks[index])
				.and_then(|entry| entry.behavior.as_any_mut())
				.and_then(|behavior| behavior.downcast_mut::<TrackBehavior>())
			{
				track.blocks.push(audio_clip);
			}
			graph
				.connect(footage, audio_clip, clip_input::TEXTURE_INPUT, -1)
				.map_err(|e| format!("connect angle audio {index}: {e:?}"))?;
			if let Some(entry) = graph.get_mut(audio_clip) {
				entry.core.links.push(clip);
			}
			if let Some(entry) = graph.get_mut(clip) {
				entry.core.links.push(audio_clip);
			}
		}
		angle_clips.push(clip);
	}

	let (core, behavior) = quercus_node::nodes::multicamnode::create();
	let multicam = graph.add_node(core, behavior);
	graph
		.connect(sequence, multicam, SEQUENCE_INPUT, -1)
		.map_err(|e| format!("connect multicam sequence: {e:?}"))?;
	for (index, clip) in angle_clips.into_iter().enumerate() {
		graph
			.input_array_insert(multicam, SOURCES_INPUT, index as i32)
			.map_err(|e| format!("multicam source slot {index}: {e:?}"))?;
		graph
			.connect(clip, multicam, SOURCES_INPUT, index as i32)
			.map_err(|e| format!("connect multicam source {index}: {e:?}"))?;
	}
	Ok((sequence, multicam))
}

/// Returns whether a footage node carries at least one audio stream.
///
/// Returns `false` for unknown nodes and for nodes that are not a
/// [`FootageBehavior`]; otherwise reads the footage's audio stream count.
///
/// # Arguments
///
/// * `graph` - Project graph to read (not mutated).
/// * `footage` - Candidate footage node id.
fn project_footage_has_audio(graph: &Graph, footage: NodeId) -> bool {
	graph
		.get(footage)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<FootageBehavior>())
		.is_some_and(|footage| footage.audio_stream_count() > 0)
}

/// Finds the host clip under the playhead, or a fallback clip.
///
/// Scans the sequence's video tracks from last to first and returns the
/// first block whose range contains `playhead` (later tracks win, matching
/// the topmost visible clip). When no block contains the playhead, returns
/// the first block of the first non-empty video track.
///
/// # Arguments
///
/// * `graph` - Project graph to read (not mutated).
/// * `sequence` - Host sequence whose video tracks are scanned.
/// * `playhead` - Playhead position as seconds ([`Rational`]).
///
/// # Returns
///
/// The matching block node id, or `None` when the sequence has no video
/// blocks.
fn host_clip_at_or_first(graph: &Graph, sequence: NodeId, playhead: Rational) -> Option<NodeId> {
	let tracks = track_ids(graph, sequence, TrackType::Video);
	for track in tracks.iter().rev() {
		for &block in &track_behavior(graph, *track)?.blocks {
			if let Some(clip) = clip_range(graph, block) {
				if playhead >= clip.0 && playhead < clip.1 {
					return Some(block);
				}
			}
		}
	}
	tracks.into_iter().find_map(|track| {
		track_behavior(graph, track).and_then(|track| track.blocks.first().copied())
	})
}

/// Creates a multicam sequence and rewires the host clip to it.
///
/// Validates the host sequence, trims `name` (empty becomes "Multi-Cam") and
/// uses the host sequence's timebase (25 fps fallback). Builds the source
/// sequence (one video track per angle plus optional audio tracks), adds it
/// to the project root as
/// an undoable folder command, then finds the host clip under the playhead
/// (or places one from angle 0 at the playhead, adding a video track when
/// the sequence has none). The host clip's texture input is disconnected and
/// reconnected to the multicam node; when angle 0 has audio, an audio track
/// is ensured and a linked AFV (audio-follows-video) audio clip is placed
/// under the host clip.
///
/// # Arguments
///
/// * `project` - Project whose graph is edited.
/// * `host_sequence` - Sequence that receives the multicam clip.
/// * `angles` - Footage node ids in angle order; angle 0 is the default.
/// * `offsets` - Per-angle start offsets in seconds.
/// * `name` - Source-sequence label; trimmed, empty means "Multi-Cam".
///
/// # Returns
///
/// The new source-sequence id and the host clip id.
///
/// # Errors
///
/// Returns a message when the host sequence is not in the project, the
/// source-sequence build fails, or a track/place/link edit is rejected.
pub fn create_multicam_sequence(
	project: &ProjectRef,
	host_sequence: NodeId,
	angles: &[NodeId],
	offsets: &[f64],
	name: &str,
) -> Result<MulticamCreateResult, String> {
	if sequence_behavior(&lock(project).graph, host_sequence).is_none() {
		return Err("host sequence is not in the project".into());
	}
	global::group_begin("Create Multicam Sequence").map_err(|e| e.to_string())?;
	match install_multicam(project, host_sequence, angles, offsets, name) {
		Ok(result) => {
			global::group_end().map_err(|e| e.to_string())?;
			Ok(result)
		}
		Err(error) => {
			global::group_abort().map_err(|e| e.to_string())?;
			Err(error)
		}
	}
}

/// The host and its default tracks are normally created outside history.
/// Capture those nodes before installing angles so a single abort/undo
/// also removes the destination, without altering the previous timeline.
pub fn create_multicam_with_host(
	project: &ProjectRef,
	format: (i32, i32, Rational, bool),
	angles: &[NodeId],
	offsets: &[f64],
	name: &str,
) -> Result<NodeId, String> {
	global::group_begin("New multicam sequence").map_err(|e| e.to_string())?;
	let before: std::collections::HashSet<_> = lock(project).graph.node_ids().into_iter().collect();
	let host = super::project::create_sequence_with_params(project, name, Some(format));
	let mut remove = UndoCommand::multi();
	for node in lock(project)
		.graph
		.node_ids()
		.into_iter()
		.filter(|n| !before.contains(n))
	{
		remove.multi_add_child(quercus_task::nodeops::remove_node_command(
			project.clone(),
			node,
		));
	}
	let capture = UndoCommand::new(SourceGraph(remove));
	let result = push_command(capture, "New multicam host").and_then(|_| {
		install_multicam(project, host, angles, offsets, &format!("{name} · Source"))
	});
	match result {
		Ok(_) => {
			global::group_end().map_err(|e| e.to_string())?;
			Ok(host)
		}
		Err(e) => {
			global::group_abort().map_err(|e| e.to_string())?;
			Err(e)
		}
	}
}

fn install_multicam(
	project: &ProjectRef,
	host_sequence: NodeId,
	angles: &[NodeId],
	offsets: &[f64],
	name: &str,
) -> Result<MulticamCreateResult, String> {
	let name = if name.trim().is_empty() {
		"Multi-Cam"
	} else {
		name.trim()
	};
	let time_base = sequence_time_base(&lock(project).graph, host_sequence).unwrap_or((1, 25));
	let (source_sequence, multicam) =
		build_multicam_sequence(project, host_sequence, angles, offsets, name, time_base)?;
	let root = lock(project).root;
	push_command(
		quercus_task::nodeops::folder_add_child_command(
			(project.clone(), root),
			(project.clone(), source_sequence),
		),
		"Mount Camera Sequence",
	)?;

	let playhead = sequence_playhead(&lock(project).graph, host_sequence);
	let existing_host = {
		let guard = lock(project);
		host_clip_at_or_first(&guard.graph, host_sequence, playhead)
	};
	let host_clip = match existing_host {
		Some(clip) => clip,
		None => {
			let footage = angles[0];
			// A late or longer angle must still be reachable after angle one ends.
			let length = {
				let guard = lock(project);
				angles
					.iter()
					.zip(offsets)
					.map(|(&angle, &delay)| {
						let duration =
							footage_duration_seconds(&guard.graph, angle).unwrap_or(10.0);
						ts_for_seconds(delay, time_base)
							.saturating_add(ts_for_seconds(duration, time_base).max(1))
					})
					.max()
					.unwrap_or(1)
			};
			if track_ids(&lock(project).graph, host_sequence, TrackType::Video).is_empty() {
				add_track(project, host_sequence, TrackType::Video)?;
			}
			let in_ts = rational_to_ts(playhead, time_base).max(0);

			place_footage_clip(
				project,
				host_sequence,
				footage,
				TrackType::Video,
				0,
				in_ts,
				in_ts + length,
				0,
			)?
		}
	};
	push_command(
		connect_command(project, multicam, host_clip, clip_input::TEXTURE_INPUT)?,
		"Connect Camera Sources",
	)?;

	if project_footage_has_audio(&lock(project).graph, angles[0]) {
		if track_ids(&lock(project).graph, host_sequence, TrackType::Audio).is_empty() {
			add_track(project, host_sequence, TrackType::Audio)?;
		}
		let (in_ts, out_ts) = {
			let guard = lock(project);
			let range = clip_range(&guard.graph, host_clip).ok_or("host clip has no range")?;
			let time_base = sequence_time_base(&guard.graph, host_sequence).unwrap_or((1, 25));
			(
				rational_to_ts(range.0, time_base),
				rational_to_ts(range.1, time_base),
			)
		};
		// Keep both host blocks coextensive so every cut has a linked audio
		// half, even when camera one starts late or ends before other angles.
		// AFV maps leading silence to negative media time, not a track gap.
		let audio_clip = place_footage_clip(
			project,
			host_sequence,
			angles[0],
			TrackType::Audio,
			0,
			in_ts,
			out_ts,
			0,
		)?;
		set_clips_linked(project, &[host_clip, audio_clip], true)?;
		if let Some(command) = super::multicam::afv_audio_switch(project, host_clip, 0) {
			push_command(command, "Align Camera Audio")?;
		}
	}
	Ok(MulticamCreateResult {
		source_sequence,
		host_clip,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The timebase helpers clamp invalid frame durations and negative
	/// offsets, and always produce a non-empty range.
	#[test]
	fn timebase_helpers_are_total() {
		let tb = (1, 30);
		assert_eq!(ts_for_seconds(0.5, tb), 15);
		assert_eq!(ts_for_seconds(-3.0, tb), 0);
		assert_eq!(ts_for_seconds(f64::NAN, tb), 0);
		assert_eq!(ts_for_seconds(1.0, (0, 0)), 25);
		assert_eq!(ts_for_seconds(1.0, (-1, 30)), 25);

		let range = range_for_seconds(0.5, 0.0, tb);
		assert_eq!(range.in_(), Rational::new(1, 2));
		assert_eq!(range.out(), Rational::new(8, 15));
		let fallback = range_for_seconds(0.0, 1.0, (0, 0));
		assert_eq!(fallback.in_(), Rational::new(0, 1));
		assert_eq!(fallback.out(), Rational::new(1, 1));
	}
}
