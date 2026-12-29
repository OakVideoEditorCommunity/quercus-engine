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

//! Render tickets: async render requests with completion delivery
//! (C++ `RenderTicket`/`RenderTicketWatcher`, Qt signals replaced by
//! boxed callbacks on a delivery thread).
//!
//! Exactly-once contract: a ticket's completion fires exactly once — on
//! success with the result, on cancel (or pool shutdown) with
//! `Error::State`. Cancellation never races the delivery: `cancel` only
//! sets a flag that `finish` honors, and `finish` is the single delivery
//! point.

use crate::procpool;
use quercus_core::frame;
use quercus_node::block;
use quercus_node::keyframe;
use quercus_node::value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use quercus_core::{Rational, TimeRange};

use crate::error::{Error, Result};
use crate::eval;
use crate::worker::{JobDispatch, JobSchedule};
use quercus_core::texture::Texture;

/// One effect of a montage clip's effect stack (M14 R3 effect-chain
/// wiring into the montage render path). The stack is ordered
/// source-first (the chain walk's signal order: the first element feeds
/// the media side, the last feeds the clip's effect input); the renderer
/// applies them in sequence after decode, before compositing.
#[derive(Clone, Debug)]
pub struct MontageEffect {
	/// Clip information captured before decoding and compositing.
	pub metadata: crate::eval::ClipMetadata,
	/// Native sequence geometry and effect duration.
	pub project: crate::eval::ProjectMetadata,
	/// Node type id: the built-in factory type id (e.g.
	/// `org.olivevideoeditor.Olive.opacity`) or the OFX plugin identifier.
	pub type_id: String,
	/// The effect's enabled flag. Disabled effects are bypassed (the C++
	/// traverser's bypass pushes the effect input through unchanged), so
	/// the renderer skips them; they are carried anyway so the render side
	/// can log what it skipped.
	pub enabled: bool,
	/// The clip/input name the source texture arrives on (the node's
	/// effect input id — "tex_in" for built-ins, "Source" for typical OFX
	/// filters; `None` when the node has no effect input).
	pub effect_input_id: Option<String>,
	/// Parameter values (input id -> value): the node's non-hidden,
	/// non-connection data inputs at their standard (non-keyframed)
	/// values — the same parameter set the inspector exposes.
	pub params: Vec<(String, value::NodeValue)>,
}

/// Explicit sidechain detector source for a `Ducking` audio effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSidechainSource {
	/// Read the post-track-FX output buffer of the track bus at this index in
	/// [`AudioTicketParams::track_buses`].
	Track(usize),
	/// Explicitly silent detector (used when a configured sidechain track is
	/// muted, unsoloed, deleted, or self-referencing). Never falls back to the
	/// legacy sequence accumulator.
	Silent,
}

/// One effect of a clip's audio effect chain (Phase 1 audio-post wiring:
/// the mixer applies these after the clip's gain, pan and fades).
///
/// The chain is stored on the clip as
/// [`quercus_node::block::ClipAudioEffect`] so preview, export and the
/// render worker read the same ordered list. The built-in `Volume`, `Pan`,
/// `EQ`, `Compressor`, `Limiter`, `Gate` and `Ducking` kernels are
/// evaluated; an unknown `type_id` is bypassed with a one-shot warning
/// instead of failing the render.
///
/// `Ducking` is a sidechain effect: when [`Self::sidechain`] is `Some`, its
/// detector is read from the referenced track bus (post-track-FX) or silence;
/// when `None`, it falls back to the already-mixed sequence accumulator at the
/// clip's or track's position (montage order; future clips are never read).
/// The same type on a master-bus chain has no detector and is bypassed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MontageAudioEffect {
	/// Built-in node type id (e.g.
	/// `org.olivevideoeditor.Olive.volume`).
	pub type_id: String,
	/// Disabled effects are bypassed by the mixer.
	pub enabled: bool,
	/// Static parameter values (input id -> value).
	pub params: Vec<(String, value::NodeValue)>,
	/// Animated parameter keyframe tracks keyed by the node input id.
	pub keyframes: Vec<(String, keyframe::KeyframeTrack)>,
	/// Optional explicit sidechain source for `Ducking`. `None` uses the
	/// legacy sequence-accumulator fallback.
	pub sidechain: Option<AudioSidechainSource>,
}

impl MontageAudioEffect {
	/// True when this effect is an enabled `Ducking` effect with explicit
	/// sidechain routing (`sidechain.is_some()`).
	pub fn is_explicit_sidechain_ducking(&self) -> bool {
		self.enabled
			&& self.type_id == block::AUDIO_EFFECT_DUCKING_TYPE_ID
			&& self.sidechain.is_some()
	}

	/// The static value of the input named `input`, if this effect carries
	/// one.
	///
	/// `input` is a node input id such as `volume_in` or `threshold_db`
	/// (exact, case-sensitive match). Only parameters stored as static values
	/// in `params` are found — an animated or absent parameter yields `None`,
	/// and when the same id appears twice the first entry wins. The caller
	/// interprets the [`quercus_node::value::NodeValue`] (normally a float);
	/// this lookup does no conversion or clamping. Pairs with the mixer's
	/// per-effect parameter reads and with the facade-side
	/// `set_audio_bus_effect_param`.
	pub fn param(&self, input: &str) -> Option<&value::NodeValue> {
		self.params
			.iter()
			.find(|(id, _)| id == input)
			.map(|(_, value)| value)
	}

	/// Looks up the animated keyframe track stored for `input`, if any.
	pub fn keyframe_track(&self, input: &str) -> Option<&keyframe::KeyframeTrack> {
		self.keyframes
			.iter()
			.find(|(id, _)| id == input)
			.map(|(_, track)| track)
	}

	/// Whether this effect is enabled and carries at least one non-empty
	/// parameter keyframe track.
	pub fn has_active_keyframes(&self) -> bool {
		self.enabled && self.keyframes.iter().any(|(_, track)| !track.is_empty())
	}
}

/// The audio parameters shared by every montage builder.
///
/// [`MontageClip`] carries these as individual fields for the mixer, but
/// preview and export must read them from the clip the same way: this
/// helper is the single conversion point from the node-side
/// [`quercus_node::block::BlockCore`] to the render-side values.
#[derive(Clone, Debug)]
pub struct MontageAudio {
	/// Playback gain (1.0 = unity).
	pub gain: f32,
	/// Constant-power stereo pan (-1..1).
	pub pan: f32,
	/// Linear fade-in duration.
	pub fade_in: Rational,
	/// Linear fade-out duration.
	pub fade_out: Rational,
	/// Animated clip gain keyframe track (empty when static).
	pub gain_keyframes: keyframe::KeyframeTrack,
	/// Ordered effect chain.
	pub effects: Vec<MontageAudioEffect>,
}

impl Default for MontageAudio {
	fn default() -> Self {
		MontageAudio {
			gain: 1.0,
			pan: 0.0,
			fade_in: Rational::new(0, 1),
			fade_out: Rational::new(0, 1),
			gain_keyframes: keyframe::KeyframeTrack::new(),
			effects: Vec::new(),
		}
	}
}

impl MontageAudio {
	/// Read the audio fields a clip persists in its [`BlockCore`]
	/// (gain/pan/fade clamped to their documented ranges).
	///
	/// [`BlockCore`]: quercus_node::block::BlockCore
	pub fn from_block_core(core: &block::BlockCore) -> Self {
		MontageAudio {
			gain: if core.audio_gain.is_finite() {
				core.audio_gain.clamp(0.0, 4.0) as f32
			} else {
				1.0
			},
			pan: if core.audio_pan.is_finite() {
				core.audio_pan.clamp(-1.0, 1.0) as f32
			} else {
				0.0
			},
			fade_in: normalize_duration(core.audio_fade_in),
			fade_out: normalize_duration(core.audio_fade_out),
			gain_keyframes: core.audio_gain_keyframes.clone(),
			effects: core
				.audio_effects
				.iter()
				.map(|effect| MontageAudioEffect {
					type_id: effect.type_id.clone(),
					enabled: effect.enabled,
					params: effect.params.clone(),
					keyframes: effect.keyframes.clone(),
					sidechain: None,
				})
				.collect(),
		}
	}
}

/// A negative/NaN duration in a hand-edited file becomes "no fade" rather
/// than an inverted ramp.
fn normalize_duration(value: Rational) -> Rational {
	let seconds = value.to_f64();
	if !seconds.is_finite() || seconds < 0.0 {
		Rational::new(0, 1)
	} else {
		value
	}
}

/// One clip of a sequence montage (M12 P0): the facade resolves the
/// timeline into an ordered list of clips; the producer decodes each and
/// composites them topmost-last.
#[derive(Clone, Debug)]
pub struct MontageClip {
	/// Optional native channel layout and output-by-input routing matrix.
	pub routing: Option<(u64, Vec<f32>)>,
	/// Footage filename.
	pub filename: String,
	/// Media stream index.
	pub stream_index: i32,
	/// Clip in point (sequence time).
	pub in_time: Rational,
	/// Clip out point (sequence time).
	pub out_time: Rational,
	/// Media in point.
	pub media_in: Rational,
	/// Playback gain (1.0 = unity).
	pub gain: f32,
	/// Constant-power stereo pan (-1 = hard left, 0 = centre, 1 = hard
	/// right). Applied to the first two output channels; mono output and
	/// extra channels are unaffected.
	pub pan: f32,
	/// Starts a local-clock submix in the retimed suffix of the montage.
	pub nested_clock: Option<NestedClock>,
	/// Uncropped clip endpoints on the outer clock for nested fades.
	pub fade_span: Option<TimeRange>,
	/// Linear fade-in duration, anchored at the original clip start.
	pub fade_in: Rational,
	/// Linear fade-out duration, anchored at the original clip end.
	pub fade_out: Rational,
	/// Animated clip gain keyframe track (empty when static).
	pub gain_keyframes: keyframe::KeyframeTrack,
	/// The clip's video effect stack (source-first; empty for audio clips
	/// and for montage builders that do not resolve effect chains).
	pub effects: Vec<MontageEffect>,
	/// The clip's audio effect chain (source-first; applied after
	/// gain/pan/fades). Empty for video montage clips.
	pub audio_effects: Vec<MontageAudioEffect>,
}

impl MontageClip {
	/// Whether this clip carries active audio keyframe automation (non-empty
	/// base gain keyframes or at least one enabled audio effect with a
	/// non-empty keyframe track).
	pub fn has_audio_keyframes(&self) -> bool {
		!self.gain_keyframes.is_empty()
			|| self
				.audio_effects
				.iter()
				.any(MontageAudioEffect::has_active_keyframes)
	}
}

/// One adjustment layer of a sequence montage (M14 W3): a time range
/// whose effect stack applies to everything composited below it.
///
/// The montage is a flat list, so the layer's position is expressed as a
/// boundary into that list rather than as a track index: the renderer
/// applies the span's effects once the accumulated frame holds
/// `track_index` clips — i.e. before compositing the clip at that index
/// (a `track_index` equal to the montage length applies after the last
/// clip, the topmost adjustment layer). Spans arrive ordered
/// bottom-up (non-decreasing `track_index`), matching the order the
/// builder walks the track list in.
#[derive(Clone, Debug)]
pub struct AdjustmentSpan {
	/// Adjustment in point (sequence time).
	pub in_time: Rational,
	/// Adjustment out point (sequence time).
	pub out_time: Rational,
	/// Montage-list boundary: the number of clips already composited
	/// below this layer. Effects apply to the accumulated frame just
	/// before the clip at this index is composited; `montage.len()`
	/// means "after every clip".
	pub track_index: usize,
	/// The adjustment's effect stack (source-first; empty for a bare
	/// adjustment layer, which passes the accumulated frame through
	/// unchanged).
	pub effects: Vec<MontageEffect>,
}

/// One track-level audio bus over a contiguous slice of
/// [`AudioTicketParams::montage`] clips.
///
/// The mixer sums the clips in `clip_start..clip_end` into a temporary
/// per-track buffer, runs `effects` in order on that track buffer (with the
/// prior-tracks accumulator as sidechain for `Ducking`), and accumulates the
/// processed track buffer into the master accumulator.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioTrackBus {
	/// Inclusive start index into [`AudioTicketParams::montage`].
	pub clip_start: usize,
	/// Exclusive end index into [`AudioTicketParams::montage`].
	pub clip_end: usize,
	/// Ordered track-level audio effect chain.
	pub effects: Vec<MontageAudioEffect>,
	/// Optional index into [`AudioTicketParams::submix_buses`]. `None` routes
	/// this track directly into the master accumulator.
	pub submix_bus: Option<usize>,
}

/// One single-layer audio submix / group bus rendered after per-track
/// effects and mixed once into the master accumulator.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioSubmixBus {
	/// Linear bus gain (`0.0..=4.0`, `1.0` = unity).
	pub gain: f32,
	/// Stereo balance pan (`-1.0..=1.0`, `0.0` = centre). Applied to the first
	/// two channels; mono output and extra surround channels pass through.
	pub pan: f32,
	/// Ordered submix-level audio effect chain.
	pub effects: Vec<MontageAudioEffect>,
}

impl Default for AudioSubmixBus {
	fn default() -> Self {
		Self {
			gain: 1.0,
			pan: 0.0,
			effects: Vec::new(),
		}
	}
}

impl AudioTrackBus {
	/// Build an active track bus from a track's clip slice and persisted audio
	/// effect chain. Returns `None` when the slice is empty
	/// (`clip_start >= clip_end`) or when no effect is enabled.
	pub fn from_track_effects(
		clip_start: usize,
		clip_end: usize,
		effects: &[block::ClipAudioEffect],
	) -> Option<Self> {
		if clip_start >= clip_end || !effects.iter().any(|e| e.enabled) {
			return None;
		}
		Some(Self {
			clip_start,
			clip_end,
			effects: effects
				.iter()
				.map(|effect| MontageAudioEffect {
					keyframes: Default::default(),
					type_id: effect.type_id.clone(),
					enabled: effect.enabled,
					params: effect.params.clone(),
					sidechain: None,
				})
				.collect(),
			submix_bus: None,
		})
	}
}

/// Resolve per-track audio buses and explicit `Ducking` sidechain routing for
/// a sequence audio montage (without submix buses).
pub fn resolve_audio_track_buses(
	clips: &mut [MontageClip],
	clip_sidechains: &[Vec<Option<quercus_node::id::NodeId>>],
	audible_tracks: &[(
		quercus_node::id::NodeId,
		usize,
		usize,
		&[block::ClipAudioEffect],
	)],
) -> Vec<AudioTrackBus> {
	let routed: Vec<_> = audible_tracks
		.iter()
		.map(|&(id, start, end, effects)| (id, start, end, effects, None))
		.collect();
	resolve_audio_buses(clips, clip_sidechains, &routed, &[]).0
}

/// Resolve per-track audio buses, single-layer audio submix buses, and
/// explicit `Ducking` sidechain routing for a sequence audio montage.
///
/// `audible_tracks` lists `(track_id, clip_start, clip_end, track_effects,
/// audio_submix)` in track order for every audible audio track.
/// `clip_sidechains` aligns 1:1 with `clips`, and each inner `Vec` aligns 1:1
/// with `clip.audio_effects`. `submixes` lists the sequence's persisted
/// [`quercus_node::sequence::AudioSubmixBus`] entries.
///
/// A submix bus is emitted only when at least one audible track with clips
/// routes into it and the submix performs non-identity processing (`gain != 1`,
/// `pan != 0`, or at least one enabled effect). Tracks routed to an unknown or
/// identity-passthrough submix route directly to the master accumulator,
/// preserving the fast path and older worker compatibility when no submix
/// processing is needed.
pub fn resolve_audio_buses(
	clips: &mut [MontageClip],
	clip_sidechains: &[Vec<Option<quercus_node::id::NodeId>>],
	audible_tracks: &[(
		quercus_node::id::NodeId,
		usize,
		usize,
		&[block::ClipAudioEffect],
		Option<u32>,
	)],
	submixes: &[quercus_node::sequence::AudioSubmixBus],
) -> (Vec<AudioTrackBus>, Vec<AudioSubmixBus>) {
	let submix_by_id: HashMap<u32, &quercus_node::sequence::AudioSubmixBus> = submixes
		.iter()
		.filter(|bus| bus.id != 0)
		.map(|bus| (bus.id, bus))
		.collect();

	// Collect submixes that have at least one audible track with clips and
	// actually modify the summed signal (gain/pan or an enabled effect).
	let mut active_submix_ids: Vec<u32> = Vec::new();
	let mut active_submix_map: HashMap<u32, usize> = HashMap::new();
	for &(_, start, end, _, submix_id) in audible_tracks {
		let end_clamped = end.min(clips.len());
		if start >= end_clamped {
			continue;
		}
		let Some(id) = submix_id.filter(|&id| id != 0) else {
			continue;
		};
		if active_submix_map.contains_key(&id) {
			continue;
		}
		let Some(&submix) = submix_by_id.get(&id) else {
			continue;
		};
		let gain = if submix.gain.is_finite() {
			submix.gain.clamp(0.0, 4.0) as f32
		} else {
			1.0
		};
		let pan = if submix.pan.is_finite() {
			submix.pan.clamp(-1.0, 1.0) as f32
		} else {
			0.0
		};
		let has_enabled_fx = submix.audio_effects.iter().any(|e| e.enabled);
		if gain != 1.0 || pan != 0.0 || has_enabled_fx {
			let idx = active_submix_ids.len();
			active_submix_ids.push(id);
			active_submix_map.insert(id, idx);
		}
	}

	let has_active_submixes = !active_submix_ids.is_empty();
	let has_explicit = audible_tracks.iter().any(|&(_, start, end, effects, _)| {
		let end_clamped = end.min(clips.len());
		let track_explicit = start < end_clamped
			&& effects.iter().any(|e| {
				e.enabled
					&& e.type_id == block::AUDIO_EFFECT_DUCKING_TYPE_ID
					&& e.sidechain_track.is_some()
			});
		let clip_explicit = (start..end_clamped).any(|ci| {
			clips[ci].audio_effects.iter().enumerate().any(|(ei, e)| {
				e.enabled
					&& e.type_id == block::AUDIO_EFFECT_DUCKING_TYPE_ID
					&& clip_sidechains
						.get(ci)
						.and_then(|v| v.get(ei))
						.copied()
						.flatten()
						.is_some()
			})
		});
		track_explicit || clip_explicit
	}) || active_submix_ids.iter().any(|id| {
		submix_by_id[id].audio_effects.iter().any(|e| {
			e.enabled
				&& e.type_id == block::AUDIO_EFFECT_DUCKING_TYPE_ID
				&& e.sidechain_track.is_some()
		})
	});

	if !has_explicit && !has_active_submixes {
		let buses = audible_tracks
			.iter()
			.filter_map(|&(_, start, end, effects, _)| {
				AudioTrackBus::from_track_effects(start, end, effects)
			})
			.collect();
		return (buses, Vec::new());
	}

	let track_bus_map: HashMap<quercus_node::id::NodeId, usize> = audible_tracks
		.iter()
		.enumerate()
		.map(|(bus_idx, &(track_id, _, _, _, _))| (track_id, bus_idx))
		.collect();

	let resolve_sidechain = |own_track: Option<quercus_node::id::NodeId>,
	                         enabled: bool,
	                         type_id: &str,
	                         sidechain_track: Option<quercus_node::id::NodeId>|
	 -> Option<AudioSidechainSource> {
		if !enabled || type_id != block::AUDIO_EFFECT_DUCKING_TYPE_ID {
			return None;
		}
		let target = sidechain_track?;
		if own_track == Some(target) {
			return Some(AudioSidechainSource::Silent);
		}
		match track_bus_map.get(&target).copied() {
			Some(bus_idx) => Some(AudioSidechainSource::Track(bus_idx)),
			None => Some(AudioSidechainSource::Silent),
		}
	};

	let mut buses = Vec::with_capacity(audible_tracks.len());
	for &(track_id, start, end, track_effects, submix_id) in audible_tracks {
		let start_clamped = start.min(clips.len());
		let end_clamped = end.min(clips.len()).max(start_clamped);
		for ci in start_clamped..end_clamped {
			for (ei, effect) in clips[ci].audio_effects.iter_mut().enumerate() {
				let sc = clip_sidechains
					.get(ci)
					.and_then(|v| v.get(ei))
					.copied()
					.flatten();
				effect.sidechain =
					resolve_sidechain(Some(track_id), effect.enabled, &effect.type_id, sc);
			}
		}
		let effects = if start_clamped < end_clamped && track_effects.iter().any(|e| e.enabled) {
			track_effects
				.iter()
				.map(|effect| MontageAudioEffect {
					type_id: effect.type_id.clone(),
					enabled: effect.enabled,
					params: effect.params.clone(),
					keyframes: effect.keyframes.clone(),
					sidechain: resolve_sidechain(
						Some(track_id),
						effect.enabled,
						&effect.type_id,
						effect.sidechain_track,
					),
				})
				.collect()
		} else {
			Vec::new()
		};
		let submix_bus = submix_id.and_then(|id| active_submix_map.get(&id).copied());
		buses.push(AudioTrackBus {
			clip_start: start_clamped,
			clip_end: end_clamped,
			effects,
			submix_bus,
		});
	}

	let resolved_submixes = active_submix_ids
		.into_iter()
		.map(|id| {
			let submix = submix_by_id[&id];
			let gain = if submix.gain.is_finite() {
				submix.gain.clamp(0.0, 4.0) as f32
			} else {
				1.0
			};
			let pan = if submix.pan.is_finite() {
				submix.pan.clamp(-1.0, 1.0) as f32
			} else {
				0.0
			};
			let effects = if submix.audio_effects.iter().any(|e| e.enabled) {
				submix
					.audio_effects
					.iter()
					.map(|effect| MontageAudioEffect {
						type_id: effect.type_id.clone(),
						enabled: effect.enabled,
						params: effect.params.clone(),
						keyframes: effect.keyframes.clone(),
						sidechain: resolve_sidechain(
							None,
							effect.enabled,
							&effect.type_id,
							effect.sidechain_track,
						),
					})
					.collect()
			} else {
				Vec::new()
			};
			AudioSubmixBus { gain, pan, effects }
		})
		.collect();

	(buses, resolved_submixes)
}

/// Audio ticket parameters (M12 P1): the output format plus the audio
/// montage to mix over the requested range.
#[derive(Clone, Debug, Default)]
pub struct AudioTicketParams {
	/// Node graph context (copied project identity).
	pub viewer: u64,
	/// The range to render (sequence time).
	pub range: TimeRange,
	/// Output sample rate (Hz).
	pub sample_rate: i32,
	/// Output channel layout mask.
	pub channel_layout: u64,
	/// Clips to mix (ordered arbitrarily; gains applied, silence
	/// elsewhere). Clips are mixed in list order; a clip's ducking
	/// effects see this accumulator as their sidechain.
	pub montage: Vec<MontageClip>,
	/// Optional per-track audio effect buses referencing contiguous clip
	/// ranges in [`Self::montage`]. Empty means clips mix directly into
	/// the master accumulator with no per-track pass.
	pub track_buses: Vec<AudioTrackBus>,
	/// Optional single-layer audio submix / group buses referenced by
	/// [`AudioTrackBus::submix_bus`]. Empty means no submix processing.
	pub submix_buses: Vec<AudioSubmixBus>,
	/// Sequence master-bus effect chain, applied to the mixed accumulator
	/// after every clip and before the final full-scale clamp. Additive
	/// field: older callers leave it empty (no bus processing).
	pub bus_effects: Vec<MontageAudioEffect>,
	/// Skip the final `[-1, 1]` delivery clamp when `true`. Defaults to
	/// `false` so playback and export clamp identically; loudness
	/// normalization enables this so true-peak measurement sees unclipped
	/// post-bus floats.
	pub unclipped: bool,
}

impl AudioTicketParams {
	/// True when at least one track bus covers a non-empty, in-range slice of
	/// [`Self::montage`] and has at least one enabled effect.
	pub fn has_active_track_buses(&self) -> bool {
		self.track_buses.iter().any(|bus| {
			bus.clip_start < bus.clip_end
				&& bus.clip_start < self.montage.len()
				&& bus.effects.iter().any(|e| e.enabled)
		})
	}

	/// Whether any clip in the montage carries active audio keyframe
	/// automation.
	pub fn has_audio_keyframes(&self) -> bool {
		self.montage.iter().any(MontageClip::has_audio_keyframes)
	}

	/// True when at least one single-layer audio submix bus is present.
	pub fn has_submix_buses(&self) -> bool {
		!self.submix_buses.is_empty()
	}

	/// True when any enabled `Ducking` effect on a montage clip, track bus, or
	/// submix bus carries an explicit sidechain routing (`sidechain.is_some()`).
	pub fn has_explicit_sidechain(&self) -> bool {
		self.montage.iter().any(|clip| {
			clip.audio_effects
				.iter()
				.any(MontageAudioEffect::is_explicit_sidechain_ducking)
		}) || self.track_buses.iter().any(|bus| {
			bus.effects
				.iter()
				.any(MontageAudioEffect::is_explicit_sidechain_ducking)
		}) || self.submix_buses.iter().any(|bus| {
			bus.effects
				.iter()
				.any(MontageAudioEffect::is_explicit_sidechain_ducking)
		})
	}
}

/// Ticket parameters (Rust view of `quercusrender_video_ticket_params`).
#[derive(Clone, Debug)]
pub struct VideoTicketParams {
	/// Node graph context (copied project identity).
	pub viewer: u64,
	/// The owning project's uuid (M16 S1): the worker renders the viewer's
	/// graph frame from the loaded snapshot ONLY when this matches the
	/// snapshot's project — empty means "no graph mode" (montage/footage/
	/// generated frames never match a loaded graph).
	pub project: String,
	/// Frame time.
	pub time: Rational,
	/// Forced size override (None = sequence size).
	pub force_size: Option<(i32, i32)>,
	/// Forced pixel format (None = pipeline default F32).
	pub force_format: Option<quercus_core::PixelFormat>,
	/// Frame cache to record into (cache identity).
	pub cache: Option<u64>,
	/// Cache directory (marshalled from the cache handle; frame-cache
	/// write path).
	pub cache_dir: Option<String>,
	/// Cache uuid.
	pub cache_id: Option<String>,
	/// Cache timebase.
	pub cache_timebase: Option<quercus_core::Rational>,
	/// Single-footage decode (footage node render; M12 P0).
	pub footage: Option<(String, i32)>,
	/// Sequence montage (ordered topmost-last; M12 P0). When set, the
	/// footage field is ignored.
	pub montage: Vec<MontageClip>,
	/// Adjustment layers over the montage (M14 W3; montage twin of the
	/// graph path's adjustment sweep). Ordered bottom-up; empty means the
	/// sequence has no enabled adjustment layer over the rendered time.
	pub adjustments: Vec<AdjustmentSpan>,
}

impl VideoTicketParams {
	/// The render size: force_size when set, else the pipeline default.
	pub fn render_size(&self) -> (i32, i32) {
		self.force_size.unwrap_or((
			frame::VideoParamsPod::DEFAULT_WIDTH,
			frame::VideoParamsPod::DEFAULT_HEIGHT,
		))
	}
}

/// Audio samples produced by an audio ticket (M12 P1).
#[derive(Clone, Debug)]
pub struct AudioSamples {
	/// Interleaved f32 samples.
	pub samples: Vec<f32>,
	/// Sample rate (Hz).
	pub sample_rate: i32,
	/// Channel layout mask.
	pub channel_layout: u64,
	/// Channel count.
	pub channel_count: i32,
}

/// The ticket completion payload: video frames or audio samples.
#[derive(Clone, Debug)]
pub enum TicketPayload {
	/// A rendered video texture.
	Video(Texture),
	/// Rendered interleaved audio.
	Audio(AudioSamples),
	/// A rendered frame living in a worker's shared-memory slot (M15
	/// process backend): zero copy — the consumer reads the pixels from
	/// the mapping and releases the slot through the dispatcher.
	ShmFrame(procpool::ShmFrameRef),
	/// Rendered audio living in a worker's shared-memory slot (M15 S3):
	/// interleaved f32 in `SLOT_FORMAT_AUDIO_F32` slots, consumed with
	/// [`crate::procpool::ShmAudioRef::samples`] and released through the
	/// dispatcher — the audio counterpart of `ShmFrame`.
	ShmAudio(procpool::ShmAudioRef),
}

/// Completion payload: the rendered texture/samples or the failure
/// reason.
pub type TicketResult = Result<TicketPayload>;

/// Completion callback (exactly-once delivery).
pub type Completion = Box<dyn FnOnce(TicketResult) + Send>;

/// Frame producer: renders the frame for a ticket. Installed by the
/// manager (eval-based CPU generation for this pass); tests install
/// custom producers.
pub type Producer = Arc<dyn Fn(Rational, &VideoTicketParams) -> TicketResult + Send + Sync>;

/// Ticket metadata: the closed set of C++ `set_property` keys
/// (no Variant property bag).
#[derive(Clone, Debug, Default)]
pub struct TicketMeta {
	/// Ticket kind (video/audio).
	pub kind: Option<i32>,
	/// Frame time.
	pub time: Option<Rational>,
	/// Cache directory/uuid/timebase (video tickets writing the frame
	/// cache).
	pub cache_dir: Option<String>,
	/// Cache uuid.
	pub cache_id: Option<String>,
	/// Cache timebase.
	pub cache_timebase: Option<Rational>,
}

/// Ticket kinds (C++ `RenderManager::TicketType`).
pub mod ticket_kind {
	/// Video ticket.
	pub const VIDEO: i32 = 0;
	/// Audio ticket.
	pub const AUDIO: i32 = 1;
}

/// A submitted ticket (arena id).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TicketId(pub u64);

enum SlotState {
	Running,
	Finished,
}

/// A single in-flight ticket (shared between the arena, the worker's job
/// closure and the FFI ticket handle).
struct TicketSlot {
	id: TicketId,
	kind: i32,
	time: Rational,
	range: TimeRange,
	meta: Mutex<TicketMeta>,
	state: Mutex<SlotState>,
	cv: Condvar,
	cancel: AtomicBool,
	delivered: AtomicBool,
	completion: Mutex<Option<Completion>>,
	result: Mutex<Option<Arc<TicketResult>>>,
	/// The dispatch the ticket posted through (M15 S2: a cancelled ticket
	/// whose render completed must recycle its shm slot — the consumer
	/// never sees the `ShmFrame` payload).
	dispatch: Arc<dyn JobDispatch>,
	/// The caller polls `wait()`/`result()` after completion (the sync
	/// render path): the arena entry must survive `finish()` until
	/// `result()` reaps it. Fire-and-forget tickets (completion-only:
	/// playback window, autocacher, manager) are reaped at the next
	/// `allocate()` once finished — the arena map must not grow
	/// unbounded (playback posts 50-100 tickets/sec).
	poll_after: bool,
}

impl TicketSlot {
	/// Publish the ticket's outcome and deliver its completion exactly once.
	///
	/// Called by the worker job's `done` (or inline by the submit path when
	/// the backend is gone). If the slot's cancel flag is set, payloads that
	/// still own a worker shm slot are recycled through the dispatch
	/// (`release_frame`/`release_audio_frame`) before the result is replaced
	/// with `Error::State`, so a cancelled ticket cannot leak a slot that the
	/// consumer will never see.
	///
	/// The result is stored before the state flips to `Finished` under the
	/// same state lock, so a [`TicketArena::wait`] caller can never observe
	/// `Finished` with an unreadable result. A second `finish` for the same
	/// slot returns early (the `Finished` check) and the completion is taken
	/// under an atomic swap, so `done` runs at most once even if finish is
	/// entered again. Waiters are woken only after the result is published.
	fn finish(&self, mut result: TicketResult) {
		if self.cancel.load(Ordering::Acquire) {
			// A cancelled ticket still holds its shm slot when the render
			// completed: recycle it now, before the payload is replaced by
			// `Error::State` and the consumer loses it.
			if let Ok(TicketPayload::ShmFrame(frame)) = &result {
				self.dispatch.release_frame(frame);
			}
			if let Ok(TicketPayload::ShmAudio(audio)) = &result {
				self.dispatch.release_audio_frame(audio);
			}
			result = Err(Error::State);
		}
		// Publish the result before flipping the state flag: `wait()` only
		// observes the state, so a waiter must never see `Finished` before
		// the result is readable (otherwise `wait()` → `result()` races).
		{
			let mut s = lock(&self.state);
			if !matches!(*s, SlotState::Running) {
				return; // already finished: keep exactly-once
			}
			*lock(&self.result) = Some(Arc::new(result));
			*s = SlotState::Finished;
		}
		self.cv.notify_all();

		if self.delivered.swap(true, Ordering::AcqRel) {
			return;
		}
		let done = lock(&self.completion).take();
		if let Some(done) = done {
			let stored = lock(&self.result).clone();
			match stored {
				Some(r) => done((*r).clone()),
				None => done(Err(Error::State)),
			}
		}
	}

	fn is_finished(&self) -> bool {
		matches!(*lock(&self.state), SlotState::Finished)
	}

	fn result(&self) -> Option<TicketResult> {
		lock(&self.result).as_ref().map(|r| (**r).clone())
	}
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
	m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The ticket arena (owned by the manager).
pub struct TicketArena {
	next: AtomicU64,
	dispatch: Arc<dyn JobDispatch>,
	audio_dispatch: Arc<dyn JobDispatch>,
	/// M15 S3: main-process inline audio fallback, used when the process
	/// dispatcher is unavailable (shutting down) — design §3.7. Audio
	/// rendering normally runs in quercus-worker; the inline fallback keeps
	/// playback alive during teardown.
	audio_fallback: Option<Arc<dyn JobDispatch>>,
	slots: Mutex<HashMap<TicketId, Arc<TicketSlot>>>,
	shutting_down: AtomicBool,
	producer: Producer,
}

impl TicketArena {
	/// Create an arena that dispatches video and audio through the same
	/// backend.
	///
	/// `dispatch` is cloned: one clone becomes the video dispatcher and the
	/// other the audio dispatcher, so a single threading backend serves both
	/// kinds. `producer` renders video frames ([`Producer`]); audio goes
	/// through `eval::render_audio_samples` instead. No inline audio fallback
	/// is installed (see [`TicketArena::new_with_audio_fallback`] for the
	/// teardown-safe variant). Ticket ids start at 1 and the arena starts
	/// without shutdown requested.
	pub fn new(dispatch: Arc<dyn JobDispatch>, producer: Producer) -> Self {
		Self::new_with_audio(dispatch.clone(), dispatch, producer)
	}

	/// Arena with separate video/audio backends (M15: video may run on
	/// the process dispatcher while audio stays on the main-process
	/// thread dispatch until S3 — design §3.7).
	pub fn new_with_audio(
		video: Arc<dyn JobDispatch>,
		audio: Arc<dyn JobDispatch>,
		producer: Producer,
	) -> Self {
		Self::new_with_audio_fallback(video, audio, None, producer)
	}

	/// Arena with separate video/audio backends plus a main-process inline
	/// audio fallback (M15 S3): when `audio` (the process dispatcher)
	/// refuses a job, it is re-posted to `audio_fallback` (an
	/// [`crate::worker::InlineDispatcher::sync`]); both gone, the ticket
	/// cancels.
	pub fn new_with_audio_fallback(
		video: Arc<dyn JobDispatch>,
		audio: Arc<dyn JobDispatch>,
		audio_fallback: Option<Arc<dyn JobDispatch>>,
		producer: Producer,
	) -> Self {
		Self {
			next: AtomicU64::new(1),
			dispatch: video,
			audio_dispatch: audio,
			audio_fallback,
			slots: Mutex::new(HashMap::new()),
			shutting_down: AtomicBool::new(false),
			producer,
		}
	}

	/// A producer that always fails (kept for tests that need a failing
	/// producer).
	pub fn audio_producer() -> Producer {
		Arc::new(|_, _| Err(Error::Failed("audio rendering not implemented".into())))
	}

	fn allocate(&self, slot: Arc<TicketSlot>) -> TicketId {
		let id = slot.id;
		let mut slots = lock(&self.slots);
		slots.insert(id, slot);
		// Reap finished fire-and-forget tickets (their completions were
		// delivered at finish(); nobody will poll them). Poll-path slots
		// survive until `result()` reaps them.
		slots.retain(|_, s| !(s.is_finished() && !s.poll_after));
		id
	}

	/// Allocate the next ticket id without submitting a job. Used by the
	/// FFI ticket layer to stamp its handle *before* the job is posted —
	/// a fast worker must never observe the placeholder id in a completion
	/// callback (see `quercusrender_ticket_render_frame` in ffi.rs).
	pub fn next_id(&self) -> TicketId {
		TicketId(self.next.fetch_add(1, Ordering::Relaxed))
	}

	/// Submit a video ticket with a caller-reserved id (allocated by
	/// [`TicketArena::next_id`]); completion fires exactly once, including
	/// on cancellation (with `Error::State`). The job posts as a Seek
	/// single-frame request (M15 S2; see
	/// [`TicketArena::submit_playback`] for the pre-render window).
	/// The caller is expected to poll `wait()`/`result()` (the sync
	/// render path); the arena entry survives until `result()` reaps it.
	pub fn submit_video_with_id(
		&self,
		id: TicketId,
		params: VideoTicketParams,
		done: Completion,
	) -> TicketId {
		self.submit_video_impl(id, params, done, JobSchedule::seek(), true)
	}

	/// The shared video-ticket submit path: register the slot, post the
	/// job with `schedule` (M15 S2), and deliver `Error::State`
	/// immediately when the backend is gone. `poll_after` marks entries
	/// the caller reaps via `result()` (sync path) rather than the
	/// completion (fire-and-forget — reaped once finished).
	fn submit_video_impl(
		&self,
		id: TicketId,
		params: VideoTicketParams,
		done: Completion,
		schedule: JobSchedule,
		poll_after: bool,
	) -> TicketId {
		let meta = TicketMeta {
			kind: Some(ticket_kind::VIDEO),
			time: Some(params.time),
			cache_dir: params.cache_dir.clone(),
			cache_id: params.cache_id.clone(),
			cache_timebase: params.cache_timebase,
		};
		let slot = Arc::new(TicketSlot {
			id,
			kind: ticket_kind::VIDEO,
			time: params.time,
			range: TimeRange::new(params.time, params.time),
			meta: Mutex::new(meta),
			state: Mutex::new(SlotState::Running),
			cv: Condvar::new(),
			cancel: AtomicBool::new(false),
			delivered: AtomicBool::new(false),
			completion: Mutex::new(Some(done)),
			result: Mutex::new(None),
			dispatch: self.dispatch.clone(),
			poll_after,
		});
		self.allocate(slot.clone());

		let params = Arc::new(params);
		let producer = self.producer.clone();
		let slot_done = slot.clone();
		let slot_cancelled = slot.clone();
		let job = crate::worker::Job {
			node_identity: params.viewer,
			time: params.time,
			params,
			audio: None,
			produce: producer,
			done: Box::new(move |result| slot_done.finish(result)),
			schedule,
			// Audit B: let the dispatcher skip producing a frame whose
			// ticket was cancelled after posting (exactly-once delivery is
			// unchanged — `finish` still fires, here with the same
			// `Error::State` a cancelled result would get).
			cancelled: Some(Arc::new(move || {
				slot_cancelled.cancel.load(Ordering::Acquire)
			})),
		};
		if !self.dispatch.post(job) {
			// Backend is gone (shutdown raced the submit): deliver now.
			slot.finish(Err(Error::State));
		}
		id
	}

	/// Submit a playback-window frame (M15 S2 pre-render window): the
	/// frame joins the scheduler at Playback priority, ordered by
	/// `distance` from the playhead and keyed under `version`. `frame` is
	/// the sequence frame number (the scheduler key / interleaved shard).
	/// The completion fires (from the dispatcher's poll) with
	/// `TicketPayload::ShmFrame`.
	pub fn submit_playback(
		&self,
		params: VideoTicketParams,
		frame: i64,
		distance: i64,
		version: u64,
		done: Completion,
	) -> TicketId {
		let id = self.next_id();
		self.submit_video_impl(
			id,
			params,
			done,
			JobSchedule::playback(frame, distance, version),
			false,
		)
	}

	/// [`TicketArena::submit_playback`] with a caller-reserved id and a
	/// pollable result slot. Used by engine-owned asynchronous preview tasks.
	pub fn submit_playback_with_id(
		&self,
		id: TicketId,
		params: VideoTicketParams,
		frame: i64,
		distance: i64,
		version: u64,
		done: Completion,
	) -> TicketId {
		self.submit_video_impl(
			id,
			params,
			done,
			JobSchedule::playback(frame, distance, version),
			true,
		)
	}

	/// Submit a frame at Background priority so exports and pre-caches do not
	/// compete with interactive rendering.
	///
	/// The job joins the scheduler with [`JobSchedule::background`]: it is
	/// rendered whenever no Seek/Playback work is pending, which is how M15
	/// S2 export/precache runs stay responsive. The id comes from
	/// [`TicketArena::next_id`] and the ticket is completion-only
	/// (`poll_after == false`), so a finished slot is reaped at the next
	/// `allocate()`; the export loop instead reserves ids itself and calls
	/// [`TicketArena::submit_video_background_with_id`]. `done` fires exactly
	/// once, with `Error::State` on cancellation or a dead backend.
	pub fn submit_video_background(&self, params: VideoTicketParams, done: Completion) -> TicketId {
		let id = self.next_id();
		self.submit_video_background_with_id(id, params, done)
	}

	/// [`TicketArena::submit_video_background`] with a caller-reserved id
	/// (the export loop pre-allocates ids through [`TicketArena::next_id`]).
	pub fn submit_video_background_with_id(
		&self,
		id: TicketId,
		params: VideoTicketParams,
		done: Completion,
	) -> TicketId {
		self.submit_video_impl(id, params, done, JobSchedule::background(), false)
	}

	/// Submit one video frame at [`JobSchedule::seek`] priority and return
	/// its freshly allocated id.
	///
	/// `params` describes the viewer, project, frame time, force size/format
	/// and the footage or montage to render; `done` is consumed by the ticket
	/// and called exactly once — with `TicketPayload::Video`/`ShmFrame` on
	/// success, and with `Error::State` on cancellation or when the backend is
	/// already gone (a shutdown race finishes the slot inline instead of
	/// posting). The frame is delivered from the dispatcher's poll loop, so a
	/// caller that blocks must pump/wait through [`TicketArena::wait`].
	///
	/// This is the completion-only variant (`poll_after == false`): once
	/// finished, the slot is reaped at the next `allocate()`. Use
	/// [`TicketArena::submit_video_with_id`] when the caller reserves the id
	/// and polls [`TicketArena::wait`]/[`TicketArena::result`], or
	/// [`TicketArena::submit_video_background`] for export/precache priority.
	pub fn submit_video(&self, params: VideoTicketParams, done: Completion) -> TicketId {
		let id = self.next_id();
		self.submit_video_impl(id, params, done, JobSchedule::seek(), false)
	}

	/// Submit an audio ticket (range pull; C++ render_audio) with a
	/// caller-reserved id (allocated by [`TicketArena::next_id`]). The
	/// completion fires exactly once. The caller is expected to poll
	/// `wait()`/`result()` (the sync path); the arena entry survives
	/// until `result()` reaps it.
	pub fn submit_audio_with_id(
		&self,
		id: TicketId,
		params: AudioTicketParams,
		done: Completion,
	) -> TicketId {
		self.submit_audio_impl(id, params, done, true)
	}

	/// The shared audio-ticket submit path behind
	/// [`TicketArena::submit_audio`] and [`TicketArena::submit_audio_with_id`].
	///
	/// Registers a slot for `id` with kind [`ticket_kind::AUDIO`], the
	/// range's in-point as its time and the full `range`, then builds the
	/// worker job: the producer ignores the video params and calls
	/// `eval::render_audio_samples` with a clone of `params`, the schedule is
	/// [`JobSchedule::seek`], and the cancellation closure reads the slot's
	/// cancel flag. `done` is moved into the slot and taken (so called at
	/// most once) when the job finishes. Posting goes to `audio_dispatch`;
	/// when it refuses (shutting down) the job is rebuilt and posted to
	/// `audio_fallback`, and if that also refuses, `slot.finish` is called
	/// directly on the caller thread so the completion still fires exactly
	/// once — with `Error::State`.
	///
	/// `poll_after` selects the reaping policy, mirroring
	/// [`TicketArena::submit_video_impl`]: `true` keeps the slot after
	/// finishing until [`TicketArena::result`] reaps it (sync wheel: the
	/// caller polls `wait`/`result`), `false` lets the next `allocate()`
	/// reap it (fire-and-forget). Always returns `id`; submission failures
	/// are delivered through `done`, not returned.
	fn submit_audio_impl(
		&self,
		id: TicketId,
		params: AudioTicketParams,
		done: Completion,
		poll_after: bool,
	) -> TicketId {
		let range = params.range;
		let meta = TicketMeta {
			kind: Some(ticket_kind::AUDIO),
			time: Some(range.in_()),
			..Default::default()
		};
		let slot = Arc::new(TicketSlot {
			id,
			kind: ticket_kind::AUDIO,
			time: range.in_(),
			range,
			meta: Mutex::new(meta),
			state: Mutex::new(SlotState::Running),
			cv: Condvar::new(),
			cancel: AtomicBool::new(false),
			delivered: AtomicBool::new(false),
			completion: Mutex::new(Some(done)),
			result: Mutex::new(None),
			dispatch: self.audio_dispatch.clone(),
			poll_after,
		});
		self.allocate(slot.clone());

		// The audio producer captures the montage + output params; the
		// video-params field of the job is a dummy (unused by the audio
		// path). M15 S3: `audio` carries the params to the process
		// dispatcher, which renders the range in quercus-worker via
		// render_audio_batch; the producer is the inline-fallback path.
		let ap = Arc::new(params);
		let viewer = ap.viewer;
		let make_job = |slot_done: Arc<TicketSlot>| {
			let ap_job = ap.clone();
			let ap_prod = ap.clone();
			let slot_cancelled = slot_done.clone();
			let producer: Producer = Arc::new(move |_, _| eval::render_audio_samples(&ap_prod));
			crate::worker::Job {
				node_identity: viewer,
				time: range.in_(),
				params: Arc::new(VideoTicketParams {
					viewer,
					project: String::new(),
					time: range.in_(),
					force_size: None,
					force_format: None,
					cache: None,
					cache_dir: None,
					cache_id: None,
					cache_timebase: None,
					footage: None,
					montage: Vec::new(),
					adjustments: Vec::new(),
				}),
				audio: Some(ap_job),
				produce: producer,
				done: Box::new(move |result| slot_done.finish(result)),
				schedule: JobSchedule::seek(),
				cancelled: Some(Arc::new(move || {
					slot_cancelled.cancel.load(Ordering::Acquire)
				})),
			}
		};
		let job = make_job(slot.clone());
		if !self.audio_dispatch.post(job) {
			// The process dispatcher is unavailable (shutting down): fall
			// back to main-process inline audio rendering (design §3.7) so
			// playback/export audio keeps flowing during teardown.
			if let Some(fallback) = &self.audio_fallback {
				let job = make_job(slot.clone());
				if !fallback.post(job) {
					slot.finish(Err(Error::State));
				}
			} else {
				slot.finish(Err(Error::State));
			}
		}
		id
	}

	/// Submit an audio range pull and return its freshly allocated ticket id.
	///
	/// `params` carries the sequence identity, the half-open range, the
	/// sample rate/channel layout, the montage and the master-bus chain;
	/// `done` is consumed by the ticket and called exactly once. The job is
	/// posted at [`JobSchedule::seek`] priority to the arena's audio backend,
	/// falling back to the inline main-process dispatcher when that backend
	/// is gone, and finishing immediately with `Error::State` if neither
	/// accepts it (shutdown). Cancellation also delivers `Error::State`
	/// rather than nothing.
	///
	/// Ids come from [`TicketArena::next_id`]. This variant is
	/// completion-only (`poll_after == false`): once finished, the slot is
	/// reaped at the next `allocate()`. A caller that later needs
	/// [`TicketArena::wait`]/[`TicketArena::result`] must use
	/// [`TicketArena::submit_audio_with_id`], which keeps the slot until
	/// `result()` reaps it.
	pub fn submit_audio(&self, params: AudioTicketParams, done: Completion) -> TicketId {
		let id = self.next_id();
		self.submit_audio_impl(id, params, done, false)
	}

	/// Whether the ticket's slot is in the finished state.
	///
	/// `true` once [`TicketSlot::finish`] has published its result — including
	/// the cancelled case, which finishes with `Error::State`. Returns
	/// `false` both for a running ticket and for an unknown or already reaped
	/// id, so it cannot distinguish "still rendering" from "no such ticket";
	/// callers that must tell those apart use [`TicketArena::result`] or keep
	/// the id alive by polling (`submit_*_with_id`).
	pub fn is_finished(&self, id: TicketId) -> bool {
		match lock(&self.slots).get(&id) {
			Some(slot) => slot.is_finished(),
			None => false,
		}
	}

	/// Blocking wait for completion (C++ wait_for_finished). M15 S2: the
	/// process dispatcher delivers completions from its poll loop, so a
	/// blocking wait pumps it (the UI tick may be blocked right here).
	pub fn wait(&self, id: TicketId) -> Result<()> {
		let slot = lock(&self.slots).get(&id).cloned().ok_or(Error::NotFound)?;
		let mut state = lock(&slot.state);
		while !matches!(*state, SlotState::Finished) {
			// Pump the backend before blocking again. The slot lock is
			// dropped first: poll() delivers completions that finish this
			// very slot (finish() takes the same lock).
			drop(state);
			self.dispatch.poll();
			state = lock(&slot.state);
			if matches!(*state, SlotState::Finished) {
				break;
			}
			let timeout = std::time::Duration::from_millis(5);
			let (g, _) = slot
				.cv
				.wait_timeout(state, timeout)
				.unwrap_or_else(|e| e.into_inner());
			state = g;
		}
		Ok(())
	}

	/// The ticket result, when finished (clone; unknown/unfinished ids give
	/// `None`).
	pub fn result(&self, id: TicketId) -> Option<TicketResult> {
		// Terminal read: the poll path's only observation point — reap
		// the entry with it (the arena map must not grow unbounded).
		lock(&self.slots).remove(&id).and_then(|s| s.result())
	}

	/// The ticket's metadata record (the C++ `property()` query).
	///
	/// Returns a clone of the [`TicketMeta`] captured at submit time: `kind`
	/// (`Some(0)`/`Some(1)`) and `time` are set for both kinds; the
	/// `cache_dir`/`cache_id`/`cache_timebase` fields are filled only for
	/// video tickets that were submitted with cache parameters, and stay
	/// `None` otherwise. The record is a fixed struct, not a general property
	/// bag, so no other keys exist. Returns `None` for an unknown or reaped
	/// id.
	pub fn meta(&self, id: TicketId) -> Option<TicketMeta> {
		lock(&self.slots).get(&id).map(|s| lock(&s.meta).clone())
	}

	/// The ticket's kind as one of the [`ticket_kind`] constants:
	/// `0` for a video ticket, `1` for an audio ticket.
	///
	/// The kind is fixed when the ticket is submitted, so it stays readable
	/// after the ticket finishes (until the slot is reaped). Returns `None`
	/// for an unknown or reaped id — distinct from a valid ticket, because
	/// both constants are non-negative.
	pub fn kind(&self, id: TicketId) -> Option<i32> {
		lock(&self.slots).get(&id).map(|s| s.kind)
	}

	/// The ticket's timestamp.
	///
	/// For video tickets this is the frame's time passed to the submit; for
	/// audio tickets it is the range's in-point (the range itself is
	/// [`TicketArena::range`]). Both are in the sequence timebase. Returns
	/// `None` when the id is unknown or already reaped.
	pub fn time(&self, id: TicketId) -> Option<Rational> {
		lock(&self.slots).get(&id).map(|s| s.time)
	}

	/// The time range this ticket represents.
	///
	/// Audio tickets store the pulled range (`params.range`, half-open), while
	/// video tickets have no range of their own and store the degenerate
	/// `time..time`; use [`TicketArena::time`] to get the frame time for
	/// either kind. Returns `None` when the id is unknown or has already been
	/// reaped (see [`TicketArena::result`]).
	pub fn range(&self, id: TicketId) -> Option<TimeRange> {
		lock(&self.slots).get(&id).map(|s| s.range)
	}

	/// Cancel a pending ticket (its completion still fires with
	/// `Error::State`; unknown ids are ignored).
	pub fn cancel(&self, id: TicketId) {
		if let Some(slot) = lock(&self.slots).get(&id) {
			slot.cancel.store(true, Ordering::Release);
		}
	}

	/// Cancel all pending tickets (manager shutdown path). Delivery happens
	/// when the backend drains the queued jobs (or the running jobs
	/// finish); call the backend's `shutdown` afterwards to guarantee all
	/// completions have fired.
	pub fn cancel_all(&self) {
		self.shutting_down.store(true, Ordering::Release);
		for slot in lock(&self.slots).values() {
			slot.cancel.store(true, Ordering::Release);
		}
	}

	/// True after [`TicketArena::cancel_all`].
	pub fn is_shutting_down(&self) -> bool {
		self.shutting_down.load(Ordering::Acquire)
	}
}

#[cfg(test)]
mod tests;

/// Mapping from the parent output clock to an independently mixed child.
/// Clip and sidechain indices within this group are local to the child.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NestedClock {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(crate) composition: Option<std::sync::Arc<crate::composition::timeline::Source>>,
	pub(crate) scale: f64,
	pub(crate) origin: f64,
	pub(crate) start: f64,
	pub(crate) end: f64,
	pub(crate) first_bus: usize,
	#[serde(default)]
	pub(crate) first_submix: usize,
}

/// Build one audio montage for playback and export. A nested video block owns
/// its source mix; multicam blocks already have a separately linked recording.
/// Keep the actual source clip boundaries across successive audio tickets.
pub fn sequence_mix(
	graph: &quercus_node::graph::Graph,
	viewer: quercus_node::id::NodeId,
	range: TimeRange,
	direct: impl Fn(
		quercus_node::id::NodeId,
		TimeRange,
	) -> (Vec<MontageClip>, Vec<AudioTrackBus>, Vec<AudioSubmixBus>),
) -> (Vec<MontageClip>, Vec<AudioTrackBus>, Vec<AudioSubmixBus>) {
	use quercus_node::{
		block::ClipBlockBehavior,
		nodes::multicamnode::MultiCamNode,
		sequence::SequenceBehavior,
		track::{TrackBehavior, TrackListBehavior, TrackType},
	};
	let behavior = |id| graph.get(id)?.behavior.as_any();
	let mut clips = Vec::new();
	let mut buses = Vec::new();
	let mut submixes = Vec::new();
	// Local time = (outer - offset) * scale. Unit-speed branches retain
	// the allocation-free translation path. Retimed groups follow those clips.
	let mut retimed = Vec::new();
	let mut jobs = vec![(
		viewer,
		Rational::new(0, 1),
		Rational::new(1, 1),
		None::<TimeRange>,
		vec![viewer],
	)];
	while let Some((id, offset, scale, bounds, path)) = jobs.pop() {
		let Some(seq) = behavior(id).and_then(|b| b.downcast_ref::<SequenceBehavior>()) else {
			continue;
		};
		let mut begin = range.in_();
		let mut end = range.out();
		if let Some(span) = &bounds {
			if begin < span.in_() {
				begin = span.in_();
			}
			if end > span.out() {
				end = span.out();
			}
		}
		let (mut local, mut tracks, mut local_submixes) = direct(
			id,
			TimeRange::new((begin - offset) * scale, (end - offset) * scale),
		);
		if scale == Rational::new(1, 1) {
			rebase_audio(
				&mut local,
				&mut tracks,
				&mut local_submixes,
				offset,
				bounds,
				clips.len(),
				buses.len(),
				submixes.len(),
			);
			clips.extend(local);
			buses.extend(tracks);
			submixes.extend(local_submixes);
		} else if let Some(span) = bounds.filter(|_| !local.is_empty()) {
			retimed.push((
				local,
				tracks,
				local_submixes,
				NestedClock {
					composition: None,
					scale: scale.to_f64(),
					origin: offset.to_f64(),
					start: span.in_().to_f64(),
					end: span.out().to_f64(),
					first_bus: 0,
					first_submix: 0,
				},
			));
		}
		// Composition sound lives on a video block. An explicitly soloed
		// audio track or submix excludes this implicit source from the sequence mix.
		let solo = quercus_node::track::any_audio_track_solo(graph, &seq.track_lists)
			|| seq.audio_submixes.iter().any(|submix| submix.solo);
		for list in seq
			.track_lists
			.iter()
			.filter_map(|&n| behavior(n)?.downcast_ref::<TrackListBehavior>())
			.filter(|l| l.kind == TrackType::Video)
		{
			for track in list
				.tracks
				.iter()
				.filter_map(|&n| behavior(n)?.downcast_ref::<TrackBehavior>())
				.filter(|t| !t.muted)
			{
				for &block in &track.blocks {
					let Some(clip) =
						behavior(block).and_then(|b| b.downcast_ref::<ClipBlockBehavior>())
					else {
						continue;
					};
					let core = &clip.core;
					let start = core.in_() / scale + offset;
					let stop = core.out() / scale + offset;
					let mut left = start.min(stop);
					let mut right = start.max(stop);
					if let Some(span) = &bounds {
						if left < span.in_() {
							left = span.in_();
						}
						if right > span.out() {
							right = span.out();
						}
					}
					if clip.footage.is_some()
						|| !core.enabled
						|| right <= left
						|| right <= range.in_()
						|| left >= range.out()
					{
						continue;
					}
					let Some(head) =
						graph.connected_output(block, block::clip_input::TEXTURE_INPUT, -1)
					else {
						continue;
					};
					let mut pending = vec![head];
					let mut visited = std::collections::HashSet::new();
					while let Some(node) = pending.pop() {
						if !visited.insert(node) {
							continue;
						}
						if graph.get(node).is_some_and(|e| {
							e.behavior.type_id() == "org.oakvideoeditor.composition"
						}) {
							if solo {
								break;
							}
							let Some(source) = crate::composition::timeline::sound(graph, node)
							else {
								break;
							};
							let speed = if core.reversed {
								-core.speed
							} else {
								core.speed
							};
							let child_scale = scale * Rational::from_double(speed);
							if child_scale.is_null() {
								break;
							}
							let zero = Rational::new(0, 1);
							let local = MontageClip {
								filename: String::new(),
								stream_index: 0,
								in_time: zero,
								out_time: core.length(),
								media_in: zero,
								routing: None,
								gain: 1.,
								pan: 0.,
								fade_span: None,
								fade_in: zero,
								fade_out: zero,
								gain_keyframes: keyframe::KeyframeTrack::new(),
								effects: Vec::new(),
								audio_effects: Vec::new(),
								nested_clock: None,
							};
							retimed.push((
								vec![local],
								Vec::new(),
								Vec::new(),
								NestedClock {
									composition: Some(source),
									scale: child_scale.to_f64(),
									origin: (start - core.media_time(core.in_()) / child_scale)
										.to_f64(),
									start: left.to_f64(),
									end: right.to_f64(),
									first_bus: 0,
									first_submix: 0,
								},
							));
							break;
						}
						let Some(b) = behavior(node) else { continue };
						if b.is::<MultiCamNode>() {
							continue;
						}
						if b.is::<SequenceBehavior>() {
							if !path.contains(&node) && path.len() <= 16 {
								let mut next = path.clone();
								next.push(node);
								let speed = if core.reversed {
									-core.speed
								} else {
									core.speed
								};
								let child_scale = scale * Rational::from_double(speed);
								if child_scale.is_null() {
									break;
								}
								jobs.push((
									node,
									start - core.media_time(core.in_()) / child_scale,
									child_scale,
									Some(TimeRange::new(left, right)),
									next,
								));
							}
							break;
						}
						pending.extend(graph.upstream(node));
					}
				}
			}
		}
	}
	for (mut local, tracks, local_submixes, mut clock) in retimed {
		clock.first_bus = buses.len();
		clock.first_submix = submixes.len();
		local[0].nested_clock = Some(clock);
		clips.extend(local);
		buses.extend(tracks);
		submixes.extend(local_submixes);
	}
	(clips, buses, submixes)
}

/// Place child audio on the outer clock without moving fades to crop edges.
pub(crate) fn rebase_audio(
	local: &mut [MontageClip],
	tracks: &mut [AudioTrackBus],
	submixes: &mut [AudioSubmixBus],
	offset: Rational,
	bounds: Option<TimeRange>,
	clip_base: usize,
	bus_base: usize,
	submix_base: usize,
) {
	let rebase = |effect: &mut MontageAudioEffect| {
		for (_, track) in &mut effect.keyframes {
			track.translate_time(offset);
		}
		if let Some(AudioSidechainSource::Track(index)) = &mut effect.sidechain {
			*index += bus_base;
		}
	};
	for clip in local {
		clip.in_time = clip.in_time + offset;
		clip.out_time = clip.out_time + offset;
		clip.gain_keyframes.translate_time(offset);
		if let Some(span) = &bounds {
			clip.fade_span = Some(TimeRange::new(clip.in_time, clip.out_time));
			if clip.in_time < span.in_() {
				clip.media_in = clip.media_in + (span.in_() - clip.in_time);
				clip.in_time = span.in_();
			}
			if clip.out_time > span.out() {
				clip.out_time = span.out();
			}
		}
		clip.audio_effects.iter_mut().for_each(&rebase);
	}
	for bus in tracks {
		bus.clip_start += clip_base;
		bus.clip_end += clip_base;
		bus.effects.iter_mut().for_each(&rebase);
		if let Some(submix) = &mut bus.submix_bus {
			*submix += submix_base;
		}
	}
	for submix in submixes {
		submix.effects.iter_mut().for_each(&rebase);
	}
}
