//! Caption transactions on the sequence's normal Subtitle track list.
use super::EditorSessionHandle;
use crate::{codec::str_arg, editor_commands as ops};
use quercus_node::{
	graph::Graph,
	id::NodeId,
	node::NodeCore,
	track::{TrackBehavior, TrackListBehavior, TrackType},
};
use std::collections::HashMap;

fn read(g: &Graph, seq: NodeId) -> Option<Captions> {
	ops::sequence_behavior(g, seq)?;
	let mut doc = Captions::default();
	for id in ops::track_ids(g, seq, TrackType::Subtitle) {
		let node = ops::track_behavior(g, id)?;
		let mut track = node.captions.clone()?;
		track.visible = !node.muted;
		track.locked = node.locked;
		let label = &g.get(id)?.core.label;
		if !label.is_empty() {
			track.name = label.clone()
		}
		doc.tracks.push(track);
	}
	Some(doc)
}
use quercus_captions::Captions;

/// Read native caption tracks as version 1 JSON. Returns the byte count
/// excluding NUL, or -1 for an invalid sequence.
/// # Safety
/// Supply a live editor and a writable buffer of buf_len bytes or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_captions_v1(
	session: *const EditorSessionHandle,
	sequence: u64,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let (Some(s), Some(seq)) = (unsafe { session.as_ref() }, NodeId::from_identity(sequence))
	else {
		return -1;
	};
	let p = s.project();
	let guard = ops::lock(&p);
	let Some(doc) = read(&guard.graph, seq) else {
		return -1;
	};
	crate::codec::copy_str_out(&doc.encode(), buf, buf_len)
}

/// Replace the expected caption document in one undoable editor command.
/// # Safety
/// Serialize edits on the editor thread. Supply a live session and two
/// readable UTF-8 JSON buffers of their respective lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_replace_captions_v1(
	session: *const EditorSessionHandle,
	sequence: u64,
	old: *const u8,
	old_len: usize,
	new_doc: *const u8,
	new_len: usize,
) -> bool {
	unsafe { replace(session, sequence, old, old_len, new_doc, new_len, vec![]) }
}
unsafe fn replace(
	session: *const EditorSessionHandle,
	sequence: u64,
	old: *const u8,
	old_len: usize,
	new_doc: *const u8,
	new_len: usize,
	items: Vec<LegacyText>,
) -> bool {
	let (Some(s), Some(seq), Some(before), Some(after)) = (
		unsafe { session.as_ref() },
		NodeId::from_identity(sequence),
		unsafe { str_arg(old, old_len) },
		unsafe { str_arg(new_doc, new_len) },
	) else {
		return false;
	};
	let (Ok(before), Ok(after)) = (
		Captions::decode(before.as_bytes()),
		Captions::decode(after.as_bytes()),
	) else {
		return false;
	};
	let p = s.project();
	if !items.is_empty() {
		let mut originals = std::collections::HashSet::new();
		if !items.iter().all(|item| originals.insert(item.clip)) {
			return false;
		}
		let mut expected = items
			.iter()
			.map(|item| (item.start, item.end, item.text.as_str()))
			.collect::<Vec<_>>();
		let mut added = vec![];
		if after.tracks.len() < before.tracks.len() {
			return false;
		}
		for (i, t) in after.tracks.iter().enumerate() {
			let mut preserved = t.clone();
			let mut old = before
				.tracks
				.get(i)
				.into_iter()
				.flat_map(|t| &t.cues)
				.peekable();
			preserved.cues.retain(|c| {
				if old.peek() == Some(&c) {
					old.next();
					true
				} else {
					added.push((c.start, c.end, c.text.clone()));
					false
				}
			});
			if before.tracks.get(i).is_some_and(|t| t != &preserved) {
				return false;
			}
		}
		expected.sort_unstable();
		added.sort_unstable();
		if !expected
			.into_iter()
			.eq(added.iter().map(|(a, b, t)| (*a, *b, t.as_str())))
		{
			return false;
		}
	}
	if before.check_edit(&after).is_err() {
		return false;
	}
	quercus_undo::global::push_prepared("Edit Captions", || {
		use quercus_undo::error::Error;
		if read(&ops::lock(&p).graph, seq).as_ref() != Some(&before) {
			return Err(Error::State);
		}
		{
			let guard = ops::lock(&p);
			for item in &items {
				if legacy(&guard.graph, seq, item.clip).as_ref() != Some(item) {
					return Err(Error::State);
				}
			}
		}
		if before == after {
			return Ok(None);
		}
		let list =
			ops::find_or_create_track_list(&p, seq, TrackType::Subtitle).ok_or(Error::Invalid)?;
		// Keep detached nodes for redo, retaining graph identities and heights.
		let detached = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
		let reservation = std::sync::Arc::new(());
		let write = |doc: Captions, enabled: bool| {
			let reservation = reservation.clone();
			let items = items.clone();
			let project = p.clone();
			let detached = detached.clone();
			move || {
				let mut saved = detached.lock().unwrap_or_else(|e| e.into_inner());
				let mut guard = ops::lock(&project);
				let g = &mut guard.graph;
				for item in &items {
					ops::with_block_core_mut(g, NodeId::from_identity(item.clip).unwrap(), |c| {
						c.enabled = enabled
					});
				}
				let mut existing = HashMap::new();
				for id in ops::track_ids(g, seq, TrackType::Subtitle) {
					if let Some(t) = ops::track_behavior(g, id).and_then(|n| n.captions.as_ref()) {
						existing.insert(t.id, id);
					}
				}
				let mut order = Vec::new();
				for t in &doc.tracks {
					let id = if let Some(id) = existing.remove(&t.id) {
						id
					} else if let Some((id, entry)) = saved.remove(&t.id) {
						g.add_entry(entry, id)
					} else {
						g.add_node(
							NodeCore::new(),
							Box::new(TrackBehavior::new(TrackType::Subtitle)),
						)
					};
					if let Some(entry) = g.get_mut(id) {
						entry.core.label = t.name.clone();
						if let Some(node) = entry
							.behavior
							.as_any_mut()
							.and_then(|a| a.downcast_mut::<TrackBehavior>())
						{
							node.muted = !t.visible;
							node.locked = t.locked;
							node.index = order.len() as i32;
							node.track_list = Some(list);
							node.captions = Some(t.clone());
						}
					}
					order.push(id);
				}
				for (key, id) in existing {
					if let Some(entry) = g.take_for_undo(id, &reservation) {
						saved.insert(key, (id, entry));
					}
				}
				if let Some(l) = g
					.get_mut(list)
					.and_then(|e| e.behavior.as_any_mut())
					.and_then(|a| a.downcast_mut::<TrackListBehavior>())
				{
					l.tracks = order
				}
			}
		};
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			write(after, false),
			write(before, true),
		)))
	})
	.is_ok()
}

#[test]
fn captions_in_worker_snapshot() {
	let _guard = crate::editor_commands::test_lock();
	quercus_undo::global::clear().unwrap();
	let p = quercus_node::project::Project::new();
	ops::lock(&p).initialize().unwrap();
	let seq = ops::create_sequence(&p, "snapshot");
	let session = EditorSessionHandle {
		inner: std::sync::Mutex::new(super::SessionState::new(p.clone())),
	};
	let mut doc = Captions::default();
	for lang in ["zh-Hans", "en", "en"] {
		let mut t = quercus_captions::Track::new("Speaker", lang);
		t.cues.push(quercus_captions::Cue::new(
			7,
			12,
			"发言人 & Speaker\nLine 2",
		));
		doc.tracks.push(t);
	}
	let a = Captions::default().encode();
	let b = doc.encode();
	assert!(unsafe {
		quercus_editor_replace_captions_v1(
			&session,
			seq.identity(),
			a.as_ptr(),
			a.len(),
			b.as_ptr(),
			b.len(),
		)
	});
	let tracks = || ops::track_ids(&ops::lock(&p).graph, seq, TrackType::Subtitle);
	let original = tracks();
	quercus_undo::global::undo().unwrap();
	assert!(tracks().is_empty());
	ops::create_sequence(&p, "intervening allocation");
	quercus_undo::global::redo().unwrap();
	assert_eq!(tracks(), original);
	quercus_undo::global::clear().unwrap();
	let store = quercus_render::worker::GraphSnapshotStore::new();
	let path = store.acquire(&p, 1).unwrap();
	let loaded = quercus_node::serializer::load(&std::fs::read_to_string(&path).unwrap()).unwrap();
	let guard = ops::lock(&loaded);
	assert_eq!(read(&guard.graph, ops::sequence_ids(&guard)[0]), Some(doc));
	store.release(&path);
	store.cleanup();
}

/// Read normalized left, top, width and height before clipping the active cue.
/// # Safety
/// Supply a valid session and four writable doubles in rect.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_caption_bounds(
	session: *const EditorSessionHandle,
	sequence: u64,
	track_index: usize,
	tick: i64,
	rect: *mut f64,
) -> bool {
	let (Some(s), Some(seq)) = (unsafe { session.as_ref() }, NodeId::from_identity(sequence))
	else {
		return false;
	};
	if rect.is_null() {
		return false;
	}
	let p = s.project();
	let g = ops::lock(&p);
	let tracks = ops::track_ids(&g.graph, seq, TrackType::Subtitle);
	let Some(track) = tracks
		.get(track_index)
		.and_then(|id| ops::track_behavior(&g.graph, *id))
	else {
		return false;
	};
	let Some(sequence) = ops::sequence_behavior(&g.graph, seq) else {
		return false;
	};
	let Some(bounds) = quercus_render::eval::caption_bounds(sequence, track, tick) else {
		return false;
	};
	unsafe { std::ptr::copy_nonoverlapping(bounds.as_ptr(), rect, 4) };
	true
}

/// Read normalized left, top, width and height and a missing glyph flag before clipping the active cue.
/// # Safety
/// Supply a valid session and five writable doubles in rect.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_caption_metrics(
	session: *const EditorSessionHandle,
	sequence: u64,
	track_index: usize,
	tick: i64,
	rect: *mut f64,
) -> bool {
	let (Some(s), Some(seq)) = (unsafe { session.as_ref() }, NodeId::from_identity(sequence))
	else {
		return false;
	};
	if rect.is_null() {
		return false;
	}
	let p = s.project();
	let g = ops::lock(&p);
	let tracks = ops::track_ids(&g.graph, seq, TrackType::Subtitle);
	let Some(track) = tracks
		.get(track_index)
		.and_then(|id| ops::track_behavior(&g.graph, *id))
	else {
		return false;
	};
	let Some(sequence) = ops::sequence_behavior(&g.graph, seq) else {
		return false;
	};
	let Some(bounds) = quercus_render::eval::caption_metrics(sequence, track, tick) else {
		return false;
	};
	unsafe { std::ptr::copy_nonoverlapping(bounds.as_ptr(), rect, 5) };
	true
}

use quercus_captions::LegacyText;
fn legacy(g: &Graph, seq: NodeId, clip: u64) -> Option<LegacyText> {
	let id = NodeId::from_identity(clip)?;
	let tb = ops::sequence_time_base(g, seq)?;
	let track = ops::track_ids(g, seq, TrackType::Video)
		.into_iter()
		.filter_map(|t| ops::track_behavior(g, t))
		.find(|t| t.blocks.contains(&id))?;
	if track.locked || track.muted || !ops::block_core_of(g, id)?.enabled {
		return None;
	}
	let (a, b, _) = ops::clip_range(g, id)?;
	let source = g.connected_output(id, quercus_node::block::clip_input::TEXTURE_INPUT, -1)?;
	if ops::node_type_id(g, source) != ops::TEXT_FOOTAGE_TYPE_ID {
		return None;
	}
	let core = &g.get(source)?.core;
	let quercus_node::value::NodeValue::Text(ref text) = core.standard_value("plain_text_in", -1)
	else {
		return None;
	};
	if text.trim().is_empty()
		|| [core, &g.get(id)?.core]
			.iter()
			.any(|n| n.keyframes.iter().any(|(_, _, t)| !t.keys().is_empty()))
		|| core
			.inputs
			.iter()
			.any(|i| g.connected_output(source, &i.id, -1).is_some())
	{
		return None;
	}
	let mut discarded_inputs = core
		.inputs
		.iter()
		.filter(|i| i.id != "plain_text_in" && core.standard_value(&i.id, -1) != i.default)
		.map(|i| i.id.clone())
		.collect::<Vec<_>>();
	if text.contains('<') && text.contains('>') {
		discarded_inputs.push("HTML".into());
	}
	Some(LegacyText {
		design: match &core.standard_value("caption_design_v1", -1) {
			quercus_node::value::NodeValue::Text(s) if !s.is_empty() => Some(s.to_string()),
			_ => None,
		},
		discarded_inputs,
		clip,
		start: ops::rational_to_ts(a, tb),
		end: ops::rational_to_ts(b, tb),
		text: text.clone(),
	})
}

/// Snapshot one selected, enabled video Text clip on an unlocked visible track.
/// # Safety
/// Supply a live session and a writable buffer of buf_len bytes or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_legacy_text_v1(
	session: *const EditorSessionHandle,
	sequence: u64,
	clip: u64,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let (Some(s), Some(seq)) = (unsafe { session.as_ref() }, NodeId::from_identity(sequence))
	else {
		return -1;
	};
	let p = s.project();
	let guard = ops::lock(&p);
	let Some(item) = legacy(&guard.graph, seq, clip) else {
		return -1;
	};
	crate::codec::copy_str_out(&LegacyText::encode(&[item]), buf, buf_len)
}

/// Replace native captions and disable explicitly selected legacy Text clips together.
/// # Safety
/// Serialize edits and supply a live session and readable JSON buffers of the given lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_convert_text_v1(
	session: *const EditorSessionHandle,
	sequence: u64,
	old: *const u8,
	old_len: usize,
	new_doc: *const u8,
	new_len: usize,
	selection: *const u8,
	selection_len: usize,
) -> bool {
	let Some(items) = unsafe { str_arg(selection, selection_len) }.and_then(LegacyText::decode)
	else {
		return false;
	};
	if items.is_empty() {
		return false;
	}
	unsafe { replace(session, sequence, old, old_len, new_doc, new_len, items) }
}

fn interchange_result(
	output: Result<serde_json::Value, String>,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let value = output.unwrap_or_else(|error| serde_json::json!({"error":error}));
	let json = value.to_string();
	if i32::try_from(json.len()).is_err() {
		return -1;
	}
	crate::codec::copy_str_out(&json, buf, buf_len)
}

/// Preview UTF-8 srt, vtt or ass (extension without dot) on new lanes.
/// Timebase is seconds per frame. Returns UTF-8 JSON {document,warnings}
/// or {error}. Only apply the filled result with editor_replace_captions_v1.
/// Returns byte count excluding NUL. Pass null for sizing, then allocate count + 1.
/// Returns -1 without writing if the output exceeds i32::MAX bytes.
/// # Safety
/// Supply readable input slices and a separate writable output buffer or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_preview_subtitles_v1(
	doc: *const u8,
	doc_len: usize,
	data: *const u8,
	data_len: usize,
	ext: *const u8,
	ext_len: usize,
	tb_num: i32,
	tb_den: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	unsafe {
		quercus_editor_preview_subtitles_v2(
			doc,
			doc_len,
			data,
			data_len,
			ext,
			ext_len,
			tb_num,
			tb_den,
			-1,
			b"und".as_ptr(),
			3,
			0,
			buf,
			buf_len,
		)
	}
}

/// Preview import into an existing zero-based track or -1 for new tracks.
/// # Safety
/// As for v1, with an additional readable UTF-8 language slice.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_preview_subtitles_v2(
	doc: *const u8,
	doc_len: usize,
	data: *const u8,
	data_len: usize,
	ext: *const u8,
	ext_len: usize,
	tb_num: i32,
	tb_den: i32,
	track_index: i32,
	language: *const u8,
	language_len: usize,
	offset: i64,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let result = (|| -> Result<_, String> {
		if data_len > 16 * 1024 * 1024 {
			return Err("16 MiB maximum".into());
		}
		let ext = unsafe { str_arg(ext, ext_len) }.ok_or("Invalid extension")?;
		let data = unsafe { str_arg(data, data_len) }.ok_or("Expected UTF-8 subtitles")?;
		let before = Captions::decode(
			unsafe { str_arg(doc, doc_len) }
				.ok_or("Invalid document")?
				.as_bytes(),
		)?;
		let mut import = quercus_captions::parse_subtitles(
			data.as_bytes(),
			ext,
			(tb_num.into(), tb_den.into()),
		)?;
		if offset < 0 {
			return Err("Negative subtitle offset".into());
		}
		let (destination, language) = if track_index == -1 {
			(
				None,
				unsafe { str_arg(language, language_len) }.ok_or("Expected UTF-8 language")?,
			)
		} else {
			let index = usize::try_from(track_index).map_err(|_| "Invalid destination")?;
			let track = before.tracks.get(index).ok_or("Missing destination")?;
			(Some(track.id), track.language.as_str())
		};
		for cue in &mut import.cues {
			cue.start = cue
				.start
				.checked_add(offset)
				.ok_or("Subtitle start overflow")?;
			cue.end = cue.end.checked_add(offset).ok_or("Subtitle end overflow")?;
		}
		let after = before.imported(import.cues, destination, language)?;
		Ok(serde_json::json!({"document":after,"warnings":import.warnings}))
	})();
	interchange_result(result, buf, buf_len)
}

/// Serialize one zero-based track to srt, vtt or ass (extension without dot).
/// Timebase is seconds per frame. No file I/O. Returns UTF-8 JSON {text}
/// or {error}. Returns byte count excluding NUL. Reserve count + 1 bytes.
/// Returns -1 without writing if the output exceeds i32::MAX bytes.
/// # Safety
/// Supply readable input slices and a separate writable output buffer or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_serialize_subtitles_v1(
	doc: *const u8,
	doc_len: usize,
	track_index: usize,
	ext: *const u8,
	ext_len: usize,
	tb_num: i32,
	tb_den: i32,
	width: u32,
	height: u32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let result = (|| -> Result<_, String> {
		let ext = unsafe { str_arg(ext, ext_len) }
			.ok_or("Invalid extension")?
			.to_ascii_lowercase();
		if !matches!(ext.as_str(), "srt" | "vtt" | "ass") {
			return Err("Choose SRT, WebVTT or ASS".into());
		}
		let doc = Captions::decode(
			unsafe { str_arg(doc, doc_len) }
				.ok_or("Invalid document")?
				.as_bytes(),
		)?;
		let track = doc.tracks.get(track_index).ok_or("Missing track")?;
		let delivery = quercus_captions::Delivery {
			sidecars: vec![track.id],
			..Default::default()
		};
		let path = format!("track.{ext}");
		let mut files = doc.subtitle_files(
			&delivery,
			std::path::Path::new(&path),
			(tb_num.into(), tb_den.into()),
			(width, height),
		)?;
		let (_, text) = files.pop().ok_or("Missing subtitle data")?;
		Ok(serde_json::json!({"text":text}))
	})();
	interchange_result(result, buf, buf_len)
}

#[test]
fn subtitle_buffer_contract() {
	let run = |buf, n| unsafe {
		quercus_editor_preview_subtitles_v1(
			std::ptr::null(),
			0,
			std::ptr::null(),
			0,
			std::ptr::null(),
			0,
			1,
			25,
			buf,
			n,
		)
	};
	let count = run(std::ptr::null_mut(), 0);
	assert!(count > 2);
	let mut short = [255; 3];
	assert_eq!(run(short.as_mut_ptr(), 2), count);
	assert_eq!(short, [b'{', 0, 255]);
	let mut result = vec![255; count as usize + 1];
	assert_eq!(run(result.as_mut_ptr(), result.len()), count);
	assert_eq!(result.pop(), Some(0));
	assert!(serde_json::from_slice::<serde_json::Value>(&result).unwrap()["error"].is_string());
}

/// Read the hidden presentation override directly from the Text generator.
/// Returns 1 for a nonempty design, 0 for plain text, -1 for invalid nodes.
/// # Safety
/// Supply a live editor session or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_text_has_caption_design(
	session: *const EditorSessionHandle,
	node: u64,
) -> i32 {
	let (Some(s), Some(id)) = (unsafe { session.as_ref() }, NodeId::from_identity(node)) else {
		return -1;
	};
	let project = s.project();
	let guard = ops::lock(&project);
	let Some(entry) = guard.graph.get(id) else {
		return -1;
	};
	if entry.behavior.type_id() != ops::TEXT_FOOTAGE_TYPE_ID {
		return -1;
	}
	match &entry.core.standard_value("caption_design_v1", -1) {
		quercus_node::value::NodeValue::Text(value) => i32::from(!value.is_empty()),
		_ => -1,
	}
}

/// Measure a text generator's evaluated box in native sequence pixels.
/// Returns 1 on success or 0 for invalid arguments. Time is clip-local.
/// # Safety
/// Supply a live editor session and writable width/height pointers or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_text_extent(
	session: *const EditorSessionHandle,
	node: u64,
	time: crate::coretypes::QuercusRational,
	width: *mut i32,
	height: *mut i32,
) -> i32 {
	use crate::handle::NativeMirror;
	let (Some(s), Some(id)) = (unsafe { session.as_ref() }, NodeId::from_identity(node)) else {
		return 0;
	};
	if width.is_null() || height.is_null() || time.den <= 0 {
		return 0;
	}
	let project = s.project();
	let guard = ops::lock(&project);
	let Some(entry) = guard.graph.get(id) else {
		return 0;
	};
	if entry.behavior.type_id() != ops::TEXT_FOOTAGE_TYPE_ID {
		return 0;
	}
	quercus_render::textengine::install();
	let (w, h) = quercus_node::nodes::TextGeneratorV3::extent(&entry.core, time.to_native());
	// SAFETY: the caller provides valid writable output pointers.
	unsafe {
		*width = w;
		*height = h;
	}
	1
}
