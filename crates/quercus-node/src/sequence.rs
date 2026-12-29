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

//! Sequence: the C++ `ViewerOutput`/`Sequence` pair — a node that owns
//! tracks, markers, work area, and playback caches.
//! `// CPP-PARITY: src/node/src/output/viewer/viewer.{h,cpp}`,
//! `// CPP-PARITY: src/node/src/project/sequence/sequence.{h,cpp}`.

use crate::handle;
use crate::id::NodeId;
use crate::input::Input;
use crate::node::{Category, NodeBehavior, NodeCore};
use crate::serializer;
use crate::value::{AudioParams, NodeValue, ValueType, VideoParams};
use quercus_core::configstore;
use quercus_core::Rational;
use std::any;

/// Sequence texture input id (C++ `ViewerOutput::k_texture_input`).
pub const TEXTURE_INPUT: &str = "tex_in";
/// Sequence audio samples input id (C++ `ViewerOutput::k_samples_input`).
pub const SAMPLES_INPUT: &str = "samples_in";
/// Sequence per-track input id format (C++ `Sequence::k_track_input_format`).
pub const TRACK_INPUT_FORMAT: &str = "track_in_%1";

/// One named single-layer audio submix / group bus owned by a sequence.
///
/// Audio tracks routed to this bus (`TrackBehavior::audio_submix == Some(id)`)
/// are summed after per-track effects, scaled by `gain` and `pan`, processed
/// through `audio_effects`, and mixed once into the sequence master bus.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioSubmixBus {
	/// Stable non-zero identifier unique within the owning sequence.
	pub id: u32,
	/// Human-readable bus name (UTF-8, XML-safe).
	pub name: String,
	/// Linear bus gain (`0.0..=4.0`, `1.0` = unity).
	pub gain: f64,
	/// Stereo balance pan (`-1.0..=1.0`, `0.0` = centre).
	pub pan: f64,
	/// Muted flag (`muted` always takes precedence over `solo`).
	pub muted: bool,
	/// Solo flag (participates in sequence-wide audio solo).
	pub solo: bool,
	/// Ordered submix-level audio effect chain.
	pub audio_effects: Vec<crate::block::ClipAudioEffect>,
}

impl AudioSubmixBus {
	/// New submix bus with unity gain, centre pan, unmuted, unsoloed, and an
	/// empty audio effect chain.
	pub fn new(id: u32, name: impl Into<String>) -> Self {
		Self {
			id,
			name: name.into(),
			gain: 1.0,
			pan: 0.0,
			muted: false,
			solo: false,
			audio_effects: Vec::new(),
		}
	}
}

/// Sequence behavior (viewer node).
pub struct SequenceBehavior {
	/// Opaque marker and work-area snapshot owned by the editor facade.
	pub editor_state: String,
	/// Track list node ids (video then audio, C++ order).
	pub track_lists: Vec<NodeId>,
	/// Timeline markers handle (quercustimeline, owned; created lazily by
	/// the facade through the C ABI).
	pub markers: handle::CHandle,
	/// Work area handle (quercustimeline, owned; created lazily by the
	/// facade through the C ABI).
	pub workarea: handle::CHandle,
	/// Length cache (C++ last_length_).
	pub last_length: quercus_core::Rational,
	/// Autocache toggles.
	pub autocache_video: bool,
	/// Audio autocache toggle.
	pub autocache_audio: bool,
	/// Playhead position (C++ ViewerOutput::playhead_).
	pub playhead: quercus_core::Rational,
	/// Video parameter streams.
	pub video_params: Vec<VideoParams>,
	/// Audio parameter streams.
	pub audio_params: Vec<AudioParams>,
	/// Single-layer named audio submix / group buses owned by this sequence.
	pub audio_submixes: Vec<AudioSubmixBus>,
	/// Next monotonic non-zero id to assign to a newly created audio submix
	/// bus (never decremented on delete so undo/redo never collides on ids).
	pub next_audio_submix_id: u32,
}

impl SequenceBehavior {
	/// Empty sequence with zero tracks and no parameters.
	pub fn new() -> Self {
		SequenceBehavior {
			editor_state: String::new(),
			track_lists: Vec::new(),
			markers: handle::CHandle::null(),
			workarea: handle::CHandle::null(),
			last_length: Rational::new(0, 1),
			autocache_video: false,
			autocache_audio: false,
			playhead: Rational::new(0, 1),
			video_params: Vec::new(),
			audio_params: Vec::new(),
			audio_submixes: Vec::new(),
			next_audio_submix_id: 1,
		}
	}

	/// Look up an audio submix bus by its sequence-local id.
	pub fn audio_submix(&self, id: u32) -> Option<&AudioSubmixBus> {
		if id == 0 {
			return None;
		}
		self.audio_submixes.iter().find(|bus| bus.id == id)
	}

	/// Mutably look up an audio submix bus by its sequence-local id.
	pub fn audio_submix_mut(&mut self, id: u32) -> Option<&mut AudioSubmixBus> {
		if id == 0 {
			return None;
		}
		self.audio_submixes.iter_mut().find(|bus| bus.id == id)
	}

	/// Reserve the next unused non-zero audio submix id for this sequence.
	pub fn allocate_audio_submix_id(&mut self) -> Option<u32> {
		let floor = self
			.audio_submixes
			.iter()
			.map(|bus| bus.id)
			.max()
			.unwrap_or(0)
			.checked_add(1)?;
		let id = self.next_audio_submix_id.max(floor).max(1);
		self.next_audio_submix_id = id.saturating_add(1);
		Some(id)
	}

	/// Constructor: the C++ `Sequence` input surface with default
	/// parameters but no track lists (`// CPP-PARITY: sequence.cpp:36`,
	/// `viewer.cpp:84`). Used by the serializer to rebuild a sequence
	/// from a file — the track lists arrive as separate nodes.
	pub fn create() -> (NodeCore, Box<dyn NodeBehavior>) {
		let mut core = NodeCore::new();
		// Bin item (C++ `sequence.cpp:37` `set_flag(k_is_item)`): nested
		// sequences are shared, never cloned, by dependency-graph copies.
		core.flags |= crate::node::flags::IS_ITEM;
		// Viewer parameter streams (C++ ViewerOutput::kVideoParamsInput /
		// kAudioParamsInput / kSubtitleParamsInput arrays).
		for (id, ty) in [
			("video_param_in", ValueType::VideoParams),
			("audio_param_in", ValueType::AudioParams),
			("subtitle_param_in", ValueType::None),
		] {
			let mut input = Input::new(id, ty, NodeValue::None);
			input.flags |= crate::input::flags::NOT_CONNECTABLE
				| crate::input::flags::NOT_KEYFRAMABLE
				| crate::input::flags::ARRAY
				| crate::input::flags::HIDDEN;
			core.add_input(input);
		}
		core.add_input(Input::new(
			TEXTURE_INPUT,
			ValueType::Texture,
			NodeValue::None,
		));
		core.add_input(Input::new(
			SAMPLES_INPUT,
			ValueType::Samples,
			NodeValue::None,
		));
		// One array input per track list (`track_in_%1`; the video list
		// owns track_in_0, audio track_in_1, subtitle track_in_2 —
		// `// CPP-PARITY: sequence.h`).
		for base in 0..3 {
			let mut track_input = Input::new(
				&TRACK_INPUT_FORMAT.replace("%1", &base.to_string()),
				ValueType::None,
				NodeValue::None,
			);
			track_input.flags |= crate::input::flags::ARRAY;
			core.add_input(track_input);
		}
		let mut behavior = SequenceBehavior::new();
		behavior.set_default_parameters();
		(core, Box::new(behavior))
	}

	/// Apply the default video/audio parameters (C++
	/// `ViewerOutput::set_default_parameters()`; the config lookups read
	/// the quercus_core config store directly).
	pub fn set_default_parameters(&mut self) {
		let config = configstore::ConfigStore::instance();
		let width = config.get_int(None, "DefaultSequenceWidth", 1920);
		let height = config.get_int(None, "DefaultSequenceHeight", 1080);
		let sample_rate = config.get_int(None, "DefaultSequenceAudioFrequency", 48000);
		// The canonical setting is the "num/den" string
		// `DefaultSequenceFrameRate` (a frame DURATION; the rate is
		// den/num, see quercus-task's footage import). The `...Num`/`...Den`
		// keys this used to read never existed anywhere in the config, so
		// every sequence silently fell back to 30/1 — while the app-side
		// playback clock defaulted to 25, and the audio chunks (sized by
		// the sequence time base) chronically underfed the output device.
		let (tb_num, tb_den) = config
			.get(None, "DefaultSequenceFrameRate")
			.ok()
			.and_then(|s| {
				let (n, d) = s.split_once('/')?;
				Some((n.trim().parse::<i64>().ok()?, d.trim().parse::<i64>().ok()?))
			})
			.filter(|(n, d)| *n > 0 && *d > 0)
			.unwrap_or((1001, 30000));

		self.video_params = vec![VideoParams {
			width,
			height,
			frame_rate: Rational::new(tb_den, tb_num),
			pixel_format: 4, // f32
			channels: 4,
			interlaced: false,
			..Default::default()
		}];
		self.audio_params = vec![AudioParams {
			sample_rate,
			channel_layout: 0x3, // stereo
			format: 4,           // f32
		}];
	}

	/// Recompute the cached lengths from the track lists (C++
	/// `ViewerOutput::verify_length()`).
	pub fn verify_length(
		&mut self,
		lengths: (
			quercus_core::Rational,
			quercus_core::Rational,
			quercus_core::Rational,
		),
	) {
		let (video, audio, overall) = lengths;
		self.last_length = overall;
		let _ = (video, audio);
	}

	/// Total stream counts.
	pub fn video_stream_count(&self) -> usize {
		self.video_params.len()
	}

	/// Number of audio streams in this sequence's stream list.
	///
	/// The count is the current `audio_params` length, i.e. what was loaded from
	/// the project file or edited in memory. The video counterpart is
	/// [`Self::video_stream_count`].
	pub fn audio_stream_count(&self) -> usize {
		self.audio_params.len()
	}
}

/// Write a rational as the attribute pair `<prefix>_num`/`<prefix>_den`.
fn write_rational_attributes(
	writer: &mut dyn serializer::XmlWrite,
	prefix: &str,
	value: quercus_core::Rational,
) {
	let numerator = format!("{}_num", prefix);
	let denominator = format!("{}_den", prefix);
	writer.attribute(&numerator, &value.numerator().to_string());
	writer.attribute(&denominator, &value.denominator().to_string());
}

/// Read a rational from the attribute pair `<prefix>_num`/`<prefix>_den`
/// (a missing denominator falls back to 1, so the value stays valid).
fn read_rational_attributes(
	reader: &dyn serializer::XmlRead,
	prefix: &str,
) -> quercus_core::Rational {
	let numerator = format!("{}_num", prefix);
	let denominator = format!("{}_den", prefix);
	let num = reader
		.attribute(&numerator)
		.and_then(|v| v.trim().parse::<i64>().ok())
		.unwrap_or(0);
	let den = reader
		.attribute(&denominator)
		.and_then(|v| v.trim().parse::<i64>().ok())
		.unwrap_or(1);
	Rational::new(num, den)
}

/// Read an integer attribute, falling back to `default` when absent or
/// malformed (the load path never fails on a missing field).
fn read_i32_attribute(reader: &dyn serializer::XmlRead, name: &str, default: i32) -> i32 {
	reader
		.attribute(name)
		.and_then(|v| v.trim().parse::<i32>().ok())
		.unwrap_or(default)
}

/// Read an unsigned integer attribute with the same fallback rules.
///
/// Parses the trimmed attribute text as `u64`; a missing attribute, an empty
/// string or malformed text yields `default`, so the load path never fails on
/// a missing field. The signed counterpart is `read_i32_attribute`.
///
/// # Arguments
///
/// * `reader` - XML source of the current element.
/// * `name` - attribute name to look up.
/// * `default` - value used when the attribute is absent or not a valid
///   `u64`.
fn read_u64_attribute(reader: &dyn serializer::XmlRead, name: &str, default: u64) -> u64 {
	reader
		.attribute(name)
		.and_then(|v| v.trim().parse::<u64>().ok())
		.unwrap_or(default)
}

/// Read a boolean attribute written as `1`/`0` (also accepts
/// `true`/`false`); absent means `false`.
///
/// Only the exact trimmed tokens `1` and `true` are truthy; `0`, `false`, an
/// empty string and malformed text all read as `false`, so the loader never
/// fails on this attribute. Pairs with the writer that emits `1`/`0`
/// (e.g. `interlaced`).
///
/// # Arguments
///
/// * `reader` - XML source of the current element.
/// * `name` - attribute name to look up; there is no default value because
///   the field is opt-in.
fn read_bool_attribute(reader: &dyn serializer::XmlRead, name: &str) -> bool {
	matches!(
		reader.attribute(name).as_deref().map(str::trim),
		Some("1" | "true")
	)
}

impl NodeBehavior for SequenceBehavior {
	fn name(&self) -> &str {
		"Sequence"
	}

	fn type_id(&self) -> &str {
		"org.olivevideoeditor.Olive.sequence"
	}

	fn categories(&self) -> &[Category] {
		&[Category::Output]
	}

	fn duplicate(&self, _core: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
		// A deep copy must keep the track-list/parameter state, or the
		// sequence reloads with no tracks. The timeline handles are
		// opaque and owned by the source project: the copy starts
		// unbound (the facade creates fresh handles on demand), matching
		// a freshly loaded sequence.
		Some(Box::new(SequenceBehavior {
			editor_state: self.editor_state.clone(),
			track_lists: self.track_lists.clone(),
			markers: handle::CHandle::null(),
			workarea: handle::CHandle::null(),
			last_length: self.last_length,
			autocache_video: self.autocache_video,
			autocache_audio: self.autocache_audio,
			playhead: self.playhead,
			video_params: self.video_params.clone(),
			audio_params: self.audio_params.clone(),
			audio_submixes: self.audio_submixes.clone(),
			next_audio_submix_id: self.next_audio_submix_id,
		}))
	}

	/// Custom project save (C++ `Sequence::SaveCustom` writes the
	/// workarea and markers; those live behind opaque quercustimeline
	/// handles in Rust, so only the track-list references and the
	/// behavior-owned parameter streams can be written here).
	///
	/// The parameter streams are persisted as one compact element per
	/// stream (attributes only, so no text escaping is needed):
	///
	/// ```xml
	/// <videoparams width="960" height="540" framerate_num="25"
	///              framerate_den="1" format="4" channels="4" interlaced="0"/>
	/// <audioparams samplerate="48000" layout="3" format="4"/>
	/// ```
	fn save_custom(&self, core: &NodeCore, writer: &mut dyn serializer::XmlWrite) {
		let _ = core;
		if !self.editor_state.is_empty() {
			writer.text_element("editorstate", &self.editor_state);
		}
		if !self.track_lists.is_empty() {
			writer.start_element("tracklists");
			for t in &self.track_lists {
				writer.text_element("tracklist", &t.identity().to_string());
			}
			writer.end_element(); // tracklists
		}
		// Video parameter streams (`ViewerOutput::k_video_params_input`
		// values live in the behavior, not in the node inputs).
		for v in &self.video_params {
			writer.start_element("videoparams");
			writer.attribute("width", &v.width.to_string());
			writer.attribute("height", &v.height.to_string());
			write_rational_attributes(writer, "framerate", v.frame_rate);
			writer.attribute("format", &v.pixel_format.to_string());
			writer.attribute("channels", &v.channels.to_string());
			writer.attribute("interlaced", if v.interlaced { "1" } else { "0" });
			if v.pixel_aspect_ratio != quercus_core::Rational::new(1, 1) {
				write_rational_attributes(writer, "pixelaspect", v.pixel_aspect_ratio);
			}
			if v.offset_x != 0.0 {
				writer.attribute("offsetx", &v.offset_x.to_string());
			}
			if v.offset_y != 0.0 {
				writer.attribute("offsety", &v.offset_y.to_string());
			}
			writer.end_element(); // videoparams
		}
		// Audio parameter streams, same convention.
		for a in &self.audio_params {
			writer.start_element("audioparams");
			writer.attribute("samplerate", &a.sample_rate.to_string());
			writer.attribute("layout", &a.channel_layout.to_string());
			writer.attribute("format", &a.format.to_string());
			writer.end_element(); // audioparams
		}
		if !self.audio_submixes.is_empty() {
			writer.start_element("audio_submixes");
			for submix in &self.audio_submixes {
				if submix.id == 0 {
					continue;
				}
				writer.start_element("audio_submix");
				writer.attribute("id", &submix.id.to_string());
				writer.attribute("name", &submix.name);
				let gain = if submix.gain.is_finite() {
					submix.gain.clamp(0.0, 4.0)
				} else {
					1.0
				};
				let pan = if submix.pan.is_finite() {
					submix.pan.clamp(-1.0, 1.0)
				} else {
					0.0
				};
				writer.attribute("gain", &gain.to_string());
				writer.attribute("pan", &pan.to_string());
				writer.attribute("muted", if submix.muted { "1" } else { "0" });
				writer.attribute("solo", if submix.solo { "1" } else { "0" });
				crate::block::save_audio_effects(writer, &submix.audio_effects);
				writer.end_element(); // audio_submix
			}
			writer.end_element(); // audio_submixes
		}
	}

	/// Custom project load (C++ `Sequence::LoadCustom`): the track-list
	/// references are collected here and resolved to live ids by the
	/// serializer's post-load pass; the parameter streams are restored
	/// into the behavior.
	///
	/// Backward compatibility: a file without `<videoparams>` /
	/// `<audioparams>` elements (every pre-existing project, and the C++
	/// writer) leaves the constructor defaults untouched. Unknown
	/// elements are skipped.
	fn load_custom(&mut self, _core: &mut NodeCore, reader: &mut dyn serializer::XmlRead) -> bool {
		let mut video_params: Vec<VideoParams> = Vec::new();
		let mut audio_params: Vec<AudioParams> = Vec::new();
		let mut has_video_params = false;
		let mut has_audio_params = false;
		while reader.next_start_element() {
			match reader.name() {
				"editorstate" => self.editor_state = reader.read_element_text(),
				"tracklists" => {
					while reader.next_start_element() {
						if reader.name() == "tracklist" {
							if let Some(id) =
								serializer::parse_node_ref(&reader.read_element_text())
							{
								self.track_lists.push(id);
							}
						} else {
							reader.skip_current_element();
						}
					}
				}
				"videoparams" => {
					has_video_params = true;
					video_params.push(VideoParams {
						width: read_i32_attribute(reader, "width", 0),
						height: read_i32_attribute(reader, "height", 0),
						frame_rate: read_rational_attributes(reader, "framerate"),
						pixel_format: read_i32_attribute(reader, "format", 0),
						channels: read_i32_attribute(reader, "channels", 0),
						interlaced: read_bool_attribute(reader, "interlaced"),
						pixel_aspect_ratio: if reader.attribute("pixelaspect_num").is_some()
							|| reader.attribute("pixelaspect_den").is_some()
						{
							read_rational_attributes(reader, "pixelaspect")
						} else {
							Rational::new(1, 1)
						},
						offset_x: reader
							.attribute("offsetx")
							.and_then(|v| v.trim().parse().ok())
							.unwrap_or(0.0),
						offset_y: reader
							.attribute("offsety")
							.and_then(|v| v.trim().parse().ok())
							.unwrap_or(0.0),
					});
					reader.skip_current_element();
				}
				"audioparams" => {
					has_audio_params = true;
					audio_params.push(AudioParams {
						sample_rate: read_i32_attribute(reader, "samplerate", 0),
						channel_layout: read_u64_attribute(reader, "layout", 0),
						format: read_i32_attribute(reader, "format", 0),
					});
					reader.skip_current_element();
				}
				"audio_submixes" => {
					self.audio_submixes.clear();
					let mut seen_ids = std::collections::HashSet::new();
					while reader.next_start_element() {
						if reader.name() != "audio_submix" {
							reader.skip_current_element();
							continue;
						}
						let id = reader
							.attribute("id")
							.and_then(|v| v.trim().parse::<u32>().ok())
							.unwrap_or(0);
						if id == 0 || !seen_ids.insert(id) {
							reader.skip_current_element();
							continue;
						}
						let name = reader.attribute("name").unwrap_or_default();
						let gain = reader
							.attribute("gain")
							.and_then(|v| v.trim().parse::<f64>().ok())
							.filter(|v| v.is_finite())
							.map(|v| v.clamp(0.0, 4.0))
							.unwrap_or(1.0);
						let pan = reader
							.attribute("pan")
							.and_then(|v| v.trim().parse::<f64>().ok())
							.filter(|v| v.is_finite())
							.map(|v| v.clamp(-1.0, 1.0))
							.unwrap_or(0.0);
						let muted = read_bool_attribute(reader, "muted");
						let solo = read_bool_attribute(reader, "solo");
						let mut audio_effects = Vec::new();
						while reader.next_start_element() {
							if reader.name() == "audio_effects" {
								crate::block::load_audio_effects(reader, &mut audio_effects);
							} else {
								reader.skip_current_element();
							}
						}
						self.audio_submixes.push(AudioSubmixBus {
							id,
							name,
							gain,
							pan,
							muted,
							solo,
							audio_effects,
						});
					}
					self.next_audio_submix_id = self
						.audio_submixes
						.iter()
						.map(|bus| bus.id)
						.max()
						.unwrap_or(0)
						.saturating_add(1)
						.max(1);
				}
				_ => reader.skip_current_element(),
			}
		}
		// Only replace the defaults when the file actually carried the
		// segments: old files keep the constructor's parameters.
		if has_video_params {
			self.video_params = video_params;
		}
		if has_audio_params {
			self.audio_params = audio_params;
		}
		true
	}

	fn as_any(&self) -> Option<&dyn any::Any> {
		Some(self)
	}

	fn as_any_mut(&mut self) -> Option<&mut dyn any::Any> {
		Some(self)
	}
}

impl Default for SequenceBehavior {
	fn default() -> Self {
		SequenceBehavior::new()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::serializer::{XmlRead, XmlWrite};

	/// `save_custom`/`load_custom` round-trip the parameter streams
	/// through the real XML bridge, and an unknown segment is skipped
	/// without losing the surrounding data.
	#[test]
	fn custom_segment_round_trips_parameter_streams() {
		let mut seq = SequenceBehavior::new();
		seq.video_params = vec![VideoParams {
			width: 960,
			height: 540,
			frame_rate: quercus_core::Rational::new(25, 1),
			pixel_format: 4,
			channels: 4,
			interlaced: false,
			..Default::default()
		}];
		seq.audio_params = vec![AudioParams {
			sample_rate: 48000,
			channel_layout: 3,
			format: 4,
		}];

		let mut writer = crate::serializer::XmlWriterBridge::new().expect("XML writer");
		writer.start_element("custom");
		seq.save_custom(&NodeCore::new(), &mut writer);
		// A segment written by a newer build that this one does not know.
		writer.start_element("futuresegment");
		writer.attribute("value", "1");
		writer.end_element();
		writer.end_element(); // custom
		let xml = writer.output();
		assert!(
			xml.contains("<videoparams width=\"960\" height=\"540\" framerate_num=\"25\" framerate_den=\"1\" format=\"4\" channels=\"4\" interlaced=\"0\""),
			"compact video params: {xml}"
		);

		let mut reader = crate::serializer::XmlReaderBridge::new(&xml).expect("XML reader");
		assert!(reader.next_start_element(), "positioned on <custom>");
		let mut loaded = SequenceBehavior::new();
		assert!(loaded.load_custom(&mut NodeCore::new(), &mut reader));
		assert_eq!(loaded.video_params, seq.video_params);
		assert_eq!(loaded.audio_params, seq.audio_params);
	}

	/// A legacy `<custom>` carrying only `<tracklists>` leaves the
	/// behavior's parameters untouched (the serializer constructs
	/// sequences through `create()`, whose defaults must survive).
	#[test]
	fn legacy_custom_segment_leaves_parameters_untouched() {
		let xml = "<custom><tracklists><tracklist>7</tracklist></tracklists></custom>";
		let mut reader = crate::serializer::XmlReaderBridge::new(xml).expect("XML reader");
		assert!(reader.next_start_element());
		let mut seq = SequenceBehavior::new();
		seq.video_params = vec![VideoParams {
			width: 1280,
			height: 720,
			frame_rate: quercus_core::Rational::new(30000, 1001),
			pixel_format: 4,
			channels: 4,
			interlaced: true,
			..Default::default()
		}];
		assert!(seq.load_custom(&mut NodeCore::new(), &mut reader));
		assert_eq!(seq.video_params.len(), 1);
		assert_eq!(seq.video_params[0].width, 1280);
		assert!(seq.video_params[0].interlaced);
		assert!(seq.audio_submixes.is_empty());
	}

	#[test]
	fn custom_segment_round_trips_audio_submixes_and_deduplicates_invalid() {
		use crate::block::{
			ClipAudioEffect, AUDIO_EFFECT_DUCKING_TYPE_ID, AUDIO_EFFECT_VOLUME_TYPE_ID,
			AUDIO_VOLUME_INPUT,
		};
		let mut seq = SequenceBehavior::new();
		let mut music = AudioSubmixBus::new(1, "Music");
		music.gain = 0.65;
		music.pan = -0.25;
		music.muted = false;
		music.solo = true;
		let mut vol = ClipAudioEffect::new(AUDIO_EFFECT_VOLUME_TYPE_ID);
		vol.set_param(AUDIO_VOLUME_INPUT, NodeValue::Float(0.8));
		let mut duck = ClipAudioEffect::new(AUDIO_EFFECT_DUCKING_TYPE_ID);
		duck.sidechain_track = Some(NodeId::from_identity(42).expect("valid id"));
		music.audio_effects = vec![vol, duck];
		seq.audio_submixes.push(music);

		let mut writer = crate::serializer::XmlWriterBridge::new().expect("XML writer");
		writer.start_element("custom");
		seq.save_custom(&NodeCore::new(), &mut writer);
		writer.end_element();
		let xml = writer.output();
		assert!(xml.contains("<audio_submixes>"), "xml: {xml}");
		assert!(xml.contains("name=\"Music\""), "xml: {xml}");

		let mut reader = crate::serializer::XmlReaderBridge::new(&xml).expect("XML reader");
		assert!(reader.next_start_element());
		let mut loaded = SequenceBehavior::new();
		assert!(loaded.load_custom(&mut NodeCore::new(), &mut reader));
		assert_eq!(loaded.audio_submixes, seq.audio_submixes);
		assert_eq!(loaded.next_audio_submix_id, 2);

		// Invalid id=0 and duplicate id=1 entries are ignored on load.
		let malformed = "<custom><audio_submixes>\
			<audio_submix id=\"0\" name=\"Zero\"/>\
			<audio_submix id=\"1\" name=\"First\" gain=\"9.0\" pan=\"-3.0\"/>\
			<audio_submix id=\"1\" name=\"Dup\"/>\
		</audio_submixes></custom>";
		let mut reader = crate::serializer::XmlReaderBridge::new(malformed).expect("XML reader");
		assert!(reader.next_start_element());
		let mut loaded = SequenceBehavior::new();
		assert!(loaded.load_custom(&mut NodeCore::new(), &mut reader));
		assert_eq!(loaded.audio_submixes.len(), 1);
		assert_eq!(loaded.audio_submixes[0].name, "First");
		assert_eq!(loaded.audio_submixes[0].gain, 4.0);
		assert_eq!(loaded.audio_submixes[0].pan, -1.0);
	}
}

#[test]
fn nondefault_par_and_offsets_round_trip_without_changing_legacy_shape() {
	use crate::serializer::{XmlRead, XmlWrite};

	let mut seq = SequenceBehavior::new();
	seq.video_params = vec![VideoParams {
		width: 3840,
		height: 2160,
		frame_rate: quercus_core::Rational::new(25, 1),
		pixel_format: 4,
		channels: 4,
		interlaced: false,
		pixel_aspect_ratio: quercus_core::Rational::new(3, 2),
		offset_x: 10.0,
		offset_y: 20.0,
	}];
	let mut writer = crate::serializer::XmlWriterBridge::new().expect("XML writer");
	writer.start_element("custom");
	seq.save_custom(&NodeCore::new(), &mut writer);
	writer.end_element();
	let xml = writer.output();
	assert!(xml.contains("pixelaspect_num=\"3\""));
	assert!(xml.contains("pixelaspect_den=\"2\""));
	assert!(xml.contains("offsetx=\"10\""));
	assert!(xml.contains("offsety=\"20\""));
	let mut reader = crate::serializer::XmlReaderBridge::new(&xml).expect("XML reader");
	assert!(reader.next_start_element());
	let mut loaded = SequenceBehavior::new();
	assert!(loaded.load_custom(&mut NodeCore::new(), &mut reader));
	assert_eq!(loaded.video_params, seq.video_params);
}
