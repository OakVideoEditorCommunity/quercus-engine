//! Subtitle styling C ABI wrappers for editor sessions.

use std::ffi::c_void;
use std::path::Path;

use crate::node::NodeId;
use crate::types::Rational;

use super::EditorSession;

/// One subtitle style, matching the text3 generator's styling inputs.
///
/// The default values mirror text3: no font-family override, 72 pt, opaque
/// white fill, opaque black outline color and a 2 px outline width. The
/// style has no separate outline-enable flag, so `outline_width > 0` enables
/// the outline when it is applied.
///
/// `margin_h`, `margin_v` and `line_spacing` are accepted for API
/// compatibility but ignored because text3 has no matching inputs. `align`
/// is carried as the 0/1/2 selector from the C ABI; text3 has no horizontal
/// alignment input, so it is mapped to vertical alignment (0 = top,
/// 1 = middle, 2 = bottom).
#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleStyle {
	/// Font family name; empty selects the backend default font.
	pub font_family: String,
	/// Font size in points.
	pub font_size: f32,
	/// RGBA fill color.
	pub color: [f64; 4],
	/// RGBA outline color.
	pub outline_color: [f64; 4],
	/// Whether the outline pass is enabled.
	pub outline_enabled: bool,
	/// Outline width in points; `0` draws nothing even when enabled.
	pub outline_width: f32,
	/// Vertical alignment selector (0 = top, 1 = middle, 2 = bottom);
	/// text3 has no horizontal alignment input.
	pub align: i32,
	/// Horizontal margin (ignored by text3).
	pub margin_h: f32,
	/// Vertical margin (ignored by text3).
	pub margin_v: f32,
	/// Line spacing multiplier (ignored by text3).
	pub line_spacing: f32,
}

impl Default for SubtitleStyle {
	fn default() -> Self {
		Self {
			font_family: String::new(),
			font_size: 72.0,
			color: [1.0, 1.0, 1.0, 1.0],
			outline_color: [0.0, 0.0, 0.0, 1.0],
			outline_enabled: true,
			outline_width: 2.0,
			align: 1,
			margin_h: 0.0,
			margin_v: 0.0,
			line_spacing: 1.0,
		}
	}
}

impl SubtitleStyle {
	/// Builds the POD C value, rejecting a font family that does not fit the
	/// 128-byte NUL-terminated field.
	fn from_raw(raw: &QuercusSubtitleStyle) -> Self {
		let end = raw
			.font_family
			.iter()
			.position(|&byte| byte == 0)
			.unwrap_or(raw.font_family.len());
		SubtitleStyle {
			font_family: String::from_utf8_lossy(&raw.font_family[..end]).into_owned(),
			font_size: raw.font_size,
			color: raw.color,
			outline_color: raw.outline_color,
			outline_enabled: raw.outline_enabled,
			outline_width: raw.outline_width,
			align: raw.align,
			margin_h: raw.margin_h,
			margin_v: raw.margin_v,
			line_spacing: raw.line_spacing,
		}
	}

	/// Converts the style to its POD C mirror, or `None` when the font family
	/// cannot be represented.
	///
	/// The font family must fit the 128-byte NUL-terminated field (at most 127
	/// bytes) and must not contain a NUL byte; every other field is copied
	/// through unchanged. The returned struct is passed by value across the C
	/// ABI. Counterpart of [`SubtitleStyle::from_raw`].
	fn to_raw(&self) -> Option<QuercusSubtitleStyle> {
		let bytes = self.font_family.as_bytes();
		if bytes.len() >= 128 || bytes.contains(&0) {
			return None;
		}
		let mut font_family = [0u8; 128];
		font_family[..bytes.len()].copy_from_slice(bytes);
		Some(QuercusSubtitleStyle {
			font_family,
			font_size: self.font_size,
			color: self.color,
			outline_color: self.outline_color,
			outline_enabled: self.outline_enabled,
			outline_width: self.outline_width,
			align: self.align,
			margin_h: self.margin_h,
			margin_v: self.margin_v,
			line_spacing: self.line_spacing,
		})
	}
}

/// POD mirror of the engine's `QuercusSubtitleStyle` C struct.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct QuercusSubtitleStyle {
	font_family: [u8; 128],
	font_size: f32,
	color: [f64; 4],
	outline_color: [f64; 4],
	outline_enabled: bool,
	outline_width: f32,
	align: i32,
	margin_h: f32,
	margin_v: f32,
	line_spacing: f32,
}

#[cfg_attr(
	all(windows, feature = "engine-cdylib"),
	windows,
	link(
		name = "quercus_engine.dll.lib",
		kind = "dylib",
		modifiers = "+verbatim"
	)
)]
#[cfg_attr(
	all(not(windows), feature = "engine-cdylib"),
	link(name = "quercus_engine", kind = "dylib")
)]
unsafe extern "C" {
	fn quercus_editor_subtitle_style_default() -> QuercusSubtitleStyle;
	fn quercus_editor_subtitle_style(
		session: *const c_void,
		clip: u64,
		out: *mut QuercusSubtitleStyle,
	) -> bool;
	fn quercus_editor_set_subtitle_style(
		session: *const c_void,
		clip: u64,
		style: *const QuercusSubtitleStyle,
	) -> bool;
	fn quercus_editor_import_subtitles_styled(
		session: *const c_void,
		path: *const u8,
		path_len: usize,
		track_index: i32,
		style: *const QuercusSubtitleStyle,
	) -> i32;
}

impl EditorSession {
	/// The engine's default subtitle style (the text3 defaults).
	pub fn default_subtitle_style() -> SubtitleStyle {
		let raw = unsafe { quercus_editor_subtitle_style_default() };
		let end = raw
			.font_family
			.iter()
			.position(|&byte| byte == 0)
			.unwrap_or(raw.font_family.len());
		SubtitleStyle {
			font_family: String::from_utf8_lossy(&raw.font_family[..end]).into_owned(),
			font_size: raw.font_size,
			color: raw.color,
			outline_color: raw.outline_color,
			outline_enabled: raw.outline_enabled,
			outline_width: raw.outline_width,
			align: raw.align,
			margin_h: raw.margin_h,
			margin_v: raw.margin_v,
			line_spacing: raw.line_spacing,
		}
	}

	/// Reads the style applied to `clip`'s Text source, or `None` when the
	/// clip has no Text generator.
	pub fn subtitle_style(&self, clip: NodeId) -> Option<SubtitleStyle> {
		let mut raw = unsafe { quercus_editor_subtitle_style_default() };
		unsafe { quercus_editor_subtitle_style(self.ptr, clip.raw(), &mut raw) }
			.then(|| SubtitleStyle::from_raw(&raw))
	}

	/// Applies `style` to the Text clip `clip` as one undoable edit.
	/// Returns false for an invalid clip, a non-text clip, invalid style
	/// values, or a font family that does not fit the C field.
	pub fn set_subtitle_style(&self, clip: NodeId, style: &SubtitleStyle) -> bool {
		let Some(raw) = style.to_raw() else {
			return false;
		};
		unsafe { quercus_editor_set_subtitle_style(self.ptr, clip.raw(), &raw) }
	}

	/// Imports an SRT file as styled Text clips on the current sequence and
	/// `track_index`. Returns the cue count.
	pub fn import_subtitles_styled(
		&self,
		path: &Path,
		track_index: usize,
		style: &SubtitleStyle,
	) -> Result<usize, i32> {
		let path = path.to_str().ok_or(-1)?;
		let Some(raw) = style.to_raw() else {
			return Err(-1);
		};
		let count = unsafe {
			quercus_editor_import_subtitles_styled(
				self.ptr,
				path.as_ptr(),
				path.len(),
				track_index as i32,
				&raw,
			)
		};
		(count >= 0).then_some(count as usize).ok_or(count)
	}
}

unsafe extern "C" {
	fn quercus_editor_captions_v1(
		session: *const c_void,
		sequence: u64,
		buf: *mut u8,
		buf_len: usize,
	) -> i32;
	fn quercus_editor_replace_captions_v1(
		session: *const c_void,
		sequence: u64,
		old: *const u8,
		old_len: usize,
		new_doc: *const u8,
		new_len: usize,
	) -> bool;
}

use quercus_captions::Captions;
impl EditorSession {
	/// Fetch an owned snapshot of a sequence's native caption lanes.
	pub fn captions(&self, seq: NodeId) -> Result<Captions, String> {
		let mut buf = Vec::new();
		loop {
			let len = unsafe {
				quercus_editor_captions_v1(self.ptr, seq.raw(), buf.as_mut_ptr(), buf.len())
			};
			let n = usize::try_from(len).map_err(|_| "Invalid caption sequence")?;
			if n < buf.len() {
				return Captions::decode(&buf[..n]);
			}
			buf.resize(n + 1, 0);
		}
	}
	/// Commit a complete, validated transaction. A stale snapshot fails
	/// instead of overwriting another edit.
	pub fn replace_captions(
		&self,
		seq: NodeId,
		old: &Captions,
		new: &Captions,
	) -> Result<(), String> {
		old.check_edit(new)?;
		let a = old.encode();
		let b = new.encode();
		unsafe {
			quercus_editor_replace_captions_v1(
				self.ptr,
				seq.raw(),
				a.as_ptr(),
				a.len(),
				b.as_ptr(),
				b.len(),
			)
		}
		.then_some(())
		.ok_or_else(|| "Caption edit failed. Refresh the sequence and retry.".into())
	}
}

#[test]
fn native_captions_transaction() {
	use crate::node::{NodeKind, Project, UNDO_SERIAL, redo, undo};
	use quercus_captions::{Cue, Track};
	let _guard = UNDO_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	let session = EditorSession::new().unwrap();
	let seq = session.create_sequence("captions").unwrap();
	assert!(
		session
			.project()
			.sequence_set_video_params(seq, 640, 360, 24000, 1001)
	);
	let old = session.captions(seq).unwrap();
	assert!(old.tracks.is_empty());
	let mut doc = old.clone();
	for lang in ["zh-Hans", "en", "en"] {
		let mut t = Track::new("A & B", lang);
		t.cues.push(Cue::new(7, 24, "<标题>\nline & \"two\""));
		t.cues.push(Cue::new(24, 48, "next"));
		assert!(t.active(6).is_none());
		assert_eq!(t.active(24), t.cues.last());
		assert!(t.active(48).is_none());
		doc.tracks.push(t);
	}
	doc.tracks[1].locked = true;
	doc.tracks[1].visible = false;
	doc.tracks[2].cues[0].layout = Some(Default::default());
	doc.tracks[0].layout.x = 0.12345678912345678;
	session.replace_captions(seq, &old, &doc).unwrap();
	assert!(session.replace_captions(seq, &old, &doc).is_err());
	let p = session.project();
	let duration = p.sequence_length(seq);
	let list = (0..p.sequence_track_list_count(seq))
		.map(|i| p.sequence_track_list_at(seq, i))
		.find(|&id| p.tracklist_kind(id) == 2)
		.unwrap();
	assert_eq!(p.tracklist_track_count(list), 3);
	assert!(p.track_muted(p.tracklist_track_at(list, 1)));
	assert!(
		session
			.execute(crate::edit::EditCommand::RemoveTrack {
				track: p.tracklist_track_at(list, 1)
			})
			.is_err()
	);
	let repeated = String::from_utf8(p.to_xml_bytes().unwrap())
		.unwrap()
		.replace(&doc.tracks[0].id.to_string(), &doc.tracks[1].id.to_string());
	assert!(matches!(
		Project::from_xml_bytes(repeated.as_bytes()),
		Err(_) | Ok((None, _))
	));
	let broken = String::from_utf8(p.to_xml_bytes().unwrap())
		.unwrap()
		.replace("<captions_v1>", "<captions_v1>!");
	assert!(matches!(
		Project::from_xml_bytes(broken.as_bytes()),
		Err(_) | Ok((None, _))
	));
	let rate = p.sequence_frame_rate(seq);
	assert!(duration.num > 0);
	assert_eq!(duration.num * rate.num, 48 * rate.den * duration.den);
	let mut bad = doc.clone();
	bad.tracks[0].name = "changed".into();
	bad.tracks[2].cues[1].start = 23;
	assert!(session.replace_captions(seq, &doc, &bad).is_err());
	bad.tracks[2].cues[1].start = 48;
	assert!(session.replace_captions(seq, &doc, &bad).is_err());
	assert_eq!(session.captions(seq).unwrap(), doc);
	assert!(undo());
	assert_eq!(session.captions(seq).unwrap(), old);
	assert!(redo());
	let mut next = doc.clone();
	next.tracks.swap(2, 0);
	next.tracks.pop();
	session.replace_captions(seq, &doc, &next).unwrap();
	assert_eq!(session.captions(seq).unwrap(), next);
	assert!(undo());
	let project = Project::from_xml_bytes(&p.to_xml_bytes().unwrap())
		.unwrap()
		.0
		.unwrap();
	let id = project
		.node_ids()
		.into_iter()
		.find(|&n| project.node_kind(n) == Some(NodeKind::Sequence))
		.unwrap();
	assert_eq!(
		EditorSession::from_project(project)
			.unwrap()
			.captions(id)
			.unwrap(),
		doc
	);
}

unsafe extern "C" {
	fn quercus_editor_caption_bounds(
		session: *const c_void,
		sequence: u64,
		track_index: usize,
		tick: i64,
		rect: *mut f64,
	) -> bool;
}
impl EditorSession {
	/// Normalized display bounds of the visible cue at the requested frame.
	pub fn caption_bounds(&self, seq: NodeId, track_index: usize, tick: i64) -> Option<[f64; 4]> {
		let mut rect = [0.; 4];
		unsafe {
			quercus_editor_caption_bounds(self.ptr, seq.raw(), track_index, tick, rect.as_mut_ptr())
		}
		.then_some(rect)
	}
}

unsafe extern "C" {
	fn quercus_editor_caption_metrics(
		session: *const c_void,
		sequence: u64,
		track_index: usize,
		tick: i64,
		rect: *mut f64,
	) -> bool;
}
impl EditorSession {
	/// Normalized display bounds and missing glyph indicator of the visible cue at the requested frame.
	pub fn caption_metrics(&self, seq: NodeId, track_index: usize, tick: i64) -> Option<[f64; 5]> {
		let mut rect = [0.; 5];
		unsafe {
			quercus_editor_caption_metrics(
				self.ptr,
				seq.raw(),
				track_index,
				tick,
				rect.as_mut_ptr(),
			)
		}
		.then_some(rect)
	}
}

use quercus_captions::LegacyText;
unsafe extern "C" {
	fn quercus_editor_text_extent(
		session: *const c_void,
		node: u64,
		time: Rational,
		width: *mut i32,
		height: *mut i32,
	) -> i32;
	fn quercus_editor_text_has_caption_design(session: *const c_void, node: u64) -> i32;
	fn quercus_editor_legacy_text_v1(
		session: *const c_void,
		sequence: u64,
		clip: u64,
		buf: *mut u8,
		buf_len: usize,
	) -> i32;
	fn quercus_editor_convert_text_v1(
		session: *const c_void,
		sequence: u64,
		old: *const u8,
		old_len: usize,
		new_doc: *const u8,
		new_len: usize,
		selection: *const u8,
		selection_len: usize,
	) -> bool;
}
impl EditorSession {
	/// Measure the text box in sequence pixels at a clip-local timestamp.
	pub fn text_extent(&self, node: NodeId, time: Rational) -> Option<(i32, i32)> {
		let (mut w, mut h) = (0, 0);
		// SAFETY: the session is live and both outputs refer to local storage.
		(unsafe { quercus_editor_text_extent(self.ptr, node.raw(), time, &mut w, &mut h) } == 1)
			.then_some((w, h))
	}
	/// Check a Text generator for a caption presentation override even behind effects. C returns 1 for rich, 0 for plain, -1 for invalid.
	pub fn text_has_caption_design(&self, node: NodeId) -> Option<bool> {
		match unsafe { quercus_editor_text_has_caption_design(self.ptr, node.raw()) } {
			0 => Some(false),
			1 => Some(true),
			_ => None,
		}
	}
	/// Snapshot direct plain text generators only. No automatic project-wide classification.
	pub fn legacy_text(&self, seq: NodeId, clip: u64) -> Option<LegacyText> {
		let mut buf = Vec::new();
		loop {
			let len = usize::try_from(unsafe {
				quercus_editor_legacy_text_v1(
					self.ptr,
					seq.raw(),
					clip,
					buf.as_mut_ptr(),
					buf.len(),
				)
			})
			.ok()?;
			if len < buf.len() {
				return LegacyText::decode(std::str::from_utf8(&buf[..len]).ok()?)?.pop();
			}
			buf.resize(len + 1, 0);
		}
	}
	/// Commit the preview and disable originals in a single undo row.
	pub fn convert_text(
		&self,
		seq: NodeId,
		old: &Captions,
		new: &Captions,
		items: &[LegacyText],
	) -> Result<(), String> {
		old.check_edit(new)?;
		let a = old.encode();
		let b = new.encode();
		let c = LegacyText::encode(items);
		unsafe {
			quercus_editor_convert_text_v1(
				self.ptr,
				seq.raw(),
				a.as_ptr(),
				a.len(),
				b.as_ptr(),
				b.len(),
				c.as_ptr(),
				c.len(),
			)
		}
		.then_some(())
		.ok_or_else(|| "Caption or source selection changed".into())
	}
}

#[test]
fn bilingual_srt_project() {
	let _guard = crate::node::UNDO_SERIAL
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let s = EditorSession::new().unwrap();
	let seq = s.create_sequence("Bilingual").unwrap();
	assert!(
		s.project()
			.sequence_set_video_params(seq, 640, 360, 24000, 1001)
	);
	let old = s.captions(seq).unwrap();
	let mut d = old.clone();
	for (lang, text) in [("zh", "你好"), ("en", "Hello")] {
		let src = format!("1\n01:00:00,000 --> 01:00:01,500\n{text}\n");
		let a = quercus_captions::parse_srt(src.as_bytes(), (1001, 24000), 0).unwrap();
		d = d.imported(a, None, lang).unwrap();
	}
	d.tracks[1].layout.anchor = 1;
	s.replace_captions(seq, &old, &d).unwrap();
	let path = std::env::temp_dir()
		.join(format!("q-bilingual-{}.ove", std::process::id()))
		.to_string_lossy()
		.into_owned();
	s.save(&path).unwrap();
	let opened = EditorSession::open(&path).unwrap();
	let doc = opened.captions(opened.snapshot().sequences[0].id).unwrap();
	assert_eq!(doc, d);
	assert_eq!(doc.tracks[1].cues[0].start, 86314);
	assert_eq!(doc.end(), 86350);
	std::fs::remove_file(path).unwrap();
}

impl EditorSession {
	/// Attach an explicit rich design to a direct Text generator. Passing None restores its original presentation.
	pub fn design_title(
		&self,
		seq: NodeId,
		clip: u64,
		design: Option<&Captions>,
	) -> Result<(), String> {
		let legacy = self
			.legacy_text(seq, clip)
			.ok_or("Choose an enabled static Text clip without connected effects")?;
		let node = NodeId::from_raw(legacy.clip);
		let graph = self.graph_snapshot(seq, Some(node)).ok_or("No graph")?;
		let source = graph
			.edges
			.iter()
			.find(|e| e.to == node && !e.synthetic && e.input_id == "tex_in")
			.ok_or("No text source")?
			.from;
		let value = if let Some(d) = design {
			d.validate()?;
			if d.tracks.len() != 1 || d.tracks[0].cues.len() != 1 {
				return Err("Choose one design".into());
			}
			if let Some(old) = legacy.design {
				let mut previous = Captions::decode(old.as_bytes())?;
				let layer = previous.tracks.first_mut().ok_or("Invalid graphic")?;
				let c = layer.cues.first_mut().ok_or("Invalid graphic")?;
				c.style = Some(d.tracks[0].style.clone());
				previous.encode()
			} else {
				d.encode()
			}
		} else {
			String::new()
		};
		self.execute(crate::edit::EditCommand::SetNodeTextValue {
			node: source,
			input_id: "caption_design_v1".into(),
			element: -1,
			value,
		})?;
		Ok(())
	}
	/// Copy non-overlapping captions to real video Text clips as a single undo transaction.
	pub fn caption_graphics(
		&self,
		seq: NodeId,
		doc: &Captions,
		ids: &[quercus_captions::Id],
		index: usize,
		suppress: bool,
	) -> Result<(), String> {
		use crate::{
			edit::EditCommand,
			node::{undo_group_abort, undo_group_begin, undo_group_end},
		};
		if self.current_sequence() != Some(seq) || &self.captions(seq)? != doc || ids.is_empty() {
			return Err("Select captions on the active sequence".into());
		}
		let snapshot = self.snapshot();
		let sequence = snapshot
			.sequences
			.iter()
			.find(|s| s.id == seq)
			.ok_or("Missing sequence")?;
		let tracks = sequence
			.tracks
			.iter()
			.filter(|t| t.kind == Some(super::TrackKind::Video))
			.collect::<Vec<_>>();
		if index > tracks.len() {
			return Err("Choose an existing or next video track".into());
		}
		let mut next = doc.clone();
		let mut graphics = vec![];
		let rate = self.project().sequence_frame_rate(seq);
		for &id in ids {
			let (i, j) = doc.locate(id).ok_or("Missing cue")?;
			let t = &doc.tracks[i];
			let c = &t.cues[j];
			if t.locked || c.text.trim().is_empty() {
				return Err("Locked or empty cue".into());
			}
			if let Some(track) = tracks.get(index) {
				if track.locked
					|| track.muted
					|| track.clips.iter().any(|b| {
						b.kind != Some(crate::node::NodeKind::Gap)
							&& b.in_time.to_f64() * rate.to_f64() < c.end as f64 - 0.00001
							&& b.out_time.to_f64() * rate.to_f64() > c.start as f64 + 0.00001
					}) {
					return Err("Choose a visible unlocked video track with a free interval".into());
				}
			}
			let mut layer = quercus_captions::Track::new(&t.name, &t.language);
			layer.layout = t.layout.clone();
			layer.style = t.style.clone();
			let mut cue = c.clone();
			cue.suppressed = false;
			cue.end -= cue.start;
			cue.start = 0;
			layer.cues.push(cue);
			graphics.push((
				c,
				Captions {
					tracks: vec![layer],
				}
				.encode(),
			));
			next.tracks[i].cues[j].suppressed = suppress;
		}
		graphics.sort_by_key(|g| g.0.start);
		if graphics.windows(2).any(|g| g[0].0.end > g[1].0.start) {
			return Err("Overlapping cues need separate video tracks".into());
		}
		if !undo_group_begin("Create caption graphics") {
			return Err("Another transaction is active".into());
		}
		let result = (|| -> Result<(), String> {
			if index == tracks.len() {
				self.execute(EditCommand::AddTrack {
					kind: super::TrackKind::Video,
				})?;
			}
			for (c, design) in graphics {
				let text = self
					.execute(EditCommand::CreateTextFootage)?
					.primary
					.ok_or("Text creation failed")?;
				for (key, value) in [
					("plain_text_in", c.text.clone()),
					("caption_design_v1", design),
				] {
					self.execute(EditCommand::SetNodeTextValue {
						node: text,
						input_id: key.into(),
						element: -1,
						value,
					})?;
				}
				self.execute(EditCommand::PlaceTextClip {
					text,
					track_index: index,
					in_ts: c.start,
					out_ts: c.end,
				})?;
			}
			self.replace_captions(seq, doc, &next)
		})();
		if let Err(e) = result {
			undo_group_abort();
			return Err(e);
		}
		undo_group_end()
			.then_some(())
			.ok_or_else(|| "Could not complete graphics edit".into())
	}
}

#[test]
fn graphics_round_trip() {
	use quercus_captions::{Cue, Style, StyleEdit};
	let _lock = crate::node::UNDO_SERIAL
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let s = EditorSession::new().unwrap();
	let seq = s.create_sequence("Captions").unwrap();
	let old = s.captions(seq).unwrap();
	let a = old
		.imported(vec![Cue::new(0, 30, "Hello")], None, "en")
		.unwrap();
	let id = a.tracks[0].cues[0].id;
	let mut style = Style::default();
	style.effects.stroke = 0.12;
	style.animation.motion = quercus_captions::Motion::Reveal;
	let a = a
		.styled(&[id], StyleEdit::Link("Interview".into(), Some(style)))
		.unwrap();
	s.replace_captions(seq, &old, &a).unwrap();
	s.caption_graphics(seq, &a, &[id], 0, true).unwrap();
	let next = s.captions(seq).unwrap();
	assert!(next.tracks[0].cues[0].suppressed);
	assert!(
		next.sidecars(
			&quercus_captions::Delivery {
				sidecars: vec![next.tracks[0].id],
				..Default::default()
			},
			std::path::Path::new("x.mkv"),
			(1, 25),
			None
		)
		.unwrap()[0]
			.1
			.contains("Hello")
	);
	assert!(crate::node::undo());
	assert_eq!(s.captions(seq).unwrap(), a);
	assert!(crate::node::redo());
	assert_eq!(s.captions(seq).unwrap(), next);
	let path = std::env::temp_dir()
		.join(format!("q-graphics-{}.ove", std::process::id()))
		.to_string_lossy()
		.into_owned();
	s.save(&path).unwrap();
	let reopened = EditorSession::open(&path).unwrap();
	assert_eq!(
		reopened
			.captions(reopened.snapshot().sequences[0].id)
			.unwrap(),
		next
	);
	let seq = reopened.snapshot().sequences[0].id;
	let graph = reopened.graph_snapshot(seq, None).unwrap();
	let node = graph
		.nodes
		.iter()
		.find(|n| n.type_id == "org.olivevideoeditor.Olive.text3")
		.unwrap()
		.id;
	assert_eq!(reopened.text_has_caption_design(node), Some(true));
	assert_eq!(reopened.text_has_caption_design(seq), None);
	let clip = graph
		.edges
		.iter()
		.find(|e| e.from == node && !e.synthetic)
		.unwrap()
		.to;
	reopened.design_title(seq, clip.raw(), None).unwrap();
	assert_eq!(reopened.text_has_caption_design(node), Some(false));
	assert!(crate::node::undo());
	assert_eq!(reopened.text_has_caption_design(node), Some(true));
	std::fs::remove_file(path).unwrap();
}

impl EditorSession {
	/// Save or attach a named project preset. All linked sequences participate
	/// in one undo group. A locked instance rejects the entire update.
	pub fn link_caption_style(
		&self,
		seq: NodeId,
		doc: &Captions,
		ids: &[quercus_captions::Id],
		name: String,
		style: Option<quercus_captions::Style>,
	) -> Result<(), String> {
		use crate::node::{undo_group_abort, undo_group_begin, undo_group_end};
		if self.captions(seq)? != *doc {
			return Err("Sequence changed".into());
		}
		let mut value = style;
		let mut docs = vec![];
		for item in self.snapshot().sequences {
			let before = self.captions(item.id)?;
			if value.is_none() {
				value = before.tracks.iter().find_map(|t| {
					t.presets
						.get(&name)
						.cloned()
						.or_else(|| (t.link.as_ref() == Some(&name)).then(|| t.style.clone()))
				})
			}
			docs.push((item.id, before))
		}
		let value = value.ok_or("Unknown project style")?;
		let mut updates = vec![];
		let next = doc.styled(
			ids,
			quercus_captions::StyleEdit::Link(name.clone(), Some(value.clone())),
		)?;
		updates.push((seq, doc.clone(), next));
		for (id, before) in docs {
			if id == seq {
				continue;
			}
			let mut next = before.clone();
			for t in &mut next.tracks {
				if t.link.as_ref() == Some(&name) {
					t.style = value.clone()
				}
				if let Some(s) = t.presets.get_mut(&name) {
					*s = value.clone()
				}
			}
			if next != before {
				before.check_edit(&next)?;
				updates.push((id, before, next))
			}
		}
		if !undo_group_begin("Update caption preset") {
			return Err("Could not start preset edit".into());
		}
		for (id, old, new) in updates {
			if let Err(e) = self.replace_captions(id, &old, &new) {
				undo_group_abort();
				return Err(e);
			}
		}
		undo_group_end()
			.then_some(())
			.ok_or_else(|| "Could not commit preset".into())
	}
}
#[test]
fn project_style_across_sequences() {
	use quercus_captions::{Cue, Style, Track};
	let _guard = crate::node::UNDO_SERIAL
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let s = EditorSession::new().unwrap();
	let mut seqs = vec![];
	for name in ["A", "B"] {
		let seq = s.create_sequence(name).unwrap();
		let mut t = Track::new(name, "en");
		t.cues.push(Cue::new(0, 20, "Hello"));
		let d = Captions { tracks: vec![t] };
		s.replace_captions(seq, &s.captions(seq).unwrap(), &d)
			.unwrap();
		s.link_caption_style(
			seq,
			&d,
			&[d.tracks[0].cues[0].id],
			"News".into(),
			seqs.is_empty().then(Style::default),
		)
		.unwrap();
		seqs.push(seq);
	}
	let b = s.captions(seqs[1]).unwrap();
	let mut updated = Style::default();
	updated.weight = 800;
	s.link_caption_style(
		seqs[1],
		&b,
		&[b.tracks[0].cues[0].id],
		"News".into(),
		Some(updated.clone()),
	)
	.unwrap();
	for seq in &seqs {
		assert_eq!(s.captions(*seq).unwrap().tracks[0].style, updated)
	}
	assert!(crate::node::undo());
	for seq in seqs {
		assert_eq!(s.captions(seq).unwrap().tracks[0].style, Style::default())
	}
}

unsafe extern "C" {
	fn quercus_editor_preview_subtitles_v1(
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
	) -> i32;
	fn quercus_editor_preview_subtitles_v2(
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
	) -> i32;
	fn quercus_editor_serialize_subtitles_v1(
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
	) -> i32;
}

fn subtitle_result(call: impl Fn(*mut u8, usize) -> i32) -> Result<serde_json::Value, String> {
	let mut bytes = vec![];
	loop {
		let count = usize::try_from(call(bytes.as_mut_ptr(), bytes.len()))
			.map_err(|_| "Subtitle conversion failed")?;
		if count >= bytes.len() {
			bytes.resize(count + 1, 0);
			continue;
		}
		let result: serde_json::Value =
			serde_json::from_slice(&bytes[..count]).map_err(|e| e.to_string())?;
		if let Some(error) = result["error"].as_str() {
			return Err(error.to_owned());
		}
		return Ok(result);
	}
}

impl EditorSession {
	/// Preview UTF-8 srt, vtt or ass (no dot, seconds per frame) on new tracks. C output is JSON {document,warnings} or {error}, query with null then reserve returned bytes + NUL, -1 on overflow.
	pub fn preview_subtitles(
		doc: &Captions,
		bytes: &[u8],
		ext: &str,
		tb: (i32, i32),
	) -> Result<(Captions, Vec<String>), String> {
		let doc = doc.encode();
		let mut out = subtitle_result(|buf, n| unsafe {
			quercus_editor_preview_subtitles_v1(
				doc.as_ptr(),
				doc.len(),
				bytes.as_ptr(),
				bytes.len(),
				ext.as_ptr(),
				ext.len(),
				tb.0,
				tb.1,
				buf,
				n,
			)
		})?;
		let doc = serde_json::from_value(out["document"].take()).map_err(|e| e.to_string())?;
		let warnings = serde_json::from_value(out["warnings"].take()).map_err(|e| e.to_string())?;
		Ok((doc, warnings))
	}

	/// Preview UTF-8 srt, vtt or ass (seconds per frame) shifted by a nonnegative frame offset. Use zero-based track index or -1 for new tracks. Existing targets supply their language. Overlaps and ASS layers spill to new tracks. C output is JSON {document,warnings} or {error}, query with null then reserve returned bytes + NUL, -1 on overflow.
	pub fn preview_subtitles_at(
		doc: &Captions,
		bytes: &[u8],
		ext: &str,
		tb: (i32, i32),
		track_index: i32,
		language: &str,
		offset: i64,
	) -> Result<(Captions, Vec<String>), String> {
		let doc = doc.encode();
		let mut out = subtitle_result(|buf, n| unsafe {
			quercus_editor_preview_subtitles_v2(
				doc.as_ptr(),
				doc.len(),
				bytes.as_ptr(),
				bytes.len(),
				ext.as_ptr(),
				ext.len(),
				tb.0,
				tb.1,
				track_index,
				language.as_ptr(),
				language.len(),
				offset,
				buf,
				n,
			)
		})?;
		let doc = serde_json::from_value(out["document"].take()).map_err(|e| e.to_string())?;
		let warnings = serde_json::from_value(out["warnings"].take()).map_err(|e| e.to_string())?;
		Ok((doc, warnings))
	}

	/// Format one zero-based track as srt, vtt or ass (no dot, seconds per frame). C output is UTF-8 JSON {text} or {error}, query with null then reserve returned bytes + NUL, -1 on overflow.
	pub fn serialize_subtitles(
		doc: &Captions,
		track: usize,
		ext: &str,
		tb: (i32, i32),
		size: (u32, u32),
	) -> Result<String, String> {
		let doc = doc.encode();
		let out = subtitle_result(|buf, n| unsafe {
			quercus_editor_serialize_subtitles_v1(
				doc.as_ptr(),
				doc.len(),
				track,
				ext.as_ptr(),
				ext.len(),
				tb.0,
				tb.1,
				size.0,
				size.1,
				buf,
				n,
			)
		})?;
		out["text"]
			.as_str()
			.map(str::to_owned)
			.ok_or_else(|| "Missing subtitle data".into())
	}
}

#[test]
fn subtitle_interchange_abi() {
	let empty = Captions::default();
	let src =
		"1\n00:00:01,001 --> 00:00:02,002\n你好\n\n2\n00:00:01,001 --> 00:00:03,003\nsecond\n";
	let tb = (1001, 30000);
	let size = (1920, 1080);
	let (doc, warnings) =
		EditorSession::preview_subtitles(&empty, src.as_bytes(), "SRT", tb).unwrap();
	assert!(warnings.is_empty());
	assert_eq!(doc.tracks.len(), 2);
	let preview = |target, tag: &str, offset| {
		EditorSession::preview_subtitles_at(&doc, src.as_bytes(), "srt", tb, target, tag, offset)
	};
	let (merged, _) = preview(0, "fr", 30).unwrap();
	assert_eq!(merged.tracks.len(), 3);
	assert_eq!(merged.tracks[0].cues[1].start, 60);
	assert_eq!(merged.tracks[2].language, "und");
	assert_eq!(preview(-1, "fr", 0).unwrap().0.tracks[2].language, "fr");
	for (target, tag, offset) in [
		(-2, "en", 0),
		(2, "en", 0),
		(-1, "bad_tag", 0),
		(0, "en", -1),
		(0, "en", i64::MAX),
	] {
		assert!(preview(target, tag, offset).is_err());
	}
	for ext in ["srt", "vtt", "ass"] {
		let text = EditorSession::serialize_subtitles(&doc, 0, ext, tb, size).unwrap();
		assert!(!text.contains("second"));
		let (next, warnings) =
			EditorSession::preview_subtitles(&doc, text.as_bytes(), ext, tb).unwrap();
		assert_eq!(warnings.is_empty(), ext == "srt");
		let cue = &next.tracks[2].cues[0];
		assert_eq!((cue.start, cue.end, cue.text.as_str()), (30, 60, "你好"));
		assert_eq!(next.tracks[..2], doc.tracks);
	}
	assert!(EditorSession::preview_subtitles(&empty, &[255], "vtt", tb).is_err());
	assert!(EditorSession::preview_subtitles(&empty, src.as_bytes(), "srt", (0, 30)).is_err());
	assert!(EditorSession::serialize_subtitles(&doc, 2, "srt", tb, size).is_err());
	assert!(EditorSession::serialize_subtitles(&doc, 0, "x.srt", tb, size).is_err());
}
