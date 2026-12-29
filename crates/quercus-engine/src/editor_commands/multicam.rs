//! Multicam graph queries and undoable session operations.
//!
//! Graph construction details and enable/disable/split behavior remain in
//! quercus-timeline. This module resolves session nodes, groups related video/AFV
//! audio edits into one history entry, and exposes only semantic operations to
//! the dispatcher.

use super::prelude::*;
use super::{
	media::{push_command, push_multi_command},
	project::{
		clip_behavior, lock, node_ref, sequence_behavior, track_behavior, track_list_behavior,
	},
	sequence::{clip_track, find_input_footage, track_ids, track_list_of},
};
use quercus_node::block::{
	AUDIO_EFFECT_PAN_TYPE_ID, AUDIO_EFFECT_VOLUME_TYPE_ID, AUDIO_PAN_INPUT, AUDIO_VOLUME_INPUT,
	ClipAudioEffect, clip_input,
};
use quercus_node::nodes::multicamnode::{CURRENT_INPUT, SEQUENCE_INPUT, SEQUENCE_TYPE_INPUT};
use quercus_node::value::NodeValue;
use quercus_undo::undocommand::{Command, UndoCommand};

/// Resolved multicam state for UI and independent SDK consumers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MulticamState {
	pub sequence: NodeId,
	pub multicam: NodeId,
	pub clip: NodeId,
	pub source_count: i32,
	pub current_source: i32,
}

/// Finds the first sequence feeding a clip's texture chain.
///
/// `clip` is the clip block; the search starts at the source of its
/// `TEXTURE_INPUT` and walks upstream depth-first (see `walk`), so a
/// footage/multicam chain is traversed to the sequence at its root. `None`
/// when the texture input is unconnected or no sequence is reachable.
pub fn clip_connected_sequence(graph: &Graph, clip: NodeId) -> Option<NodeId> {
	/// Depth-first search upstream from `node` for a sequence node.
	///
	/// `visited` guards against cycles in the (multi-input) graph; it is
	/// appended to, so the caller can share one visited set across the walk.
	/// Returns the first directly connected sequence found, or `None`.
	fn walk(graph: &Graph, node: NodeId, visited: &mut Vec<NodeId>) -> Option<NodeId> {
		if visited.contains(&node) {
			return None;
		}
		visited.push(node);
		for (from, _, _) in graph.input_connections(node) {
			if sequence_behavior(graph, from).is_some() {
				return Some(from);
			}
			if let Some(found) = walk(graph, from, visited) {
				return Some(found);
			}
		}
		None
	}
	let source = graph.connected_output(clip, clip_input::TEXTURE_INPUT, -1)?;
	if sequence_behavior(graph, source).is_some() {
		return Some(source);
	}
	walk(graph, source, &mut Vec::new())
}

/// Whether a clip's texture input is directly fed by a multicam node.
pub fn clip_is_multicam(graph: &Graph, clip: NodeId) -> bool {
	graph
		.connected_output(clip, clip_input::TEXTURE_INPUT, -1)
		.and_then(|source| graph.get(source))
		.is_some_and(|entry| entry.behavior.type_id() == "org.olivevideoeditor.Olive.multicam")
}

/// The track type (video or audio) a multicam node selects its angles from.
///
/// Reads the node's `SEQUENCE_TYPE` standard value; an unknown node or an
/// unrecognized value falls back to [`TrackType::Video`].
fn sequence_type(graph: &Graph, multicam: NodeId) -> TrackType {
	graph
		.get(multicam)
		.map(|entry| {
			let value = entry
				.core
				.standard_value(SEQUENCE_TYPE_INPUT, -1)
				.to_double() as i32;
			TrackType::from_c(value).unwrap_or(TrackType::Video)
		})
		.unwrap_or(TrackType::Video)
}

/// The currently selected angle index of a multicam node.
///
/// Reads the node's `CURRENT_INPUT` standard value. Returns `-1` when the node
/// is unknown or the value is unset, which callers treat as "no angle
/// selected".
fn current_source(graph: &Graph, multicam: NodeId) -> i32 {
	graph
		.get(multicam)
		.map(|entry| entry.core.standard_value(CURRENT_INPUT, -1).to_double() as i32)
		.unwrap_or(-1)
}

/// Number of angles (tracks of the multicam node's type) in the connected
/// source sequence.
///
/// Returns `0` when `multicam` has no connected sequence, the sequence's track
/// list cannot be resolved, or it holds no tracks of that type.
fn source_count(graph: &Graph, multicam: NodeId) -> i32 {
	let Some(sequence) = graph.connected_output(multicam, SEQUENCE_INPUT, -1) else {
		return 0;
	};
	track_list_of(graph, sequence, sequence_type(graph, multicam))
		.and_then(|list| track_list_behavior(graph, list))
		.map(|list| list.tracks.len() as i32)
		.unwrap_or(0)
}

/// Returns the source sequence connected to a multicam node.
///
/// `multicam` is the multicam node; the result comes from its `SEQUENCE_INPUT`
/// connection and is `None` when that input is unconnected or `multicam` is
/// unknown to `graph`.
pub fn multicam_sequence(graph: &Graph, multicam: NodeId) -> Option<NodeId> {
	graph.connected_output(multicam, SEQUENCE_INPUT, -1)
}

/// Returns the angle's track inside the connected source sequence.
///
/// `multicam` is the multicam node and `source` the zero-based angle index;
/// the track type (video or audio) follows the multicam node's
/// `SEQUENCE_TYPE` input. `None` when `source` is negative, the node has no
/// connected source sequence, or the index is past the last track.
pub fn multicam_source_track(
	project: &ProjectRef,
	multicam: NodeId,
	source: i32,
) -> Option<NodeId> {
	if source < 0 {
		return None;
	}
	let guard = lock(project);
	let sequence = multicam_sequence(&guard.graph, multicam)?;
	track_ids(
		&guard.graph,
		sequence,
		sequence_type(&guard.graph, multicam),
	)
	.get(source as usize)
	.copied()
}

/// Resolves a clip's multicam node, source sequence and angle selection.
///
/// `clip` is the clip block to resolve. The returned [`MulticamState`] carries
/// the source sequence the multicam node is connected to plus the angle count
/// and current angle index (see `source_count`/`current_source`). `None` when
/// `clip` is not a multicam clip or its multicam node has no connected source
/// sequence.
pub fn multicam_state(project: &ProjectRef, clip: NodeId) -> Option<MulticamState> {
	let multicam = quercus_timeline::multicam::clip_find_multicam(&node_ref(project, clip))?;
	let guard = lock(project);
	let sequence = guard
		.graph
		.connected_output(multicam.id, SEQUENCE_INPUT, -1)?;
	Some(MulticamState {
		sequence,
		multicam: multicam.id,
		clip,
		source_count: source_count(&guard.graph, multicam.id),
		current_source: current_source(&guard.graph, multicam.id),
	})
}

/// Finds the multicam clip covering `time` on a sequence's video tracks.
///
/// `sequence` is the sequence to scan and `time` is compared against each
/// block's `[in, out)` range, so a block ending exactly at `time` does not
/// match. Blocks that do not resolve to a multicam node are skipped; the first
/// covering multicam block is returned.
pub fn multicam_clip_at(project: &ProjectRef, sequence: NodeId, time: Rational) -> Option<NodeId> {
	let candidates: Vec<NodeId> = {
		let guard = lock(project);
		track_ids(&guard.graph, sequence, TrackType::Video)
			.into_iter()
			.flat_map(|track| {
				track_behavior(&guard.graph, track)
					.map(|behavior| behavior.blocks.clone())
					.unwrap_or_default()
			})
			.filter(|&block| {
				clip_behavior(&guard.graph, block)
					.is_some_and(|clip| time >= clip.core.in_() && time < clip.core.out())
			})
			.collect()
	};
	candidates.into_iter().find(|&clip| {
		quercus_timeline::multicam::clip_find_multicam(&node_ref(project, clip)).is_some()
	})
}

/// Enables or disables multicam on every valid selected clip as one undo
/// entry.
///
/// `clips` is the current selection (ids that are not clips are ignored) and
/// `enabled` picks the direction. Enabling wraps each eligible clip — one
/// whose texture chain reaches a sequence and that is not already a multicam —
/// grouping the per-sequence commands into a single multi-command history
/// entry, so clips from the same source sequence share one multicam node.
/// Disabling unwraps every selected clip, again as one entry. Nothing is pushed
/// when no clip is eligible.
///
/// # Errors
///
/// Returns a message when the command cannot be pushed; a no-op call returns
/// `Ok(())`.
pub fn set_multicam_enabled(
	project: &ProjectRef,
	clips: &[NodeId],
	enabled: bool,
) -> Result<(), String> {
	let mut all_clips = Vec::new();
	let mut eligible = Vec::new();
	{
		let guard = lock(project);
		for &clip in clips {
			if clip_behavior(&guard.graph, clip).is_none() {
				continue;
			}
			all_clips.push(clip);
			if let Some(sequence) = clip_connected_sequence(&guard.graph, clip) {
				eligible.push((clip, sequence));
			}
		}
	}
	if enabled {
		// A clip that already has a multicam keeps its existing node; wrapping
		// it again would nest multicams and duplicate the undo entry. Drop
		// those clips up front (the timeline command guards this too).
		eligible.retain(|(clip, _)| {
			quercus_timeline::multicam::clip_find_multicam(&node_ref(project, *clip)).is_none()
		});
		if eligible.is_empty() {
			return Ok(());
		}
		let mut groups: Vec<(NodeId, Vec<NodeRef>)> = Vec::new();
		for (clip, sequence) in eligible.iter().copied() {
			let index = groups
				.iter()
				.position(|(candidate, _)| *candidate == sequence)
				.unwrap_or_else(|| {
					groups.push((sequence, Vec::new()));
					groups.len() - 1
				});
			groups[index].1.push(node_ref(project, clip));
		}
		let children = groups
			.into_iter()
			.map(|(sequence, clips)| {
				quercus_timeline::multicam::multicam_enable(clips, node_ref(project, sequence))
			})
			.collect();
		push_multi_command(
			children,
			&quercus_timeline::multicam::enable_label(eligible.len()),
		)
	} else {
		if all_clips.is_empty() {
			return Ok(());
		}
		let clip_refs = all_clips
			.iter()
			.map(|&clip| node_ref(project, clip))
			.collect();
		push_command(
			quercus_timeline::multicam::multicam_disable(clip_refs),
			&quercus_timeline::multicam::disable_label(all_clips.len()),
		)
	}
}

/// Move only the footage edge of a private linear AFV chain, disabling the
/// linked audio while the selected angle has none. Do not bypass effects or
/// modify other consumers of a shared or mixed input.
pub(super) fn afv_audio_switch(
	project: &ProjectRef,
	clip: NodeId,
	source: i32,
) -> Option<UndoCommand> {
	let sequence = multicam_state(project, clip)?.sequence;
	let guard = lock(project);
	let graph = &guard.graph;
	let mut to = graph.links_of(clip).into_iter().find(|&linked| {
		clip_track(graph, linked)
			.and_then(|track| track_behavior(graph, track))
			.is_some_and(|track| track.kind == TrackType::Audio)
	})?;
	let audio_block = to;
	let mut input = clip_input::TEXTURE_INPUT.to_string();
	let mut from = graph.connected_output(to, &input, -1)?;
	let old_footage = find_input_footage(graph, to)?;
	let mut seen = std::collections::HashSet::new();
	while from != old_footage {
		if !seen.insert(from) || graph.output_connections(from).len() != 1 {
			return None;
		}
		let connections = graph.input_connections(from);
		let [(upstream, name, -1)] = connections.as_slice() else {
			return None;
		};
		to = from;
		input = name.clone();
		from = *upstream;
	}
	let video = clip_behavior(graph, clip)?;
	let audio = clip_behavior(graph, audio_block)?;
	let angle_audio = |index: i32| {
		let list = track_list_of(graph, sequence, TrackType::Audio)?;
		let tracks = &track_list_behavior(graph, list)?.tracks;
		let track = *usize::try_from(index).ok().and_then(|i| tracks.get(i))?;
		let angle = *track_behavior(graph, track)?.blocks.first()?;
		Some((
			find_input_footage(graph, angle)?,
			clip_behavior(graph, angle)?,
		))
	};
	let target = angle_audio(source);
	let old_in = audio.core.media_in;
	let old_state = (audio.core.enabled, audio.core.afv_muted);
	// Only AFV may restore a companion that it muted itself.
	let follows = audio.core.enabled || audio.core.afv_muted;
	let enabled = target.is_some() && video.core.enabled && follows;
	let afv_muted = target.is_none() && follows;
	let mut command = UndoCommand::multi();
	if let Some((target_footage, recording)) = target {
		// Map the linked audio start through the host into the recording.
		let media_in = recording
			.core
			.media_time(video.core.media_time(audio.core.in_()));
		if old_footage != target_footage {
			command.multi_add_child(super::tracks::rewire(
				project,
				to,
				&input,
				Some(old_footage),
				Some(target_footage),
			));
		}
		if old_in != media_in {
			let redo = node_ref(project, audio_block);
			let undo = redo.clone();
			command.multi_add_child(UndoCommand::from_closures(
				move || clip_set_media_in(&redo, media_in),
				move || clip_set_media_in(&undo, old_in),
			));
		}
	}
	if old_state != (enabled, afv_muted) {
		let redo = node_ref(project, audio_block);
		let undo = redo.clone();
		command.multi_add_child(UndoCommand::from_closures(
			move || quercus_timeline::util::block_set_enabled_state(&redo, (enabled, afv_muted)),
			move || quercus_timeline::util::block_set_enabled_state(&undo, old_state),
		));
	}
	Some(command)
}

/// A split creates the right-hand linked audio block only when the video
/// command runs. Resolve it afterwards, and undo its rewire before joining
/// the halves. Never fall back to changing the left-hand audio.
struct FollowAngle {
	project: ProjectRef,
	clip: NodeId,
	source: i32,
	cut: Option<Rational>,
	command: Option<UndoCommand>,
}

impl FollowAngle {
	fn target(&self) -> Option<NodeId> {
		let Some(time) = self.cut else {
			return Some(self.clip);
		};
		let guard = lock(&self.project);
		let graph = &guard.graph;
		let track = track_behavior(graph, clip_track(graph, self.clip)?)?;
		let pair = track.blocks.windows(2).find(|pair| pair[0] == self.clip)?;
		let next = pair[1];
		(clip_behavior(graph, next)?.core.in_() == time).then_some(next)
	}
}

impl Command for FollowAngle {
	fn redo(&mut self) {
		self.command = self
			.target()
			.and_then(|clip| afv_audio_switch(&self.project, clip, self.source));
		if let Some(command) = &mut self.command {
			command.redo_now();
		}
	}

	fn undo(&mut self) {
		if let Some(command) = &mut self.command {
			command.undo_now();
		}
	}
}

/// Switches video and linked AFV audio in one undo group, optionally splitting
/// at `playhead` through quercus-timeline's identity-preserving split command.
pub fn switch_multicam(
	project: &ProjectRef,
	clip: NodeId,
	source: i32,
	split_clip: bool,
	playhead: Rational,
) -> Result<(), String> {
	let Some(state) = multicam_state(project, clip) else {
		return Ok(());
	};
	if source < 0 || source >= state.source_count || source == state.current_source {
		return Ok(());
	}
	let is_cut = split_clip
		&& clip_behavior(&lock(project).graph, clip)
			.is_some_and(|c| c.core.in_() < playhead && playhead < c.core.out());
	let commands = vec![
		quercus_timeline::multicam::multicam_switch(
			node_ref(project, clip),
			source,
			split_clip,
			playhead,
		),
		UndoCommand::new(FollowAngle {
			project: project.clone(),
			clip,
			source,
			cut: is_cut.then_some(playhead),
			command: None,
		}),
	];
	push_multi_command(commands, quercus_timeline::multicam::SWITCH_LABEL)
}

/// Rebind a newly linked companion, preserving any signed source offset.
pub fn align_multicam_audio(project: &ProjectRef, clip: NodeId) -> Result<(), String> {
	let state = multicam_state(project, clip).ok_or("not a camera clip")?;
	let command = afv_audio_switch(project, clip, state.current_source)
		.ok_or("camera has no linked audio or matching source")?;
	push_command(command, "Align Camera Audio")
}

/// Sets a clip's audio gain as one undoable command.
///
/// `clip` must be a clip block; `gain` is a linear multiplier (1.0 = unity,
/// 0.0 = silence) that has to be finite and within `0.0..=4.0`. The undo row
/// restores the previous gain; assigning the value the clip already has is a
/// no-op and pushes nothing.
///
/// # Errors
///
/// Returns a message when `gain` is non-finite or out of range, when the node
/// is not a clip, or when the command cannot be pushed.
pub fn set_clip_gain(project: &ProjectRef, clip: NodeId, gain: f64) -> Result<(), String> {
	set_clip_gain_with_label(project, clip, gain, "Set Clip Gain", None).map(|_| ())
}

/// Set a clip's audio gain (`0.0..=4.0`) under a custom undo label.
///
/// Returns `Ok(true)` when a change was applied and pushed to the undo stack,
/// or `Ok(false)` when the clip already had that gain (no-op).
pub(crate) fn set_clip_gain_with_label(
	project: &ProjectRef,
	clip: NodeId,
	gain: f64,
	label: &'static str,
	measured_gain: Option<f64>,
) -> Result<bool, String> {
	if !gain.is_finite() || !(0.0..=4.0).contains(&gain) {
		return Err("audio gain must be finite and within 0..=4".into());
	}
	let mut applied = false;
	super::media::prepare_edit(label, || {
		let old = {
			let guard = lock(project);
			guard
				.graph
				.get(clip)
				.and_then(|entry| entry.behavior.as_any())
				.and_then(|behavior| {
					behavior.downcast_ref::<quercus_node::block::ClipBlockBehavior>()
				})
				.map(|clip| {
					if measured_gain.is_some_and(|old| {
						old != f64::from(clip.core.audio_gain as f32)
							|| !clip.core.audio_gain_keyframes.is_empty()
					}) {
						Err("clip gain changed during loudness measurement".to_string())
					} else {
						Ok(clip.core.audio_gain)
					}
				})
				.ok_or_else(|| "the node is not a clip".to_string())??
		};
		if (old - gain).abs() < f64::EPSILON {
			return Ok(None);
		}
		let redo_project = project.clone();
		let undo_project = project.clone();
		applied = true;
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			move || {
				let mut guard = lock(&redo_project);
				if let Some(clip) = guard
					.graph
					.get_mut(clip)
					.and_then(|entry| entry.behavior.as_any_mut())
					.and_then(|behavior| {
						behavior.downcast_mut::<quercus_node::block::ClipBlockBehavior>()
					}) {
					clip.core.audio_gain = gain;
					guard.modified = true;
				}
			},
			move || {
				let mut guard = lock(&undo_project);
				if let Some(clip) = guard
					.graph
					.get_mut(clip)
					.and_then(|entry| entry.behavior.as_any_mut())
					.and_then(|behavior| {
						behavior.downcast_mut::<quercus_node::block::ClipBlockBehavior>()
					}) {
					clip.core.audio_gain = old;
					guard.modified = true;
				}
			},
		)))
	})?;
	Ok(applied)
}

/// Replace one clip's whole [`BlockCore`] (undo/redo hook for the
/// audio-parameter commands below).
fn set_clip_core(project: &ProjectRef, clip: NodeId, core: &BlockCore) {
	if let Some(clip) = lock(project)
		.graph
		.get_mut(clip)
		.and_then(|entry| entry.behavior.as_any_mut())
		.and_then(|behavior| behavior.downcast_mut::<ClipBlockBehavior>())
	{
		clip.core = core.clone();
	}
}

/// Apply `update` to a cloned clip core and push one undo row. The
/// closure returns whether anything changed; a no-op push is skipped.
///
/// The whole core is captured in both directions, matching the gain
/// command's semantics: undo restores every field, not just the ones the
/// command touched.
fn update_clip_core(
	project: &ProjectRef,
	clip: NodeId,
	label: &'static str,
	update: impl FnOnce(&mut BlockCore) -> Result<bool, String>,
) -> Result<(), String> {
	super::media::prepare_edit(label, || {
		let (old, new) = {
			let guard = lock(project);
			let old = guard
				.graph
				.get(clip)
				.and_then(|entry| entry.behavior.as_any())
				.and_then(|behavior| behavior.downcast_ref::<ClipBlockBehavior>())
				.map(|clip| clip.core.clone())
				.ok_or_else(|| "the node is not a clip".to_string())?;
			let mut new = old.clone();
			if !update(&mut new)? {
				return Ok(None);
			}
			(old, new)
		};
		let redo_project = project.clone();
		let undo_project = project.clone();
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			move || set_clip_core(&redo_project, clip, &new),
			move || set_clip_core(&undo_project, clip, &old),
		)))
	})
}

/// Validate a fade duration: finite and non-negative. A fade longer than
/// the clip is allowed; the mixer clamps the ramp at the clip's bounds.
fn validate_fade(which: &str, fade: Rational) -> Result<(), String> {
	let seconds = fade.to_f64();
	if !seconds.is_finite() || seconds < 0.0 {
		return Err(format!("audio {which} fade must be finite and >= 0"));
	}
	Ok(())
}

/// Set a clip's constant-power stereo pan (-1 = hard left, 1 = hard right)
/// as one undoable command.
pub fn set_clip_pan(project: &ProjectRef, clip: NodeId, pan: f64) -> Result<(), String> {
	if !pan.is_finite() || !(-1.0..=1.0).contains(&pan) {
		return Err("audio pan must be finite and within -1..=1".into());
	}
	update_clip_core(project, clip, "Set Clip Pan", |core| {
		if core.audio_pan == pan {
			return Ok(false);
		}
		core.audio_pan = pan;
		Ok(true)
	})
}

/// Set a clip's linear fade-in/fade-out durations as one undoable
/// command. Both are anchored at the clip's timeline in/out points.
pub fn set_clip_fade(
	project: &ProjectRef,
	clip: NodeId,
	fade_in: Rational,
	fade_out: Rational,
) -> Result<(), String> {
	validate_fade("in", fade_in)?;
	validate_fade("out", fade_out)?;
	update_clip_core(project, clip, "Set Clip Fade", |core| {
		if core.audio_fade_in == fade_in && core.audio_fade_out == fade_out {
			return Ok(false);
		}
		core.audio_fade_in = fade_in;
		core.audio_fade_out = fade_out;
		Ok(true)
	})
}

/// Attach an audio effect to a clip at `index` (clamped to the chain
/// length) as one undoable command.
///
/// Phase 1 evaluates the built-in `Volume` and `Pan` kernels; any other
/// type id is carried in the chain and bypassed with a one-shot render
/// warning, so attaching a not-yet-supported effect is non-destructive.
pub fn add_clip_audio_effect(
	project: &ProjectRef,
	clip: NodeId,
	type_id: &str,
	index: usize,
) -> Result<(), String> {
	let type_id = type_id.trim();
	if type_id.is_empty() {
		return Err("audio effect type id must not be empty".into());
	}
	let effect = ClipAudioEffect::new(type_id);
	update_clip_core(project, clip, "Add Clip Audio Effect", |core| {
		let index = index.min(core.audio_effects.len());
		core.audio_effects.insert(index, effect);
		Ok(true)
	})
}

/// Move a complete audio effect, preserving automation and sidechain routing.
pub fn move_clip_audio_effect(
	project: &ProjectRef,
	clip: NodeId,
	from: usize,
	to: usize,
) -> Result<(), String> {
	update_clip_core(project, clip, "Move Clip Audio Effect", |core| {
		let effects = &mut core.audio_effects;
		if from >= effects.len() || to >= effects.len() {
			return Err("audio effect index out of range".into());
		}
		if from == to {
			return Ok(false);
		}
		let entry = effects.remove(from);
		effects.insert(to, entry);
		Ok(true)
	})
}

/// Remove one entry of a clip's audio effect chain as one undoable
/// command.
pub fn remove_clip_audio_effect(
	project: &ProjectRef,
	clip: NodeId,
	index: usize,
) -> Result<(), String> {
	update_clip_core(project, clip, "Remove Clip Audio Effect", |core| {
		if index >= core.audio_effects.len() {
			return Err("audio effect index out of range".into());
		}
		core.audio_effects.remove(index);
		Ok(true)
	})
}

/// Enable/disable one entry of a clip's audio effect chain (disabled
/// effects are bypassed by the mixer).
pub fn set_clip_audio_effect_enabled(
	project: &ProjectRef,
	clip: NodeId,
	index: usize,
	enabled: bool,
) -> Result<(), String> {
	update_clip_core(project, clip, "Set Clip Audio Effect Enabled", |core| {
		let effect = core
			.audio_effects
			.get_mut(index)
			.ok_or_else(|| "audio effect index out of range".to_string())?;
		if effect.enabled == enabled {
			return Ok(false);
		}
		effect.enabled = enabled;
		Ok(true)
	})
}

/// Set one static float parameter of a clip's audio effect.
///
/// Use `upsert_clip_audio_keyframe` to animate Volume (`volume_in`) or
/// Pan (`panning_in`). Setting a static value leaves existing keys intact.
pub fn set_clip_audio_effect_param(
	project: &ProjectRef,
	clip: NodeId,
	index: usize,
	input_id: &str,
	value: f64,
) -> Result<(), String> {
	let input_id = input_id.trim();
	if input_id.is_empty() {
		return Err("audio effect input id must not be empty".into());
	}
	if !value.is_finite() {
		return Err("audio effect parameter must be finite".into());
	}
	let input_id = input_id.to_string();
	update_clip_core(project, clip, "Set Clip Audio Effect Param", |core| {
		let effect = core
			.audio_effects
			.get_mut(index)
			.ok_or_else(|| "audio effect index out of range".to_string())?;
		if effect.param(&input_id) == Some(&NodeValue::Float(value)) {
			return Ok(false);
		}
		effect.set_param(&input_id, NodeValue::Float(value));
		Ok(true)
	})
}

/// Read the explicit sidechain source track of one clip audio effect entry.
///
/// Returns `Ok(None)` when the entry uses the legacy sequence-accumulator
/// fallback, or `Ok(Some(track_id))` when an explicit sidechain track is set.
///
/// # Errors
///
/// Returns `Err` when `clip` is not a clip block or `index` is out of range.
pub fn clip_audio_effect_sidechain_track(
	project: &ProjectRef,
	clip: NodeId,
	index: usize,
) -> Result<Option<NodeId>, String> {
	let guard = lock(project);
	let clip_behavior = guard
		.graph
		.get(clip)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<ClipBlockBehavior>())
		.ok_or_else(|| "the node is not a clip".to_string())?;
	let effect = clip_behavior
		.core
		.audio_effects
		.get(index)
		.ok_or_else(|| "audio effect index out of range".to_string())?;
	Ok(effect.sidechain_track)
}

/// Set or clear the explicit sidechain source track of one clip audio effect
/// entry as one undoable command.
///
/// Passing `None` clears the routing back to the legacy sequence-accumulator
/// fallback. Passing `Some(target)` requires the effect to be `Ducking`,
/// `clip` to belong to a track in a sequence, and `target` to be a different
/// `TrackType::Audio` track in the same sequence. Writing the already stored
/// value is a no-op and pushes no undo row.
pub fn set_clip_audio_effect_sidechain_track(
	project: &ProjectRef,
	clip: NodeId,
	index: usize,
	sidechain_track: Option<NodeId>,
) -> Result<(), String> {
	super::media::prepare_edit("Set Clip Audio Effect Sidechain", || {
		let (old, new) = {
			let guard = lock(project);
			let clip_core = guard
				.graph
				.get(clip)
				.and_then(|entry| entry.behavior.as_any())
				.and_then(|behavior| behavior.downcast_ref::<ClipBlockBehavior>())
				.map(|clip| &clip.core)
				.ok_or_else(|| "the node is not a clip".to_string())?;
			let effect = clip_core
				.audio_effects
				.get(index)
				.ok_or_else(|| "audio effect index out of range".to_string())?;
			if let Some(target) = sidechain_track {
				if effect.type_id != quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID {
					return Err(
						"explicit sidechain routing is only supported on Ducking effects".into(),
					);
				}
				let (own_track, own_seq) =
					super::track_audio::owning_track_and_sequence_of_clip(&guard.graph, clip)
						.ok_or_else(|| "clip is not attached to a sequence track".to_string())?;
				super::track_audio::validate_sidechain_target(
					&guard.graph,
					own_track,
					own_seq,
					target,
				)?;
			}
			if effect.sidechain_track == sidechain_track {
				return Ok(None);
			}
			let old = clip_core.clone();
			let mut new = old.clone();
			new.audio_effects[index].sidechain_track = sidechain_track;
			(old, new)
		};
		let redo_project = project.clone();
		let undo_project = project.clone();
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			move || set_clip_core(&redo_project, clip, &new),
			move || set_clip_core(&undo_project, clip, &old),
		)))
	})
}

/// The Volume effect type id (re-exported for the dispatcher's validation
/// and for SDK-side convenience constants).
pub const VOLUME_AUDIO_EFFECT: &str = AUDIO_EFFECT_VOLUME_TYPE_ID;

/// The Pan effect type id.
pub const PAN_AUDIO_EFFECT: &str = AUDIO_EFFECT_PAN_TYPE_ID;

/// The Volume effect's parameter input id.
pub const VOLUME_AUDIO_EFFECT_INPUT: &str = AUDIO_VOLUME_INPUT;

/// The Pan effect's parameter input id.
pub const PAN_AUDIO_EFFECT_INPUT: &str = AUDIO_PAN_INPUT;
