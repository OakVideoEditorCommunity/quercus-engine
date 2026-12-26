//! Undoable keyframe commands for clip audio gain and built-in audio effects.
//!
//! Only the targeted keyframe track's prior state (including whether an effect
//! track entry previously existed) is captured so each edit is one undo entry
//! that restores all keys and Bezier handles verbatim.

use quercus_core::Rational;
use quercus_node::block::{
	AUDIO_EFFECT_PAN_TYPE_ID, AUDIO_EFFECT_VOLUME_TYPE_ID, AUDIO_GAIN_INPUT, AUDIO_PAN_INPUT,
	AUDIO_VOLUME_INPUT, ClipAudioEffect, ClipBlockBehavior,
};
use quercus_node::keyframe::{Interpolation, Keyframe, KeyframeTrack};
use quercus_node::value::NodeValue;

use super::media::prepare_edit;
use super::prelude::*;
use super::project::{clip_behavior, lock};

/// Validated target for a clip audio keyframe command.
#[derive(Clone, Debug, PartialEq, Eq)]
enum AudioKeyframeTarget {
	/// Clip base `audio_gain_keyframes` (`effect_index == None`).
	BaseGain,
	/// Built-in effect parameter track at `effect_index` in `clip.core.audio_effects`.
	Effect { index: usize, input_id: String },
}

/// Mutable borrow of a clip node's behavior.
fn clip_behavior_mut(graph: &mut Graph, clip: NodeId) -> Option<&mut ClipBlockBehavior> {
	graph
		.get_mut(clip)?
		.behavior
		.as_any_mut()?
		.downcast_mut::<ClipBlockBehavior>()
}

/// Validates a clip audio keyframe time: finite rational with positive
/// denominator and non-negative value (`0/1` and times outside the clip span
/// are allowed so keyframes survive trimming).
fn validate_time(time: Rational) -> Result<(), String> {
	if time.denominator() <= 0 {
		return Err("audio keyframe: time denominator must be > 0".into());
	}
	if time.numerator() < 0 {
		return Err("audio keyframe: time must be >= 0".into());
	}
	Ok(())
}

/// Validates that `clip`, `effect_index` and `input_id` address a supported
/// clip audio keyframe parameter, returning the resolved target and the
/// allowed `(min, max)` scalar value range (`None` max means unbounded above).
fn resolve_target(
	clip: &ClipBlockBehavior,
	effect_index: Option<usize>,
	input_id: &str,
) -> Result<(AudioKeyframeTarget, (f64, Option<f64>)), String> {
	match effect_index {
		None => {
			if input_id != AUDIO_GAIN_INPUT {
				return Err(format!(
					"audio keyframe: base clip only supports \"{AUDIO_GAIN_INPUT}\", got \"{input_id}\""
				));
			}
			Ok((AudioKeyframeTarget::BaseGain, (0.0, Some(4.0))))
		}
		Some(index) => {
			let effect = clip
				.core
				.audio_effects
				.get(index)
				.ok_or_else(|| "audio keyframe: audio effect index out of range".to_string())?;
			let bounds = match (effect.type_id.as_str(), input_id) {
				(AUDIO_EFFECT_VOLUME_TYPE_ID, AUDIO_VOLUME_INPUT) => (0.0, None),
				(AUDIO_EFFECT_PAN_TYPE_ID, AUDIO_PAN_INPUT) => (-1.0, Some(1.0)),
				(AUDIO_EFFECT_VOLUME_TYPE_ID | AUDIO_EFFECT_PAN_TYPE_ID, _) => {
					return Err(format!(
						"audio keyframe: unsupported input \"{input_id}\" for effect \"{}\"",
						effect.type_id
					));
				}
				_ => {
					return Err(format!(
						"audio keyframe: keyframes are not supported for effect \"{}\"",
						effect.type_id
					));
				}
			};
			Ok((
				AudioKeyframeTarget::Effect {
					index,
					input_id: input_id.to_string(),
				},
				bounds,
			))
		}
	}
}

impl AudioKeyframeTarget {
	/// A valid static effect may have no stored track yet.
	fn track<'a>(&self, clip: &'a ClipBlockBehavior) -> Option<&'a KeyframeTrack> {
		match self {
			Self::BaseGain => Some(&clip.core.audio_gain_keyframes),
			Self::Effect { index, input_id } => clip
				.core
				.audio_effects
				.get(*index)?
				.keyframe_track(input_id),
		}
	}
}

/// Borrow the stored, time-ordered keys without creating a track or evaluating
/// the effect. Disabled effects retain their keys, just like enabled effects.
pub(crate) fn clip_audio_keyframes<'a>(
	graph: &'a Graph,
	clip: NodeId,
	effect_index: Option<usize>,
	input_id: &str,
) -> Option<&'a [Keyframe]> {
	let clip = clip_behavior(graph, clip)?;
	let (target, _) = resolve_target(clip, effect_index, input_id).ok()?;
	Some(target.track(clip).map_or(&[], KeyframeTrack::keys))
}

/// Validates a scalar keyframe value against `bounds` (`(min, max)`) and checks
/// that all four Bezier handle coordinates are finite.
fn validate_value_and_handles(
	input_id: &str,
	value: f64,
	bounds: (f64, Option<f64>),
	bezier_in: (f64, f64),
	bezier_out: (f64, f64),
) -> Result<(), String> {
	if !value.is_finite() {
		return Err(format!(
			"audio keyframe: \"{input_id}\" value must be finite"
		));
	}
	if (value as f32).is_infinite() {
		return Err(format!(
			"audio keyframe: \"{input_id}\" value must fit in finite f32"
		));
	}
	let (min, max) = bounds;
	let in_range = value >= min && max.is_none_or(|hi| value <= hi);
	if !in_range {
		return match max {
			Some(hi) => Err(format!(
				"audio keyframe: \"{input_id}\" value must be within {min}..={hi}"
			)),
			None => Err(format!(
				"audio keyframe: \"{input_id}\" value must be >= {min}"
			)),
		};
	}
	if !bezier_in.0.is_finite()
		|| !bezier_in.1.is_finite()
		|| !bezier_out.0.is_finite()
		|| !bezier_out.1.is_finite()
	{
		return Err("audio keyframe: bezier handles must be finite".into());
	}
	Ok(())
}

/// Applies an effect keyframe track state (`None` removes the entry completely).
fn apply_effect_track(effect: &mut ClipAudioEffect, input_id: &str, state: Option<&KeyframeTrack>) {
	match state {
		Some(track) => {
			*effect.keyframe_track_mut(input_id) = track.clone();
		}
		None => {
			effect.keyframes.retain(|(id, _)| id != input_id);
		}
	}
}

/// Applies `state` to the targeted track on `clip` and marks `project.modified`.
fn apply_target_track(
	project: &ProjectRef,
	clip: NodeId,
	target: &AudioKeyframeTarget,
	state: Option<&KeyframeTrack>,
) {
	let mut guard = lock(project);
	if let Some(clip) = clip_behavior_mut(&mut guard.graph, clip) {
		match target {
			AudioKeyframeTarget::BaseGain => {
				clip.core.audio_gain_keyframes = state.cloned().unwrap_or_default();
			}
			AudioKeyframeTarget::Effect { index, input_id } => {
				if let Some(effect) = clip.core.audio_effects.get_mut(*index) {
					apply_effect_track(effect, input_id, state);
				}
			}
		}
		guard.modified = true;
	}
}

/// Inserts or replaces a clip audio keyframe (base clip `audio_gain` when
/// `effect_index` is `None`, or a built-in Volume/Pan effect parameter when
/// `Some(index)`) as one undoable command.
///
/// All target, time, value and Bezier-handle validation runs before any state
/// mutation or undo-stack push; on error the project and undo history remain
/// completely unchanged.
pub fn upsert_clip_audio_keyframe(
	project: &ProjectRef,
	clip: NodeId,
	effect_index: Option<usize>,
	input_id: &str,
	time: Rational,
	value: f64,
	interpolation: Interpolation,
	bezier_in: (f64, f64),
	bezier_out: (f64, f64),
) -> Result<(), String> {
	validate_time(time)?;
	prepare_edit("Set Clip Audio Keyframe", || {
		let (target, old, new) = {
			let guard = lock(project);
			let clip_node = clip_behavior(&guard.graph, clip)
				.ok_or_else(|| "audio keyframe: the node is not a clip".to_string())?;
			let (target, bounds) = resolve_target(clip_node, effect_index, input_id)?;
			validate_value_and_handles(input_id, value, bounds, bezier_in, bezier_out)?;
			let old = target.track(clip_node).cloned();
			let mut new = old.clone().unwrap_or_default();
			new.set_key(Keyframe {
				time,
				value: NodeValue::Float(value),
				interpolation,
				bezier_in,
				bezier_out,
			});
			(target, old, Some(new))
		};
		let redo_project = project.clone();
		let undo_project = project.clone();
		let redo_target = target.clone();
		let undo_target = target;
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			move || apply_target_track(&redo_project, clip, &redo_target, new.as_ref()),
			move || apply_target_track(&undo_project, clip, &undo_target, old.as_ref()),
		)))
	})
}

/// Removes the clip audio keyframe at exact rational `time` as one undoable
/// command.
///
/// Missing tracks or absent keys return an error without pushing an undo entry.
/// Removing the last keyframe of an audio effect parameter prunes its empty
/// track entry from `ClipAudioEffect::keyframes`, and undo restores it intact.
pub fn remove_clip_audio_keyframe(
	project: &ProjectRef,
	clip: NodeId,
	effect_index: Option<usize>,
	input_id: &str,
	time: Rational,
) -> Result<(), String> {
	validate_time(time)?;
	prepare_edit("Remove Clip Audio Keyframe", || {
		let (target, old, new) = {
			let guard = lock(project);
			let clip_node = clip_behavior(&guard.graph, clip)
				.ok_or_else(|| "audio keyframe: the node is not a clip".to_string())?;
			let (target, _) = resolve_target(clip_node, effect_index, input_id)?;
			let (old, new) = match &target {
				AudioKeyframeTarget::BaseGain => {
					let old = clip_node.core.audio_gain_keyframes.clone();
					if old.is_empty() {
						return Err("audio keyframe: track not found".into());
					}
					let mut new = old.clone();
					if !new.remove_key(time) {
						return Err("audio keyframe: no key at that time".into());
					}
					(Some(old), Some(new))
				}
				AudioKeyframeTarget::Effect { index, input_id } => {
					let Some(old) = clip_node.core.audio_effects[*index]
						.keyframe_track(input_id)
						.cloned()
					else {
						return Err("audio keyframe: track not found".into());
					};
					let mut new = old.clone();
					if !new.remove_key(time) {
						return Err("audio keyframe: no key at that time".into());
					}
					let next = (!new.is_empty()).then_some(new);
					(Some(old), next)
				}
			};
			(target, old, new)
		};
		let redo_project = project.clone();
		let undo_project = project.clone();
		let redo_target = target.clone();
		let undo_target = target;
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			move || apply_target_track(&redo_project, clip, &redo_target, new.as_ref()),
			move || apply_target_track(&undo_project, clip, &undo_target, old.as_ref()),
		)))
	})
}

#[cfg(test)]
mod tests {
	use std::ffi::c_void;
	use std::ptr;
	use std::sync::{Arc, Mutex};

	use super::*;
	use crate::editor::notify::{quercus_editor_edit_subscribe, quercus_editor_edit_unsubscribe};
	use crate::editor::{
		EditorSessionHandle, quercus_editor_new, quercus_editor_release,
		quercus_editor_remove_clip_audio_keyframe, quercus_editor_upsert_clip_audio_keyframe,
	};
	use crate::editor_commands::{add_clip_audio_effect, create_sequence, test_lock};
	use crate::editor_dispatch::WireRational;
	use crate::editor_dispatch::abi::{
		QuercusEditOp, QuercusEditParams, QuercusEditResult, quercus_editor_edit,
	};
	use quercus_core::TimeRange;
	use quercus_node::block::AUDIO_EFFECT_EQ_TYPE_ID;

	fn add_clip_to_project(project: &ProjectRef) -> NodeId {
		let mut guard = lock(project);
		let (core, behavior) = quercus_node::block::clip_create();
		let clip = guard.graph.add_node(core, behavior);
		if let Some(c) = clip_behavior_mut(&mut guard.graph, clip) {
			c.core.range = TimeRange::new(Rational::new(1, 1), Rational::new(3, 1));
		}
		clip
	}

	#[test]
	fn normalization_rejects_gain_changed_during_measurement() {
		let _g = test_lock();
		quercus_undo::global::clear().unwrap();
		let project = crate::editor_commands::create_project();
		let clip = add_clip_to_project(&project);
		let apply = || {
			crate::editor_commands::set_clip_gain_with_label(
				&project,
				clip,
				0.5,
				"Normalize",
				Some(1.0),
			)
		};
		crate::editor_commands::set_clip_gain(&project, clip, 0.7).unwrap();
		assert!(apply().is_err());
		assert!(
			crate::editor_commands::set_clip_gain_with_label(
				&project,
				clip,
				0.5,
				"Normalize",
				Some(f64::from(0.7f32))
			)
			.unwrap()
		);
		quercus_undo::global::undo().unwrap();
		assert_eq!(
			clip_behavior(&lock(&project).graph, clip)
				.unwrap()
				.core
				.audio_gain,
			0.7
		);
		quercus_undo::global::undo().unwrap();
		upsert_clip_audio_keyframe(
			&project,
			clip,
			None,
			AUDIO_GAIN_INPUT,
			Rational::new(1, 1),
			0.5,
			Interpolation::Linear,
			(0., 0.),
			(0., 0.),
		)
		.unwrap();
		assert!(apply().is_err());
		quercus_undo::global::undo().unwrap();
		assert!(apply().unwrap());
		quercus_undo::global::clear().unwrap();
	}

	#[test]
	fn pan_edits_preserve_concurrent_gain_keys() {
		let _g = test_lock();
		quercus_undo::global::clear().unwrap();
		let project = crate::editor_commands::create_project();
		let clip = add_clip_to_project(&project);
		let barrier = std::sync::Barrier::new(2);
		std::thread::scope(|scope| {
			scope.spawn(|| {
				for i in 1..=16 {
					barrier.wait();
					crate::editor_commands::set_clip_pan(&project, clip, i as f64 / 16.).unwrap();
				}
			});
			for i in 1..=16 {
				barrier.wait();
				upsert_clip_audio_keyframe(
					&project,
					clip,
					None,
					AUDIO_GAIN_INPUT,
					Rational::new(i, 16),
					0.5,
					Interpolation::Linear,
					(0., 0.),
					(0., 0.),
				)
				.unwrap();
			}
		});
		assert_eq!(snapshot_audio_keyframes(&project, clip).0.keys().len(), 16);
		assert_eq!(
			clip_behavior(&lock(&project).graph, clip)
				.unwrap()
				.core
				.audio_pan,
			1.
		);
		quercus_undo::global::clear().unwrap();
	}
	fn snapshot_audio_keyframes(
		project: &ProjectRef,
		clip: NodeId,
	) -> (KeyframeTrack, Vec<(String, KeyframeTrack)>) {
		let guard = lock(project);
		let c = clip_behavior(&guard.graph, clip).expect("clip");
		let effect_tracks = c
			.core
			.audio_effects
			.iter()
			.flat_map(|e| e.keyframes.clone())
			.collect();
		(c.core.audio_gain_keyframes.clone(), effect_tracks)
	}

	unsafe extern "C" fn record_edit(user_data: *mut c_void, op: u32, revision: i64) {
		let events = unsafe { &*(user_data as *const Mutex<Vec<(u32, i64)>>) };
		events
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.push((op, revision));
	}

	fn edit_raw(
		session: *mut EditorSessionHandle,
		op: QuercusEditOp,
		params: &QuercusEditParams,
	) -> (i32, QuercusEditResult, String) {
		let mut result = QuercusEditResult::default();
		let mut err_buf = [0u8; 512];
		let code = unsafe {
			quercus_editor_edit(
				session,
				op as u32,
				params,
				&mut result,
				err_buf.as_mut_ptr(),
				err_buf.len(),
			)
		};
		let len = err_buf
			.iter()
			.position(|&b| b == 0)
			.unwrap_or(err_buf.len());
		let err = String::from_utf8_lossy(&err_buf[..len]).into_owned();
		(code, result, err)
	}

	#[test]
	fn upsert_overwrite_delete_and_undo_redo_across_gain_volume_and_pan() {
		let _guard = test_lock();
		quercus_undo::global::clear().unwrap();

		let session_ptr = quercus_editor_new();
		let session = unsafe { &*session_ptr };
		let project = session
			.inner
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.project
			.clone();
		let clip = add_clip_to_project(&project);

		add_clip_audio_effect(&project, clip, AUDIO_EFFECT_VOLUME_TYPE_ID, 0).expect("add volume");
		add_clip_audio_effect(&project, clip, AUDIO_EFFECT_PAN_TYPE_ID, 1).expect("add pan");
		quercus_undo::global::clear().unwrap();

		let events: Arc<Mutex<Vec<(u32, i64)>>> = Arc::new(Mutex::new(Vec::new()));
		let sub_id = unsafe {
			quercus_editor_edit_subscribe(
				session_ptr,
				Some(record_edit),
				Arc::as_ptr(&events) as *mut c_void,
				None,
			)
		};
		assert_ne!(sub_id, 0);

		// 1. Linear base gain at 0/1 (before clip in=1s) and 5/1 (after clip out=3s).
		assert!(unsafe {
			quercus_editor_upsert_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				-1,
				AUDIO_GAIN_INPUT.as_ptr(),
				AUDIO_GAIN_INPUT.len(),
				0,
				1,
				0.5,
				1, // Linear
				0.0,
				0.0,
				0.0,
				0.0,
			)
		});
		assert!(unsafe {
			quercus_editor_upsert_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				-1,
				AUDIO_GAIN_INPUT.as_ptr(),
				AUDIO_GAIN_INPUT.len(),
				5,
				1,
				4.0,
				0, // Hold
				0.0,
				0.0,
				0.0,
				0.0,
			)
		});
		{
			let g = lock(&project);
			let keys = clip_behavior(&g.graph, clip)
				.unwrap()
				.core
				.audio_gain_keyframes
				.keys();
			assert_eq!(keys.len(), 2);
			assert_eq!(keys[0].time, Rational::new(0, 1));
			assert_eq!(keys[0].value, NodeValue::Float(0.5));
			assert_eq!(keys[0].interpolation, Interpolation::Linear);
			assert_eq!(keys[1].time, Rational::new(5, 1));
			assert_eq!(keys[1].value, NodeValue::Float(4.0));
			assert_eq!(keys[1].interpolation, Interpolation::Hold);
		}
		assert_eq!(
			events
				.lock()
				.unwrap()
				.iter()
				.map(|(op, _)| *op)
				.collect::<Vec<_>>(),
			vec![76, 76]
		);

		// 2. Bezier Volume `volume_in` upsert, overwrite at equivalent rational `2/4 == 1/2`,
		//    and undo/redo verifying exact restoration of all 4 Bezier handles.
		let vol_in = AUDIO_VOLUME_INPUT;
		let (code, _, err) = edit_raw(
			session_ptr,
			QuercusEditOp::UpsertClipAudioKeyframe,
			&QuercusEditParams {
				a: clip.identity(),
				element: 0,
				input_id: vol_in.as_ptr(),
				input_id_len: vol_in.len(),
				rate: WireRational { num: 1, den: 2 },
				x: 1.25,
				kind: 2, // Bezier
				bezier_in_x: -0.25,
				bezier_in_y: 0.1,
				bezier_out_x: 0.3,
				bezier_out_y: -0.15,
				..Default::default()
			},
		);
		assert_eq!(code, 0, "unexpected error: {err}");

		// Undo first Volume keyframe must remove the empty track entry completely.
		quercus_undo::global::undo().unwrap();
		{
			let g = lock(&project);
			let c = clip_behavior(&g.graph, clip).unwrap();
			assert!(c.core.audio_effects[0].keyframes.is_empty());
		}
		quercus_undo::global::redo().unwrap();

		// Overwrite same time via unreduced `2/4` with different value and all 4 Bezier handles.
		assert!(unsafe {
			quercus_editor_upsert_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				0,
				vol_in.as_ptr(),
				vol_in.len(),
				2,
				4,
				2.5,
				2, // Bezier
				-0.75,
				0.4,
				0.8,
				-0.6,
			)
		});
		{
			let g = lock(&project);
			let keys = clip_behavior(&g.graph, clip).unwrap().core.audio_effects[0]
				.keyframe_track(vol_in)
				.unwrap()
				.keys();
			assert_eq!(keys.len(), 1);
			assert_eq!(keys[0].time, Rational::new(1, 2));
			assert_eq!(keys[0].value, NodeValue::Float(2.5));
			assert_eq!(keys[0].bezier_in, (-0.75, 0.4));
			assert_eq!(keys[0].bezier_out, (0.8, -0.6));
		}

		// Single undo restores the original value and all 4 Bezier handles verbatim.
		quercus_undo::global::undo().unwrap();
		{
			let g = lock(&project);
			let keys = clip_behavior(&g.graph, clip).unwrap().core.audio_effects[0]
				.keyframe_track(vol_in)
				.unwrap()
				.keys();
			assert_eq!(keys.len(), 1);
			assert_eq!(keys[0].value, NodeValue::Float(1.25));
			assert_eq!(keys[0].interpolation, Interpolation::Bezier);
			assert_eq!(keys[0].bezier_in, (-0.25, 0.1));
			assert_eq!(keys[0].bezier_out, (0.3, -0.15));
		}
		quercus_undo::global::redo().unwrap();
		{
			let g = lock(&project);
			let keys = clip_behavior(&g.graph, clip).unwrap().core.audio_effects[0]
				.keyframe_track(vol_in)
				.unwrap()
				.keys();
			assert_eq!(keys[0].value, NodeValue::Float(2.5));
			assert_eq!(keys[0].bezier_in, (-0.75, 0.4));
			assert_eq!(keys[0].bezier_out, (0.8, -0.6));
		}

		// 3. Pan `panning_in` upsert (boundary -1.0 and 1.0) and delete last keyframe.
		let pan_in = AUDIO_PAN_INPUT;
		assert!(unsafe {
			quercus_editor_upsert_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				1,
				pan_in.as_ptr(),
				pan_in.len(),
				1,
				1,
				-1.0,
				2,
				-0.1,
				0.2,
				0.3,
				-0.4,
			)
		});
		assert!(unsafe {
			quercus_editor_remove_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				1,
				pan_in.as_ptr(),
				pan_in.len(),
				1,
				1,
			)
		});
		assert_eq!(events.lock().unwrap().last().map(|(op, _)| *op), Some(77));
		{
			let g = lock(&project);
			let c = clip_behavior(&g.graph, clip).unwrap();
			assert!(
				c.core.audio_effects[1].keyframes.is_empty(),
				"removing last effect keyframe must prune the empty track entry"
			);
		}
		// Undo restores the Pan track entry with exact handles.
		quercus_undo::global::undo().unwrap();
		{
			let g = lock(&project);
			let keys = clip_behavior(&g.graph, clip).unwrap().core.audio_effects[1]
				.keyframe_track(pan_in)
				.expect("pan track restored on undo")
				.keys();
			assert_eq!(keys.len(), 1);
			assert_eq!(keys[0].value, NodeValue::Float(-1.0));
			assert_eq!(keys[0].bezier_in, (-0.1, 0.2));
			assert_eq!(keys[0].bezier_out, (0.3, -0.4));
		}
		// Redo removes it again.
		quercus_undo::global::redo().unwrap();
		{
			let g = lock(&project);
			assert!(
				clip_behavior(&g.graph, clip).unwrap().core.audio_effects[1]
					.keyframes
					.is_empty()
			);
		}

		// 4. Delete base gain keyframe and undo/redo.
		assert!(unsafe {
			quercus_editor_remove_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				-1,
				AUDIO_GAIN_INPUT.as_ptr(),
				AUDIO_GAIN_INPUT.len(),
				0,
				1,
			)
		});
		assert_eq!(
			lock(&project)
				.graph
				.get(clip)
				.and_then(|e| e.behavior.as_any())
				.and_then(|a| a.downcast_ref::<ClipBlockBehavior>())
				.unwrap()
				.core
				.audio_gain_keyframes
				.keys()
				.len(),
			1
		);
		quercus_undo::global::undo().unwrap();
		assert_eq!(snapshot_audio_keyframes(&project, clip).0.keys().len(), 2);

		assert!(unsafe { quercus_editor_edit_unsubscribe(session_ptr, sub_id) });
		unsafe { quercus_editor_release(session_ptr) };
	}

	#[test]
	fn invalid_inputs_fail_without_mutating_project_undo_or_observers() {
		let _guard = test_lock();
		quercus_undo::global::clear().unwrap();

		let session_ptr = quercus_editor_new();
		let session = unsafe { &*session_ptr };
		let project = session
			.inner
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.project
			.clone();
		let seq = create_sequence(&project, "Seq");
		let clip = add_clip_to_project(&project);
		add_clip_audio_effect(&project, clip, AUDIO_EFFECT_VOLUME_TYPE_ID, 0).expect("volume");
		add_clip_audio_effect(&project, clip, AUDIO_EFFECT_PAN_TYPE_ID, 1).expect("pan");
		add_clip_audio_effect(&project, clip, AUDIO_EFFECT_EQ_TYPE_ID, 2).expect("eq");
		quercus_undo::global::clear().unwrap();

		// Seed one valid base keyframe so we can verify it stays untouched.
		upsert_clip_audio_keyframe(
			&project,
			clip,
			None,
			AUDIO_GAIN_INPUT,
			Rational::new(1, 1),
			1.0,
			Interpolation::Linear,
			(0.0, 0.0),
			(0.0, 0.0),
		)
		.expect("seed key");

		{
			lock(&project).modified = false;
		}
		let baseline_tracks = snapshot_audio_keyframes(&project, clip);
		let baseline_undo_count = quercus_undo::global::count().unwrap();
		let baseline_revision = quercus_undo::global::index().unwrap();

		let events: Arc<Mutex<Vec<(u32, i64)>>> = Arc::new(Mutex::new(Vec::new()));
		let sub_id = unsafe {
			quercus_editor_edit_subscribe(
				session_ptr,
				Some(record_edit),
				Arc::as_ptr(&events) as *mut c_void,
				None,
			)
		};

		let assert_unchanged = |label: &str| {
			assert_eq!(
				snapshot_audio_keyframes(&project, clip),
				baseline_tracks,
				"{label}: tracks mutated"
			);
			assert_eq!(
				quercus_undo::global::count().unwrap(),
				baseline_undo_count,
				"{label}: undo count changed"
			);
			assert_eq!(
				quercus_undo::global::index().unwrap(),
				baseline_revision,
				"{label}: revision changed"
			);
			assert!(!lock(&project).modified, "{label}: project marked modified");
			assert!(
				events.lock().unwrap().is_empty(),
				"{label}: observer fired on error"
			);
		};

		let invalid_utf8 = [0xffu8, 0xfeu8];
		let gain = AUDIO_GAIN_INPUT;
		let vol = AUDIO_VOLUME_INPUT;
		let pan = AUDIO_PAN_INPUT;

		// Both successful and failed snapshots must leave clean state and observers alone.
		unsafe {
			use crate::editor_params::*;
			let read = |session, index, id: &[u8]| {
				quercus_editor_clip_audio_keyframes_snapshot(
					session,
					clip.identity(),
					index,
					id.as_ptr(),
					id.len(),
				)
				.cast::<EditorParamHandle>()
			};
			let session = session_ptr.cast_const().cast();
			assert!(read(ptr::null(), -1, gain.as_bytes()).is_null());
			assert!(read(session, -2, gain.as_bytes()).is_null());
			assert!(read(session, i32::MIN, gain.as_bytes()).is_null());
			assert!(read(session, -1, &invalid_utf8).is_null());
			assert!(
				quercus_editor_clip_audio_keyframes_snapshot(
					session,
					clip.identity(),
					-1,
					ptr::null(),
					0,
				)
				.is_null()
			);
			for (index, input, count) in [(-1, gain, 1), (0, vol, 0), (1, pan, 0)] {
				let snapshot = read(session, index, input.as_bytes());
				assert!(!snapshot.is_null());
				assert_eq!(quercus_editor_params_count(snapshot), 1);
				assert_eq!(quercus_editor_params_revision(snapshot), baseline_revision);
				let mut param = QuercusParam::default();
				assert!(quercus_editor_params_at(snapshot, 0, &mut param));
				assert_eq!(param.value_type, 2);
				assert_eq!(param.track_count, 1);
				assert_eq!(quercus_editor_params_keyframe_count(snapshot, 0, -1), count);
				quercus_editor_params_release(snapshot);
			}
		}
		assert_unchanged("audio keyframe snapshots");

		// Null session.
		assert!(!unsafe {
			quercus_editor_upsert_clip_audio_keyframe(
				ptr::null(),
				clip.identity(),
				-1,
				gain.as_ptr(),
				gain.len(),
				0,
				1,
				1.0,
				1,
				0.0,
				0.0,
				0.0,
				0.0,
			)
		});
		assert!(!unsafe {
			quercus_editor_remove_clip_audio_keyframe(
				ptr::null(),
				clip.identity(),
				-1,
				gain.as_ptr(),
				gain.len(),
				1,
				1,
			)
		});

		// Batch of invalid upsert requests through `quercus_editor_edit`.
		let bad_upserts: Vec<(&str, QuercusEditParams)> = vec![
			(
				"invalid clip id 0",
				QuercusEditParams {
					a: 0,
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"non-clip sequence node",
				QuercusEditParams {
					a: seq.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"effect_index < -1",
				QuercusEditParams {
					a: clip.identity(),
					element: -2,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"effect_index i32::MIN",
				QuercusEditParams {
					a: clip.identity(),
					element: i32::MIN,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"effect_index out of range",
				QuercusEditParams {
					a: clip.identity(),
					element: 99,
					input_id: vol.as_ptr(),
					input_id_len: vol.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"base clip mismatched input_id",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: vol.as_ptr(),
					input_id_len: vol.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"volume mismatched input_id",
				QuercusEditParams {
					a: clip.identity(),
					element: 0,
					input_id: pan.as_ptr(),
					input_id_len: pan.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 0.5,
					kind: 1,
					..Default::default()
				},
			),
			(
				"pan mismatched input_id",
				QuercusEditParams {
					a: clip.identity(),
					element: 1,
					input_id: vol.as_ptr(),
					input_id_len: vol.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 0.5,
					kind: 1,
					..Default::default()
				},
			),
			(
				"unsupported effect type (EQ)",
				QuercusEditParams {
					a: clip.identity(),
					element: 2,
					input_id: "low_gain_db".as_ptr(),
					input_id_len: "low_gain_db".len(),
					rate: WireRational { num: 0, den: 1 },
					x: 0.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"null input_id",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: ptr::null(),
					input_id_len: 0,
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"empty input_id",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: "".as_ptr(),
					input_id_len: 0,
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"invalid UTF-8 input_id",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: invalid_utf8.as_ptr(),
					input_id_len: invalid_utf8.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"zero denominator time",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 1, den: 0 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"null rational 0/0",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 0 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"negative denominator (-1/-2 must not normalize to +1/2)",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: -1, den: -2 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"negative time",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: -1, den: 2 },
					x: 1.0,
					kind: 1,
					..Default::default()
				},
			),
			(
				"NaN value",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: f64::NAN,
					kind: 1,
					..Default::default()
				},
			),
			(
				"Inf value",
				QuercusEditParams {
					a: clip.identity(),
					element: 0,
					input_id: vol.as_ptr(),
					input_id_len: vol.len(),
					rate: WireRational { num: 0, den: 1 },
					x: f64::INFINITY,
					kind: 1,
					..Default::default()
				},
			),
			(
				"audio_gain < 0",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: -0.01,
					kind: 1,
					..Default::default()
				},
			),
			(
				"audio_gain > 4",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 4.01,
					kind: 1,
					..Default::default()
				},
			),
			(
				"volume_in < 0",
				QuercusEditParams {
					a: clip.identity(),
					element: 0,
					input_id: vol.as_ptr(),
					input_id_len: vol.len(),
					rate: WireRational { num: 0, den: 1 },
					x: -0.01,
					kind: 1,
					..Default::default()
				},
			),
			(
				"volume_in overflows f32 (1e40)",
				QuercusEditParams {
					a: clip.identity(),
					element: 0,
					input_id: vol.as_ptr(),
					input_id_len: vol.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1e40,
					kind: 1,
					..Default::default()
				},
			),
			(
				"panning_in < -1",
				QuercusEditParams {
					a: clip.identity(),
					element: 1,
					input_id: pan.as_ptr(),
					input_id_len: pan.len(),
					rate: WireRational { num: 0, den: 1 },
					x: -1.01,
					kind: 1,
					..Default::default()
				},
			),
			(
				"panning_in > 1",
				QuercusEditParams {
					a: clip.identity(),
					element: 1,
					input_id: pan.as_ptr(),
					input_id_len: pan.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.01,
					kind: 1,
					..Default::default()
				},
			),
			(
				"non-finite bezier_in_x",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 2,
					bezier_in_x: f64::NAN,
					..Default::default()
				},
			),
			(
				"non-finite bezier_in_y",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 2,
					bezier_in_y: f64::INFINITY,
					..Default::default()
				},
			),
			(
				"non-finite bezier_out_x",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 2,
					bezier_out_x: f64::NEG_INFINITY,
					..Default::default()
				},
			),
			(
				"non-finite bezier_out_y",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 2,
					bezier_out_y: f64::NAN,
					..Default::default()
				},
			),
			(
				"invalid interpolation -1",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: -1,
					..Default::default()
				},
			),
			(
				"invalid interpolation 3",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 0, den: 1 },
					x: 1.0,
					kind: 3,
					..Default::default()
				},
			),
		];

		for (label, params) in &bad_upserts {
			let (code, _, err) =
				edit_raw(session_ptr, QuercusEditOp::UpsertClipAudioKeyframe, params);
			assert_eq!(code, -1, "{label}: expected -1");
			assert!(!err.is_empty(), "{label}: expected non-empty error text");
			assert_unchanged(label);
		}

		// Invalid remove cases: missing track, missing key time, bad UTF-8, bad time, bad index.
		let bad_removes: Vec<(&str, QuercusEditParams)> = vec![
			(
				"remove missing effect track",
				QuercusEditParams {
					a: clip.identity(),
					element: 0,
					input_id: vol.as_ptr(),
					input_id_len: vol.len(),
					rate: WireRational { num: 1, den: 1 },
					..Default::default()
				},
			),
			(
				"remove missing key time on base track",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 2, den: 1 },
					..Default::default()
				},
			),
			(
				"remove invalid UTF-8 input_id",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: invalid_utf8.as_ptr(),
					input_id_len: invalid_utf8.len(),
					rate: WireRational { num: 1, den: 1 },
					..Default::default()
				},
			),
			(
				"remove negative denominator",
				QuercusEditParams {
					a: clip.identity(),
					element: -1,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 1, den: -1 },
					..Default::default()
				},
			),
			(
				"remove effect_index < -1",
				QuercusEditParams {
					a: clip.identity(),
					element: -2,
					input_id: gain.as_ptr(),
					input_id_len: gain.len(),
					rate: WireRational { num: 1, den: 1 },
					..Default::default()
				},
			),
		];
		for (label, params) in &bad_removes {
			let (code, _, err) =
				edit_raw(session_ptr, QuercusEditOp::RemoveClipAudioKeyframe, params);
			assert_eq!(code, -1, "{label}: expected -1");
			assert!(!err.is_empty(), "{label}: expected non-empty error text");
			assert_unchanged(label);
		}

		// Also verify convenience C ABI rejects invalid UTF-8 and missing key with zero side effects.
		assert!(!unsafe {
			quercus_editor_upsert_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				-1,
				invalid_utf8.as_ptr(),
				invalid_utf8.len(),
				0,
				1,
				1.0,
				1,
				0.0,
				0.0,
				0.0,
				0.0,
			)
		});
		assert!(!unsafe {
			quercus_editor_remove_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				-1,
				gain.as_ptr(),
				gain.len(),
				99,
				1,
			)
		});
		assert_unchanged("convenience C ABI rejections");

		assert!(unsafe { quercus_editor_edit_unsubscribe(session_ptr, sub_id) });
		unsafe { quercus_editor_release(session_ptr) };
	}

	#[test]
	fn inexact_wire_rational_is_rejected_without_touching_existing_keyframe() {
		let _guard = test_lock();
		quercus_undo::global::clear().unwrap();

		let session_ptr = quercus_editor_new();
		let session = unsafe { &*session_ptr };
		let project = session
			.inner
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.project
			.clone();
		let clip = add_clip_to_project(&project);
		quercus_undo::global::clear().unwrap();

		// Seed a keyframe at 10/1. `Rational::new(10_000_000_001, 1_000_000_000)`
		// approximates to 10/1 via continued-fraction reduction against i32::MAX,
		// so the ABI boundary must reject it instead of colliding with 10/1.
		assert!(unsafe {
			quercus_editor_upsert_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				-1,
				AUDIO_GAIN_INPUT.as_ptr(),
				AUDIO_GAIN_INPUT.len(),
				10,
				1,
				0.75,
				1,
				0.0,
				0.0,
				0.0,
				0.0,
			)
		});
		{
			lock(&project).modified = false;
		}
		let baseline_tracks = snapshot_audio_keyframes(&project, clip);
		let baseline_undo_count = quercus_undo::global::count().unwrap();
		let baseline_revision = quercus_undo::global::index().unwrap();

		let events: Arc<Mutex<Vec<(u32, i64)>>> = Arc::new(Mutex::new(Vec::new()));
		let sub_id = unsafe {
			quercus_editor_edit_subscribe(
				session_ptr,
				Some(record_edit),
				Arc::as_ptr(&events) as *mut c_void,
				None,
			)
		};

		let inexact = WireRational {
			num: 10_000_000_001,
			den: 1_000_000_000,
		};
		let gain = AUDIO_GAIN_INPUT;

		let (upsert_code, _, upsert_err) = edit_raw(
			session_ptr,
			QuercusEditOp::UpsertClipAudioKeyframe,
			&QuercusEditParams {
				a: clip.identity(),
				element: -1,
				input_id: gain.as_ptr(),
				input_id_len: gain.len(),
				rate: inexact,
				x: 2.0,
				kind: 1,
				..Default::default()
			},
		);
		assert_eq!(upsert_code, -1, "inexact upsert must be rejected");
		assert!(!upsert_err.is_empty());

		let (remove_code, _, remove_err) = edit_raw(
			session_ptr,
			QuercusEditOp::RemoveClipAudioKeyframe,
			&QuercusEditParams {
				a: clip.identity(),
				element: -1,
				input_id: gain.as_ptr(),
				input_id_len: gain.len(),
				rate: inexact,
				..Default::default()
			},
		);
		assert_eq!(remove_code, -1, "inexact remove must be rejected");
		assert!(!remove_err.is_empty());

		assert!(!unsafe {
			quercus_editor_remove_clip_audio_keyframe(
				session_ptr,
				clip.identity(),
				-1,
				gain.as_ptr(),
				gain.len(),
				inexact.num,
				inexact.den,
			)
		});

		assert_eq!(snapshot_audio_keyframes(&project, clip), baseline_tracks);
		assert_eq!(quercus_undo::global::count().unwrap(), baseline_undo_count);
		assert_eq!(quercus_undo::global::index().unwrap(), baseline_revision);
		assert!(!lock(&project).modified);
		assert!(events.lock().unwrap().is_empty());

		// Confirm the original 10/1 keyframe is intact with its exact value.
		let guard = lock(&project);
		let keys = clip_behavior(&guard.graph, clip)
			.unwrap()
			.core
			.audio_gain_keyframes
			.keys();
		assert_eq!(keys.len(), 1);
		assert_eq!(keys[0].time, Rational::new(10, 1));
		assert_eq!(keys[0].value, NodeValue::Float(0.75));
		drop(guard);

		assert!(unsafe { quercus_editor_edit_unsubscribe(session_ptr, sub_id) });
		unsafe { quercus_editor_release(session_ptr) };
	}
}
