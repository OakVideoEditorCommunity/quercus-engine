// Quercus Video Editor - Non-Linear Video Editor
// Copyright (C) 2026 Quercus Team
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! Single-layer sequence audio submix / group bus queries and undoable
//! commands.
//!
//! Submix buses live directly on [`SequenceBehavior::audio_submixes`] and each
//! audio track's assignment lives on [`TrackBehavior::audio_submix`], so both
//! persist in `.ove` project XML and survive deep copies and undo/redo cleanly.

use super::prelude::*;
use super::project::{lock, sequence_behavior, track_behavior, track_list_behavior};
use super::track_audio::{owning_sequence_of_track, validate_xml_id};
use quercus_node::block::{AUDIO_EFFECT_DUCKING_TYPE_ID, ClipAudioEffect};
use quercus_node::sequence::AudioSubmixBus;
use quercus_node::value::NodeValue;
use quercus_undo::error::Error;

/// Maximum UTF-8 byte length of a submix bus name (fits a 128-byte C buffer
/// with trailing NUL).
const MAX_SUBMIX_NAME_BYTES: usize = 127;

/// Validate a submix bus name at the public API boundary.
fn validate_submix_name(raw: &str) -> Result<&str, String> {
	let name = validate_xml_id(raw, "audio submix name")?;
	if name.len() > MAX_SUBMIX_NAME_BYTES {
		return Err("audio submix name must be shorter than 128 bytes".into());
	}
	Ok(name)
}

/// Validate a submix bus gain value (`0.0..=4.0`, finite).
fn validate_submix_gain(gain: f64) -> Result<f64, String> {
	if !gain.is_finite() || !(0.0..=4.0).contains(&gain) {
		return Err("audio submix gain must be finite and within 0.0..=4.0".into());
	}
	Ok(gain)
}

/// Validate a submix bus stereo balance pan value (`-1.0..=1.0`, finite).
fn validate_submix_pan(pan: f64) -> Result<f64, String> {
	if !pan.is_finite() || !(-1.0..=1.0).contains(&pan) {
		return Err("audio submix pan must be finite and within -1.0..=1.0".into());
	}
	Ok(pan)
}

/// Validate that `target` is a live audio track belonging to `own_sequence`.
fn validate_submix_sidechain_target(
	graph: &Graph,
	own_sequence: NodeId,
	target: NodeId,
) -> Result<(), String> {
	let target_behavior = track_behavior(graph, target)
		.ok_or_else(|| "sidechain target is not a track".to_string())?;
	if target_behavior.kind != TrackType::Audio {
		return Err("sidechain target must be an audio track".into());
	}
	let target_sequence = owning_sequence_of_track(graph, target)
		.ok_or_else(|| "sidechain target track is not in a sequence".to_string())?;
	if target_sequence != own_sequence {
		return Err("sidechain target track must belong to the same sequence".into());
	}
	Ok(())
}

/// Replace `SequenceBehavior::audio_submixes` (and optionally advance
/// `next_audio_submix_id`) and mark the project modified.
fn set_sequence_submixes(
	project: &ProjectRef,
	sequence: NodeId,
	submixes: &[AudioSubmixBus],
	min_next_id: Option<u32>,
) {
	let mut guard = lock(project);
	if let Some(seq) = guard
		.graph
		.get_mut(sequence)
		.and_then(|entry| entry.behavior.as_any_mut())
		.and_then(|behavior| behavior.downcast_mut::<SequenceBehavior>())
	{
		seq.audio_submixes = submixes.to_vec();
		if let Some(next_id) = min_next_id {
			seq.next_audio_submix_id = seq.next_audio_submix_id.max(next_id);
		}
		guard.modified = true;
	}
}

/// Replace `SequenceBehavior::audio_submixes` and update `TrackBehavior::audio_submix`
/// on the listed tracks atomically under one project lock.
fn set_sequence_submixes_and_track_assignments(
	project: &ProjectRef,
	sequence: NodeId,
	submixes: &[AudioSubmixBus],
	tracks: &[NodeId],
	assignment: Option<u32>,
) {
	let mut guard = lock(project);
	if let Some(seq) = guard
		.graph
		.get_mut(sequence)
		.and_then(|entry| entry.behavior.as_any_mut())
		.and_then(|behavior| behavior.downcast_mut::<SequenceBehavior>())
	{
		seq.audio_submixes = submixes.to_vec();
	}
	for &track_id in tracks {
		if let Some(track) = guard
			.graph
			.get_mut(track_id)
			.and_then(|entry| entry.behavior.as_any_mut())
			.and_then(|behavior| behavior.downcast_mut::<TrackBehavior>())
		{
			track.audio_submix = assignment;
		}
	}
	guard.modified = true;
}

/// Replace `TrackBehavior::audio_submix` on `track` and mark the project
/// modified.
fn set_track_submix_assignment(project: &ProjectRef, track: NodeId, submix_id: Option<u32>) {
	let mut guard = lock(project);
	if let Some(behavior) = guard
		.graph
		.get_mut(track)
		.and_then(|entry| entry.behavior.as_any_mut())
		.and_then(|behavior| behavior.downcast_mut::<TrackBehavior>())
	{
		behavior.audio_submix = submix_id;
		guard.modified = true;
	}
}

/// Apply `update` to a cloned sequence submix list and push one undo row when
/// anything changed.
fn update_sequence_submixes(
	project: &ProjectRef,
	sequence: NodeId,
	label: &'static str,
	update: impl FnOnce(&mut Vec<AudioSubmixBus>) -> Result<bool, String>,
) -> Result<(), String> {
	quercus_undo::global::push_prepared(label, || {
		let (old, new) = {
			let guard = lock(project);
			let seq = sequence_behavior(&guard.graph, sequence)
				.ok_or_else(|| Error::Failed("the node is not a sequence".into()))?;
			let mut new = seq.audio_submixes.clone();
			if !update(&mut new).map_err(Error::Failed)? || new == seq.audio_submixes {
				return Ok(None);
			}
			(seq.audio_submixes.clone(), new)
		};
		let redo_project = project.clone();
		let undo_project = project.clone();
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			move || set_sequence_submixes(&redo_project, sequence, &new, None),
			move || set_sequence_submixes(&undo_project, sequence, &old, None),
		)))
	})
	.map_err(|e| e.to_string())
}

/// Borrow a sequence's audio submix buses under the project lock.
pub fn with_audio_submixes<R>(
	project: &ProjectRef,
	sequence: NodeId,
	f: impl FnOnce(&[AudioSubmixBus]) -> R,
) -> Result<R, String> {
	let guard = lock(project);
	let seq = sequence_behavior(&guard.graph, sequence)
		.ok_or_else(|| "the node is not a sequence".to_string())?;
	Ok(f(&seq.audio_submixes))
}

/// Borrow one audio submix bus by id under the project lock.
pub fn with_audio_submix<R>(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
	f: impl FnOnce(&AudioSubmixBus) -> R,
) -> Result<R, String> {
	with_audio_submixes(project, sequence, |submixes| {
		submixes
			.iter()
			.find(|bus| bus.id == submix_id && submix_id != 0)
			.map(f)
			.ok_or_else(|| "audio submix bus not found".to_string())
	})?
}

/// Count the audio submix buses on `sequence`.
pub fn audio_submix_count(project: &ProjectRef, sequence: NodeId) -> Result<usize, String> {
	with_audio_submixes(project, sequence, <[AudioSubmixBus]>::len)
}

/// Read an owned snapshot of `sequence`'s audio submix buses.
pub fn audio_submixes(
	project: &ProjectRef,
	sequence: NodeId,
) -> Result<Vec<AudioSubmixBus>, String> {
	with_audio_submixes(project, sequence, <[AudioSubmixBus]>::to_vec)
}

/// Create a new named audio submix bus on `sequence` as one undo row and
/// return its stable non-zero sequence-local id.
pub fn create_audio_submix(
	project: &ProjectRef,
	sequence: NodeId,
	name: &str,
) -> Result<u32, String> {
	let name = validate_submix_name(name)?.to_string();
	let mut created_id = 0u32;
	quercus_undo::global::push_prepared("Create Audio Submix", || {
		let (old, new, next_id) = {
			let guard = lock(project);
			let seq = sequence_behavior(&guard.graph, sequence)
				.ok_or_else(|| Error::Failed("the node is not a sequence".into()))?;
			let floor = seq
				.audio_submixes
				.iter()
				.map(|bus| bus.id)
				.max()
				.unwrap_or(0)
				.checked_add(1)
				.ok_or_else(|| Error::Failed("audio submix id space exhausted".into()))?;
			let id = seq.next_audio_submix_id.max(floor).max(1);
			if seq.audio_submixes.iter().any(|bus| bus.id == id) {
				return Err(Error::Failed("audio submix id space exhausted".into()));
			}
			let next_id = id.saturating_add(1);
			let old = seq.audio_submixes.clone();
			let mut new = old.clone();
			new.push(AudioSubmixBus::new(id, name.clone()));
			created_id = id;
			(old, new, next_id)
		};
		let redo_project = project.clone();
		let undo_project = project.clone();
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			move || set_sequence_submixes(&redo_project, sequence, &new, Some(next_id)),
			move || set_sequence_submixes(&undo_project, sequence, &old, None),
		)))
	})
	.map_err(|e| e.to_string())?;
	Ok(created_id)
}

/// Remove an audio submix bus and unassign all audio tracks in `sequence`
/// routed to it as one atomic undo row.
pub fn remove_audio_submix(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
) -> Result<(), String> {
	if submix_id == 0 {
		return Err("audio submix bus not found".into());
	}
	quercus_undo::global::push_prepared("Remove Audio Submix", || {
		let (old, new, affected_tracks) = {
			let guard = lock(project);
			let seq = sequence_behavior(&guard.graph, sequence)
				.ok_or_else(|| Error::Failed("the node is not a sequence".into()))?;
			let Some(pos) = seq
				.audio_submixes
				.iter()
				.position(|bus| bus.id == submix_id)
			else {
				return Err(Error::Failed("audio submix bus not found".into()));
			};
			let old = seq.audio_submixes.clone();
			let mut new = old.clone();
			new.remove(pos);
			let mut affected_tracks = Vec::new();
			for &list_id in &seq.track_lists {
				let Some(list) = track_list_behavior(&guard.graph, list_id) else {
					continue;
				};
				if list.kind != TrackType::Audio {
					continue;
				}
				for &track_id in &list.tracks {
					if track_behavior(&guard.graph, track_id)
						.is_some_and(|t| t.audio_submix == Some(submix_id))
					{
						affected_tracks.push(track_id);
					}
				}
			}
			(old, new, affected_tracks)
		};
		let redo_project = project.clone();
		let undo_project = project.clone();
		let redo_tracks = affected_tracks.clone();
		let undo_tracks = affected_tracks;
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			move || {
				set_sequence_submixes_and_track_assignments(
					&redo_project,
					sequence,
					&new,
					&redo_tracks,
					None,
				)
			},
			move || {
				set_sequence_submixes_and_track_assignments(
					&undo_project,
					sequence,
					&old,
					&undo_tracks,
					Some(submix_id),
				)
			},
		)))
	})
	.map_err(|e| e.to_string())
}

/// Rename an audio submix bus as one undo row. Setting the existing name is a
/// no-op and pushes no undo row.
pub fn rename_audio_submix(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
	name: &str,
) -> Result<(), String> {
	if submix_id == 0 {
		return Err("audio submix bus not found".into());
	}
	let name = validate_submix_name(name)?.to_string();
	update_sequence_submixes(project, sequence, "Rename Audio Submix", |submixes| {
		let bus = submixes
			.iter_mut()
			.find(|bus| bus.id == submix_id)
			.ok_or_else(|| "audio submix bus not found".to_string())?;
		if bus.name == name {
			return Ok(false);
		}
		bus.name = name;
		Ok(true)
	})
}

/// Set an audio submix bus's gain, pan, mute, and solo flags as one undo row.
/// Writing the already stored state is a no-op and pushes no undo row.
pub fn set_audio_submix_state(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
	gain: f64,
	pan: f64,
	muted: bool,
	solo: bool,
) -> Result<(), String> {
	if submix_id == 0 {
		return Err("audio submix bus not found".into());
	}
	let gain = validate_submix_gain(gain)?;
	let pan = validate_submix_pan(pan)?;
	update_sequence_submixes(project, sequence, "Set Audio Submix State", |submixes| {
		let bus = submixes
			.iter_mut()
			.find(|bus| bus.id == submix_id)
			.ok_or_else(|| "audio submix bus not found".to_string())?;
		if bus.gain == gain && bus.pan == pan && bus.muted == muted && bus.solo == solo {
			return Ok(false);
		}
		bus.gain = gain;
		bus.pan = pan;
		bus.muted = muted;
		bus.solo = solo;
		Ok(true)
	})
}

/// Read an audio track's assigned submix bus id (`None` = direct to master).
pub fn track_audio_submix(project: &ProjectRef, track: NodeId) -> Result<Option<u32>, String> {
	let guard = lock(project);
	let behavior =
		track_behavior(&guard.graph, track).ok_or_else(|| "the node is not a track".to_string())?;
	if behavior.kind != TrackType::Audio {
		return Err("audio submix routing is only supported on audio tracks".into());
	}
	Ok(behavior.audio_submix.filter(|&id| id != 0))
}

/// Assign or clear an audio track's single-layer submix bus routing as one
/// undo row. Passing `None` routes directly to the master bus.
pub fn set_track_audio_submix(
	project: &ProjectRef,
	track: NodeId,
	submix_id: Option<u32>,
) -> Result<(), String> {
	if submix_id == Some(0) {
		return Err("audio submix bus not found".into());
	}
	quercus_undo::global::push_prepared("Set Track Audio Submix", || {
		let old = {
			let guard = lock(project);
			let behavior = track_behavior(&guard.graph, track)
				.ok_or_else(|| Error::Failed("the node is not a track".into()))?;
			if behavior.kind != TrackType::Audio {
				return Err(Error::Failed(
					"audio submix routing is only supported on audio tracks".into(),
				));
			}
			if let Some(target_id) = submix_id {
				let own_seq = owning_sequence_of_track(&guard.graph, track)
					.ok_or_else(|| Error::Failed("track is not attached to a sequence".into()))?;
				let seq = sequence_behavior(&guard.graph, own_seq)
					.ok_or_else(|| Error::Failed("the node is not a sequence".into()))?;
				if seq.audio_submix(target_id).is_none() {
					return Err(Error::Failed("audio submix bus not found".into()));
				}
			}
			let current = behavior.audio_submix.filter(|&id| id != 0);
			if current == submix_id {
				return Ok(None);
			}
			current
		};
		let redo_project = project.clone();
		let undo_project = project.clone();
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			move || set_track_submix_assignment(&redo_project, track, submix_id),
			move || set_track_submix_assignment(&undo_project, track, old),
		)))
	})
	.map_err(|e| e.to_string())
}

/// Read one static scalar parameter of a submix bus effect entry.
pub fn audio_submix_effect_param(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
	index: usize,
	input_id: &str,
) -> Option<f64> {
	let input_id = validate_xml_id(input_id, "audio submix effect input id").ok()?;
	with_audio_submix(project, sequence, submix_id, |bus| {
		bus.audio_effects
			.get(index)?
			.param(input_id)
			.map(NodeValue::to_double)
	})
	.ok()?
}

/// Attach an audio effect to a submix bus at `index` (clamped to the chain
/// length) as one undo row.
pub fn add_audio_submix_effect(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
	type_id: &str,
	index: usize,
) -> Result<(), String> {
	if submix_id == 0 {
		return Err("audio submix bus not found".into());
	}
	let type_id = validate_xml_id(type_id, "audio submix effect type id")?;
	if type_id.len() >= 128 {
		return Err("audio submix effect type id must be shorter than 128 bytes".into());
	}
	let effect = ClipAudioEffect::new(type_id);
	update_sequence_submixes(project, sequence, "Add Audio Submix Effect", |submixes| {
		let bus = submixes
			.iter_mut()
			.find(|bus| bus.id == submix_id)
			.ok_or_else(|| "audio submix bus not found".to_string())?;
		let index = index.min(bus.audio_effects.len());
		bus.audio_effects.insert(index, effect);
		Ok(true)
	})
}

/// Remove one entry from a submix bus's effect chain as one undo row.
pub fn remove_audio_submix_effect(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
	index: usize,
) -> Result<(), String> {
	if submix_id == 0 {
		return Err("audio submix bus not found".into());
	}
	update_sequence_submixes(
		project,
		sequence,
		"Remove Audio Submix Effect",
		|submixes| {
			let bus = submixes
				.iter_mut()
				.find(|bus| bus.id == submix_id)
				.ok_or_else(|| "audio submix bus not found".to_string())?;
			if index >= bus.audio_effects.len() {
				return Err("audio submix effect index out of range".into());
			}
			bus.audio_effects.remove(index);
			Ok(true)
		},
	)
}

/// Enable or disable one entry of a submix bus's effect chain as one undo row.
pub fn set_audio_submix_effect_enabled(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
	index: usize,
	enabled: bool,
) -> Result<(), String> {
	if submix_id == 0 {
		return Err("audio submix bus not found".into());
	}
	update_sequence_submixes(
		project,
		sequence,
		"Set Audio Submix Effect Enabled",
		|submixes| {
			let bus = submixes
				.iter_mut()
				.find(|bus| bus.id == submix_id)
				.ok_or_else(|| "audio submix bus not found".to_string())?;
			let effect = bus
				.audio_effects
				.get_mut(index)
				.ok_or_else(|| "audio submix effect index out of range".to_string())?;
			if effect.enabled == enabled {
				return Ok(false);
			}
			effect.enabled = enabled;
			Ok(true)
		},
	)
}

/// Set one static float parameter of a submix bus effect entry as one undo
/// row.
pub fn set_audio_submix_effect_param(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
	index: usize,
	input_id: &str,
	value: f64,
) -> Result<(), String> {
	if submix_id == 0 {
		return Err("audio submix bus not found".into());
	}
	let input_id = validate_xml_id(input_id, "audio submix effect input id")?;
	if !value.is_finite() {
		return Err("audio submix effect parameter must be finite".into());
	}
	let input_id = input_id.to_string();
	update_sequence_submixes(
		project,
		sequence,
		"Set Audio Submix Effect Param",
		|submixes| {
			let bus = submixes
				.iter_mut()
				.find(|bus| bus.id == submix_id)
				.ok_or_else(|| "audio submix bus not found".to_string())?;
			let effect = bus
				.audio_effects
				.get_mut(index)
				.ok_or_else(|| "audio submix effect index out of range".to_string())?;
			if effect.param(&input_id) == Some(&NodeValue::Float(value)) {
				return Ok(false);
			}
			effect.set_param(&input_id, NodeValue::Float(value));
			Ok(true)
		},
	)
}

/// Read the explicit sidechain source track of one submix bus effect entry.
pub fn audio_submix_effect_sidechain_track(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
	index: usize,
) -> Result<Option<NodeId>, String> {
	with_audio_submix(project, sequence, submix_id, |bus| {
		bus.audio_effects
			.get(index)
			.map(|effect| effect.sidechain_track)
			.ok_or_else(|| "audio submix effect index out of range".to_string())
	})?
}

/// Set or clear the explicit sidechain source track of one submix bus effect
/// entry as one undo row.
pub fn set_audio_submix_effect_sidechain_track(
	project: &ProjectRef,
	sequence: NodeId,
	submix_id: u32,
	index: usize,
	sidechain_track: Option<NodeId>,
) -> Result<(), String> {
	if submix_id == 0 {
		return Err("audio submix bus not found".into());
	}
	quercus_undo::global::push_prepared("Set Audio Submix Effect Sidechain", || {
		let (old, new) = {
			let guard = lock(project);
			let seq = sequence_behavior(&guard.graph, sequence)
				.ok_or_else(|| Error::Failed("the node is not a sequence".into()))?;
			let Some(bus_pos) = seq.audio_submixes.iter().position(|b| b.id == submix_id) else {
				return Err(Error::Failed("audio submix bus not found".into()));
			};
			let effect = seq.audio_submixes[bus_pos]
				.audio_effects
				.get(index)
				.ok_or_else(|| Error::Failed("audio submix effect index out of range".into()))?;
			if let Some(target) = sidechain_track {
				if effect.type_id != AUDIO_EFFECT_DUCKING_TYPE_ID {
					return Err(Error::Failed(
						"explicit sidechain routing is only supported on Ducking effects".into(),
					));
				}
				validate_submix_sidechain_target(&guard.graph, sequence, target)
					.map_err(Error::Failed)?;
			}
			if effect.sidechain_track == sidechain_track {
				return Ok(None);
			}
			let old = seq.audio_submixes.clone();
			let mut new = old.clone();
			new[bus_pos].audio_effects[index].sidechain_track = sidechain_track;
			(old, new)
		};
		let redo_project = project.clone();
		let undo_project = project.clone();
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			move || set_sequence_submixes(&redo_project, sequence, &new, None),
			move || set_sequence_submixes(&undo_project, sequence, &old, None),
		)))
	})
	.map_err(|e| e.to_string())
}
