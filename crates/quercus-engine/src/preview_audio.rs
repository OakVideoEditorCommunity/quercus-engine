//! Owned preview-audio mixing and C ABI buffers.

use crate::editor_commands;
use quercus_codec::proxymanager;
use quercus_core::TimeRange;
use quercus_core::configstore;
use quercus_node::block::ClipBlockBehavior;
use quercus_node::footage::FootageBehavior;
use quercus_node::id::NodeId;
use quercus_node::project::Project;
use quercus_node::sequence::SequenceBehavior;
#[cfg(test)]
use quercus_node::track::TrackType;
use quercus_node::track::{TrackBehavior, TrackListBehavior};
use quercus_render::audio;
use quercus_render::eval;
use quercus_render::manager::RenderManager;
use quercus_render::ticket::{
	AudioSubmixBus, AudioTicketParams, AudioTrackBus, MontageAudio, MontageClip, TicketPayload,
	resolve_audio_buses,
};
use std::ptr;
use std::sync;

use crate::coretypes::QuercusTimeRange;
use crate::handle::NativeMirror;

/// Owned interleaved F32 audio and its timing/layout metadata.
#[derive(Clone, Debug)]
pub struct AudioBufferData {
	pub range: TimeRange,
	pub sample_rate: i32,
	pub channel_layout: u64,
	pub channel_count: i32,
	pub samples: Vec<f32>,
}

/// Metadata without the variable-length sample buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioBufferMetadata {
	/// Timeline range covered by this block.
	pub range: TimeRange,
	/// Output sample rate in Hz.
	pub sample_rate: i32,
	/// FFmpeg-style channel layout mask.
	pub channel_layout: u64,
	/// Number of interleaved channels.
	pub channel_count: i32,
	/// Number of F32 values (`sample frames * channels`).
	pub sample_count: usize,
}

impl AudioBufferData {
	fn metadata(&self) -> AudioBufferMetadata {
		AudioBufferMetadata {
			range: self.range,
			sample_rate: self.sample_rate,
			channel_layout: self.channel_layout,
			channel_count: self.channel_count,
			sample_count: self.samples.len(),
		}
	}
}

/// Opaque reference-counted audio result.
pub struct AudioBufferHandle {
	pub(crate) data: AudioBufferData,
}

crate::export_handle!(
	AudioBufferHandle,
	quercus_audio_buffer_add_ref,
	quercus_audio_buffer_release
);

impl AudioBufferHandle {
	/// Wrap `data` in a new refcounted [`AudioBufferHandle`] and return it as an
	/// opaque C pointer with strong count 1.
	///
	/// Ownership of that single reference moves to the caller, which must pass
	/// the pointer to `quercus_audio_buffer_release` when done; other users take
	/// an extra reference with `quercus_audio_buffer_add_ref`. `data` (samples
	/// plus timing/layout) is moved into the handle.
	pub(crate) fn from_data(data: AudioBufferData) -> *const Self {
		crate::handle::into_ffi(Self { data })
	}
}

/// Timing, layout and interleaved-element count of an audio block.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct QuercusAudioBufferInfo {
	pub range: QuercusTimeRange,
	pub sample_rate: i32,
	pub channel_layout: u64,
	pub channel_count: i32,
	pub sample_count: usize,
}

impl NativeMirror for QuercusAudioBufferInfo {
	type Native = AudioBufferMetadata;

	fn from_native(native: &Self::Native) -> Self {
		Self {
			range: QuercusTimeRange::from_native(&native.range),
			sample_rate: native.sample_rate,
			channel_layout: native.channel_layout,
			channel_count: native.channel_count,
			sample_count: native.sample_count,
		}
	}

	fn to_native(&self) -> Self::Native {
		Self::Native {
			range: self.range.to_native(),
			sample_rate: self.sample_rate,
			channel_layout: self.channel_layout,
			channel_count: self.channel_count,
			sample_count: self.sample_count,
		}
	}
}

/// Writes the timing, layout and element count of `audio` into `*out`.
///
/// `out` receives a `#[repr(C)]` mirror: time range in seconds, sample rate in
/// Hz, FFmpeg-style channel layout mask, interleaved channel count and total
/// `f32` element count (`sample frames * channels`). Returns `false` without
/// writing when either pointer is null.
///
/// # Safety
///
/// `audio` must be null or live for the duration of the call; `out` must be
/// null or valid for writes of one `QuercusAudioBufferInfo`. The handle is
/// borrowed, not consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_audio_buffer_info(
	audio: *const AudioBufferHandle,
	out: *mut QuercusAudioBufferInfo,
) -> bool {
	let (Some(audio), Some(out)) = (unsafe { audio.as_ref() }, unsafe { out.as_mut() }) else {
		return false;
	};
	*out = QuercusAudioBufferInfo::from_native(&audio.data.metadata());
	true
}

/// Copies the handle's interleaved F32 samples into caller storage.
///
/// `audio` is the borrowed handle, `dst` the destination buffer and
/// `dst_capacity` its length in `f32` elements. On success returns the number
/// of elements written (`sample frames * channels`) and copies exactly that
/// many; the copy is non-overlapping, so `dst` must not alias the handle's
/// storage. Returns 0 and writes nothing when `audio` or `dst` is null, or when
/// `dst_capacity` is smaller than the sample count.
///
/// # Safety
///
/// `audio` must be null or live for the duration of the call; `dst` must be
/// null or valid for writes of `dst_capacity` `f32` values. The handle is
/// borrowed, not consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_audio_buffer_copy_samples(
	audio: *const AudioBufferHandle,
	dst: *mut f32,
	dst_capacity: usize,
) -> usize {
	let Some(audio) = (unsafe { audio.as_ref() }) else {
		return 0;
	};
	if dst.is_null() || dst_capacity < audio.data.samples.len() {
		return 0;
	}
	unsafe { ptr::copy_nonoverlapping(audio.data.samples.as_ptr(), dst, audio.data.samples.len()) };
	audio.data.samples.len()
}

/// Choose the file and stream index to decode when previewing `footage`'s
/// audio.
///
/// Prefers the first non-video stream of the source file; when the source has
/// none, falls back to stream index 1 provided the filename is non-empty. If
/// `UseProxyMedia` is enabled in the config store and `footage`'s proxy is
/// enabled, `Ready`, and has an audio stream, the proxy file (stream 1) wins
/// over the original.
///
/// # Returns
///
/// `(filename, stream_index)` to hand to the mixer in [`render_audio`];
/// `None` when there is no source file at all (empty filename and no streams).
fn preview_media(footage: &FootageBehavior) -> Option<(String, i32)> {
	let original = footage
		.streams
		.iter()
		.find(|stream| !stream.is_video)
		.map(|stream| (footage.filename.clone(), stream.index))
		.or_else(|| (!footage.filename.is_empty()).then(|| (footage.filename.clone(), 1)))?;
	let use_proxy = configstore::ConfigStore::instance().get_bool(None, "UseProxyMedia", 1) != 0;
	if use_proxy
		&& footage.routing.is_none()
		&& footage.proxy_enabled
		&& proxymanager::ProxyManager::get_proxy_state(&footage.proxy)
			== proxymanager::ProxyState::Ready
		&& proxymanager::ProxyManager::proxy_filename_has_audio(&footage.proxy)
	{
		Some((footage.proxy.clone(), 1))
	} else {
		Some(original)
	}
}

/// The [`FootageBehavior`] behind `clip`, found through the input feeding that
/// block.
///
/// `project` supplies the graph and `clip` is the block node (as returned by
/// `crate::editor_commands::find_input_footage`). Returns `None` when the block
/// has no footage input, the input node is gone, or its behavior is not
/// footage.
fn footage_of(project: &Project, clip: NodeId) -> Option<&FootageBehavior> {
	let footage = editor_commands::find_input_footage(&project.graph, clip)?;
	project
		.graph
		.get(footage)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<FootageBehavior>())
}

/// Build the montage clip list for `sequence` over `range`, from its audio
/// track lists.
///
/// `project` supplies the graph; `sequence` must be a sequence node (any other
/// node yields an empty vector). Only audio track lists are walked; when any
/// audio track has `solo == true`, only unmuted soloed tracks contribute,
/// otherwise all unmuted audio tracks contribute (`muted` always takes
/// precedence over `solo`). Disabled clips, clips outside the range and its DSP
/// preroll, and clips whose footage cannot be resolved are skipped. Each surviving clip
/// carries its timeline in/out, media in point, gain/pan/fades and audio
/// effects, with the preview media chosen by [`preview_media`].
///
/// # Returns
///
/// `(clips, track_buses)` ready for the mixer in [`render_audio`]; empty when
/// nothing is audible. A track bus is emitted only for audible tracks that
/// contribute at least one overlapping clip and carry at least one enabled
/// track-level audio effect.
#[cfg(test)]
fn audio_montage(
	project: &Project,
	sequence: NodeId,
	range: TimeRange,
) -> (Vec<MontageClip>, Vec<AudioTrackBus>) {
	let (clips, track_buses, _) = audio_montage_with_submixes(project, sequence, range);
	(clips, track_buses)
}

fn audio_montage_with_submixes(
	project: &Project,
	sequence: NodeId,
	range: TimeRange,
) -> (Vec<MontageClip>, Vec<AudioTrackBus>, Vec<AudioSubmixBus>) {
	quercus_render::ticket::sequence_mix(&project.graph, sequence, range, |id, span| {
		direct_audio(project, id, span)
	})
}

fn direct_audio(
	project: &Project,
	sequence: NodeId,
	range: TimeRange,
) -> (Vec<MontageClip>, Vec<AudioTrackBus>, Vec<AudioSubmixBus>) {
	let Some(sequence) = project
		.graph
		.get(sequence)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<SequenceBehavior>())
	else {
		return (Vec::new(), Vec::new(), Vec::new());
	};
	let (tracks, history) = quercus_node::track::audible_tracks_with_submix_history(
		&project.graph,
		&sequence.track_lists,
		&sequence.audio_submixes,
	);
	let decode_start = range.in_() - history;
	let mut clips = Vec::new();
	let mut clip_sidechains: Vec<Vec<Option<NodeId>>> = Vec::new();
	let mut audible_tracks: Vec<(
		NodeId,
		usize,
		usize,
		&[quercus_node::block::ClipAudioEffect],
		Option<u32>,
	)> = Vec::new();
	for (track_id, track) in tracks {
		let clip_start = clips.len();
		for block_id in &track.blocks {
			let Some(clip) = project
				.graph
				.get(*block_id)
				.and_then(|entry| entry.behavior.as_any())
				.and_then(|behavior| behavior.downcast_ref::<ClipBlockBehavior>())
			else {
				continue;
			};
			let in_time = clip.core.in_();
			let out_time = clip.core.out();
			if !clip.core.enabled || out_time <= decode_start || in_time >= range.out() {
				continue;
			}
			let Some(footage) = footage_of(project, *block_id) else {
				continue;
			};
			let Some((filename, stream_index)) = preview_media(footage) else {
				continue;
			};
			let audio = MontageAudio::from_block_core(&clip.core);
			clip_sidechains.push(
				clip.core
					.audio_effects
					.iter()
					.map(|e| e.sidechain_track)
					.collect(),
			);
			clips.push(MontageClip {
				filename,
				stream_index,
				in_time,
				out_time,
				media_in: clip.core.media_in,
				gain: audio.gain,
				pan: audio.pan,
				fade_in: audio.fade_in,
				fade_out: audio.fade_out,
				nested_clock: None,
				fade_span: None,
				gain_keyframes: audio.gain_keyframes,
				effects: Vec::new(),
				routing: footage.routing.clone(),
				audio_effects: audio.effects,
			});
		}
		let clip_end = clips.len();
		audible_tracks.push((
			track_id,
			clip_start,
			clip_end,
			&track.audio_effects,
			track.audio_submix,
		));
	}
	let (track_buses, submix_buses) = resolve_audio_buses(
		&mut clips,
		&clip_sidechains,
		&audible_tracks,
		&sequence.audio_submixes,
	);
	(clips, track_buses, submix_buses)
}

/// Mixes one sequence or footage range. Existing render managers keep their
/// ticket/worker path; headless consumers use the same mixer on an engine task.
pub(crate) fn render_audio(
	project: sync::Arc<sync::Mutex<Project>>,
	viewer: NodeId,
	range: TimeRange,
	sample_rate: i32,
	channel_layout: u64,
) -> Result<AudioBufferData, String> {
	render_audio_with_clamp(project, viewer, range, sample_rate, channel_layout, false)
}

fn render_audio_with_clamp(
	project: sync::Arc<sync::Mutex<Project>>,
	viewer: NodeId,
	range: TimeRange,
	sample_rate: i32,
	channel_layout: u64,
	unclipped: bool,
) -> Result<AudioBufferData, String> {
	if range.out() <= range.in_() || sample_rate <= 0 || channel_layout == 0 {
		return Err("invalid audio range or output layout".into());
	}
	let (montage, track_buses, submix_buses, bus_effects) = {
		let guard = project.lock().unwrap_or_else(|e| e.into_inner());
		if guard
			.graph
			.get(viewer)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<SequenceBehavior>())
			.is_some()
		{
			let (montage, track_buses, submix_buses) =
				audio_montage_with_submixes(&guard, viewer, range);
			(
				montage,
				track_buses,
				submix_buses,
				audio::load_bus_effects(&guard.settings, viewer.identity()),
			)
		} else {
			let footage = guard
				.graph
				.get(viewer)
				.and_then(|entry| entry.behavior.as_any())
				.and_then(|behavior| behavior.downcast_ref::<FootageBehavior>())
				.ok_or("audio viewer is not footage")?;
			let (filename, stream_index) = preview_media(footage).ok_or("footage has no audio")?;
			{
				let audio = MontageAudio::default();
				(
					vec![MontageClip {
						filename,
						stream_index,
						in_time: range.in_(),
						out_time: range.out(),
						media_in: range.in_(),
						gain: audio.gain,
						pan: audio.pan,
						fade_in: audio.fade_in,
						fade_out: audio.fade_out,
						nested_clock: None,
						fade_span: None,
						gain_keyframes: audio.gain_keyframes,
						effects: Vec::new(),
						routing: footage.routing.clone(),
						audio_effects: audio.effects,
					}],
					Vec::new(),
					Vec::new(),
					Vec::new(),
				)
			}
		}
	};
	let params = AudioTicketParams {
		viewer: viewer.identity(),
		range,
		sample_rate,
		channel_layout,
		montage,
		track_buses,
		submix_buses,
		bus_effects,
		unclipped,
	};
	execute_audio_ticket(params)
}

/// Submit an audio render ticket through `RenderManager` (or inline fallback)
/// and wrap the resulting interleaved samples into [`AudioBufferData`].
fn execute_audio_ticket(params: AudioTicketParams) -> Result<AudioBufferData, String> {
	let range = params.range;
	let samples = if let Some(manager) = RenderManager::global() {
		let id = manager.tickets.next_id();
		manager
			.tickets
			.submit_audio_with_id(id, params, Box::new(|_| {}));
		manager.tickets.wait(id).map_err(|e| e.to_string())?;
		let result = manager
			.tickets
			.result(id)
			.ok_or("audio ticket produced no result")?;
		match result {
			Ok(TicketPayload::Audio(samples)) => samples,
			Ok(TicketPayload::ShmAudio(audio)) => {
				let samples = audio.to_audio_samples();
				manager.release_audio_frame(&audio);
				samples
			}
			_ => return Err("audio render produced no samples".into()),
		}
	} else {
		match eval::render_audio_samples(&params).map_err(|e| e.to_string())? {
			TicketPayload::Audio(samples) => samples,
			_ => return Err("audio render produced no samples".into()),
		}
	};
	Ok(AudioBufferData {
		range,
		sample_rate: samples.sample_rate,
		channel_layout: samples.channel_layout,
		channel_count: samples.channel_count,
		samples: samples.samples,
	})
}

/// Whether a built-in clip audio effect scales output linearly with pre-effect
/// `audio_gain`. Non-linear dynamics effects (`Compressor`, `Limiter`, `Gate`,
/// `Ducking`) and unknown effects return `false`.
fn is_linear_clip_audio_effect(type_id: &str) -> bool {
	matches!(
		type_id,
		quercus_node::block::AUDIO_EFFECT_VOLUME_TYPE_ID
			| quercus_node::block::AUDIO_EFFECT_PAN_TYPE_ID
			| quercus_node::block::AUDIO_EFFECT_EQ_TYPE_ID
	)
}

/// Find the sequence whose track lists contain `clip`, if any.
fn owning_sequence_of(project: &Project, clip: NodeId) -> Option<NodeId> {
	for id in project.graph.node_ids() {
		let Some(seq) = project
			.graph
			.get(id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<SequenceBehavior>())
		else {
			continue;
		};
		for list_id in &seq.track_lists {
			let Some(list) = project
				.graph
				.get(*list_id)
				.and_then(|entry| entry.behavior.as_any())
				.and_then(|behavior| behavior.downcast_ref::<TrackListBehavior>())
			else {
				continue;
			};
			for track_id in &list.tracks {
				let Some(track) = project
					.graph
					.get(*track_id)
					.and_then(|entry| entry.behavior.as_any())
					.and_then(|behavior| behavior.downcast_ref::<TrackBehavior>())
				else {
					continue;
				};
				if track.blocks.contains(&clip) {
					return Some(id);
				}
			}
		}
	}
	None
}

/// Render a single clip's audio over its own timeline span without master-bus
/// effects and without the final `[-1, 1]` delivery clamp.
///
/// Resolves audio parameters from the sequence that owns `clip` (falling back
/// to `fallback_sequence`, then 48 kHz stereo for standalone clips), ignoring
/// track mute/solo. Rejects disabled clips and clips with any enabled
/// non-linear audio effect (such as Compressor, Limiter, Gate, or Ducking).
/// Returns the rendered unclipped buffer and the clip's effective pre-render
/// gain (`0..=4`) so loudness normalization can scale it consistently.
pub(crate) fn render_clip_audio(
	project: sync::Arc<sync::Mutex<Project>>,
	fallback_sequence: Option<NodeId>,
	clip: NodeId,
) -> Result<(AudioBufferData, f64), String> {
	let (params, effective_gain) = {
		let guard = project.lock().unwrap_or_else(|e| e.into_inner());
		let clip_behavior = guard
			.graph
			.get(clip)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<ClipBlockBehavior>())
			.ok_or_else(|| "the node is not a clip".to_string())?;
		if !clip_behavior.core.enabled {
			return Err("clip is disabled".into());
		}
		if clip_behavior
			.core
			.audio_effects
			.iter()
			.any(|effect| effect.enabled && !is_linear_clip_audio_effect(&effect.type_id))
		{
			return Err(
				"clip has enabled non-linear audio effects; normalize the sequence master bus instead"
					.into(),
			);
		}
		let in_time = clip_behavior.core.in_();
		let out_time = clip_behavior.core.out();
		if out_time <= in_time {
			return Err("clip has empty time range".into());
		}
		let footage =
			footage_of(&guard, clip).ok_or_else(|| "clip has no input footage".to_string())?;
		let (filename, stream_index) =
			preview_media(footage).ok_or_else(|| "clip footage has no audio".to_string())?;
		let (sample_rate, channel_layout) = owning_sequence_of(&guard, clip)
			.or(fallback_sequence)
			.map(|seq| sequence_audio_params(&guard, seq))
			.unwrap_or((48_000, 0x3));
		let audio = MontageAudio::from_block_core(&clip_behavior.core);
		let effective_gain = f64::from(audio.gain);
		let range = TimeRange::new(in_time, out_time);
		let params = AudioTicketParams {
			viewer: clip.identity(),
			range,
			sample_rate,
			channel_layout,
			montage: vec![MontageClip {
				filename,
				stream_index,
				in_time,
				out_time,
				media_in: clip_behavior.core.media_in,
				gain: audio.gain,
				pan: audio.pan,
				fade_in: audio.fade_in,
				fade_out: audio.fade_out,
				nested_clock: None,
				fade_span: None,
				gain_keyframes: audio.gain_keyframes,
				effects: Vec::new(),
				routing: footage.routing.clone(),
				audio_effects: audio.effects,
			}],
			bus_effects: Vec::new(),
			unclipped: true,
			..Default::default()
		};
		(params, effective_gain)
	};
	let data = execute_audio_ticket(params)?;
	Ok((data, effective_gain))
}

/// The sequence's audio output `(sample_rate, channel_layout)`, defaulting
/// to the sequence defaults for a stale/non-sequence viewer.
pub(crate) fn sequence_audio_params(project: &Project, sequence: NodeId) -> (i32, u64) {
	let Some(params) = project
		.graph
		.get(sequence)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<SequenceBehavior>())
		.and_then(|sequence| sequence.audio_params.first())
	else {
		return (48_000, 0x3);
	};
	(params.sample_rate.max(1), params.channel_layout.max(1))
}

/// Mix one sequence range through the normal public preview-audio path,
/// using the sequence's own audio parameters. Used by the loudness
/// measurement ABI so it evaluates exactly what playback/export would.
pub(crate) fn render_sequence_audio(
	project: sync::Arc<sync::Mutex<Project>>,
	sequence: NodeId,
	range: TimeRange,
) -> Result<AudioBufferData, String> {
	let (sample_rate, channel_layout) = {
		let guard = project.lock().unwrap_or_else(|e| e.into_inner());
		sequence_audio_params(&guard, sequence)
	};
	render_audio_with_clamp(project, sequence, range, sample_rate, channel_layout, false)
}

/// Mix one sequence range without the final `[-1, 1]` delivery clamp so
/// loudness normalization measures true peak on unclipped post-bus floats.
pub(crate) fn render_sequence_audio_unclipped(
	project: sync::Arc<sync::Mutex<Project>>,
	sequence: NodeId,
	range: TimeRange,
) -> Result<AudioBufferData, String> {
	let (sample_rate, channel_layout) = {
		let guard = project.lock().unwrap_or_else(|e| e.into_inner());
		sequence_audio_params(&guard, sequence)
	};
	render_audio_with_clamp(project, sequence, range, sample_rate, channel_layout, true)
}

#[cfg(test)]
mod tests {
	use super::*;
	use quercus_core::Rational;
	use quercus_node::footage::StreamInfo;

	fn setup_two_track_project() -> (sync::Arc<sync::Mutex<Project>>, NodeId, NodeId, NodeId) {
		let project_ref = Project::new();
		let (sequence, track1, track2) = {
			let mut project = project_ref.lock().unwrap();
			let (sc, sb) = SequenceBehavior::create();
			let sequence = project.graph.add_node(sc, sb);
			let (lc, lb) = TrackListBehavior::create();
			let list = project.graph.add_node(lc, lb);
			let (t1c, t1b) = TrackBehavior::create();
			let track1 = project.graph.add_node(t1c, t1b);
			let (t2c, t2b) = TrackBehavior::create();
			let track2 = project.graph.add_node(t2c, t2b);

			let add_clip = |project: &mut Project, track: NodeId, name: &str| {
				let (fc, fb) = FootageBehavior::create();
				let footage = project.graph.add_node(fc, fb);
				if let Some(f) = project
					.graph
					.get_mut(footage)
					.and_then(|e| e.behavior.as_any_mut())
					.and_then(|a| a.downcast_mut::<FootageBehavior>())
				{
					f.filename = name.to_string();
					f.streams.push(StreamInfo {
						index: 1,
						is_video: false,
						video: None,
						audio: None,
						duration: Rational::new(5, 1),
					});
				}
				let (cc, cb) = quercus_node::block::clip_create();
				let clip = project.graph.add_node(cc, cb);
				if let Some(c) = project
					.graph
					.get_mut(clip)
					.and_then(|e| e.behavior.as_any_mut())
					.and_then(|a| a.downcast_mut::<ClipBlockBehavior>())
				{
					c.core.range = TimeRange::new(Rational::new(0, 1), Rational::new(2, 1));
				}
				let _ = project.graph.connect(
					footage,
					clip,
					quercus_node::block::clip_input::TEXTURE_INPUT,
					-1,
				);
				if let Some(t) = project
					.graph
					.get_mut(track)
					.and_then(|e| e.behavior.as_any_mut())
					.and_then(|a| a.downcast_mut::<TrackBehavior>())
				{
					t.blocks.push(clip);
				}
			};

			for (track, name) in [(track1, "track1.wav"), (track2, "track2.wav")] {
				if let Some(t) = project
					.graph
					.get_mut(track)
					.and_then(|e| e.behavior.as_any_mut())
					.and_then(|a| a.downcast_mut::<TrackBehavior>())
				{
					t.kind = TrackType::Audio;
				}
				add_clip(&mut project, track, name);
			}
			if let Some(l) = project
				.graph
				.get_mut(list)
				.and_then(|e| e.behavior.as_any_mut())
				.and_then(|a| a.downcast_mut::<TrackListBehavior>())
			{
				l.kind = TrackType::Audio;
				l.tracks = vec![track1, track2];
			}
			if let Some(s) = project
				.graph
				.get_mut(sequence)
				.and_then(|e| e.behavior.as_any_mut())
				.and_then(|a| a.downcast_mut::<SequenceBehavior>())
			{
				s.track_lists = vec![list];
			}
			(sequence, track1, track2)
		};
		(project_ref, sequence, track1, track2)
	}

	#[test]
	fn audio_montage_respects_solo_and_mute_precedence() {
		let (project_ref, sequence, track1, track2) = setup_two_track_project();
		let range = TimeRange::new(Rational::new(0, 1), Rational::new(2, 1));
		let names = || -> Vec<String> {
			let p = project_ref.lock().unwrap();
			audio_montage(&p, sequence, range)
				.0
				.into_iter()
				.map(|c| c.filename)
				.collect()
		};
		let set_flags = |id: NodeId, muted: bool, solo: bool| {
			let mut p = project_ref.lock().unwrap();
			let t = p
				.graph
				.get_mut(id)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap();
			t.muted = muted;
			t.solo = solo;
		};

		// No solo: both unmuted tracks play; muting track1 drops only track1.
		assert_eq!(names(), vec!["track1.wav", "track2.wav"]);
		set_flags(track1, true, false);
		assert_eq!(names(), vec!["track2.wav"]);

		// Solo track1 while track2 is unmuted: only track1 plays if unmuted.
		set_flags(track1, false, true);
		assert_eq!(names(), vec!["track1.wav"]);

		// Multiple solos: both unmuted soloed tracks play.
		set_flags(track2, false, true);
		assert_eq!(names(), vec!["track1.wav", "track2.wav"]);

		// Muted overrides solo, while solo mode still silences unsoloed track2.
		set_flags(track2, false, false);
		set_flags(track1, true, true);
		assert!(names().is_empty());
	}

	#[test]
	fn ducking_keeps_previous_track_as_detector_across_seek() {
		let (project, seq, first, second) = setup_two_track_project();
		let mut p = project.lock().unwrap();

		let source = p
			.graph
			.get(first)
			.unwrap()
			.behavior
			.as_any()
			.unwrap()
			.downcast_ref::<TrackBehavior>()
			.unwrap()
			.blocks[0];
		let clip = p
			.graph
			.get_mut(source)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<ClipBlockBehavior>()
			.unwrap();
		clip.core.range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 1));
		let range = TimeRange::new(Rational::new(1, 1), Rational::new(2, 1));
		assert_eq!(audio_montage(&p, seq, range).0.len(), 1);
		p.graph
			.get_mut(second)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<TrackBehavior>()
			.unwrap()
			.audio_effects
			.push(quercus_node::block::ClipAudioEffect::new(
				quercus_node::block::AUDIO_EFFECT_DUCKING_TYPE_ID,
			));
		let (clips, buses) = audio_montage(&p, seq, range);
		assert_eq!(clips.len(), 2);
		assert_eq!(buses[0].clip_start, 1);
	}
	#[test]
	fn audio_montage_collects_track_buses_and_omits_inactive_tracks() {
		use quercus_node::block::{
			AUDIO_EFFECT_PAN_TYPE_ID, AUDIO_EFFECT_VOLUME_TYPE_ID, AUDIO_VOLUME_INPUT,
			ClipAudioEffect,
		};
		use quercus_node::value::NodeValue;

		let (project_ref, sequence, track1, track2) = setup_two_track_project();
		let range = TimeRange::new(Rational::new(0, 1), Rational::new(2, 1));

		let mut vol = ClipAudioEffect::new(AUDIO_EFFECT_VOLUME_TYPE_ID);
		vol.set_param(AUDIO_VOLUME_INPUT, NodeValue::Float(0.5));
		let mut disabled_pan = ClipAudioEffect::new(AUDIO_EFFECT_PAN_TYPE_ID);
		disabled_pan.enabled = false;

		{
			let mut p = project_ref.lock().unwrap();
			let t1 = p
				.graph
				.get_mut(track1)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap();
			t1.audio_effects = vec![vol.clone()];

			let t2 = p
				.graph
				.get_mut(track2)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap();
			t2.audio_effects = vec![disabled_pan];
		}

		// Both tracks audible: track1 produces a bus covering clip 0..1;
		// track2 has only a disabled effect so it is omitted from track_buses.
		{
			let p = project_ref.lock().unwrap();
			let (clips, buses) = audio_montage(&p, sequence, range);
			assert_eq!(clips.len(), 2);
			assert_eq!(buses.len(), 1);
			assert_eq!(buses[0].clip_start, 0);
			assert_eq!(buses[0].clip_end, 1);
			assert_eq!(buses[0].effects.len(), 1);
			assert_eq!(buses[0].effects[0].type_id, AUDIO_EFFECT_VOLUME_TYPE_ID);
			assert_eq!(
				buses[0].effects[0].param(AUDIO_VOLUME_INPUT),
				Some(&NodeValue::Float(0.5))
			);
		}

		// Muting track1 drops both its clip and its track bus.
		{
			let mut p = project_ref.lock().unwrap();
			p.graph
				.get_mut(track1)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap()
				.muted = true;
			let (clips, buses) = audio_montage(&p, sequence, range);
			assert_eq!(clips.len(), 1);
			assert_eq!(clips[0].filename, "track2.wav");
			assert!(buses.is_empty());
		}

		// Unmute track1, solo track2: track1 is excluded by solo, track2 has
		// disabled-only effect, so track_buses is empty.
		{
			let mut p = project_ref.lock().unwrap();
			p.graph
				.get_mut(track1)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap()
				.muted = false;
			p.graph
				.get_mut(track2)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap()
				.solo = true;
			let (clips, buses) = audio_montage(&p, sequence, range);
			assert_eq!(clips.len(), 1);
			assert_eq!(clips[0].filename, "track2.wav");
			assert!(buses.is_empty());
		}

		// Querying a range with no overlapping clips produces no track buses.
		{
			let mut p = project_ref.lock().unwrap();
			p.graph
				.get_mut(track2)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap()
				.solo = false;
			let empty_range = TimeRange::new(Rational::new(10, 1), Rational::new(12, 1));
			let (clips, buses) = audio_montage(&p, sequence, empty_range);
			assert!(clips.is_empty());
			assert!(buses.is_empty());
		}
	}

	#[test]
	fn audio_montage_resolves_explicit_sidechain_and_silences_muted_or_self() {
		use quercus_node::block::{AUDIO_EFFECT_DUCKING_TYPE_ID, ClipAudioEffect};
		use quercus_render::ticket::AudioSidechainSource;

		let (project_ref, sequence, track1, track2) = setup_two_track_project();
		let range = TimeRange::new(Rational::new(0, 1), Rational::new(2, 1));

		// Attach Ducking on Track 1 (bus 0) with explicit sidechain -> Track 2 (bus 1).
		let mut duck = ClipAudioEffect::new(AUDIO_EFFECT_DUCKING_TYPE_ID);
		duck.sidechain_track = Some(track2);
		{
			let mut p = project_ref.lock().unwrap();
			p.graph
				.get_mut(track1)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap()
				.audio_effects = vec![duck];
		}

		// Both tracks audible -> dense track_buses (len 2), Track 1 ducking -> Track(1).
		{
			let p = project_ref.lock().unwrap();
			let (clips, buses) = audio_montage(&p, sequence, range);
			assert_eq!(clips.len(), 2);
			assert_eq!(buses.len(), 2);
			assert_eq!(
				buses[0].effects[0].sidechain,
				Some(AudioSidechainSource::Track(1))
			);
			assert!(buses[1].effects.is_empty());
		}

		// Mute Track 2 -> Track 1 ducking must resolve to Silent (never legacy None!).
		{
			let mut p = project_ref.lock().unwrap();
			p.graph
				.get_mut(track2)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap()
				.muted = true;
			let (clips, buses) = audio_montage(&p, sequence, range);
			assert_eq!(clips.len(), 1);
			assert_eq!(buses.len(), 1);
			assert_eq!(
				buses[0].effects[0].sidechain,
				Some(AudioSidechainSource::Silent)
			);
		}

		// Unmute Track 2, solo Track 1 -> Track 2 excluded by solo -> Silent!
		{
			let mut p = project_ref.lock().unwrap();
			p.graph
				.get_mut(track2)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap()
				.muted = false;
			p.graph
				.get_mut(track1)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap()
				.solo = true;
			let (clips, buses) = audio_montage(&p, sequence, range);
			assert_eq!(clips.len(), 1);
			assert_eq!(buses.len(), 1);
			assert_eq!(
				buses[0].effects[0].sidechain,
				Some(AudioSidechainSource::Silent)
			);
		}

		// Self-reference (Track 1 -> Track 1) resolves to Silent even when Track 1 is audible.
		{
			let mut p = project_ref.lock().unwrap();
			let t1 = p
				.graph
				.get_mut(track1)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.unwrap();
			t1.solo = false;
			t1.audio_effects[0].sidechain_track = Some(track1);
			let (_, buses) = audio_montage(&p, sequence, range);
			assert_eq!(buses.len(), 2);
			assert_eq!(
				buses[0].effects[0].sidechain,
				Some(AudioSidechainSource::Silent)
			);
		}
	}
}
