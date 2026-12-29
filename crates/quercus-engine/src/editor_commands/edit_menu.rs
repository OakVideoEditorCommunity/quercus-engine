//! Composite edit-menu operations built from lower-level timeline commands.
//!
//! Public operations execute and group their commands into undo entries.
//! Helpers ending in `_commands` only assemble commands so a caller can combine
//! them with other edits. Integer positions and durations use the sequence's
//! frame timebase unless a function explicitly accepts rational time.

#![allow(unused_imports)]
use super::prelude::*;
use super::{
	editing::*, generators::*, media::*, moving::*, project::*, sequence::*, tracks::*,
	transitions::*,
};

fn shift_audio(state: &mut BlockCore, delta: Rational) {
	let shift = |track: &mut quercus_node::keyframe::KeyframeTrack| {
		let old = std::mem::take(track);
		track.behavior = old.behavior.clone();
		for mut key in old.keys().iter().cloned() {
			key.time = key.time + delta;
			track.set_key(key);
		}
	};
	shift(&mut state.audio_gain_keyframes);
	for effect in &mut state.audio_effects {
		for (_, keys) in &mut effect.keyframes {
			shift(keys);
		}
	}
}

fn move_with_audio(block: &NodeRef, position: Rational) {
	{
		let mut g = lock(&block.project);
		if let Some(clip) = g
			.graph
			.get_mut(block.id)
			.and_then(|entry| entry.behavior.as_any_mut())
			.and_then(|behavior| behavior.downcast_mut::<ClipBlockBehavior>())
		{
			let delta = position - clip.core.in_();
			shift_audio(&mut clip.core, delta);
			clip.core.set_in(position);
			return;
		}
	}
	block_set_in(block, position);
}

fn has_sidechain(item: &ClipboardClip) -> bool {
	item.state
		.audio_effects
		.iter()
		.any(|effect| effect.sidechain_track.is_some())
}

fn paste_multicam(
	p: &ProjectRef,
	snapshot: &ClipboardMulticam,
) -> (NodeId, quercus_undo::undocommand::UndoCommand) {
	use quercus_node::nodes::multicamnode::{MultiCamNode, SEQUENCE_INPUT};

	let sequence = snapshot
		.inputs
		.iter()
		.find_map(|(from, input, _)| (input == SEQUENCE_INPUT).then_some(*from));
	let (_, mut behavior) = quercus_node::nodes::multicamnode::create();
	let mut state = snapshot.state.clone();
	state.links.clear();
	if let Some(camera) = behavior
		.as_any_mut()
		.and_then(|behavior| behavior.downcast_mut::<MultiCamNode>())
	{
		camera.set_sequence(&mut state, sequence);
	}
	let id = lock(p).graph.add_node(state, behavior);
	let parked = Arc::new(Mutex::new(None));
	let reservation = Arc::new(());
	let (redo_parked, undo_parked) = (parked.clone(), parked.clone());
	let (redo_project, undo_project) = (p.clone(), p.clone());
	let redo_inputs = snapshot.inputs.clone();
	let undo_reservation = reservation.clone();
	let command = quercus_undo::undocommand::UndoCommand::from_closures(
		move || {
			let mut g = lock(&redo_project);
			if let Some(entry) = redo_parked.lock().unwrap_or_else(|e| e.into_inner()).take() {
				g.graph.add_entry(entry, id);
			}
			for (from, input, element) in &redo_inputs {
				let _ = g.graph.connect(*from, id, input, *element);
			}
			let sequence = g.graph.connected_output(id, SEQUENCE_INPUT, -1);
			if let Some(entry) = g.graph.get_mut(id)
				&& let Some(camera) = entry
					.behavior
					.as_any_mut()
					.and_then(|behavior| behavior.downcast_mut::<MultiCamNode>())
			{
				camera.set_sequence(&mut entry.core, sequence);
			}
		},
		move || {
			let mut g = lock(&undo_project);
			let entry = g.graph.take_for_undo(id, &undo_reservation);
			*undo_parked.lock().unwrap_or_else(|e| e.into_inner()) = entry;
		},
	);
	(id, command)
}

fn paste_clip_layout(items: &[ClipboardClip], tb: (i64, i64)) -> Result<Vec<(i64, i64)>, String> {
	if items
		.iter()
		.any(|item| item.time_base.0 <= 0 || item.time_base.1 <= 0)
	{
		return Err("Clipboard has an invalid frame rate".into());
	}
	let anchor = items[0].start();
	items
		.iter()
		.map(|item| {
			if item.length_ts <= 0 || item.state.length() <= Rational::new(0, 1) {
				return Err("Clipboard clip duration must be positive".into());
			}
			let start = item.start() - anchor;
			let end = rational_to_ts(start + item.duration(), tb);
			let start = rational_to_ts(start, tb);
			if end <= start {
				return Err(
					"Clipboard clip duration collapses at the destination frame rate".into(),
				);
			}
			Ok((start, end))
		})
		.collect()
}

fn paste_span(items: &[ClipboardClip], tb: (i64, i64)) -> Result<i64, String> {
	Ok(paste_clip_layout(items, tb)?
		.into_iter()
		.map(|(_, out)| out)
		.max()
		.unwrap_or(0))
}

/// Duplicate `clips` right after the selection's end (undoable
/// "Duplicate"): clipboard copy + paste anchored at the latest out point
/// (the C++ Edit > Duplicate semantics).
pub fn duplicate_clips(
	p: &ProjectRef,
	seq: NodeId,
	clips: &[NodeId],
) -> Result<Vec<NodeId>, String> {
	if clips.is_empty() {
		return Err("nothing selected".to_string());
	}
	let items = copy_clips(p, clips);
	if items.is_empty() {
		return Err("nothing to duplicate".to_string());
	}
	let tb = sequence_time_base(&lock(p).graph, seq).ok_or("sequence has no valid frame rate")?;
	let end = items.iter().map(|item| item.state.out()).max().unwrap();
	// Never overwrite the original's fractional tail.
	let frame = rational_to_ts(end, tb);
	let start = frame + i64::from(ts_to_rational(frame, tb) < end);
	paste_clips(p, seq, &items, start)
}

/// Builds commands that shift every unlocked block starting at or after
/// `from_ts` by `delta_ts` (both are frame timestamps). The boundary is
/// inclusive: a block starting exactly at `from_ts` is also shifted.
///
/// The commands are returned without being executed or pushed onto the undo
/// stack, allowing insert-paste to combine the shifts and placement into one
/// undo entry.
pub(crate) fn shift_blocks_at_or_after_commands(
	p: &ProjectRef,
	seq: NodeId,
	from_ts: i64,
	delta_ts: i64,
) -> Result<Vec<quercus_undo::undocommand::UndoCommand>, String> {
	if delta_ts == 0 {
		return Ok(Vec::new());
	}
	let (tb, targets) = {
		let g = lock(p);
		let tb = sequence_time_base(&g.graph, seq)
			.ok_or_else(|| "sequence has no valid frame rate".to_string())?;
		let from = ts_to_rational(from_ts, tb);
		let mut targets = Vec::new();
		for kind in [TrackType::Video, TrackType::Audio] {
			let Some(list) = track_list_of(&g.graph, seq, kind) else {
				continue;
			};
			let Some(l) = track_list_behavior(&g.graph, list) else {
				continue;
			};
			for &track in &l.tracks {
				if track_behavior(&g.graph, track)
					.map(|t| t.locked)
					.unwrap_or(false)
				{
					continue;
				}
				let Some(t) = track_behavior(&g.graph, track) else {
					continue;
				};
				for &b in &t.blocks {
					let Some(core) = block_core_of(&g.graph, b) else {
						continue;
					};
					if core.range.in_() >= from {
						targets.push(b);
					}
				}
			}
		}
		(tb, targets)
	};
	let delta = ts_to_rational(delta_ts, tb);
	let mut children = Vec::new();
	for b in targets {
		let (r1, r2) = (node_ref(p, b), node_ref(p, b));
		let old_in = block_in(&r1);
		children.push(quercus_undo::undocommand::UndoCommand::from_closures(
			move || move_with_audio(&r1, old_in + delta),
			move || move_with_audio(&r2, old_in),
		));
	}
	Ok(children)
}

/// Pastes with ripple as one undoable "Paste Insert" entry.
///
/// The pasted span is measured in seconds from the first start to the latest
/// relative end in the clipboard, then rounded to destination frames. Every
/// unlocked video/audio block starting at or after the playhead first shifts
/// right by that span; the clipboard is then pasted
/// with its first item anchored at the playhead. An empty clipboard is an
/// error, and no commands are executed if command construction fails.
pub fn paste_clips_insert(
	p: &ProjectRef,
	seq: NodeId,
	items: &[ClipboardClip],
	playhead_ts: i64,
) -> Result<Vec<NodeId>, String> {
	if items.is_empty() {
		return Err("the clipboard is empty".to_string());
	}
	let tb = {
		let g = lock(p);
		sequence_time_base(&g.graph, seq)
			.ok_or_else(|| "sequence has no valid frame rate".to_string())?
	};
	let span = paste_span(items, tb)?;
	let mut children = shift_blocks_at_or_after_commands(p, seq, playhead_ts, span)?;
	// The paste machinery's command builder, minus its push.
	let (mut paste_cmds, new_ids) = paste_clips_commands(p, seq, items, playhead_ts)?;
	children.append(&mut paste_cmds);
	push_multi(children, "Paste Insert")?;
	Ok(new_ids)
}

/// Anchors the lowest copied lane of the selected kind at the target track.
/// Preserve lane spacing and reject unavailable destinations before paste can
/// clamp them to the last track. Other kinds and the clipboard stay unchanged.
pub fn retarget_clipboard(
	p: &ProjectRef,
	seq: NodeId,
	items: &[ClipboardClip],
	target: NodeId,
) -> Result<Vec<ClipboardClip>, String> {
	if target == NodeId::INVALID {
		return Ok(items.to_vec());
	}
	let g = lock(p);
	let track = track_behavior(&g.graph, target).ok_or("Missing target track")?;
	if track.locked {
		return Err("Target track is locked".into());
	}
	let kind = track.kind;
	if kind == TrackType::Subtitle {
		return Err("Cannot paste media onto a subtitle track".into());
	}
	let list = track_list_of(&g.graph, seq, kind).ok_or("Missing target track list")?;
	if track.track_list != Some(list) {
		return Err("Target track belongs to another sequence".into());
	}
	let tracks = &track_list_behavior(&g.graph, list)
		.ok_or("Missing target track list")?
		.tracks;
	let target_index = tracks
		.iter()
		.position(|&id| id == target)
		.ok_or("Missing target track")?;
	let Some(min_index) = items
		.iter()
		.filter(|item| item.kind == kind)
		.map(|item| item.track_index)
		.min()
	else {
		return Ok(items.to_vec());
	};
	let mut result = items.to_vec();
	for item in result.iter_mut().filter(|item| item.kind == kind) {
		let dest_index = target_index
			.checked_add(item.track_index - min_index)
			.ok_or("Target track index overflow")?;
		let &dest = tracks.get(dest_index).ok_or("Not enough target tracks")?;
		let dest_track = track_behavior(&g.graph, dest).ok_or("Missing target track")?;
		if dest_track.locked {
			return Err("Target track is locked".into());
		}
		item.track_index = dest_index;
	}
	Ok(result)
}

/// Builds the placement, footage-connection and link commands for a paste.
///
/// The returned commands and node IDs follow `items` order and are not executed
/// here, allowing paste-insert to prepend tail shifts in the same undo entry.
/// Source frame timestamps are converted through rational seconds into the
/// destination timebase. Only links whose endpoints are both in the clipboard
/// are restored. Sidechains are remapped by audio-track index and rejected when
/// their source or destination track cannot be resolved.
/// Validate the whole layout, tracks and source references before allocating clips.
pub(crate) fn paste_clips_commands(
	p: &ProjectRef,
	seq: NodeId,
	items: &[ClipboardClip],
	playhead_ts: i64,
) -> Result<(Vec<quercus_undo::undocommand::UndoCommand>, Vec<NodeId>), String> {
	if items.is_empty() {
		return Err("the clipboard is empty".to_string());
	}
	let tb = {
		let g = lock(p);
		sequence_time_base(&g.graph, seq)
			.ok_or_else(|| "sequence has no valid frame rate".to_string())?
	};
	let clips = items
		.iter()
		.zip(paste_clip_layout(items, tb)?)
		.map(|(item, (start, out))| (item, playhead_ts + start, playhead_ts + out))
		.collect::<Vec<_>>();
	let destinations = {
		let g = lock(p);
		items
			.iter()
			.map(|item| {
				if let Some(snapshot) = &item.multicam
					&& snapshot
						.inputs
						.iter()
						.any(|(from, _, _)| !g.graph.is_valid(*from))
				{
					return Err("The copied multicam source is no longer available".into());
				}
				let list = track_list_of(&g.graph, seq, item.kind)
					.ok_or("sequence has no track list for this type")?;
				let last = track_list_behavior(&g.graph, list)
					.and_then(|list| list.tracks.len().checked_sub(1))
					.ok_or("no track of the clip's kind to paste onto")?;
				let track_index = item.track_index.min(last);
				let sidechains = item
					.state
					.audio_effects
					.iter()
					.map(|effect| {
						let Some(source) = effect.sidechain_track else {
							return Ok(None);
						};
						if source == NodeId::INVALID {
							return Ok(Some(NodeId::INVALID));
						}
						let source_index = track_behavior(&g.graph, source)
							.filter(|track| track.kind == TrackType::Audio)
							.and_then(|track| track.track_list)
							.and_then(|list| track_list_behavior(&g.graph, list))
							.filter(|list| list.kind == TrackType::Audio)
							.and_then(|list| list.tracks.iter().position(|&track| track == source))
							.ok_or("Missing copied sidechain source track")?;
						let tracks = &track_list_of(&g.graph, seq, TrackType::Audio)
							.and_then(|list| track_list_behavior(&g.graph, list))
							.ok_or("Missing sidechain track list")?
							.tracks;
						let target = *tracks
							.get(source_index)
							.ok_or("Missing target sidechain track")?;
						if item.kind == TrackType::Audio {
							let clip_target =
								tracks.get(track_index).ok_or("Missing target track")?;
							if target == *clip_target {
								return Err(
									"The copied sidechain cannot reference its own track".into()
								);
							}
						}
						Ok(Some(target))
					})
					.collect::<Result<Vec<_>, String>>()?;
				Ok((list, track_index, sidechains))
			})
			.collect::<Result<Vec<_>, String>>()?
	};

	let mut new_ids = Vec::with_capacity(items.len());
	let mut commands = Vec::new();
	let effects = clips
		.iter()
		.map(|(item, start, out)| {
			crate::effect::prepare_chain(
				p,
				item,
				ts_to_rational(*start, tb).to_f64(),
				ts_to_rational(*out, tb).to_f64(),
			)
		})
		.collect::<Result<Vec<_>, _>>()?;
	for (((item, start, out), chain), (list, track_index, item_sidechains)) in
		clips.into_iter().zip(effects).zip(destinations)
	{
		let in_r = ts_to_rational(start, tb);
		let media_r = item.state.media_in;
		let length_r = ts_to_rational(out, tb) - in_r;
		let source = if let Some(snapshot) = &item.multicam {
			let (multicam, command) = paste_multicam(p, snapshot);
			commands.push(command);
			multicam
		} else {
			item.footage
		};

		let clip = {
			let mut g = lock(p);
			let id = create_footage_clip(&mut g.graph, item.footage, media_r, length_r);
			let entry = g.graph.get_mut(id).expect("newly allocated clip");
			entry.core.label.clone_from(&item.label);
			entry.core.override_color = item.color;
			if let Some(c) = entry
				.behavior
				.as_any_mut()
				.and_then(|a| a.downcast_mut::<ClipBlockBehavior>())
			{
				// Keep the new placement and media window. Automation is
				// expressed in sequence seconds, so move it with the clip.
				let mut state = item.state.clone();
				let delta = in_r - state.range.in_();
				shift_audio(&mut state, delta);
				for (effect, sidechain) in state.audio_effects.iter_mut().zip(item_sidechains) {
					effect.sidechain_track = sidechain;
				}
				state.range = c.core.range;
				state.media_in = c.core.media_in;
				state.speed = item.speed;
				c.core = state;
			}
			id
		};
		new_ids.push(clip);
		commands.push(
			quercus_timeline::undopointer::TrackPlaceBlockCommand::new(
				node_ref(p, list),
				track_index as i32,
				node_ref(p, clip),
				in_r,
			)
			.to_command(),
		);
		if chain.is_empty() {
			commands.push(connect_command(
				p,
				source,
				clip,
				quercus_node::block::clip_input::TEXTURE_INPUT,
			)?);
		} else {
			commands.push(crate::effect::paste_chain(p, source, clip, chain));
		}
	}
	let positions: std::collections::HashMap<_, _> = items
		.iter()
		.enumerate()
		.map(|(i, item)| (item.original, i))
		.collect();
	for (i, item) in items.iter().enumerate() {
		let first = new_ids[i];
		for &j in item
			.links
			.iter()
			.filter_map(|id| positions.get(id))
			.filter(|&&j| j > i)
		{
			let other = new_ids[j];
			let (p1, p2) = (p.clone(), p.clone());
			commands.push(quercus_undo::undocommand::UndoCommand::from_closures(
				move || {
					lock(&p1).graph.link(first, other);
				},
				move || {
					lock(&p2).graph.unlink(first, other);
				},
			));
		}
	}
	Ok((commands, new_ids))
}

/// Builds one area-deletion undo entry across every unlocked video/audio track.
///
/// Each selected track receives a `TrackRippleRemoveAreaCommand` for the half-
/// open `[in_ts, out_ts)` range. When `ripple` is true, blocks whose original
/// in-point is at or after `out_ts` also receive a command shifting them left
/// by the range duration. When it is false, no additional tail-shift commands
/// are added. Locked tracks are excluded, and `out_ts <= in_ts` is rejected
/// before any command is constructed.
pub fn delete_area(
	p: &ProjectRef,
	seq: NodeId,
	in_ts: i64,
	out_ts: i64,
	ripple: bool,
) -> Result<(), String> {
	if out_ts <= in_ts {
		return Err("invalid area (need in < out)".to_string());
	}
	let (tb, tracks) = {
		let g = lock(p);
		let tb = sequence_time_base(&g.graph, seq)
			.ok_or_else(|| "sequence has no valid frame rate".to_string())?;
		let mut tracks = Vec::new();
		for kind in [TrackType::Video, TrackType::Audio] {
			let Some(list) = track_list_of(&g.graph, seq, kind) else {
				continue;
			};
			let Some(l) = track_list_behavior(&g.graph, list) else {
				continue;
			};
			for &track in &l.tracks {
				if track_behavior(&g.graph, track)
					.map(|t| t.locked)
					.unwrap_or(false)
				{
					continue;
				}
				tracks.push(track);
			}
		}
		(tb, tracks)
	};
	let in_r = ts_to_rational(in_ts, tb);
	let out_r = ts_to_rational(out_ts, tb);
	let mut children = Vec::new();
	for track in &tracks {
		children.push(
			quercus_timeline::undoripple::TrackRippleRemoveAreaCommand::new(
				node_ref(p, *track),
				TimeRange::new(in_r, out_r),
			)
			.to_command(),
		);
	}
	if ripple {
		// Capture the original tail before executing any removal command. The
		// shifts are appended after the removals; multi-command undo runs in
		// reverse order, restoring these positions before undoing the removals.
		let span = out_r - in_r;
		let targets = {
			let g = lock(p);
			let mut targets = Vec::new();
			for &track in &tracks {
				let Some(t) = track_behavior(&g.graph, track) else {
					continue;
				};
				for &b in &t.blocks {
					let Some(core) = block_core_of(&g.graph, b) else {
						continue;
					};
					if core.range.in_() >= out_r {
						targets.push(b);
					}
				}
			}
			targets
		};
		for b in targets {
			let (r1, r2) = (node_ref(p, b), node_ref(p, b));
			let old_in = block_in(&r1);
			children.push(quercus_undo::undocommand::UndoCommand::from_closures(
				move || move_with_audio(&r1, old_in - span),
				move || move_with_audio(&r2, old_in),
			));
		}
	}
	push_multi(
		children,
		if ripple {
			"Ripple Delete In/Out"
		} else {
			"Delete In/Out"
		},
	)
}

/// Rolls one clip edge and its immediate neighbor to `frame_ts`.
///
/// `at_in` selects the previous block; otherwise the next block is used.
/// A missing neighbor or a non-clip, non-gap neighbor is a successful no-op.
/// An explicit gap is rejected because it has no media to roll. Otherwise this
/// delegates to [`roll_edit`]: the blocks must share an exact boundary,
/// and `frame_ts` must lie strictly inside their combined range. Invalid
/// boundaries or out-of-range positions return an error rather than no-op.
pub fn roll_clip_edge_to(
	p: &ProjectRef,
	clip: NodeId,
	at_in: bool,
	frame_ts: i64,
) -> Result<(), String> {
	let (track, blocks, index) = {
		let g = lock(p);
		let track =
			clip_track(&g.graph, clip).ok_or_else(|| "the clip is not on a track".to_string())?;
		let blocks = track_behavior(&g.graph, track)
			.map(|t| t.blocks.clone())
			.unwrap_or_default();
		let index = blocks
			.iter()
			.position(|&b| b == clip)
			.ok_or_else(|| "the clip is not on its track".to_string())?;
		(track, blocks, index)
	};
	let neighbor = if at_in {
		index.checked_sub(1).map(|i| blocks[i])
	} else {
		blocks.get(index + 1).copied()
	};
	let Some(neighbor) = neighbor else {
		return Ok(());
	};
	let is_gap = |b: NodeId| {
		let g = lock(p);
		g.graph
			.get(b)
			.and_then(|node| node.behavior.as_any())
			.is_some_and(|b| b.is::<quercus_node::block::GapBlockBehavior>())
	};
	if is_gap(neighbor) {
		return Err("roll edit: cannot roll across a gap".into());
	}
	let is_clip = |b: NodeId| {
		let g = lock(p);
		clip_behavior(&g.graph, b).is_some()
	};
	if !is_clip(neighbor) {
		return Ok(());
	}
	let (a, b) = if at_in {
		(neighbor, clip)
	} else {
		(clip, neighbor)
	};
	roll_edit(p, track, a, b, frame_ts)
}

/// Nest `clips` into a new sequence and replace them with one nested
/// clip spanning their range ("嵌套"): the new sequence (named after the
/// first clip) lands in the root folder and holds the clips at their
/// relative offsets; the originals are deleted from the host sequence.
///
/// The steps are separate undo entries (the sequence factory and the
/// placement machinery predate command composition).
pub fn nest_clips(p: &ProjectRef, seq: NodeId, clips: &[NodeId]) -> Result<NodeId, String> {
	if clips.is_empty() {
		return Err("nothing selected".to_string());
	}
	let items = copy_clips(p, clips);
	if items.is_empty() {
		return Err("nothing to nest".to_string());
	}
	// Validate before creating the nested sequence, which has its own undo entry.
	let tb = sequence_time_base(&lock(p).graph, seq).ok_or("Invalid sequence time base")?;
	let start = items[0].start_ts;
	let end = start + paste_span(&items, tb)?;
	// A partial overwrite can split a selected block and leave a fragment
	// whose new ID is not among the originals removed below.
	let nest_start = ts_to_rational(start, tb);
	let nest_end = ts_to_rational(end, tb);
	if items
		.iter()
		.any(|item| item.state.in_() < nest_start || item.state.out() > nest_end)
	{
		return Err("Nesting would leave a fractional clip fragment".into());
	}
	let track_index = items
		.iter()
		.find(|item| item.kind == TrackType::Video)
		.ok_or("Nesting requires a video clip")?
		.track_index;
	{
		let g = lock(p);
		let host = track_ids(&g.graph, seq, TrackType::Video);
		let track = host
			.get(track_index)
			.and_then(|id| track_behavior(&g.graph, *id))
			.ok_or("Missing nesting track")?;
		if track.blocks.iter().any(|id| {
			!clips.contains(id)
				&& block_core_of(&g.graph, *id)
					.is_some_and(|c| c.in_() < nest_end && c.out() > nest_start)
		}) {
			return Err("Nesting would overwrite an unselected block".into());
		}
	}
	let label = {
		let g = lock(p);
		g.graph
			.get(clips[0])
			.map(|e| e.core.label.clone())
			.filter(|s| !s.is_empty())
			.unwrap_or_else(|| "Nested Sequence".to_string())
	};
	if items.len() != clips.len() || items.iter().any(has_sidechain) {
		return Err("Cannot nest unsupported sources or sidechain references".into());
	}
	let params = {
		let g = lock(p);
		let v = sequence_behavior(&g.graph, seq)
			.and_then(|s| s.video_params.first())
			.ok_or("Missing sequence video parameters")?;
		(v.width, v.height, v.frame_rate, v.interlaced)
	};
	let nested_seq = create_sequence_with_params(p, &label, Some(params));
	// The default two tracks must not collapse overlapping higher layers.
	for kind in [TrackType::Video, TrackType::Audio] {
		let needed = items
			.iter()
			.filter(|c| c.kind == kind)
			.map(|c| c.track_index + 1)
			.max()
			.unwrap_or(0);
		let count = track_ids(&lock(p).graph, nested_seq, kind).len();
		if needed > count {
			let list = find_or_create_track_list(p, nested_seq, kind)
				.ok_or("Missing nested track list")?;
			for _ in count..needed {
				quercus_timeline::undogeneral::TimelineAddTrackCommand::new(node_ref(p, list))
					.redo();
			}
		}
	}
	// Paste already anchors the first clip at zero, retaining exact offsets.
	paste_clips(p, nested_seq, &items, 0)?;
	let nested = place_nested_sequence_clip(p, seq, nested_seq, track_index, start, end)?;
	// The nested clip's placement overwrites the covered originals
	// (the placement machinery splits/removes what it covers); delete
	// whatever survives, ignoring the already-gone.
	for &clip in clips {
		let _ = delete_clip(p, clip);
	}
	Ok(nested)
}
