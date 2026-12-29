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

//! Blocks (C++ `Block`, `ClipBlock`, `GapBlock`, `TransitionBlock`).
//! `// CPP-PARITY: src/node/src/block/*`.

use crate::nodes;
use crate::serializer;
use quercus_core::{Rational, TimeRange};
use std::any;

use crate::id::NodeId;
use crate::input::Input;
use crate::keyframe::KeyframeTrack;
use crate::node::{Category, NodeBehavior, NodeCore};
use crate::value::{NodeValue, NodeValueRow, NodeValueTable, ValueType};

/// Volume effect type id (matches `nodes::volume::VolumeNode::type_id`).
pub const AUDIO_EFFECT_VOLUME_TYPE_ID: &str = "org.olivevideoeditor.Olive.volume";

/// Pan effect type id (matches `nodes::pan::PanNode::type_id`).
pub const AUDIO_EFFECT_PAN_TYPE_ID: &str = "org.olivevideoeditor.Olive.pan";

/// Three-band EQ effect type id (matches `nodes::eq::EqNode::type_id`).
pub const AUDIO_EFFECT_EQ_TYPE_ID: &str = "org.olivevideoeditor.Olive.eq";

/// Dynamics compressor effect type id (matches
/// `nodes::compressor::CompressorNode::type_id`).
pub const AUDIO_EFFECT_COMPRESSOR_TYPE_ID: &str = "org.olivevideoeditor.Olive.compressor";

/// Brick-wall limiter effect type id (matches
/// `nodes::limiter::LimiterNode::type_id`).
pub const AUDIO_EFFECT_LIMITER_TYPE_ID: &str = "org.olivevideoeditor.Olive.limiter";

/// Noise gate effect type id (matches `nodes::gate::GateNode::type_id`).
pub const AUDIO_EFFECT_GATE_TYPE_ID: &str = "org.olivevideoeditor.Olive.gate";

/// Sidechain ducker effect type id (matches
/// `nodes::ducking::DuckingNode::type_id`). In clip mixing its sidechain is
/// the already-mixed sequence accumulator at that clip's position (see
/// [`ClipAudioEffect`] and the renderer docs).
pub const AUDIO_EFFECT_DUCKING_TYPE_ID: &str = "org.olivevideoeditor.Olive.ducking";

/// Base clip audio gain keyframe input id (`audio_gain`).
pub const AUDIO_GAIN_INPUT: &str = "audio_gain";

/// Volume effect parameter input id (`volume_in`).
pub const AUDIO_VOLUME_INPUT: &str = "volume_in";

/// Pan effect parameter input id (`panning_in`).
pub const AUDIO_PAN_INPUT: &str = "panning_in";

/// EQ low-band gain in dB.
pub const AUDIO_EQ_LOW_GAIN_INPUT: &str = "low_gain_db";
/// EQ mid-band gain in dB.
pub const AUDIO_EQ_MID_GAIN_INPUT: &str = "mid_gain_db";
/// EQ high-band gain in dB.
pub const AUDIO_EQ_HIGH_GAIN_INPUT: &str = "high_gain_db";
/// Compressor threshold in dBFS.
pub const AUDIO_COMP_THRESHOLD_INPUT: &str = "threshold_db";
/// Compressor ratio (n:1).
pub const AUDIO_COMP_RATIO_INPUT: &str = "ratio";
/// Compressor attack in milliseconds.
pub const AUDIO_COMP_ATTACK_INPUT: &str = "attack_ms";
/// Compressor release in milliseconds.
pub const AUDIO_COMP_RELEASE_INPUT: &str = "release_ms";
/// Compressor makeup gain in dB.
pub const AUDIO_COMP_MAKEUP_INPUT: &str = "makeup_db";
/// Limiter ceiling in dBFS.
pub const AUDIO_LIMITER_CEILING_INPUT: &str = "ceiling_db";
/// Limiter release time in milliseconds.
pub const AUDIO_LIMITER_RELEASE_INPUT: &str = "release_ms";
/// Gate threshold in dBFS.
pub const AUDIO_GATE_THRESHOLD_INPUT: &str = "threshold_db";
/// Gate attack time in milliseconds.
pub const AUDIO_GATE_ATTACK_INPUT: &str = "attack_ms";
/// Gate release time in milliseconds.
pub const AUDIO_GATE_RELEASE_INPUT: &str = "release_ms";
/// Gate hold time in milliseconds.
pub const AUDIO_GATE_HOLD_INPUT: &str = "hold_ms";
/// Ducking detector threshold in dBFS.
pub const AUDIO_DUCKING_THRESHOLD_INPUT: &str = "threshold_db";
/// Ducking gain reduction in dB (negative).
pub const AUDIO_DUCKING_AMOUNT_INPUT: &str = "amount_db";
/// Ducking attack time in milliseconds.
pub const AUDIO_DUCKING_ATTACK_INPUT: &str = "attack_ms";
/// Ducking release time in milliseconds.
pub const AUDIO_DUCKING_RELEASE_INPUT: &str = "release_ms";

/// One entry of a clip's audio effect chain.
///
/// The chain lives on the clip (rather than being resolved from graph
/// connections) so that the montage builder, the mixer and the C ABI all
/// see the same ordered list. The built-in float-parameter effects are
/// `Volume`, `Pan`, `EQ`, `Compressor`, `Limiter`, `Gate` and `Ducking`;
/// an unknown `type_id` is carried through and skipped with a one-shot
/// render warning. Clip Volume and Pan support keyframes. Other effect
/// parameters are static. Graph-attached OFX audio effects remain unsupported.
///
/// `Ducking` is a sidechain effect: when [`Self::sidechain_track`] is `Some`,
/// its detector comes from the post-track-FX output of that audio track; when
/// `None`, its detector falls back to the already-mixed sequence accumulator at
/// this clip's or track's position (montage order). It is bypassed on the
/// master bus, which has no sidechain.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClipAudioEffect {
	/// Effect type id (`org.olivevideoeditor.Olive.volume` / `.pan`).
	pub type_id: String,
	/// Disabled effects are bypassed by the mixer.
	pub enabled: bool,
	/// Static parameter values keyed by the node input id.
	pub params: Vec<(String, NodeValue)>,
	/// Animated parameter keyframe tracks keyed by the node input id.
	pub keyframes: Vec<(String, KeyframeTrack)>,
	/// Optional explicit sidechain source audio track id (used by `Ducking`).
	/// `None` uses the legacy sequence-accumulator fallback.
	/// `Some(NodeId::INVALID)` preserves a missing source as silence.
	pub sidechain_track: Option<NodeId>,
}

impl ClipAudioEffect {
	/// New enabled effect with no explicit parameters (the node defaults
	/// apply: Volume 1.0, Pan 0.0), no keyframes, and no explicit sidechain track.
	pub fn new(type_id: impl Into<String>) -> Self {
		ClipAudioEffect {
			type_id: type_id.into(),
			enabled: true,
			..Default::default()
		}
	}

	/// Looks up the static value stored for the node input `input`.
	///
	/// Returns `None` when the effect carries no explicit value for that input,
	/// in which case the node's own default applies. The returned reference
	/// borrows `self` until the next mutation. Counterpart of
	/// [`Self::set_param`].
	pub fn param(&self, input: &str) -> Option<&NodeValue> {
		self.params
			.iter()
			.find(|(id, _)| id == input)
			.map(|(_, value)| value)
	}

	/// Sets a static parameter value on this effect.
	///
	/// `input` is the node input id (for example `"volume_in"`); `value` is
	/// stored by value. An existing entry for `input` is replaced in place, so
	/// the parameter order written to the project file stays stable; a new id is
	/// appended. Read the value back with [`Self::param`].
	pub fn set_param(&mut self, input: &str, value: NodeValue) {
		if let Some((_, existing)) = self.params.iter_mut().find(|(id, _)| id == input) {
			*existing = value;
		} else {
			self.params.push((input.to_string(), value));
		}
	}

	/// Looks up the keyframe track stored for the node input `input`.
	pub fn keyframe_track(&self, input: &str) -> Option<&KeyframeTrack> {
		self.keyframes
			.iter()
			.find(|(id, _)| id == input)
			.map(|(_, track)| track)
	}

	/// Mutable keyframe track for `input`, creating an empty track if absent.
	pub fn keyframe_track_mut(&mut self, input: &str) -> &mut KeyframeTrack {
		if let Some(pos) = self.keyframes.iter().position(|(id, _)| id == input) {
			&mut self.keyframes[pos].1
		} else {
			self.keyframes
				.push((input.to_string(), KeyframeTrack::new()));
			&mut self.keyframes.last_mut().unwrap().1
		}
	}
}

/// Block core data (C++ `Block` members): timeline span + media range.
#[derive(Clone, Debug)]
pub struct BlockCore {
	/// Native image extent at insertion. Absent in legacy projects whose
	/// single-frame media was stretched to the sequence raster.
	pub still_extent: Option<(i32, i32)>,
	/// Position and length on the timeline.
	pub range: TimeRange,
	/// Media in-point.
	pub media_in: Rational,
	/// Speed (1.0 = normal).
	pub speed: f64,
	/// Reversed flag.
	pub reversed: bool,
	/// Linked blocks (C++ block_links_).
	pub links: Vec<NodeId>,
	/// Enabled flag (C++ `Block::enabled_`).
	pub enabled: bool,
	/// Runtime only: audio follow video muted this block for a silent angle.
	pub afv_muted: bool,
	/// Maintain audio pitch (ClipBlock `maintain_audio_pitch_in`).
	pub maintain_audio_pitch: bool,
	/// Loop mode (ClipBlock `loop_in`).
	pub loop_mode: i32,
	/// Owning track id (None when trackless).
	pub track: Option<NodeId>,
	/// Per-clip audio gain (1.0 = unity).
	pub audio_gain: f64,
	/// Animated keyframe track for per-clip audio gain (empty when static).
	pub audio_gain_keyframes: KeyframeTrack,
	/// Per-clip stereo pan (-1 = hard left, 0 = centre, 1 = hard right).
	/// The mixer uses the constant-power (equal-power) law, so centre is
	/// -3 dB on both channels rather than unity.
	pub audio_pan: f64,
	/// Linear fade-in duration anchored at the clip's timeline in-point.
	pub audio_fade_in: Rational,
	/// Linear fade-out duration anchored at the clip's timeline out-point.
	pub audio_fade_out: Rational,
	/// Ordered audio effect chain (source-first; applied after gain/pan/
	/// fade by the mixer).
	pub audio_effects: Vec<ClipAudioEffect>,
}

impl Default for BlockCore {
	fn default() -> Self {
		BlockCore {
			still_extent: None,
			range: TimeRange::new(Rational::new(0, 1), Rational::new(1, 1)),
			media_in: Rational::new(0, 1),
			speed: 1.0,
			reversed: false,
			links: Vec::new(),
			enabled: true,
			afv_muted: false,
			maintain_audio_pitch: false,
			loop_mode: 0,
			track: None,
			audio_gain: 1.0,
			audio_gain_keyframes: KeyframeTrack::new(),
			audio_pan: 0.0,
			audio_fade_in: Rational::new(0, 1),
			audio_fade_out: Rational::new(0, 1),
			audio_effects: Vec::new(),
		}
	}
}

impl BlockCore {
	/// The timeline in-point: the inclusive start of the block's span (C++
	/// `Block::in()`).
	///
	/// Together with [`Self::out`] this is the block's placement on the
	/// timeline, independent of the media range (`media_in` / [`Self::media_out`]).
	pub fn in_(&self) -> Rational {
		self.range.in_()
	}

	/// The timeline out-point: the exclusive end of the block's span (C++
	/// `Block::out()`).
	///
	/// Use [`Self::length`] rather than subtracting by hand; the span is stored
	/// as `in_..out` and normalized.
	pub fn out(&self) -> Rational {
		self.range.out()
	}

	/// The timeline length, `out() - in()` (C++ `Block::length()`).
	///
	/// The underlying range is normalized on construction, so the value is never
	/// negative. The default [`BlockCore`] spans `0..1`.
	pub fn length(&self) -> Rational {
		self.range.length()
	}

	/// Moves the timeline in-point to `in_`, keeping the current length.
	///
	/// `in_` is a timeline time; the out-point becomes `in_ + length()`. The
	/// media in-point is left untouched, so the same media content is shown at a
	/// new timeline position. Contrast [`Self::set_out`], which keeps the
	/// in-point instead.
	pub fn set_in(&mut self, in_: Rational) {
		let length = self.length();
		self.range = TimeRange::new(in_, in_ + length);
	}

	/// Set the out-point, keeping the in-point (C++ `Block::set_out`).
	pub fn set_out(&mut self, out: Rational) {
		self.range = TimeRange::new(self.in_(), out);
	}

	/// Set the length, keeping the timeline in-point and the media in-point
	/// anchored (C++ `Block::set_length_and_media_out`): the out-point
	/// shifts (and the media out follows it). The stored-range model has no
	/// track layout to derive the in-point from, so the caller arranges the
	/// neighbouring blocks explicitly when a different anchor is wanted.
	pub fn set_length_and_media_out(&mut self, length: Rational) {
		self.range = TimeRange::new(self.in_(), self.in_() + length);
	}

	/// Set the length, keeping the timeline in-point and the MEDIA OUT
	/// anchored (C++ `Block::set_length_and_media_in`): the media in-point
	/// moves by `old_length - length` so the media content end stays put
	/// while the timeline out-point follows the length.
	pub fn set_length_and_media_in(&mut self, length: Rational) {
		let delta = self.length() - length;
		self.range = TimeRange::new(self.in_(), self.in_() + length);
		self.media_in = self.media_in + delta;
	}

	/// Set the length, keeping the timeline OUT-point and the media content
	/// between the two ends anchored: the in-point shifts by the length
	/// delta and the media in-point follows it, so the media out stays put
	/// too (the stored-range model's net for a head trim, where the C++
	/// derives the new in-point from the resized previous block).
	pub fn set_length_keeping_out(&mut self, length: Rational) {
		let delta = self.length() - length;
		let out = self.out();
		self.range = TimeRange::new(out - length, out);
		self.media_in = self.media_in + delta;
	}

	/// The media out-point, computed as `media_in + length()` (C++
	/// `Block::media_out`).
	///
	/// The timeline length is used directly, so `speed` is not folded in: at
	/// non-unit speed the result is the media in-point plus the timeline span,
	/// not the media that is actually consumed. Pairs with [`Self::in_`] /
	/// [`Self::out`] for the timeline side of the span.
	pub fn media_out(&self) -> Rational {
		self.media_in + self.length()
	}

	/// Preserve the source clock when trimming or splitting. A reversed
	/// block measures from its end, so resizing also changes its origin.
	pub fn media_in_for_range(&self, start: Rational, end: Rational) -> Rational {
		let at_start = self.media_time(start);
		if self.reversed {
			at_start - (end - start)
		} else {
			at_start
		}
	}

	/// Convert an absolute timeline timestamp to the source clock. A move
	/// changes only the timeline origin, while a head trim changes both.
	pub fn media_time(&self, time: Rational) -> Rational {
		let mut media = time - self.in_();
		if (self.speed - 1.0).abs() > 1e-9 {
			if self.speed.abs() < 1e-12 {
				media = Rational::new(0, 1);
			} else {
				media = Rational::from_double(media.to_f64() * self.speed);
			}
		}
		if self.reversed {
			media = self.length() - media;
		}
		media + self.media_in
	}
}

/// Clip block behavior (media-bearing block; C++ `ClipBlock`).
pub struct ClipBlockBehavior {
	/// Block core.
	pub core: BlockCore,
	/// Connected footage (via the footage input edge).
	pub footage: Option<NodeId>,
}

/// Gap block behavior (empty span; C++ `GapBlock`).
pub struct GapBlockBehavior {
	/// Block core.
	pub core: BlockCore,
}

/// Transition block behavior (C++ `TransitionBlock`).
pub struct TransitionBlockBehavior {
	/// Block core.
	pub core: BlockCore,
	/// In offset (C++ in_offset).
	pub in_offset: Rational,
	/// Out offset.
	pub out_offset: Rational,
}

/// Adjustment block behavior: a block spanning a timeline range that hosts
/// an effect chain (the "adjustment layer"). Its effect chain is attached
/// exactly like a clip's, through `tex_in`; the source texture is supplied
/// by the renderer (the composite of the tracks below), so `value()` only
/// passes a connected texture through and a bare adjustment block is inert.
pub struct AdjustmentBlockBehavior {
	/// Block core.
	pub core: BlockCore,
}

/// ClipBlock input ids (C++ `clip.cpp`).
pub mod clip_input {
	/// `tex_in` (texture, static) — the clip's effect input (C++
	/// `set_effect_input`; the Rust clip keeps the `tex_in` naming used by
	/// every effect node while C++ master names the buffer `buffer_in`).
	pub const TEXTURE_INPUT: &str = "tex_in";
	/// `media_in_in` (rational, static).
	pub const MEDIA_IN: &str = "media_in_in";
	/// `speed_in` (float, static).
	pub const SPEED: &str = "speed_in";
	/// `reverse_in` (boolean, static).
	pub const REVERSE: &str = "reverse_in";
	/// `maintain_audio_pitch_in` (boolean, static).
	pub const MAINTAIN_AUDIO_PITCH: &str = "maintain_audio_pitch_in";
	/// `loop_in` (combo, static).
	pub const LOOP_MODE: &str = "loop_in";
}

/// TransitionBlock connection inputs (C++ `transition.cpp`).
pub mod transition_input {
	/// `out_block_in` (the outgoing side).
	pub const OUT_BLOCK: &str = "out_block_in";
	/// `in_block_in` (the incoming side).
	pub const IN_BLOCK: &str = "in_block_in";
	/// The transition style combo (`crate::nodes::transitions` owns the
	/// names and the shader ids they map to). Not part of the C++ input
	/// set — the C++ transition block is cross-dissolve only.
	pub const TYPE_INPUT: &str = "type_in";
}

/// AdjustmentBlock input ids.
pub mod adjustment_input {
	/// `tex_in` (texture, static) — the adjustment layer's effect input
	/// (same id every effect node and the clip use, so the effect chain
	/// machinery works unchanged).
	pub const TEXTURE_INPUT: &str = "tex_in";
}

/// Serialize one audio-effect parameter as `(type tag, text value)`.
/// Phase 1 effects use float parameters; the other plain-data forms are
/// carried so a future effect model does not need a file-format break.
fn audio_param_to_text(value: &NodeValue) -> (&'static str, String) {
	match value {
		NodeValue::Int(v) => ("int", v.to_string()),
		NodeValue::Float(v) => ("float", v.to_string()),
		NodeValue::Boolean(v) => ("bool", if *v { "1" } else { "0" }.to_string()),
		NodeValue::Text(v) => ("text", v.clone()),
		NodeValue::Rational(v) => ("rational", v.to_display_string()),
		_ => ("float", value.to_double().to_string()),
	}
}

/// Rebuilds a [`NodeValue`] from its serialized `(type tag, text)` form.
///
/// `kind` is the `type` attribute written by [`audio_param_to_text`]
/// (`"int"`, `"bool"`, `"text"`, `"rational"`, anything else = float) and
/// `text` is the element text. A numeric parse failure falls back to `0` /
/// `0.0`, `"bool"` accepts `"1"` or `"true"`, and an unknown tag degrades to
/// a float so a malformed parameter never fails the whole project load.
fn audio_param_from_text(kind: &str, text: &str) -> NodeValue {
	match kind {
		"int" => NodeValue::Int(text.trim().parse().unwrap_or(0)),
		"bool" => NodeValue::Boolean(text.trim() == "1" || text.trim() == "true"),
		"text" => NodeValue::Text(text.to_string()),
		"rational" => NodeValue::Rational(Rational::from_string(text)),
		_ => NodeValue::Float(text.trim().parse().unwrap_or(0.0)),
	}
}

/// Writes an ordered audio-effect chain as `<audio_effects>...</audio_effects>`.
/// Writes nothing when `effects` is empty so legacy / effect-free files stay
/// clean and backward-compatible. Reader counterpart: [`load_audio_effects`].
pub(crate) fn save_audio_effects(
	writer: &mut dyn serializer::XmlWrite,
	effects: &[ClipAudioEffect],
) {
	if effects.is_empty() {
		return;
	}
	writer.start_element("audio_effects");
	for effect in effects {
		writer.start_element("audio_effect");
		writer.attribute("type_id", &effect.type_id);
		writer.attribute("enabled", if effect.enabled { "1" } else { "0" });
		if let Some(track) = effect.sidechain_track.filter(|id| id.valid()) {
			writer.attribute("sidechain_track", &track.identity().to_string());
		} else if effect.sidechain_track.is_some() {
			writer.attribute("sidechain_missing", "1");
		}
		for (input, value) in &effect.params {
			let (kind, text) = audio_param_to_text(value);
			writer.start_element("param");
			writer.attribute("input", input);
			writer.attribute("type", kind);
			writer.characters(&text);
			writer.end_element(); // param
		}
		save_audio_keyframes(
			writer,
			effect
				.keyframes
				.iter()
				.map(|(input, track)| (input.as_str(), track)),
		);
		writer.end_element(); // audio_effect
	}
	writer.end_element(); // audio_effects
}

/// Write non-empty `(input, KeyframeTrack)` pairs inside an `<audio_keyframes>`
/// wrapper. Empty tracks produce no XML so legacy/static clips stay compact.
fn save_audio_keyframes<'a>(
	writer: &mut dyn serializer::XmlWrite,
	tracks: impl IntoIterator<Item = (&'a str, &'a KeyframeTrack)>,
) {
	let mut opened = false;
	for (input, track) in tracks {
		if input.is_empty() || track.is_empty() {
			continue;
		}
		if !opened {
			writer.start_element("audio_keyframes");
			opened = true;
		}
		writer.start_element("track");
		writer.attribute("input", input);
		for (attr, mode) in [
			("pre_extrapolation", track.behavior.pre),
			("post_extrapolation", track.behavior.post),
		] {
			if mode != crate::keyframe::ExtrapolationMode::Hold {
				writer.attribute(attr, &u8::from(mode).to_string());
			}
		}
		serializer::save_keyframe_track_keys(writer, input, track, ValueType::Float);
		writer.end_element(); // track
	}
	if opened {
		writer.end_element(); // audio_keyframes
	}
}

/// Read an `<audio_keyframes>` element's `<track input="...">` children into
/// non-empty `(input, KeyframeTrack)` pairs. Unknown children are skipped.
fn load_audio_keyframes(reader: &mut dyn serializer::XmlRead) -> Vec<(String, KeyframeTrack)> {
	let mut tracks: Vec<(String, KeyframeTrack)> = Vec::new();
	while reader.next_start_element() {
		if reader.name() != "track" {
			reader.skip_current_element();
			continue;
		}
		let input = reader.attribute("input").unwrap_or_default();
		let mode = |name: &str| {
			crate::keyframe::ExtrapolationMode::from(
				reader
					.attribute(name)
					.and_then(|v| v.parse::<u8>().ok())
					.unwrap_or(0),
			)
		};
		let pre = mode("pre_extrapolation");
		let post = mode("post_extrapolation");
		let keys = serializer::load_keyframe_track_keys(reader, ValueType::Float);
		if input.is_empty() || keys.is_empty() {
			continue;
		}
		let track = if let Some((_, existing)) = tracks.iter_mut().find(|(id, _)| id == &input) {
			existing
		} else {
			tracks.push((input, KeyframeTrack::new()));
			&mut tracks.last_mut().unwrap().1
		};
		track.behavior.pre = pre;
		track.behavior.post = post;
		for key in keys {
			track.set_key(key);
		}
	}
	tracks
}

/// Writes the shared [`BlockCore`] fields as the block's custom segment.
///
/// `writer` must already be positioned inside the node's custom section (no
/// wrapper element is opened); `core` is only read. The timeline span goes
/// out as `<range in out>` and `media_in`, `speed`, `reversed`, `enabled`,
/// `maintain_audio_pitch`, `loop_mode`, the audio gain/pan/fades, the ordered
/// `<audio_effects>` chain and the owning `track` reference follow; `track`
/// is omitted for a trackless block. C++ derives the span from the `length_in`
/// input and the track's block order, so this custom element is the Rust
/// model's own carrier: old readers skip the unknown elements. Reader
/// counterpart: [`load_block_core`].
fn save_block_core(writer: &mut dyn serializer::XmlWrite, core: &BlockCore) {
	writer.start_element("range");
	writer.attribute("in", &core.in_().to_display_string());
	writer.attribute("out", &core.out().to_display_string());
	writer.end_element(); // range
	writer.text_element("media_in", &core.media_in.to_display_string());
	writer.text_element("speed", &format!("{}", core.speed));
	writer.text_element("reversed", if core.reversed { "1" } else { "0" });
	writer.text_element("enabled", if core.enabled { "1" } else { "0" });
	writer.text_element(
		"maintain_audio_pitch",
		if core.maintain_audio_pitch { "1" } else { "0" },
	);
	writer.text_element("loop_mode", &core.loop_mode.to_string());
	writer.text_element("audio_gain", &core.audio_gain.to_string());
	writer.text_element("audio_pan", &core.audio_pan.to_string());
	writer.text_element("audio_fade_in", &core.audio_fade_in.to_display_string());
	writer.text_element("audio_fade_out", &core.audio_fade_out.to_display_string());
	save_audio_keyframes(writer, [(AUDIO_GAIN_INPUT, &core.audio_gain_keyframes)]);
	save_audio_effects(writer, &core.audio_effects);
	if let Some(t) = core.track {
		writer.text_element("track", &t.identity().to_string());
	}
}

/// Parse one `<audio_effect>` child list (the reader is positioned at
/// `<audio_effects>`). Uses the same nested-element walk as the other
/// custom segments: unknown children are skipped, never fatal.
pub(crate) fn load_audio_effects(
	reader: &mut dyn serializer::XmlRead,
	effects: &mut Vec<ClipAudioEffect>,
) {
	effects.clear();
	while reader.next_start_element() {
		if reader.name() != "audio_effect" {
			reader.skip_current_element();
			continue;
		}
		let mut effect = ClipAudioEffect::new(reader.attribute("type_id").unwrap_or_default());
		effect.enabled = reader
			.attribute("enabled")
			.map(|v| v != "0")
			.unwrap_or(true);
		effect.sidechain_track = reader
			.attribute("sidechain_track")
			.and_then(|v| serializer::parse_node_ref(&v))
			.or_else(|| {
				(reader.attribute("sidechain_missing").as_deref() == Some("1"))
					.then_some(NodeId::INVALID)
			});
		while reader.next_start_element() {
			match reader.name() {
				"param" => {
					let input = reader.attribute("input").unwrap_or_default();
					let kind = reader.attribute("type").unwrap_or_else(|| "float".into());
					let text = reader.read_element_text();
					if !input.is_empty() {
						effect
							.params
							.push((input, audio_param_from_text(&kind, &text)));
					}
				}
				"audio_keyframes" => {
					for (input, loaded_track) in load_audio_keyframes(reader) {
						let target = effect.keyframe_track_mut(&input);
						target.behavior = loaded_track.behavior.clone();
						for key in loaded_track.keys() {
							target.set_key(key.clone());
						}
					}
				}
				_ => reader.skip_current_element(),
			}
		}
		effects.push(effect);
	}
}

/// Parse one block custom element. Elements owned by the block core are
/// applied to `core`; everything else is handed to `extra` so subclass
/// state (clip footage, transition offsets) can hook in.
fn load_block_core(
	reader: &mut dyn serializer::XmlRead,
	core: &mut BlockCore,
	extra: &mut dyn FnMut(&str, &mut dyn serializer::XmlRead) -> bool,
) {
	while reader.next_start_element() {
		let name = reader.name().to_string();
		match name.as_str() {
			"range" => {
				let in_ = reader
					.attribute("in")
					.map(|t| Rational::from_string(&t))
					.unwrap_or_else(|| core.in_());
				let out = reader
					.attribute("out")
					.map(|t| Rational::from_string(&t))
					.unwrap_or_else(|| core.out());
				core.range = TimeRange::new(in_, out);
				// Consume the element (self-closing `<range/>` emits an
				// EndElement token that the element loop must not treat
				// as its own terminator).
				let _ = reader.read_element_text();
			}
			"media_in" => core.media_in = Rational::from_string(&reader.read_element_text()),
			"speed" => {
				core.speed = reader
					.read_element_text()
					.trim()
					.parse()
					.unwrap_or(core.speed)
			}
			"reversed" => core.reversed = reader.read_element_text().trim() == "1",
			"enabled" => core.enabled = reader.read_element_text().trim() != "0",
			"maintain_audio_pitch" => {
				core.maintain_audio_pitch = reader.read_element_text().trim() == "1"
			}
			"loop_mode" => {
				core.loop_mode = reader
					.read_element_text()
					.trim()
					.parse()
					.unwrap_or(core.loop_mode)
			}
			"audio_gain" => {
				core.audio_gain = reader
					.read_element_text()
					.trim()
					.parse()
					.unwrap_or(core.audio_gain)
			}
			"audio_pan" => {
				core.audio_pan = reader
					.read_element_text()
					.trim()
					.parse()
					.unwrap_or(core.audio_pan)
			}
			"audio_fade_in" => {
				core.audio_fade_in = Rational::from_string(&reader.read_element_text())
			}
			"audio_fade_out" => {
				core.audio_fade_out = Rational::from_string(&reader.read_element_text())
			}
			"audio_keyframes" => {
				core.audio_gain_keyframes = load_audio_keyframes(reader)
					.into_iter()
					.find(|(input, _)| input == AUDIO_GAIN_INPUT)
					.map(|(_, track)| track)
					.unwrap_or_default();
			}
			"audio_effects" => load_audio_effects(reader, &mut core.audio_effects),
			"track" => core.track = serializer::parse_node_ref(&reader.read_element_text()),
			_ => {
				if !extra(&name, reader) {
					reader.skip_current_element();
				}
			}
		}
	}
}

impl ClipBlockBehavior {
	/// New clip with a default length of one second.
	pub fn new() -> Self {
		ClipBlockBehavior {
			core: BlockCore::default(),
			footage: None,
		}
	}
}

impl GapBlockBehavior {
	/// New gap with a default length of one second.
	pub fn new() -> Self {
		GapBlockBehavior {
			core: BlockCore::default(),
		}
	}
}

impl TransitionBlockBehavior {
	/// New transition with zero offsets (C++ `TransitionBlock`).
	pub fn new() -> Self {
		TransitionBlockBehavior {
			core: BlockCore::default(),
			in_offset: Rational::new(0, 1),
			out_offset: Rational::new(0, 1),
		}
	}

	/// Whether both sides are connected to clips (C++
	/// `TransitionBlock::is_dual`, graph-side query; the ffi checks the
	/// edges).
	pub fn is_dual(&self) -> bool {
		false
	}
}

impl AdjustmentBlockBehavior {
	/// New adjustment layer with a default length of one second.
	pub fn new() -> Self {
		AdjustmentBlockBehavior {
			core: BlockCore::default(),
		}
	}
}

fn block_categories() -> &'static [Category] {
	&[Category::Timeline]
}

impl NodeBehavior for ClipBlockBehavior {
	fn name(&self) -> &str {
		"Clip"
	}

	fn type_id(&self) -> &str {
		"org.olivevideoeditor.Olive.clipblock"
	}

	fn categories(&self) -> &[Category] {
		block_categories()
	}

	fn as_any(&self) -> Option<&dyn any::Any> {
		Some(self)
	}

	fn as_any_mut(&mut self) -> Option<&mut dyn any::Any> {
		Some(self)
	}

	fn duplicate(&self, _core: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
		Some(Box::new(ClipBlockBehavior {
			core: self.core.clone(),
			footage: self.footage,
		}))
	}

	/// Custom project save: the shared block span/state plus the
	/// footage reference (C++ persists the span through inputs; the Rust
	/// block owns it in [`BlockCore`]).
	fn save_custom(&self, core: &NodeCore, writer: &mut dyn serializer::XmlWrite) {
		let _ = core;
		save_block_core(writer, &self.core);
		if let Some((w, h)) = self.core.still_extent {
			writer.text_element("still_extent", &format!("{w}x{h}"));
		}
		if let Some(f) = self.footage {
			writer.text_element("footage", &f.identity().to_string());
		}
	}

	/// Custom project load; the footage/track references resolve in the
	/// serializer's post-load pass.
	fn load_custom(&mut self, _core: &mut NodeCore, reader: &mut dyn serializer::XmlRead) -> bool {
		let footage = &mut self.footage;
		let mut extent: Option<(i32, i32)> = None;
		load_block_core(reader, &mut self.core, &mut |name, reader| match name {
			"still_extent" => {
				extent = reader
					.read_element_text()
					.split_once('x')
					.and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
					.filter(|&(w, h)| w > 0 && h > 0);
				true
			}
			"footage" => {
				*footage = serializer::parse_node_ref(&reader.read_element_text());
				true
			}
			_ => false,
		});
		self.core.still_extent = extent;
		true
	}

	/// Timeline -> media time mapping on the texture input (C++
	/// `ClipBlock::InputTimeAdjustment`): `media = (time - in) * speed`
	/// (reversed flips inside the block span), offset by the media
	/// in-point. Other inputs pass through unchanged.
	fn input_time_adjustment(
		&self,
		_core: &NodeCore,
		input: &str,
		_element: i32,
		time: TimeRange,
		_traverse: bool,
	) -> TimeRange {
		if input != clip_input::TEXTURE_INPUT {
			return time;
		}
		let media = self.core.media_time(time.in_());
		TimeRange::new(media, media + (time.out() - time.in_()))
	}

	/// Pass the connected texture through (C++ `ClipBlock::ProcessFrame`
	/// copies `tex_in` to the output). An unconnected `tex_in` yields
	/// nothing, so a bare clip is inert.
	fn value(
		&self,
		_core: &NodeCore,
		inputs: &NodeValueRow,
		_time: Rational,
		table: &mut NodeValueTable,
	) {
		if !self.core.enabled {
			return;
		}
		let Some(value) = inputs.get(clip_input::TEXTURE_INPUT) else {
			return;
		};
		// `NodeValue::clone` addrefs the texture handle so the table row
		// owns its own reference (released on drop); a plain handle copy
		// would double-release the input's reference.
		table.push(ValueType::Texture, value.clone(), None);
	}
}

impl NodeBehavior for GapBlockBehavior {
	fn name(&self) -> &str {
		"Gap"
	}

	fn type_id(&self) -> &str {
		"org.olivevideoeditor.Olive.gapblock"
	}

	fn categories(&self) -> &[Category] {
		block_categories()
	}

	fn as_any(&self) -> Option<&dyn any::Any> {
		Some(self)
	}

	fn as_any_mut(&mut self) -> Option<&mut dyn any::Any> {
		Some(self)
	}

	fn duplicate(&self, _core: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
		Some(Box::new(GapBlockBehavior {
			core: self.core.clone(),
		}))
	}

	/// Custom project save: the shared block span/state only.
	fn save_custom(&self, core: &NodeCore, writer: &mut dyn serializer::XmlWrite) {
		let _ = core;
		save_block_core(writer, &self.core);
	}

	/// Custom project load; the track reference resolves in the
	/// serializer's post-load pass.
	fn load_custom(&mut self, _core: &mut NodeCore, reader: &mut dyn serializer::XmlRead) -> bool {
		load_block_core(reader, &mut self.core, &mut |_, _| false);
		true
	}

	/// No video output (the compositor skips uncovered spans).
	fn value(
		&self,
		_core: &NodeCore,
		_inputs: &NodeValueRow,
		_time: Rational,
		_table: &mut NodeValueTable,
	) {
	}
}

impl NodeBehavior for TransitionBlockBehavior {
	fn name(&self) -> &str {
		"Transition"
	}

	fn type_id(&self) -> &str {
		"org.olivevideoeditor.Olive.transitionblock"
	}

	fn categories(&self) -> &[Category] {
		block_categories()
	}

	fn as_any(&self) -> Option<&dyn any::Any> {
		Some(self)
	}

	fn as_any_mut(&mut self) -> Option<&mut dyn any::Any> {
		Some(self)
	}

	fn duplicate(&self, _core: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
		Some(Box::new(TransitionBlockBehavior {
			core: self.core.clone(),
			in_offset: self.in_offset,
			out_offset: self.out_offset,
		}))
	}

	/// Custom project save: the shared block span/state plus the
	/// transition offsets.
	fn save_custom(&self, core: &NodeCore, writer: &mut dyn serializer::XmlWrite) {
		let _ = core;
		save_block_core(writer, &self.core);
		writer.text_element("in_offset", &self.in_offset.to_display_string());
		writer.text_element("out_offset", &self.out_offset.to_display_string());
	}

	/// Custom project load; the track reference resolves in the
	/// serializer's post-load pass.
	fn load_custom(&mut self, _core: &mut NodeCore, reader: &mut dyn serializer::XmlRead) -> bool {
		load_block_core(reader, &mut self.core, &mut |name, reader| match name {
			"in_offset" => {
				self.in_offset = Rational::from_string(&reader.read_element_text());
				true
			}
			"out_offset" => {
				self.out_offset = Rational::from_string(&reader.read_element_text());
				true
			}
			_ => false,
		});
		true
	}

	/// No video output of its own: the renderer blends the two blocks
	/// this one joins at the track level (`quercus_render::eval`'s transition
	/// step), so the block node itself never produces a texture and a
	/// track carrying only a transition renders as a hole.
	fn value(
		&self,
		_core: &NodeCore,
		_inputs: &NodeValueRow,
		_time: Rational,
		_table: &mut NodeValueTable,
	) {
	}
}

impl NodeBehavior for AdjustmentBlockBehavior {
	fn name(&self) -> &str {
		"Adjustment Layer"
	}

	fn type_id(&self) -> &str {
		"org.olivevideoeditor.Olive.adjustment"
	}

	fn categories(&self) -> &[Category] {
		block_categories()
	}

	fn as_any(&self) -> Option<&dyn any::Any> {
		Some(self)
	}

	fn as_any_mut(&mut self) -> Option<&mut dyn any::Any> {
		Some(self)
	}

	fn duplicate(&self, _core: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
		Some(Box::new(AdjustmentBlockBehavior {
			core: self.core.clone(),
		}))
	}

	/// Custom project save: the shared block span/state only (the effect
	/// chain lives in the graph edges, like a clip's).
	fn save_custom(&self, core: &NodeCore, writer: &mut dyn serializer::XmlWrite) {
		let _ = core;
		save_block_core(writer, &self.core);
	}

	/// Custom project load; the track reference resolves in the
	/// serializer's post-load pass.
	fn load_custom(&mut self, _core: &mut NodeCore, reader: &mut dyn serializer::XmlRead) -> bool {
		load_block_core(reader, &mut self.core, &mut |_, _| false);
		true
	}

	/// Pass the connected texture through (same shape as the clip's
	/// `value()`): an unconnected `tex_in` yields nothing, so a bare
	/// adjustment layer is inert. The renderer drives the adjustment by
	/// feeding the lower composition into the head of the effect chain.
	fn value(
		&self,
		_core: &NodeCore,
		inputs: &NodeValueRow,
		_time: Rational,
		table: &mut NodeValueTable,
	) {
		if !self.core.enabled {
			return;
		}
		let Some(value) = inputs.get(adjustment_input::TEXTURE_INPUT) else {
			return;
		};
		// `NodeValue::clone` addrefs the texture handle so the table row
		// owns its own reference (released on drop); a plain handle copy
		// would double-release the input's reference.
		table.push(ValueType::Texture, value.clone(), None);
	}
}

/// Constructor for a clip block (C++ `ClipBlock::ClipBlock()`): adds the
/// static clip inputs (`media_in_in`, `speed_in`, `reverse_in`,
/// `maintain_audio_pitch_in`, `autocache_in`, `loop_in`) and the texture
/// input (`tex_in`, prepended ahead of the static ones), which doubles as
/// the clip's effect input.
pub fn clip_create() -> (NodeCore, Box<dyn NodeBehavior>) {
	let mut core = NodeCore::new();

	// The texture input (C++ `ClipBlock` prepends it ahead of the static
	// inputs): this is where the effect chain attaches, so it sits right
	// after the inherited `enabled_in` and stays connectable. An unconnected
	// `tex_in` is inert — [`ClipBlockBehavior::value`] passes only a
	// connected texture through (the traverser feeds rows from actual
	// edges), so a bare clip (no effects) emits no output.
	let mut tex = Input::new(
		clip_input::TEXTURE_INPUT,
		ValueType::Texture,
		NodeValue::None,
	);
	tex.flags |= crate::input::flags::NOT_KEYFRAMABLE;
	core.inputs.insert(1, tex);
	core.effect_input = clip_input::TEXTURE_INPUT.to_string();

	let mut media_in = Input::new(
		clip_input::MEDIA_IN,
		ValueType::Rational,
		NodeValue::Rational(Rational::new(0, 1)),
	);
	media_in.flags |= crate::input::flags::NOT_CONNECTABLE | crate::input::flags::NOT_KEYFRAMABLE;
	core.add_input(media_in);

	let mut speed = Input::new(clip_input::SPEED, ValueType::Float, NodeValue::Float(1.0));
	speed.flags |= crate::input::flags::NOT_CONNECTABLE | crate::input::flags::NOT_KEYFRAMABLE;
	speed.properties = vec![
		("min".to_string(), NodeValue::Float(0.0)),
		("max".to_string(), NodeValue::Float(4.0)),
	];
	core.add_input(speed);

	let mut reverse = Input::new(
		clip_input::REVERSE,
		ValueType::Boolean,
		NodeValue::Boolean(false),
	);
	reverse.flags |= crate::input::flags::NOT_CONNECTABLE | crate::input::flags::NOT_KEYFRAMABLE;
	core.add_input(reverse);

	let mut pitch = Input::new(
		clip_input::MAINTAIN_AUDIO_PITCH,
		ValueType::Boolean,
		NodeValue::Boolean(false),
	);
	pitch.flags |= crate::input::flags::NOT_CONNECTABLE | crate::input::flags::NOT_KEYFRAMABLE;
	core.add_input(pitch);

	let mut loop_mode = Input::new(clip_input::LOOP_MODE, ValueType::Combo, NodeValue::Combo(0));
	loop_mode.flags |= crate::input::flags::NOT_CONNECTABLE | crate::input::flags::NOT_KEYFRAMABLE;
	loop_mode.properties = vec![(
		"combobox_strings".to_string(),
		NodeValue::Binary("No Loop,Loop Clips,Loop Section".as_bytes().to_vec()),
	)];
	core.add_input(loop_mode);

	(core, Box::new(ClipBlockBehavior::new()))
}

/// Constructor for a gap block (C++ `GapBlock::GapBlock()`): no own
/// inputs.
pub fn gap_create() -> (NodeCore, Box<dyn NodeBehavior>) {
	(NodeCore::new(), Box::new(GapBlockBehavior::new()))
}

/// Constructor for a transition block (C++ `TransitionBlock`): adds the
/// `out_block_in`/`in_block_in` node-typed connection inputs plus the
/// transition style combo (the C++ block is cross-dissolve only; the
/// combo lets the composite driver pick between the four shaders in
/// [`crate::nodes::transitions`]).
pub fn transition_create() -> (NodeCore, Box<dyn NodeBehavior>) {
	let mut core = NodeCore::new();
	let mut out = Input::new(
		transition_input::OUT_BLOCK,
		ValueType::NodeRef,
		NodeValue::None,
	);
	out.flags |= crate::input::flags::NOT_KEYFRAMABLE;
	out.display_name = "From".to_string();
	core.add_input(out);

	let mut inn = Input::new(
		transition_input::IN_BLOCK,
		ValueType::NodeRef,
		NodeValue::None,
	);
	inn.flags |= crate::input::flags::NOT_KEYFRAMABLE;
	inn.display_name = "To".to_string();
	core.add_input(inn);

	let mut ty = Input::new(
		transition_input::TYPE_INPUT,
		ValueType::Combo,
		NodeValue::Combo(0),
	);
	ty.flags |= crate::input::flags::NOT_CONNECTABLE | crate::input::flags::NOT_KEYFRAMABLE;
	ty.properties = vec![(
		"combobox_strings".to_string(),
		NodeValue::Binary(nodes::transitions::TYPE_NAMES.join(",").into_bytes()),
	)];
	core.add_input(ty);

	(core, Box::new(TransitionBlockBehavior::new()))
}

/// Constructor for an adjustment block (the "adjustment layer"): a single
/// connectable, non-keyframable `tex_in` texture input that doubles as the
/// block's effect input. No footage link and no media/speed/reverse inputs
/// — the block owns only its timeline span.
pub fn adjustment_create() -> (NodeCore, Box<dyn NodeBehavior>) {
	let mut core = NodeCore::new();

	// Same convention as `clip_create`: the texture input sits right after
	// the inherited `enabled_in` so the effect chain attaches at position
	// one and the renderer can swap the whole chain in and out.
	let mut tex = Input::new(
		adjustment_input::TEXTURE_INPUT,
		ValueType::Texture,
		NodeValue::None,
	);
	tex.flags |= crate::input::flags::NOT_KEYFRAMABLE;
	core.inputs.insert(1, tex);
	core.effect_input = adjustment_input::TEXTURE_INPUT.to_string();

	(core, Box::new(AdjustmentBlockBehavior::new()))
}

#[cfg(test)]
mod tests;

/// Keep a bounded history for filter and dynamics state when seeking into
/// a track. Stateless effects need no extra decoding.
pub fn track_preroll<'a>(enabled_ids: impl Iterator<Item = &'a str>) -> Rational {
	for id in enabled_ids {
		if matches!(
			id,
			AUDIO_EFFECT_EQ_TYPE_ID
				| AUDIO_EFFECT_COMPRESSOR_TYPE_ID
				| AUDIO_EFFECT_GATE_TYPE_ID
				| AUDIO_EFFECT_LIMITER_TYPE_ID
				| AUDIO_EFFECT_DUCKING_TYPE_ID
		) {
			return Rational::new(1, 10);
		}
	}
	Rational::new(0, 1)
}
