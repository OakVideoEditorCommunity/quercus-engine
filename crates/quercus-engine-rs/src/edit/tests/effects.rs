//! Effect-chain command and animated-parameter undo regression tests.

use crate::edit::EditCommand;
use crate::effect;
use crate::node::NodeValue;
use std::fs;

use super::{fixture, ok};

#[test]
fn effect_commands_undo_redo_and_static_parameter_roundtrip() {
	let _guard = crate::node::UNDO_SERIAL
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let f = fixture();
	let project = f.session.project();
	let host = project.create_clip().expect("effect host");
	let effect_type = effect::factory_entries()
		.into_iter()
		.find(|entry| entry.flags & effect::NODE_FLAG_VIDEO_EFFECT != 0)
		.expect("video effect")
		.type_id;
	let first = ok(
		&f.session,
		EditCommand::EffectInsert {
			host: host,
			index: 0,
			type_id: effect_type.clone(),
		},
	)
	.primary
	.expect("first effect");
	let second = ok(
		&f.session,
		EditCommand::EffectInsert {
			host: host,
			index: 0,
			type_id: effect_type,
		},
	)
	.primary
	.expect("second effect");
	assert_eq!(project.effect_chain(host), vec![second, first]);

	ok(
		&f.session,
		EditCommand::EffectMove {
			host: host,
			effect: second,
			new_index: 1,
		},
	);
	assert_eq!(project.effect_chain(host), vec![first, second]);
	assert!(crate::node::undo());
	assert_eq!(project.effect_chain(host), vec![second, first]);
	assert!(crate::node::redo());
	assert_eq!(project.effect_chain(host), vec![first, second]);

	ok(
		&f.session,
		EditCommand::SetNodeStandardValue {
			node: first,
			input_id: "enabled_in".into(),
			element: -1,
			value: NodeValue {
				kind: 3,
				num: 0,
				..NodeValue::default()
			},
		},
	);
	assert!(!project.effect_is_enabled(first));
	assert!(crate::node::undo());
	assert!(project.effect_is_enabled(first));
	assert!(crate::node::redo());
	assert!(!project.effect_is_enabled(first));

	ok(
		&f.session,
		EditCommand::EffectSetEnabled {
			effect: first,
			enabled: true,
		},
	);
	assert!(project.effect_is_enabled(first));
	ok(
		&f.session,
		EditCommand::EffectRemove {
			host: host,
			effect: second,
		},
	);
	assert_eq!(project.effect_chain(host), vec![first]);
	assert!(crate::node::undo());
	assert_eq!(project.effect_chain(host), vec![first, second]);
	assert!(crate::node::redo());
	assert_eq!(project.effect_chain(host), vec![first]);
	let _ = fs::remove_file(f.media);
}

#[test]
fn clip_audio_keyframes_read_targets_history_and_exact_values() {
	use crate::editor::KeyframeInterpolation::{Bezier, Hold, Linear};
	use crate::node::{NodeId, redo, undo, undo_count, undo_index};
	use crate::types::Rational;

	let _guard = crate::node::UNDO_SERIAL
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let f = fixture();
	let s = &f.session;
	let clip = f.first;
	for (i, name) in ["volume", "pan", "volume", "eq"].iter().enumerate() {
		assert!(s.add_clip_audio_effect(clip, &format!("org.olivevideoeditor.Olive.{name}"), i));
	}
	let read = |index, input: &str| s.clip_audio_keyframes(clip, index, input).unwrap();
	for (index, input) in [
		(None, "audio_gain"),
		(Some(0), "volume_in"),
		(Some(1), "panning_in"),
	] {
		assert!(read(index, input).is_empty());
	}

	// Insert the out-of-span key first. A round trip through f32 loses precision.
	let start = Rational::new(0, 1);
	let late = Rational::new(1001, 24);
	let t = Rational::new(1001, 30000);
	let handles = ((-0.125, 0.375), (0.625, -0.875));
	for (index, input, time, value, mode) in [
		(None, "audio_gain", late, 1.0000000001, Linear),
		(None, "audio_gain", start, 0.25, Hold),
		(Some(0), "volume_in", t, 1.234567890123, Bezier),
		(Some(1), "panning_in", t, -0.333333333333, Linear),
		(Some(2), "volume_in", t, 2.25, Hold),
	] {
		assert!(s.upsert_clip_audio_keyframe(
			clip, index, input, time, value, mode, handles.0, handles.1
		));
	}
	assert!(s.set_clip_audio_effect_enabled(clip, 0, false));
	assert!(s.set_clip_audio_effect_enabled(clip, 1, false));

	let state = || {
		(
			s.snapshot().revision,
			undo_count(),
			undo_index(),
			s.project().modified(),
		)
	};
	let before = state();
	let gain = read(None, "  audio_gain ");
	assert_eq!(gain.len(), 2);
	assert_eq!((gain[0].time, gain[0].interpolation), (start, Hold));
	assert_eq!((gain[1].time, gain[1].interpolation), (late, Linear));
	assert_eq!(gain[0].value.pod.unwrap().f[0], 0.25);
	assert_eq!(gain[1].value.pod.unwrap().f[0], 1.0000000001);

	let check_effect = |index, input: &str, value, mode| {
		let keys = read(Some(index), input);
		assert_eq!(keys.len(), 1);
		let key = &keys[0];
		assert_eq!(key.time, t);
		let pod = key.value.pod.unwrap();
		assert_eq!(pod.kind, 2);
		assert_eq!(pod.f[0], value);
		assert_eq!(key.interpolation, mode);
		assert_eq!((key.bezier_in, key.bezier_out), handles);
	};
	check_effect(0, " volume_in ", 1.234567890123, Bezier);
	check_effect(1, "panning_in", -0.333333333333, Linear);
	check_effect(2, "volume_in", 2.25, Hold);
	for (node, index, input) in [
		(NodeId::INVALID, None, "audio_gain"),
		(f.source, None, "audio_gain"),
		(clip, Some(4), "volume_in"),
		(clip, Some(usize::MAX), "audio_gain"),
		(clip, None, ""),
		(clip, None, "  "),
		(clip, None, "volume_in"),
		(clip, Some(0), "panning_in"),
		(clip, Some(1), "volume_in"),
		(clip, Some(3), "low_gain_db"),
	] {
		assert!(s.clip_audio_keyframes(node, index, input).is_none());
	}
	assert_eq!(state(), before);

	assert!(s.remove_clip_audio_keyframe(clip, Some(0), "volume_in", t));
	assert!(read(Some(0), "volume_in").is_empty());
	check_effect(2, "volume_in", 2.25, Hold);
	assert!(undo());
	check_effect(0, "volume_in", 1.234567890123, Bezier);
	assert!(redo());
	assert!(read(Some(0), "volume_in").is_empty());
	let _ = fs::remove_file(f.media);
}

#[test]
fn clip_audio_keyframes_command_and_session_helpers_roundtrip() {
	let _guard = crate::node::UNDO_SERIAL
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let f = fixture();
	let clip = f.first;

	// Attach Volume (index 0) and Pan (index 1).
	assert!(
		f.session
			.add_clip_audio_effect(clip, "org.olivevideoeditor.Olive.volume", 0)
	);
	assert!(
		f.session
			.add_clip_audio_effect(clip, "org.olivevideoeditor.Olive.pan", 1)
	);

	// 1. EditCommand::UpsertClipAudioKeyframe (base gain Linear).
	let before = f.session.snapshot().revision;
	let res = ok(
		&f.session,
		EditCommand::UpsertClipAudioKeyframe {
			clip,
			effect_index: None,
			input_id: "audio_gain".into(),
			time: crate::types::Rational::new(0, 1),
			value: 0.75,
			interpolation: crate::editor::KeyframeInterpolation::Linear,
			bezier_in: (0.0, 0.0),
			bezier_out: (0.0, 0.0),
		},
	);
	assert!(res.revision > before);

	// 2. EditCommand::UpsertClipAudioKeyframe (Volume Bezier) and RemoveClipAudioKeyframe.
	ok(
		&f.session,
		EditCommand::UpsertClipAudioKeyframe {
			clip,
			effect_index: Some(0),
			input_id: "volume_in".into(),
			time: crate::types::Rational::new(1, 2),
			value: 1.5,
			interpolation: crate::editor::KeyframeInterpolation::Bezier,
			bezier_in: (-0.2, 0.1),
			bezier_out: (0.2, -0.1),
		},
	);
	ok(
		&f.session,
		EditCommand::RemoveClipAudioKeyframe {
			clip,
			effect_index: Some(0),
			input_id: "volume_in".into(),
			time: crate::types::Rational::new(1, 2),
		},
	);
	assert!(crate::node::undo());
	// Removing again succeeds because undo restored the Volume keyframe.
	ok(
		&f.session,
		EditCommand::RemoveClipAudioKeyframe {
			clip,
			effect_index: Some(0),
			input_id: "volume_in".into(),
			time: crate::types::Rational::new(1, 2),
		},
	);

	// 3. EditorSession convenience helpers (Pan + checked usize -> i32 overflow).
	assert!(f.session.upsert_clip_audio_keyframe(
		clip,
		Some(1),
		"panning_in",
		crate::types::Rational::new(1, 4),
		-0.5,
		crate::editor::KeyframeInterpolation::Hold,
		(0.0, 0.0),
		(0.0, 0.0),
	));
	assert!(f.session.remove_clip_audio_keyframe(
		clip,
		Some(1),
		"panning_in",
		crate::types::Rational::new(1, 4),
	));
	assert!(!f.session.remove_clip_audio_keyframe(
		clip,
		Some(1),
		"panning_in",
		crate::types::Rational::new(1, 4),
	));

	// Overflowing usize effect_index is rejected safely in both helpers and EditCommand.
	let rev_before_err = f.session.snapshot().revision;
	assert!(!f.session.upsert_clip_audio_keyframe(
		clip,
		Some(usize::MAX),
		"volume_in",
		crate::types::Rational::new(0, 1),
		1.0,
		crate::editor::KeyframeInterpolation::Linear,
		(0.0, 0.0),
		(0.0, 0.0),
	));
	assert!(!f.session.remove_clip_audio_keyframe(
		clip,
		Some(usize::MAX),
		"volume_in",
		crate::types::Rational::new(0, 1),
	));
	assert!(
		f.session
			.execute(EditCommand::UpsertClipAudioKeyframe {
				clip,
				effect_index: Some(usize::MAX),
				input_id: "volume_in".into(),
				time: crate::types::Rational::new(0, 1),
				value: 1.0,
				interpolation: crate::editor::KeyframeInterpolation::Linear,
				bezier_in: (0.0, 0.0),
				bezier_out: (0.0, 0.0),
			})
			.is_err()
	);
	assert!(
		f.session
			.execute(EditCommand::UpsertClipAudioKeyframe {
				clip,
				effect_index: None,
				input_id: "audio_gain".into(),
				time: crate::types::Rational::new(0, 0),
				value: 1.0,
				interpolation: crate::editor::KeyframeInterpolation::Linear,
				bezier_in: (0.0, 0.0),
				bezier_out: (0.0, 0.0),
			})
			.is_err()
	);
	assert_eq!(f.session.snapshot().revision, rev_before_err);

	// Remove base gain keyframe via helper.
	assert!(f.session.remove_clip_audio_keyframe(
		clip,
		None,
		"audio_gain",
		crate::types::Rational::new(0, 1),
	));

	let _ = fs::remove_file(f.media);
}
