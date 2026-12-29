//! Linked clip movement, deletion, markers, clipboard and block-property edits.
//!
//! Public mutation functions push their own undo entries unless their document
//! comment says otherwise. Clipboard capture is read-only; command builders in
//! other modules are used when several operations must share one undo entry.
//! Integer timeline/media fields are frame timestamps in the owning sequence's
//! timebase, while marker and work-area APIs use rational time directly.

#![allow(unused_imports)]
use super::prelude::*;
use super::{
	edit_menu::*, editing::*, generators::*, media::*, project::*, sequence::*, tracks::*,
	transitions::*,
};

/// Moves `clip` to `new_in_ts` and moves every linked follower by the same
/// frame delta as one undoable "Move Clip" entry.
///
/// `dest_track` changes only the dragged clip's track; each follower remains
/// on its own track. The dragged clip supplies the reference delta, and that
/// delta is clamped against the earliest in-point in the whole group. Thus no
/// participant moves before frame 0 and their relative offsets are preserved.
/// The main clip must be a tracked clip with a valid sequence timebase.
/// Followers that have become detached from their tracks are skipped, while
/// other invalid followers return an error before any command is executed.
pub fn move_clip_with_links(
	p: &ProjectRef,
	clip: NodeId,
	dest_track: Option<NodeId>,
	new_in_ts: i64,
	linked: &[NodeId],
) -> Result<(), String> {
	// Only the pointer delta is frame-quantized. Rounding each individual
	// start destroys sub-frame offsets on a vertical move and skews A/V sync.
	let moves = {
		let g = lock(p);
		let source =
			clip_track(&g.graph, clip).ok_or_else(|| "the clip is not on a track".to_string())?;
		let tb = track_behavior(&g.graph, source)
			.and_then(|t| t.track_list)
			.and_then(|l| track_list_behavior(&g.graph, l))
			.and_then(|l| l.sequence)
			.and_then(|s| sequence_time_base(&g.graph, s))
			.ok_or_else(|| "the clip's sequence has no valid frame rate".to_string())?;
		let start = clip_range(&g.graph, clip)
			.ok_or_else(|| "the node is not a clip".to_string())?
			.0;
		let mut group = vec![(clip, dest_track.unwrap_or(source), start)];
		let mut seen = std::collections::HashSet::from([clip]);
		for &other in linked {
			if !seen.insert(other) {
				continue;
			}
			let Some(track) = clip_track(&g.graph, other) else {
				continue;
			};
			let rate = track_behavior(&g.graph, track)
				.and_then(|t| t.track_list)
				.and_then(|l| track_list_behavior(&g.graph, l))
				.and_then(|l| l.sequence)
				.and_then(|s| sequence_time_base(&g.graph, s));
			if rate != Some(tb) {
				return Err("incompatible linked sequence timebase".into());
			}
			let point = clip_range(&g.graph, other)
				.ok_or_else(|| "a linked node is not a clip".to_string())?
				.0;
			group.push((other, track, point));
		}
		let frames = new_in_ts
			.max(0)
			.checked_sub(rational_to_ts(start, tb))
			.ok_or_else(|| "move delta overflow".to_string())?;
		let earliest = group.iter().map(|(_, _, point)| *point).min().unwrap();
		let delta = ts_to_rational(frames, tb).max(Rational::new(0, 1) - earliest);
		group
			.into_iter()
			.map(move |(id, lane, point)| (id, lane, point + delta))
	};
	// Destructive placement must never see another moving clip at its old
	// position. Detach the whole group first, then re-home and place it.
	// The reverse undo order consequently restores every original slot.
	let mut gaps = Vec::new();
	let mut rehomes = Vec::new();
	let mut places = Vec::new();
	for (node, track, point) in moves {
		let mut commands =
			move_clip_to_track_commands(p, node, track, MovePosition::Exact(point))?.into_iter();
		gaps.push(commands.next().expect("move gap command"));
		rehomes.push(commands.next().expect("move re-home command"));
		places.push(commands.next().expect("move place command"));
	}
	let commands = gaps
		.into_iter()
		.chain(rehomes)
		.chain(places)
		.collect::<Vec<_>>();
	push_multi(commands, "Move Clip")
}

/// Links or unlinks the supplied blocks as one undoable entry.
///
/// Linking creates every unordered pair inside the set, not merely a chain or
/// a link to the first block. Unlinking removes all internal pairs. In both
/// cases, undo restores the exact internal links captured before the edit;
/// links to nodes outside `blocks` are never changed. Fewer than two blocks
/// are a successful no-op and do not create an undo entry.
pub fn set_clips_linked(p: &ProjectRef, blocks: &[NodeId], linked: bool) -> Result<(), String> {
	if blocks.len() < 2 {
		return Ok(());
	}
	let blocks: Vec<NodeId> = blocks.to_vec();
	// Snapshot the prior links among the set (the undo's target state).
	let prior: Vec<(NodeId, NodeId)> = {
		let g = lock(p);
		let mut v = Vec::new();
		for (i, &a) in blocks.iter().enumerate() {
			for &b in &blocks[i + 1..] {
				if g.graph.links_of(a).contains(&b) {
					v.push((a, b));
				}
			}
		}
		v
	};
	let all_pairs: Vec<(NodeId, NodeId)> = {
		let mut v = Vec::new();
		for (i, &a) in blocks.iter().enumerate() {
			for &b in &blocks[i + 1..] {
				v.push((a, b));
			}
		}
		v
	};
	// The shared mutation: clear the set's internal links, then restore the
	// target topology (redo: all pairs when linking, none when unlinking;
	// undo: the snapshot).
	/// Rewrite the link topology among `blocks` to exactly `target`.
	///
	/// `p` is the project, `blocks` the node set whose internal links change, and
	/// `target` the pairs that must be linked afterwards. Every pairwise link inside
	/// the set is removed first, then each `(a, b)` in `target` is linked, so the
	/// result depends only on `target` (not on the previous topology). Runs inside
	/// the redo/undo closures: redo passes the full pair set when linking and none
	/// when unlinking, undo the snapshot taken before the edit; links to nodes
	/// outside `blocks` are never touched.
	fn apply(p: &ProjectRef, blocks: &[NodeId], target: &[(NodeId, NodeId)]) {
		let mut g = lock(p);
		for (i, &a) in blocks.iter().enumerate() {
			for &b in &blocks[i + 1..] {
				g.graph.unlink(a, b);
			}
		}
		for &(a, b) in target {
			g.graph.link(a, b);
		}
	}
	let redo_target = if linked { all_pairs } else { Vec::new() };
	let (p1, p2) = (p.clone(), p.clone());
	let (b1, b2) = (blocks.clone(), blocks);
	push_command(
		quercus_undo::undocommand::UndoCommand::from_closures(
			move || apply(&p1, &b1, &redo_target),
			move || apply(&p2, &b2, &prior),
		),
		if linked { "Link Clips" } else { "Unlink Clips" },
	)
}

/// Deletes one tracked clip without moving later blocks.
///
/// The first command replaces the clip on its track with a gap of the same
/// duration; the second removes the clip node from the project graph. Both are
/// grouped into one undoable "Delete Clips" entry, so undo restores both the
/// node and its track placement. A clip that is not on a track is rejected.
pub fn delete_clip(p: &ProjectRef, clip: NodeId) -> Result<(), String> {
	let source_track = {
		let g = lock(p);
		clip_track(&g.graph, clip).ok_or_else(|| "the clip is not on a track".to_string())?
	};
	let gap = quercus_timeline::undogeneral::TrackReplaceBlockWithGapCommand::new(
		node_ref(p, source_track),
		node_ref(p, clip),
		true,
	)
	.to_command();
	let remove = quercus_task::nodeops::remove_node_command(p.clone(), clip);
	push_multi(vec![gap, remove], "Delete Clips")
}

/// Removes one tracked clip and ripples its owning track over the clip range.
///
/// Removing a block from the track list leaves the absolute in-points of
/// subsequent blocks intact. Shift those blocks by the exact duration, keeping
/// intervening gaps and source offsets. Undo restores their original times.
pub fn ripple_delete_clip(p: &ProjectRef, clip: NodeId) -> Result<(), String> {
	let (track, range, tail) = {
		let g = lock(p);
		let track =
			clip_track(&g.graph, clip).ok_or_else(|| "the clip is not on a track".to_string())?;
		let (in_r, out_r, _) =
			clip_range(&g.graph, clip).ok_or_else(|| "the node is not a clip".to_string())?;
		let blocks = &track_behavior(&g.graph, track)
			.ok_or("missing track")?
			.blocks;
		let index = blocks
			.iter()
			.position(|&id| id == clip)
			.ok_or("missing clip")?;
		(
			track,
			TimeRange::new(in_r, out_r),
			blocks[index + 1..].to_vec(),
		)
	};
	let mut commands = vec![
		quercus_timeline::undoripple::TrackRippleRemoveAreaCommand::new(node_ref(p, track), range)
			.to_command(),
	];
	for id in tail {
		let block = node_ref(p, id);
		let old = block_in(&block);
		let new = old - range.length();
		let restore = block.clone();
		commands.push(quercus_undo::undocommand::UndoCommand::from_closures(
			move || block_set_in(&block, new),
			move || block_set_in(&restore, old),
		));
	}
	push_multi(commands, "Ripple Delete Clip")
}

/// Adds a zero-length marker at `time` as one undoable "Add Marker" entry.
///
/// `time` is rational seconds, and `name` and `color` are stored unchanged.
/// An existing marker whose in-point compares equal to `time` is rejected
/// before command construction, avoiding the marker list's duplicate-time
/// assertion. This is the legacy `CHandle` variant; session dispatch uses its
/// Arc-backed marker list directly.
pub fn marker_add(markers: &CHandle, time: Rational, name: &str, color: i32) -> Result<(), String> {
	if marker_index_at(markers, time).is_some() {
		return Err("a marker already exists at that time".to_string());
	}
	push(
		quercus_timeline::marker::MarkerAddCommand::new(
			*markers,
			TimeRange::new(time, time),
			name,
			color,
		)
		.to_command(),
		"Add Marker",
	)
}

/// Removes the first marker whose in-point equals `time`.
///
/// The removal is one undoable "Remove Marker" entry. If no marker has that
/// exact rational time, this function returns `Err("no marker at that time")`;
/// it does not silently treat a missing marker as a successful no-op.
pub fn marker_remove(markers: &CHandle, time: Rational) -> Result<(), String> {
	let Some(index) = marker_index_at(markers, time) else {
		return Err("no marker at that time".to_string());
	};
	push(
		quercus_timeline::marker::MarkerRemoveCommand::new(*markers, index).to_command(),
		"Remove Marker",
	)
}

/// Undoable workarea set ("Set Workarea"): the enabled flag plus the
/// in/out range as ONE entry. `old_range` is supplied by the caller (the
/// range read before the change — e.g. the drag-start range of a ruler
/// work-area drag); the enabled flag's previous value is captured by the
/// module command itself.
pub fn workarea_set_undoable(
	wa: &CHandle,
	enabled: bool,
	range: TimeRange,
	old_range: TimeRange,
) -> Result<(), String> {
	push_multi(
		vec![
			quercus_timeline::workarea::WorkareaSetEnabledCommand::new(*wa, enabled).to_command(),
			quercus_timeline::workarea::WorkareaSetRangeCommand::new_with_old(
				*wa, range, old_range,
			)
			.to_command(),
		],
		"Set Workarea",
	)
}

/// Undoable removal of `node` from the project graph ("Remove Node"; the
/// module's remove command drops incident edges and restores the entry on
/// undo). The sequence node itself (the graph's output) cannot be
/// removed.
pub fn remove_node(p: &ProjectRef, node: NodeId) -> Result<(), String> {
	push(
		quercus_timeline::undocommon::create_remove_command(&node_ref(p, node)),
		"Remove Node",
	)
}

// ---------------------------------------------------------------------------
// Test serialization
// ---------------------------------------------------------------------------

/// A process-wide test lock for state shared by engine and app tests.
///
/// Tests that touch the global undo stack, quercus_core configuration or codec
/// decode sessions hold this guard to prevent cross-test interference.
#[cfg(test)]
pub fn test_lock() -> std::sync::MutexGuard<'static, ()> {
	// Share the undo-stack lock with the node tests: both modules mutate
	// the same process-global stack, so separate mutexes still race.
	crate::node::UNDO_SERIAL
		.lock()
		.unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Clipboard (Cut / Copy / Paste)
// ---------------------------------------------------------------------------

/// An owned multicam snapshot, including the selected angle and source edges.
#[derive(Clone)]
pub(crate) struct ClipboardMulticam {
	pub(crate) state: quercus_node::node::NodeCore,
	pub(crate) inputs: Vec<(NodeId, String, i32)>,
}

impl std::fmt::Debug for ClipboardMulticam {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("ClipboardMulticam").field("inputs", &self.inputs).finish_non_exhaustive()
	}
}

/// One clip captured in the clipboard (Cut/Copy). Everything needed to
/// re-place it on a timeline is here; effect snapshots stay in the session.
#[derive(Clone, Debug)]
pub struct ClipboardClip {
	pub(crate) state: quercus_node::block::BlockCore,
	pub(crate) time_base: (i64, i64),
	copied_time_base: (i64, i64),
	pub(crate) label: String,
	pub(crate) color: i32,
	pub(crate) original: NodeId,
	pub(crate) links: Vec<NodeId>,
	pub(crate) effects: Vec<crate::effect::CopiedEffect>,
	pub(crate) multicam: Option<ClipboardMulticam>,
	/// The footage, generator or original multicam node feeding the clip.
	pub footage: NodeId,
	/// Track type the clip was on.
	pub kind: TrackType,
	/// Per-type index of the track it was on (re-used on paste when the
	/// track still exists).
	pub track_index: usize,
	/// Media in-point in frame timestamps.
	pub media_in_ts: i64,
	/// Timeline in-point in frame timestamps.
	pub start_ts: i64,
	/// Duration in frame timestamps.
	pub length_ts: i64,
	/// Playback speed.
	pub speed: f64,
}

// The integer summary must not advertise a positive subframe span as empty.
// Placement still uses the exact range and checks the destination edges.
fn clipboard_length_ts(length: Rational, tb: (i64, i64)) -> i64 {
	rational_to_ts(length, tb).max(i64::from(length > Rational::new(0, 1)))
}

impl ClipboardClip {
	// Keep exact times unless a caller edited the frame fields after copying.
	pub(super) fn start(&self) -> Rational {
		if self.time_base == self.copied_time_base
			&& self.start_ts == rational_to_ts(self.state.in_(), self.time_base)
		{
			self.state.in_()
		} else {
			ts_to_rational(self.start_ts, self.time_base)
		}
	}

	pub(super) fn duration(&self) -> Rational {
		if self.time_base == self.copied_time_base
			&& self.length_ts == clipboard_length_ts(self.state.length(), self.time_base)
		{
			self.state.length()
		} else {
			ts_to_rational(self.length_ts, self.time_base)
		}
	}
}

/// Captures footage-, generator- and multicam-backed clips into owned,
/// time-ordered clipboard entries.
///
/// Nodes without a supported source, a readable clip range, an owning track or
/// a track list are skipped. Frame timestamps are derived from
/// each source sequence's timebase, falling back to 1/25 when that timebase is
/// unavailable. The returned entries are sorted by exact start time; no graph mutation
/// or undo entry is produced. Cut is implemented by callers as copy followed by
/// delete.
pub fn copy_clips(p: &ProjectRef, clips: &[NodeId]) -> Vec<ClipboardClip> {
	let g = lock(p);
	let mut out = Vec::new();
	for &clip in clips {
		let is_multicam = |id| {
			g.graph.get(id).is_some_and(|entry| {
				entry.behavior.as_any().is_some_and(|behavior| {
					behavior.is::<quercus_node::nodes::multicamnode::MultiCamNode>()
				})
			})
		};
		let Some(footage) = crate::effect::media_source(&g.graph, clip)
			.filter(|&id| {
				super::footage_behavior(&g.graph, id).is_some()
					|| is_multicam(id)
					|| g.graph.get(id).is_some_and(|entry| {
						entry
							.behavior
							.categories()
							.contains(&quercus_node::node::Category::Generator)
					})
			})
			.or_else(|| {
				if crate::effect::chain(&g.graph, clip).is_empty() {
					find_input_footage(&g.graph, clip)
				} else {
					None
				}
			})
		else {
			continue;
		};
		let multicam = is_multicam(footage).then(|| {
			let entry = g.graph.get(footage).unwrap();
			let mut state = entry.core.clone();
			state.links.clear();
			ClipboardMulticam {
				state,
				inputs: g.graph.input_connections(footage),
			}
		});
		let Some((in_r, out_r, media_in)) = clip_range(&g.graph, clip) else {
			continue;
		};
		let Some(track) = clip_track(&g.graph, clip) else {
			continue;
		};
		let Some(t) = track_behavior(&g.graph, track) else {
			continue;
		};
		let Some(list) = t.track_list.and_then(|l| track_list_behavior(&g.graph, l)) else {
			continue;
		};
		let time_base = list
			.sequence
			.and_then(|s| sequence_time_base(&g.graph, s))
			.unwrap_or((1, 25));
		let Some(source) = clip_behavior(&g.graph, clip) else {
			continue;
		};
		let mut state = source.core.clone();
		state.track = None;
		state.links.clear();
		let speed = state.speed;
		let node = &g.graph.get(clip).unwrap().core;
		out.push(ClipboardClip {
			state,
			time_base,
			copied_time_base: time_base,
			label: node.label.clone(),
			color: node.override_color,
			original: clip,
			links: g.graph.links_of(clip),
			effects: crate::effect::snapshot_chain(&g.graph, clip),
			multicam,
			footage,
			kind: list.kind,
			track_index: t.index.max(0) as usize,
			media_in_ts: rational_to_ts(media_in, time_base),
			start_ts: rational_to_ts(in_r, time_base),
			length_ts: clipboard_length_ts(out_r - in_r, time_base),
			speed,
		});
	}
	out.sort_by_key(|c| c.state.in_());
	out
}

/// Pastes clipboard entries at `playhead_ts` as one undoable "Paste" entry.
///
/// `items[0]` anchors the paste: its start becomes the playhead and subsequent
/// entries retain their offsets from that first entry. Each clip reuses its
/// recorded per-kind track index, clamped to the last available track of that
/// kind. Links between copied clips are reconstructed on the new nodes.
/// Returned node IDs follow `items` order.
pub fn paste_clips(
	p: &ProjectRef,
	seq: NodeId,
	items: &[ClipboardClip],
	playhead_ts: i64,
) -> Result<Vec<NodeId>, String> {
	let (commands, new_ids) = paste_clips_commands(p, seq, items, playhead_ts)?;
	push_multi(commands, "Paste")?;
	Ok(new_ids)
}

// ---------------------------------------------------------------------------
// Block property edits (启用/禁用、速度、重命名)
// ---------------------------------------------------------------------------

/// Enables or disables every supplied block as one undoable batch.
///
/// Skip missing nodes, non-blocks and unchanged blocks. An explicit disable
/// overrides an automatic AFV mute even when the block is already silent.
/// Undo restores both flags.
pub fn set_blocks_enabled(p: &ProjectRef, blocks: &[NodeId], enabled: bool) -> Result<(), String> {
	let mut children = Vec::new();
	for &b in blocks {
		if block_core_of(&lock(p).graph, b)
			.is_some_and(|core| core.enabled != enabled || core.afv_muted)
		{
			children.push(
				quercus_timeline::undogeneral::BlockEnableDisableCommand::new(
					node_ref(p, b),
					enabled,
				)
				.to_command(),
			);
		}
	}
	push_multi(
		children,
		if enabled {
			"Enable Clips"
		} else {
			"Disable Clips"
		},
	)
}

/// Sets `BlockCore::speed` on the supplied clips without changing their
/// timeline ranges or media-in points.
///
/// Speed must be finite and non-zero; negative values are accepted. Nodes that
/// are not blocks, and clips already within `1e-12` of the requested speed,
/// are skipped. All remaining changes form one "Speed/Duration" undo entry,
/// with each block's previous speed restored independently on undo.
pub fn set_clips_speed(p: &ProjectRef, clips: &[NodeId], speed: f64) -> Result<(), String> {
	if !(speed.is_finite() && speed.abs() > 1e-9) {
		return Err("speed must be a non-zero finite number".to_string());
	}
	let mut children = Vec::new();
	for &c in clips {
		let old = {
			let g = lock(p);
			match block_core_of(&g.graph, c) {
				Some(core) if (core.speed - speed).abs() > 1e-12 => core.speed,
				_ => continue,
			}
		};
		let (r1, r2) = (node_ref(p, c), node_ref(p, c));
		children.push(quercus_undo::undocommand::UndoCommand::from_closures(
			move || {
				let mut g = lock(&r1.project);
				with_block_core_mut(&mut g.graph, r1.id, |core| core.speed = speed);
			},
			move || {
				let mut g = lock(&r2.project);
				with_block_core_mut(&mut g.graph, r2.id, |core| core.speed = old);
			},
		));
	}
	push_multi(children, "Speed/Duration")
}

/// Sets the node label of every supplied block as one undoable "Rename" entry.
///
/// Whitespace-only names are rejected; otherwise `name` is stored exactly as
/// supplied, including surrounding whitespace. Missing nodes and nodes already
/// carrying the label are skipped. Each changed node restores its own previous
/// label on undo.
pub fn rename_blocks(p: &ProjectRef, blocks: &[NodeId], name: &str) -> Result<(), String> {
	if name.trim().is_empty() {
		return Err("empty name".to_string());
	}
	let mut children = Vec::new();
	for &b in blocks {
		let Some(old) = ({
			let g = lock(p);
			g.graph.get(b).map(|e| e.core.label.clone())
		}) else {
			continue;
		};
		if old == name {
			continue;
		}
		let (p1, p2) = (p.clone(), p.clone());
		let (new_name, old_name) = (name.to_string(), old);
		children.push(quercus_undo::undocommand::UndoCommand::from_closures(
			move || {
				if let Some(e) = lock(&p1).graph.get_mut(b) {
					e.core.label = new_name.clone();
				}
			},
			move || {
				if let Some(e) = lock(&p2).graph.get_mut(b) {
					e.core.label = old_name.clone();
				}
			},
		));
	}
	push_multi(children, "Rename")
}
