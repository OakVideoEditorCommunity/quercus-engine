//! Execute one strongly typed semantic command against a live editor session.
//!
//! This module is deliberately the only command dispatcher. The C ABI converts
//! its native parameters into [`EditCommand`], while the SDK performs the same
//! mapping in Rust. Both paths arrive here, so undo grouping, current-sequence
//! selection, validation and result construction cannot drift apart.
//!
//! # Conventions
//!
//! * `project` is the session's only live project, never a reloaded copy.
//! * `sequence` is captured from `current_sequence` once per command. Clip and
//!   timeline operations that do not take an explicit sequence use this value.
//! * IDs cross the boundary as generational `u64` tokens and are validated by
//!   [`id`]/[`ids`]. Invalid IDs return an error before the edit is attempted.
//! * `primary`, `many`, `value` and `empty` keep result shapes consistent; they
//!   do not execute commands or alter the undo stack.
//! * Domain helpers in `editor_commands` own the actual undo semantics. This
//!   dispatcher must not wrap every operation in another undo group.

use crate::effect;
use crate::node;
use quercus_core::TimeRange;
use quercus_node::id::NodeId;
use quercus_node::keyframe;
use quercus_timeline::marker;
use quercus_timeline::workarea;
use std::path;

use crate::editor::SessionState;
use crate::editor_commands as ops;

use super::{EditCommand, EditResult, WireClipboardClip, WireRational, id, track_kind};

fn ids(raw: &[u64]) -> Result<Vec<NodeId>, String> {
	raw.iter().map(|&raw| id(raw)).collect()
}

/// Wire interpolation discriminant (`0` Hold, `1` Linear, `2` Bezier),
/// intentionally separate from project-XML serialization codes.
struct WireInterpolation(keyframe::Interpolation);

impl TryFrom<i32> for WireInterpolation {
	type Error = String;

	fn try_from(raw: i32) -> Result<Self, Self::Error> {
		match raw {
			0 => Ok(Self(keyframe::Interpolation::Hold)),
			1 => Ok(Self(keyframe::Interpolation::Linear)),
			2 => Ok(Self(keyframe::Interpolation::Bezier)),
			_ => Err(format!("invalid keyframe interpolation: {raw}")),
		}
	}
}

/// Decodes the ABI effect-index slot (`-1` = base clip gain, `>= 0` = effect
/// chain index, `< -1` = invalid).
fn clip_audio_effect_index(raw: i32) -> Result<Option<usize>, String> {
	if raw == -1 {
		Ok(None)
	} else if raw >= 0 {
		Ok(Some(raw as usize))
	} else {
		Err(format!("audio keyframe: invalid effect index {raw}"))
	}
}

/// Validates a wire rational time for clip audio keyframes before converting
/// to [`quercus_core::Rational`], rejecting non-positive denominators,
/// negative values, and `i64` fractions that [`quercus_core::Rational`] can
/// only represent approximately (preventing silent collision with a different
/// keyframe timestamp).
fn clip_audio_keyframe_time(raw: WireRational) -> Result<quercus_core::Rational, String> {
	if raw.den <= 0 {
		return Err("audio keyframe: time denominator must be > 0".into());
	}
	if raw.num < 0 {
		return Err("audio keyframe: time must be >= 0".into());
	}
	let r = raw.native();
	if r.is_nan()
		|| r.denominator() <= 0
		|| r.numerator() < 0
		|| i128::from(raw.num) * i128::from(r.denominator())
			!= i128::from(r.numerator()) * i128::from(raw.den)
	{
		return Err(format!(
			"audio keyframe: time {}/{} cannot be represented exactly",
			raw.num, raw.den
		));
	}
	Ok(r)
}

/// Converts an operation that creates one node into the common result shape.
/// The `?` is intentional: failed creation returns no ID and no result object.
fn primary(value: Result<NodeId, String>) -> Result<EditResult, String> {
	Ok(EditResult {
		primary: Some(value?.identity()),
		..EditResult::default()
	})
}

/// Converts multi-node results (linked placement, paste, duplicate, nesting).
/// IDs are returned in domain order so callers can map them back to requests.
fn many(value: Result<Vec<NodeId>, String>) -> Result<EditResult, String> {
	Ok(EditResult {
		ids: value?.into_iter().map(|id| id.identity()).collect(),
		..EditResult::default()
	})
}

/// Converts count/index results such as AddTrack and AddDefaultTransition.
fn value(result: Result<usize, String>) -> Result<EditResult, String> {
	Ok(EditResult {
		value: result? as i64,
		..EditResult::default()
	})
}

/// Converts a mutation with no direct return value. `revision` is filled in
/// by the ABI wrapper after execution, not guessed here.
fn empty(result: Result<(), String>) -> Result<EditResult, String> {
	result.map(|()| EditResult::default())
}

/// Executes `command` once and propagates domain errors unchanged.
///
/// Atomicity and undo grouping are the domain command's contract; this layer
/// never reports success after a failed operation and never replays a command
/// to make output buffers fit.
pub(crate) struct ExecuteOutcome {
	pub(crate) result: Result<EditResult, String>,
	pub(crate) committed: bool,
	pub(crate) actions: Vec<ops::parameters::DeferredParameterAction>,
}

pub(crate) fn execute(session: &mut SessionState, command: EditCommand) -> ExecuteOutcome {
	let revision = quercus_undo::global::edit_revision();
	let (result, actions) = ops::parameters::defer_actions(|| execute_inner(session, command));
	let committed = quercus_undo::global::edit_revision() != revision;
	ExecuteOutcome {
		result,
		committed,
		actions,
	}
}

fn execute_inner(session: &mut SessionState, command: EditCommand) -> Result<EditResult, String> {
	let project = &session.project;
	let sequence = session.current_sequence;
	match command {
		// ---- tracks and project/sequence structure ------------------------
		EditCommand::AddTrack { kind } => {
			let kind = track_kind(kind)?;
			let index = ops::add_track(project, sequence, kind)?;
			let guard = project.lock().unwrap_or_else(|e| e.into_inner());
			let track = ops::track_ids(&guard.graph, sequence, kind)
				.get(index)
				.copied();
			Ok(EditResult {
				primary: track.map(|id| id.identity()),
				value: index as i64,
				..EditResult::default()
			})
		}
		EditCommand::RemoveTrack { track } => empty(ops::remove_track(project, id(track)?)),
		EditCommand::SetTrackHeight { track, height } => {
			ops::set_track_height(project, id(track)?, height);
			Ok(EditResult::default())
		}
		EditCommand::SetTrackMuted { track, muted } => {
			empty(ops::set_track_muted(project, id(track)?, muted))
		}
		EditCommand::SetTrackSolo { track, solo } => {
			empty(ops::set_track_solo(project, id(track)?, solo))
		}
		EditCommand::SetTrackLocked { track, locked } => {
			empty(ops::set_track_locked(project, id(track)?, locked))
		}
		EditCommand::CreateSequence {
			// All four format fields are either present or absent. Mixing a
			// custom width with default rate/interlacing would be ambiguous,
			// so reject it rather than silently inventing parameters.
			name,
			width,
			height,
			rate,
			interlaced,
		} => {
			let params = match (width, height, rate, interlaced) {
				(Some(width), Some(height), Some(rate), Some(interlaced)) => {
					Some((width, height, rate.native(), interlaced))
				}
				(None, None, None, None) => None,
				_ => return Err("sequence params must be all present or all absent".into()),
			};
			let id = ops::create_sequence_edit(project, || {
				Ok(ops::create_sequence_with_params(project, &name, params))
			})?;
			session.select_sequence(id);
			Ok(EditResult {
				primary: Some(id.identity()),
				..EditResult::default()
			})
		}
		EditCommand::SetSequenceParameters {
			sequence,
			name,
			width,
			height,
			rate,
			interlaced,
		} => empty(ops::set_sequence_parameters(
			project,
			id(sequence)?,
			&name,
			width,
			height,
			rate.native(),
			interlaced,
		)),
		EditCommand::SetSequencePlayhead { sequence, time } => {
			// Playhead writes are not undoable edits, matching viewer seek.
			ops::sequence_set_playhead(project, id(sequence)?, time.native());
			Ok(EditResult::default())
		}
		EditCommand::CreateFolder { name } => primary(ops::create_folder(project, &name)),
		EditCommand::CreateTextFootage => primary(ops::create_text_footage_node(project)),
		EditCommand::ImportFootage { path } => {
			primary(ops::import_footage(project, path::Path::new(&path)))
		}
		EditCommand::EnsureSequencesMounted => {
			ops::ensure_sequences_mounted(project);
			Ok(EditResult::default())
		}
		EditCommand::ReprobeUnprobedFootage => {
			ops::reprobe_unprobed_footage(project);
			Ok(EditResult::default())
		}
		EditCommand::CreateAdjustmentLayer {
			track,
			in_ts,
			out_ts,
		} => primary(ops::create_adjustment_layer(
			project,
			sequence,
			id(track)?,
			in_ts,
			out_ts,
		)),
		EditCommand::PlaceFootageClip {
			footage,
			kind,
			track_index,
			in_ts,
			out_ts,
			media_in_ts,
		} => primary(ops::place_footage_clip(
			project,
			sequence,
			id(footage)?,
			track_kind(kind)?,
			track_index,
			in_ts,
			out_ts,
			media_in_ts,
		)),
		EditCommand::PlaceNestedSequenceClip {
			source,
			track_index,
			in_ts,
			out_ts,
		} => primary(ops::place_nested_sequence_clip(
			project,
			sequence,
			id(source)?,
			track_index,
			in_ts,
			out_ts,
		)),
		EditCommand::PlaceTextClip {
			text,
			track_index,
			in_ts,
			out_ts,
		} => primary(ops::place_text_clip(
			project,
			sequence,
			id(text)?,
			track_index,
			in_ts,
			out_ts,
		)),
		EditCommand::PlaceGeneratorClip {
			generator,
			track_index,
			in_ts,
			out_ts,
		} => primary(ops::place_generator_clip(
			project,
			sequence,
			id(generator)?,
			track_index,
			in_ts,
			out_ts,
		)),
		EditCommand::PlaceFootageClipsLinked {
			// A/V drops are one undo entry. Placement tuples retain their
			// caller-provided order; `many` preserves the created clip order.
			footage,
			placements,
			in_ts,
			out_ts,
			media_in_ts,
		} => {
			let placements = placements
				.into_iter()
				.map(|(kind, index)| Ok((track_kind(kind)?, index)))
				.collect::<Result<Vec<_>, String>>()?;
			many(ops::place_footage_clips_linked(
				project,
				sequence,
				id(footage)?,
				&placements,
				in_ts,
				out_ts,
				media_in_ts,
			))
		}
		EditCommand::AddTransitionAtSeam {
			previous,
			next,
			half,
		} => primary(ops::add_transition_at_seam(
			project,
			id(previous)?,
			id(next)?,
			half.native(),
		)),
		EditCommand::AddTransitionAtEdge {
			clip,
			start_edge,
			length,
		} => primary(ops::add_transition_at_edge(
			project,
			id(clip)?,
			start_edge,
			length.native(),
		)),
		EditCommand::AddDefaultTransition { clips, half } => value(ops::add_default_transition(
			project,
			sequence,
			&ids(&clips)?,
			half.native(),
		)),
		EditCommand::SetTransitionLength {
			clip,
			start_edge,
			// `frame` is the minimum wedge width, `length` is the requested
			// width. The domain clamps to the clip length and returns the
			// actual width, which must reach the caller unchanged.
			frame,
			length,
		} => {
			let clamped = ops::set_transition_length(
				project,
				id(clip)?,
				start_edge,
				frame.native(),
				length.native(),
			)?;
			Ok(EditResult {
				rational: Some(WireRational {
					num: clamped.numerator(),
					den: clamped.denominator(),
				}),
				..EditResult::default()
			})
		}
		EditCommand::SplitClip { clip, time_ts } => {
			primary(ops::split_clip(project, id(clip)?, time_ts))
		}
		EditCommand::SplitClipsPreservingLinks { clips, time_ts } => empty(
			ops::split_clips_preserving_links(project, &ids(&clips)?, time_ts),
		),
		EditCommand::TrimClip {
			clip,
			new_in_ts,
			new_out_ts,
		} => empty(ops::trim_clip(project, id(clip)?, new_in_ts, new_out_ts)),
		EditCommand::RippleTrimClip {
			clip,
			start_edge,
			new_frame,
		} => empty(ops::ripple_trim_clip(
			project,
			id(clip)?,
			start_edge,
			new_frame,
		)),
		EditCommand::RollEdit {
			track,
			a,
			b,
			new_frame,
		} => empty(ops::roll_edit(
			project,
			id(track)?,
			id(a)?,
			id(b)?,
			new_frame,
		)),
		EditCommand::SlideClip { clip, new_start } => {
			empty(ops::slide_clip(project, id(clip)?, new_start))
		}
		EditCommand::SlipClip { clip, new_media_in } => {
			empty(ops::slip_clip(project, id(clip)?, new_media_in))
		}
		EditCommand::MoveClip { clip, new_in_ts } => {
			empty(ops::move_clip(project, id(clip)?, new_in_ts))
		}
		EditCommand::MoveClipToTrack {
			clip,
			track,
			new_in_ts,
		} => empty(ops::move_clip_to_track(
			project,
			id(clip)?,
			id(track)?,
			new_in_ts,
		)),
		EditCommand::MoveClipWithLinks {
			// `None` means move on the current track; `Some(id)` is a real
			// destination track, not the invalid-ID sentinel.
			clip,
			track,
			new_in_ts,
			linked,
		} => {
			let track = match track {
				Some(track) => Some(id(track)?),
				None => None,
			};
			empty(ops::move_clip_with_links(
				project,
				id(clip)?,
				track,
				new_in_ts,
				&ids(&linked)?,
			))
		}
		EditCommand::SetClipsLinked { clips, linked } => {
			empty(ops::set_clips_linked(project, &ids(&clips)?, linked))
		}
		EditCommand::DeleteClip { clip } => empty(ops::delete_clip(project, id(clip)?)),
		EditCommand::RippleDeleteClip { clip } => {
			empty(ops::ripple_delete_clip(project, id(clip)?))
		}
		EditCommand::DeleteArea {
			in_ts,
			out_ts,
			ripple,
		} => empty(ops::delete_area(project, sequence, in_ts, out_ts, ripple)),
		EditCommand::RollClipEdgeTo {
			clip,
			at_in,
			frame_ts,
		} => empty(ops::roll_clip_edge_to(project, id(clip)?, at_in, frame_ts)),
		EditCommand::MarkerAdd { time, name, color } => {
			// Session auxiliaries are already native Arc values. Constructing
			// a temporary CHandle here previously caused a segfault, so the
			// undo command is created directly with `new_arc`.
			let time = time.native();
			if session
				.markers
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.get_marker_at_time(time)
				.is_some()
			{
				return Err("a marker already exists at that time".into());
			}
			empty(ops::push_command(
				marker::MarkerAddCommand::new_arc(
					session.markers.clone(),
					TimeRange::new(time, time),
					&name,
					color,
				)
				.to_command(),
				"Add Marker",
			))
		}
		EditCommand::MarkerRemove { time } => {
			// Removing a missing marker is an error. As with add, the marker
			// list is read under its own lock and the lock is released before
			// the undo command executes.
			let time = time.native();
			let list = session.markers.lock().unwrap_or_else(|e| e.into_inner());
			let Some(index) = (0..list.size()).find(|&index| {
				list.at(index)
					.is_some_and(|marker| marker.time.in_() == time)
			}) else {
				return Err("no marker at that time".into());
			};
			drop(list);
			empty(ops::push_command(
				marker::MarkerRemoveCommand::new_arc(session.markers.clone(), index).to_command(),
				"Remove Marker",
			))
		}
		EditCommand::WorkareaSet { enabled, range } => {
			// Preview writes during a ruler drag are deliberately not pushed
			// to undo history. The drag commit uses WorkareaSetUndoable below.
			let mut workarea = session.workarea.lock().unwrap_or_else(|e| e.into_inner());
			workarea.enabled = enabled;
			workarea.range = range.native();
			drop(workarea);
			Ok(EditResult::default())
		}
		EditCommand::WorkareaSetUndoable {
			// Enabled and range form one undo entry. `old_range` belongs to
			// the drag start, not necessarily to the currently previewed range.
			enabled,
			range,
			old_range,
		} => empty(ops::push_multi_command(
			vec![
				workarea::WorkareaSetEnabledCommand::new_arc(session.workarea.clone(), enabled)
					.to_command(),
				workarea::WorkareaSetRangeCommand::new_with_old_arc(
					session.workarea.clone(),
					range.native(),
					old_range.native(),
				)
				.to_command(),
			],
			"Set Workarea",
		)),
		EditCommand::CreateNode {
			context,
			type_id,
			x,
			y,
		} => primary(effect::create_impl(project, id(context)?, &type_id, x, y)),
		EditCommand::RemoveNode { node } => empty(ops::remove_node(project, id(node)?)),
		EditCommand::Connect { from, to, input_id } => empty(ops::push_command(
			ops::connect_command(project, id(from)?, id(to)?, &input_id)?,
			"Connect Nodes",
		)),
		EditCommand::Disconnect { to, input_id } => empty(ops::push_command(
			ops::disconnect_command(project, id(to)?, &input_id)?,
			"Disconnect Nodes",
		)),
		EditCommand::SetContextPosition {
			node,
			context,
			x,
			y,
		} => empty(ops::push_command(
			ops::set_context_position_command(project, id(node)?, id(context)?, x, y)?,
			"Move Node",
		)),
		EditCommand::CopyClips { clips } => {
			// Clipboard ownership belongs to the session, not the project or
			// an AppEngine widget. A copy also returns an owned DTO snapshot;
			// a later paste uses the same session clipboard.
			let selection = ids(&clips)?;
			crate::ofx::host::sync_private_data(project, Some(&selection))?;
			let copied = ops::copy_clips(project, &selection);
			if copied.len() != selection.len() {
				return Err("Some selected clips cannot be copied".into());
			}
			session.clipboard = copied;
			Ok(EditResult {
				clipboard: session
					.clipboard
					.iter()
					.cloned()
					.map(WireClipboardClip::wire)
					.collect(),
				..EditResult::default()
			})
		}
		EditCommand::PasteClips {
			playhead_ts,
			target_track,
		} => {
			let target = if target_track == 0 {
				NodeId::INVALID
			} else {
				NodeId::from_identity(target_track).ok_or("Missing target track")?
			};
			let items = ops::retarget_clipboard(project, sequence, &session.clipboard, target)?;
			many(ops::paste_clips(project, sequence, &items, playhead_ts))
		}
		EditCommand::SetBlocksEnabled { clips, enabled } => {
			empty(ops::set_blocks_enabled(project, &ids(&clips)?, enabled))
		}
		EditCommand::SetClipsSpeed { clips, speed } => {
			empty(ops::set_clips_speed(project, &ids(&clips)?, speed))
		}
		EditCommand::RenameBlocks { clips, name } => {
			empty(ops::rename_blocks(project, &ids(&clips)?, &name))
		}
		EditCommand::DuplicateClips { clips } => {
			crate::ofx::host::sync_private_data(project, Some(&ids(&clips)?))?;
			many(ops::duplicate_clips(project, sequence, &ids(&clips)?))
		}
		EditCommand::PasteClipsInsert {
			playhead_ts,
			target_track,
		} => {
			let target = if target_track == 0 {
				NodeId::INVALID
			} else {
				NodeId::from_identity(target_track).ok_or("Missing target track")?
			};
			let items = ops::retarget_clipboard(project, sequence, &session.clipboard, target)?;
			many(ops::paste_clips_insert(
				project,
				sequence,
				&items,
				playhead_ts,
			))
		}
		EditCommand::NestClips { clips } => {
			primary(ops::nest_clips(project, sequence, &ids(&clips)?))
		}
		EditCommand::EffectInsert {
			host,
			index,
			type_id,
		} => primary(effect::insert_impl(project, id(host)?, index, &type_id)),
		EditCommand::EffectRemove { host, effect } => {
			empty(effect::remove_impl(project, id(host)?, id(effect)?))
		}
		EditCommand::EffectMove {
			host,
			effect,
			new_index,
		} => empty(effect::move_impl(
			project,
			id(host)?,
			id(effect)?,
			new_index,
		)),
		EditCommand::EffectSetEnabled { effect, enabled } => {
			empty(effect::set_enabled_impl(project, id(effect)?, enabled))
		}
		EditCommand::SetNodeStandardValue {
			node,
			input_id,
			element,
			value,
		} => empty(node::set_standard_value_impl(
			project,
			id(node)?,
			&input_id,
			element,
			value,
		)),
		EditCommand::UpsertNodeKeyframe {
			node,
			input_id,
			element,
			time,
			value,
			interpolation,
			bezier_in,
			bezier_out,
		} => {
			let interpolation = WireInterpolation::try_from(interpolation)?.0;
			empty(ops::upsert_keyframe(
				project,
				id(node)?,
				&input_id,
				element,
				time.native(),
				value,
				interpolation,
				bezier_in,
				bezier_out,
			))
		}
		EditCommand::SetNodeExtrapolation {
			node,
			input_id,
			element,
			pre,
			post,
		} => empty(ops::set_extrapolation(
			project,
			id(node)?,
			&input_id,
			element,
			pre,
			post,
		)),
		EditCommand::RemoveNodeKeyframe {
			node,
			input_id,
			element,
			time,
		} => empty(ops::remove_keyframe(
			project,
			id(node)?,
			&input_id,
			element,
			time.native(),
		)),
		EditCommand::SetNodeValueAtTime {
			node,
			input_id,
			element,
			time,
			value,
		} => empty(ops::set_value_at_time(
			project,
			id(node)?,
			&input_id,
			element,
			time.native(),
			value,
		)),
		EditCommand::PushNodeButton { node, input_id } => {
			empty(ops::push_button(project, id(node)?, &input_id))
		}
		EditCommand::SetNodeTextValue {
			node,
			input_id,
			element,
			value,
		} => empty(ops::set_text_value(
			project,
			id(node)?,
			&input_id,
			element,
			&value,
		)),
		EditCommand::ReplaceFootage { footage, path } => empty(ops::replace_footage(
			project,
			id(footage)?,
			path::Path::new(&path),
		)),
		EditCommand::AlignMulticamAudio { clip } => {
			empty(ops::align_multicam_audio(project, id(clip)?))
		}
		EditCommand::SetAudioRouting { node, gains } => {
			empty(ops::set_audio_routing(project, id(node)?, gains))
		}
		EditCommand::MoveEntry { node, folder } => {
			empty(ops::move_entry(project, id(node)?, id(folder)?))
		}
		EditCommand::DeleteEntry { node } => empty(ops::delete_entry(project, id(node)?)),
		EditCommand::SetFootageProxyParams { footage, params } => empty(
			ops::set_footage_proxy_params(project, id(footage)?, Some(params)),
		),
		EditCommand::ClearFootageProxyParams { footage } => {
			empty(ops::set_footage_proxy_params(project, id(footage)?, None))
		}
		EditCommand::CreateSequenceFromFootage { footage, name } => {
			primary(ops::create_sequence_edit(project, || {
				ops::create_sequence_from_footage(project, id(footage)?, &name)
			}))
		}
		EditCommand::DeleteProxy { footage } => {
			if session.proxy_tasks.contains_key(&footage) {
				return Err("cannot delete a proxy while it is generating".into());
			}
			empty(ops::delete_proxy(project, id(footage)?))
		}
		EditCommand::SetProxyEnabled { footage, enabled } => {
			empty(ops::set_proxy_enabled(project, id(footage)?, enabled))
		}
		EditCommand::SetMulticamEnabled { clips, enabled } => {
			empty(ops::set_multicam_enabled(project, &ids(&clips)?, enabled))
		}
		EditCommand::SwitchMulticam {
			clip,
			source,
			split_clip,
			playhead,
		} => empty(ops::switch_multicam(
			project,
			id(clip)?,
			source,
			split_clip,
			playhead.native(),
		)),
		EditCommand::CreateMulticamWithHost {
			width,
			height,
			rate,
			interlaced,
			angles,
			offsets,
			name,
		} => {
			if width <= 0 || height <= 0 || rate.num <= 0 || rate.den <= 0 {
				return Err("Invalid camera destination format".into());
			}
			let host = ops::create_multicam_with_host(
				project,
				(width, height, rate.native(), interlaced),
				&ids(&angles)?,
				&offsets,
				&name,
			)?;
			session.select_sequence(host);
			Ok(EditResult {
				primary: Some(host.identity()),
				..EditResult::default()
			})
		}
		EditCommand::CreateMulticamSequence {
			host_sequence,
			angles,
			offsets,
			name,
		} => {
			let result = ops::create_multicam_sequence(
				project,
				id(host_sequence)?,
				&ids(&angles)?,
				&offsets,
				&name,
			)?;
			Ok(EditResult {
				primary: Some(result.source_sequence.identity()),
				ids: vec![result.host_clip.identity()],
				..EditResult::default()
			})
		}
		EditCommand::UpsertClipAudioKeyframe {
			clip,
			effect_index,
			input_id,
			time,
			value,
			interpolation,
			bezier_in,
			bezier_out,
		} => empty(ops::upsert_clip_audio_keyframe(
			project,
			id(clip)?,
			clip_audio_effect_index(effect_index)?,
			&input_id,
			clip_audio_keyframe_time(time)?,
			value,
			WireInterpolation::try_from(interpolation)?.0,
			bezier_in,
			bezier_out,
		)),
		EditCommand::RemoveClipAudioKeyframe {
			clip,
			effect_index,
			input_id,
			time,
		} => empty(ops::remove_clip_audio_keyframe(
			project,
			id(clip)?,
			clip_audio_effect_index(effect_index)?,
			&input_id,
			clip_audio_keyframe_time(time)?,
		)),
	}
}
