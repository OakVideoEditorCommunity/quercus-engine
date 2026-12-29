use super::*;

fn cstr_arg(s: &str) -> (*const u8, usize) {
	(s.as_ptr(), s.len())
}

#[test]
fn block_links_read_the_node_link_group() {
	let project = quercus_project_new();
	let (a, b) = unsafe {
		let inner = &*project;
		let mut guard = inner.inner.lock().unwrap();
		let (a_core, a_behavior) = quercus_node::block::clip_create();
		let a = guard.graph.add_node(a_core, a_behavior);
		let (b_core, b_behavior) = quercus_node::block::clip_create();
		let b = guard.graph.add_node(b_core, b_behavior);
		assert!(guard.graph.link(a, b));
		(a.identity(), b.identity())
	};
	unsafe {
		assert_eq!(quercus_block_link_count(project, a), 1);
		assert_eq!(quercus_block_link_count(project, b), 1);
		assert_eq!(quercus_block_link_at(project, a, 0), b);
		assert_eq!(quercus_block_link_at(project, b, 0), a);
		quercus_project_release(project);
	}
}

/// A project with one footage node in the root folder.
fn project_with_footage() -> *mut ProjectHandle {
	let project = quercus_project_new();
	assert!(!project.is_null());
	// Build a footage node through quercus-node directly (the engine's
	// read API is what's under test).
	{
		let inner = unsafe { &*project }.inner.clone();
		let mut g = inner.lock().unwrap();
		let (core, mut behavior) = quercus_node::footage::FootageBehavior::create();
		{
			let b = behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<FootageBehavior>()
				.unwrap();
			b.filename = "/tmp/quercus-node-test.mp4".to_string();
		}
		let id = g.graph.add_node(core, behavior);
		let root = g.root;
		g.graph
			.get_mut(root)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<FolderBehavior>()
			.unwrap()
			.add_child(id);
	}
	project
}

#[test]
fn id_tokens_and_project_basics() {
	assert_eq!(quercus_node_id_invalid(), u32::MAX as u64);
	assert!(!quercus_node_id_is_valid(quercus_node_id_invalid()));

	let project = quercus_project_new();
	unsafe {
		let root = quercus_project_root(project);
		assert!(
			quercus_node_id_is_valid(root),
			"initialized project has a root"
		);
		assert_eq!(quercus_node_kind(project, root), 1, "root is a folder");
		assert_eq!(quercus_folder_child_count(project, root), 0);

		let mut buf = [0u8; 128];
		let n = quercus_node_type_id(project, root, buf.as_mut_ptr(), buf.len());
		assert!(
			std::str::from_utf8(&buf[..n as usize])
				.unwrap()
				.ends_with("folder")
		);
		assert!(quercus_project_filename(project, buf.as_mut_ptr(), buf.len()) >= 0);
		assert!(!quercus_project_modified(project));

		quercus_project_release(project);
	}
}

/// Node labels and sequence introspection through the C ABI.
#[test]
fn node_label_and_sequence_params() {
	// Folder creation is undoable; serialize against the other
	// undo-stack tests.
	let _guard = UNDO_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	unsafe {
		let project = quercus_project_new();
		let root = quercus_project_root(project);
		let (n, nl) = ("Labeled".as_ptr(), 7);
		let folder = quercus_folder_create(project, root, n, nl);
		assert!(quercus_node_id_is_valid(folder));

		let mut buf = [0u8; 64];
		let len = quercus_node_label(project, folder, buf.as_mut_ptr(), buf.len());
		assert_eq!(
			std::str::from_utf8(&buf[..len as usize]).unwrap(),
			"Labeled"
		);
		assert!(quercus_node_set_label(
			project,
			folder,
			"Renamed".as_ptr(),
			7
		));
		let len = quercus_node_label(project, folder, buf.as_mut_ptr(), buf.len());
		assert_eq!(
			std::str::from_utf8(&buf[..len as usize]).unwrap(),
			"Renamed"
		);
		assert_eq!(
			quercus_node_label(project, u64::MAX, buf.as_mut_ptr(), 64),
			-1
		);
		assert!(!quercus_node_set_label(project, u64::MAX, "x".as_ptr(), 1));

		let (s, sl) = ("Seq".as_ptr(), 3);
		let seq = quercus_sequence_create(project, s, sl);
		// A fresh sequence carries the default 29.97 fps video params.
		assert_eq!(
			quercus_sequence_frame_rate(project, seq),
			QuercusRational {
				num: 30000,
				den: 1001
			}
		);
		assert!(quercus_sequence_geometry(
			project,
			seq,
			std::ptr::null_mut(),
			std::ptr::null_mut()
		));
		assert!(quercus_sequence_set_video_params(
			project, seq, 1920, 1080, 24, 1
		));
		assert_eq!(
			quercus_sequence_frame_rate(project, seq),
			QuercusRational { num: 24, den: 1 }
		);
		let (mut w, mut h) = (0, 0);
		assert!(quercus_sequence_geometry(project, seq, &mut w, &mut h));
		assert_eq!((w, h), (1920, 1080));
		assert_eq!(
			quercus_sequence_length(project, seq),
			QuercusRational { num: 0, den: 1 }
		);
		assert!(!quercus_sequence_set_video_params(
			project,
			u64::MAX,
			1,
			1,
			1,
			1
		));

		// Default audio params (48 kHz stereo) + 5.1 round-trip and boundary validation.
		let mut audio = QuercusStreamAudioParams::default();
		assert!(quercus_sequence_audio_params(project, seq, &mut audio));
		assert_eq!(audio.sample_rate, 48_000);
		assert_eq!(audio.channel_layout, 0x3);
		assert!(quercus_sequence_set_audio_params(
			project, seq, 44_100, 0x60F
		));
		assert!(quercus_sequence_audio_params(project, seq, &mut audio));
		assert_eq!(audio.sample_rate, 44_100);
		assert_eq!(audio.channel_layout, 0x60F);

		// Invalid inputs rejected at the C ABI boundary without mutating state or `*out`.
		let sentinel = QuercusStreamAudioParams {
			sample_rate: 99,
			channel_layout: 0x1,
			format: 7,
		};
		let mut out = sentinel;
		assert!(!quercus_sequence_audio_params(
			project,
			seq,
			std::ptr::null_mut()
		));
		assert!(!quercus_sequence_audio_params(
			std::ptr::null(),
			seq,
			&mut out
		));
		assert!(!quercus_sequence_audio_params(project, folder, &mut out));
		assert_eq!(out.sample_rate, sentinel.sample_rate);
		assert_eq!(out.channel_layout, sentinel.channel_layout);
		assert!(!quercus_sequence_set_audio_params(project, seq, 0, 0x60F));
		assert!(!quercus_sequence_set_audio_params(project, seq, -1, 0x60F));
		assert!(!quercus_sequence_set_audio_params(project, seq, 48_000, 0));
		assert!(!quercus_sequence_set_audio_params(
			project,
			seq,
			48_000,
			1u64 << 63
		));
		assert!(!quercus_sequence_set_audio_params(
			project, folder, 48_000, 0x60F
		));
		assert!(!quercus_sequence_set_audio_params(
			std::ptr::null(),
			seq,
			48_000,
			0x60F
		));
		assert!(quercus_sequence_audio_params(project, seq, &mut audio));
		assert_eq!(audio.sample_rate, 44_100);
		assert_eq!(audio.channel_layout, 0x60F);

		quercus_project_release(project);
		assert!(quercus_undo::global::clear().is_ok());
	}
}

#[test]
fn active_project_slot() {
	unsafe {
		quercus_project_set_active(std::ptr::null());
		assert!(quercus_project_active().is_null());

		let project = quercus_project_new();
		quercus_project_set_active(project);
		let active = quercus_project_active();
		assert!(!active.is_null());
		// Same underlying project: the root token matches.
		assert_eq!(quercus_project_root(active), quercus_project_root(project));

		quercus_project_set_active(std::ptr::null());
		assert!(quercus_project_active().is_null());

		quercus_project_release(active);
		quercus_project_release(project);
	}
}

#[test]
fn footage_traversal() {
	let project = project_with_footage();
	unsafe {
		let root = quercus_project_root(project);
		assert_eq!(quercus_folder_child_count(project, root), 1);
		let child = quercus_folder_child_at(project, root, 0);
		assert!(quercus_node_id_is_valid(child));
		assert_eq!(quercus_node_kind(project, child), 2, "footage");

		let mut buf = [0u8; 128];
		let n = quercus_footage_filename(project, child, buf.as_mut_ptr(), buf.len());
		assert_eq!(
			std::str::from_utf8(&buf[..n as usize]).unwrap(),
			"/tmp/quercus-node-test.mp4"
		);

		// Unprobed: zero streams.
		assert_eq!(quercus_footage_total_stream_count(project, child), 0);
		assert!(!quercus_footage_video_params(
			project,
			child,
			0,
			std::ptr::null_mut()
		));

		quercus_project_release(project);
	}
}

#[test]
fn sequence_track_tracklist_traversal() {
	let project = quercus_project_new();
	{
		let inner = unsafe { &*project }.inner.clone();
		let mut g = inner.lock().unwrap();
		// sequence → tracklist(video) → track(video)
		let (seq_core, seq_b) = quercus_node::sequence::SequenceBehavior::create();
		let seq = g.graph.add_node(seq_core, seq_b);
		let (tl_core, tl_b) = quercus_node::track::TrackListBehavior::create();
		let tl = g.graph.add_node(tl_core, tl_b);
		let (tr_core, tr_b) = quercus_node::track::TrackBehavior::create();
		let tr = g.graph.add_node(tr_core, tr_b);

		let tl_b = g
			.graph
			.get_mut(tl)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<TrackListBehavior>()
			.unwrap();
		tl_b.tracks.push(tr);
		let seq_b = g
			.graph
			.get_mut(seq)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<SequenceBehavior>()
			.unwrap();
		seq_b.track_lists.push(tl);
	}
	unsafe {
		let root = quercus_project_root(project);
		let _ = root;
		// find the sequence via graph scan (it is not in the bin)
		// — simpler: the traversal entry points are exercised directly.
		// (sequence id is not discoverable via the folder tree)
		let mut found_seq = 0u64;
		{
			let inner = &*project;
			let g = inner.inner.lock().unwrap();
			for id in g.graph.node_ids() {
				if g.graph.get(id).unwrap().behavior.type_id()
					== "org.olivevideoeditor.Olive.sequence"
				{
					found_seq = id.identity();
				}
			}
		}
		assert_eq!(quercus_sequence_track_list_count(project, found_seq), 1);
		let tl = quercus_sequence_track_list_at(project, found_seq, 0);
		assert_eq!(quercus_tracklist_track_count(project, tl), 1);
		let tr = quercus_tracklist_track_at(project, tl, 0);
		assert_eq!(quercus_track_block_count(project, tr), 0);
		let mut pixels = [7.0f32; 16];
		let mut preview = |track, den, capacity| {
			crate::render::quercus_render_preview_f32(
				project,
				found_seq,
				track,
				crate::coretypes::QuercusRational { num: 0, den },
				2,
				2,
				false,
				pixels.as_mut_ptr(),
				capacity,
			)
		};
		assert_eq!(preview(tr, 1, 15), -1);
		assert_eq!(preview(tr, i64::MIN, 16), -1);
		assert_eq!(preview(tr, 0, 16), -1);
		assert_eq!(preview(tl, 1, 16), -1);
		assert_eq!(preview(tr, 1, 16), 0);
		quercus_project_release(project);
	}
}

#[test]
fn param_reads_and_undo_readonly() {
	let project = project_with_footage();
	unsafe {
		let root = quercus_project_root(project);
		let child = quercus_folder_child_at(project, root, 0);

		// footage has a "file_in" text input — not POD-representable,
		// so the read must fail cleanly (false), not crash.
		let mut out = quercus_node::value::QuercusNodeValue::none();
		let (i, il) = cstr_arg("file_in");
		assert!(!quercus_node_standard_value(
			project, child, i, il, -1, &mut out
		));
		// Unknown input id: false.
		let (i, il) = cstr_arg("no_such_input");
		assert!(!quercus_node_standard_value(
			project, child, i, il, -1, &mut out
		));
		// value_at_time on a static text input: also false (string).
		let (i, il) = cstr_arg("file_in");
		assert!(!quercus_node_value_at_time(
			project,
			child,
			i,
			il,
			-1,
			QuercusRational { num: 0, den: 1 },
			&mut out,
		));

		// Fresh process-wide stack state is whatever the suite left;
		// just verify the calls work.
		let _ = quercus_undo_can_undo();
		let _ = quercus_undo_can_redo();
		assert!(quercus_undo_count() >= 0);
		assert!(quercus_undo_index() >= 0 || quercus_undo_count() == 0);

		quercus_project_release(project);
	}
}

#[test]
fn null_safety_sweep() {
	unsafe {
		let mut buf = [0u8; 64];
		assert_eq!(quercus_node_kind(std::ptr::null(), 1), 0);
		assert_eq!(
			quercus_node_type_id(std::ptr::null(), 1, buf.as_mut_ptr(), 64),
			-1
		);
		assert_eq!(quercus_folder_child_count(std::ptr::null(), 1), 0);
		assert_eq!(
			quercus_folder_child_at(std::ptr::null(), 1, 0),
			QUERCUS_NODE_ID_INVALID
		);
		assert_eq!(
			quercus_footage_filename(std::ptr::null(), 1, buf.as_mut_ptr(), 64),
			-1
		);
		assert_eq!(quercus_footage_duration(std::ptr::null(), 1).den, 0);
		assert_eq!(quercus_sequence_track_list_count(std::ptr::null(), 1), 0);
		assert_eq!(quercus_tracklist_kind(std::ptr::null(), 1), -1);
		assert_eq!(quercus_track_length(std::ptr::null(), 1).num, 0);
		assert_eq!(quercus_block_in(std::ptr::null(), 1).den, 0);
		assert!(!quercus_project_modified(std::ptr::null()));
		assert_eq!(
			quercus_project_root(std::ptr::null()),
			QUERCUS_NODE_ID_INVALID
		);
		quercus_project_release(std::ptr::null());
	}
}

#[test]
fn ofx_sequence_metadata_uses_canonical_geometry() {
	let _guard = UNDO_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	unsafe {
		let p = quercus_project_new();
		let seq = quercus_sequence_create(p, b"S".as_ptr(), 1);
		let mut empty = std::mem::MaybeUninit::uninit();
		assert!(quercus_ofx_sequence_metadata(
			p,
			seq,
			false,
			empty.as_mut_ptr()
		));
		assert_eq!(empty.assume_init().effect_duration, 0.0);
		assert!(quercus_sequence_set_video_params(
			p, seq, 720, 576, 24000, 1001
		));
		with_project_mut(p, |g| {
			let seq = g
				.graph
				.get_mut(NodeId::from_identity(seq).unwrap())
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<SequenceBehavior>()
				.unwrap();
			let v = &mut seq.video_params[0];

			v.offset_x = -4.;
			v.offset_y = 8.;
			seq.last_length = Rational::new(7, 2);
		})
		.unwrap();
		assert!(quercus_sequence_set_pixel_aspect(p, seq, 16, 15));
		assert!(!quercus_sequence_set_pixel_aspect(p, seq, 0, 15));
		assert!(!quercus_sequence_set_pixel_aspect(p, seq, 16, 0));
		let mut out = std::mem::MaybeUninit::uninit();
		assert!(!quercus_ofx_sequence_metadata(
			p,
			seq,
			true,
			std::ptr::null_mut()
		));
		assert!(quercus_ofx_sequence_metadata(
			p,
			seq,
			true,
			out.as_mut_ptr()
		));
		let mut m = out.assume_init();
		assert_eq!(
			(m.width, m.height, m.offset_x, m.offset_y),
			(768., 576., -4., 8.)
		);
		assert_eq!(
			(m.frame_rate, m.pixel_aspect_ratio, m.effect_duration),
			(24000. / 1001., 16. / 15., 3.5)
		);
		assert!(m.interactive);
		let before = m;
		assert!(!quercus_ofx_sequence_metadata(
			p,
			quercus_project_root(p),
			false,
			&mut m
		));
		assert!(!quercus_ofx_sequence_metadata(
			std::ptr::null(),
			seq,
			false,
			&mut m
		));
		assert_eq!(before, m);
		quercus_project_release(p);
		quercus_undo::global::clear().unwrap();
	}
}

#[test]
fn reversed_clip_flag_is_independent_of_speed() {
	let p = quercus_project_new();
	unsafe {
		let id = {
			let mut guard = (*p).inner.lock().unwrap();
			let (core, behavior) = quercus_node::block::clip_create();
			let id = guard.graph.add_node(core, behavior);
			let entry = guard.graph.get_mut(id).unwrap();
			entry
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<quercus_node::block::ClipBlockBehavior>()
				.unwrap()
				.core
				.reversed = true;
			id.identity()
		};
		assert!(quercus_block_reversed(p, id));
		assert_eq!(quercus_block_speed(p, id), 1.);
		assert!(!quercus_block_reversed(p, 0));
		quercus_project_release(p);
	}
}

#[test]
fn video_length_tracks_video_ordinal_not_longest_stream() {
	let project = project_with_footage();
	unsafe {
		let root = quercus_project_root(project);
		let child = quercus_folder_child_at(project, root, 0);
		{
			let mut guard = (*project).inner.lock().unwrap();
			let entry = guard.graph.get_mut(node_id(child).unwrap()).unwrap();
			let footage = entry
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<FootageBehavior>()
				.unwrap();
			for (index, seconds) in [30, 2, 10, 0].into_iter().enumerate() {
				footage.streams.push(quercus_node::footage::StreamInfo {
					index: index as i32,
					is_video: index != 0,
					video: None,
					audio: None,
					duration: quercus_core::Rational::new(seconds, 1),
				});
			}
		}
		assert_eq!(quercus_footage_video_length(project, child).num, 10);
		let unknown = quercus_footage_video_stream_length(project, child, 2);
		assert_eq!((unknown.num, unknown.den), (0, 1));
		assert_eq!(
			quercus_footage_video_stream_length(project, child, 0).num,
			2
		);
		assert_eq!(
			quercus_footage_video_stream_length(project, child, 1).num,
			10
		);
		assert_eq!(
			quercus_footage_video_stream_length(project, child, 3).den,
			0
		);
		assert_eq!(
			quercus_footage_video_stream_length(project, child, -1).den,
			0
		);
		quercus_project_release(project);
	}
}

#[test]
fn render_copy_keeps_viewer_ids_after_deletion() {
	let project = quercus_project_new();
	assert!(!project.is_null());
	// SAFETY: both handles stay live until their respective releases.
	unsafe {
		let hole = {
			let mut p = (*project).inner.lock().unwrap();
			let (core, behavior) = quercus_node::block::clip_create();
			p.graph.add_node(core, behavior)
		};
		let (name, len) = cstr_arg("Export");
		let viewer = quercus_sequence_create(project, name, len);
		(*project)
			.inner
			.lock()
			.unwrap()
			.graph
			.remove_node(hole)
			.unwrap();
		let copy = quercus_project_deep_copy(project);
		assert!(!copy.is_null());
		quercus_project_release(project);
		let (mut width, mut height) = (0, 0);
		assert!(quercus_sequence_geometry(
			copy,
			viewer,
			&mut width,
			&mut height
		));
		assert!(width > 0 && height > 0);
		quercus_project_release(copy);
	}
}
