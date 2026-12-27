//! Sequence/footage montage construction shared by inline and worker renders.

use crate::effect;
use quercus_codec::proxymanager;
use quercus_core::Rational;
use quercus_node::block::{AdjustmentBlockBehavior, ClipBlockBehavior, clip_input};
use quercus_node::footage::FootageBehavior;
use quercus_node::id::NodeId;
use quercus_node::input;
use quercus_node::node;
use quercus_node::nodes::multicamnode::{active_sequence_clip, multicam_source};
use quercus_node::project::Project;
use quercus_node::sequence::SequenceBehavior;
use quercus_node::track::{TrackBehavior, TrackListBehavior, TrackType};
use quercus_node::value::ValueType;
use quercus_render::ticket::{AdjustmentSpan, MontageAudio, MontageClip, MontageEffect};

use crate::editor_commands as ops;

/// Returns preview video media after proxy and source-stream selection.
pub(crate) fn preview_media(footage: &FootageBehavior) -> Option<(String, i32)> {
	footage
		.video_media(true)
		.or_else(|| (!footage.filename.is_empty()).then(|| (footage.filename.clone(), 0)))
}

/// Collect the effect descriptors applied to `clip` at `time`.
///
/// `project` supplies the graph, `clip` is the clip node, and `time` is the
/// timeline position used to evaluate each effect input's standard/keyframed
/// value. Returns one [`MontageEffect`] per effect in the clip's chain that has
/// an effect input; texture/samples/matrix, hidden inputs and `enabled_in` are
/// excluded from `params`, while `enabled` records the effect's own flag.
fn clip_effects(
	project: &Project,
	sequence: &SequenceBehavior,
	clip: NodeId,
	time: Rational,
) -> Vec<MontageEffect> {
	effect::full_chain(&project.graph, clip)
		.into_iter()
		.filter(|&effect| effect::effect_input_of(&project.graph, effect).is_some())
		.filter_map(|effect| {
			let entry = project.graph.get(effect)?;
			let params = entry
				.core
				.inputs
				.iter()
				.filter(|input| {
					!matches!(
						input.value_type,
						ValueType::Texture | ValueType::Samples | ValueType::Matrix
					) && (input.flags & input::flags::HIDDEN == 0
						|| input.value_type == ValueType::Binary)
						&& input.id != node::ENABLED_INPUT
				})
				.map(|input| {
					(
						input.id.clone(),
						entry.core.value_at_time(&input.id, -1, time),
					)
				})
				.collect();
			Some(MontageEffect {
				metadata: quercus_render::eval::ClipMetadata::for_montage(
					&project.graph,
					effect,
					clip,
					sequence,
				),
				project: quercus_render::eval::ProjectMetadata::for_block(
					&project.graph,
					clip,
					sequence,
					true,
				),
				type_id: entry.behavior.type_id().to_string(),
				enabled: effect::is_enabled(&project.graph, effect),
				effect_input_id: effect::effect_input_of(&project.graph, effect),
				params,
			})
		})
		.collect()
}

/// Find the enabled adjustment block covering `time` on one track.
///
/// `project` supplies the graph, `blocks` is the track's block list in order,
/// `time` is the timeline position, and `below` is the track index stored in the
/// returned span. Returns the first [`AdjustmentSpan`] whose block is enabled
/// and whose `[in, out)` range covers `time` (with its effects evaluated at
/// `time`), or `None` when no adjustment block covers it.
fn covering_adjustment(
	project: &Project,
	sequence: &SequenceBehavior,
	blocks: &[NodeId],
	time: Rational,
	below: usize,
) -> Option<AdjustmentSpan> {
	for &block in blocks {
		let Some(adjustment) = project
			.graph
			.get(block)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<AdjustmentBlockBehavior>())
		else {
			continue;
		};
		if adjustment.core.enabled && time >= adjustment.core.in_() && time < adjustment.core.out()
		{
			return Some(AdjustmentSpan {
				in_time: adjustment.core.in_(),
				out_time: adjustment.core.out(),
				track_index: below,
				effects: clip_effects(project, sequence, block, time),
			});
		}
	}
	None
}

/// Resolve the active angle at `time`, offsetting its media relative to
/// the host clip's timeline in point. Missing media leaves a transparent gap.
fn multicam_media(
	project: &Project,
	multicam: NodeId,
	host: &quercus_node::block::BlockCore,
	time: Rational,
) -> Option<(String, i32, Rational)> {
	let local = host.media_time(time);
	let block = active_sequence_clip(&project.graph, multicam, local)?;
	let clip = ops::clip_behavior(&project.graph, block)?;
	let footage_id = ops::find_input_footage(&project.graph, block)?;
	let footage = ops::footage_behavior(&project.graph, footage_id)?;
	let (filename, stream_index) = preview_media(footage)?;
	// The montage sampler adds the elapsed host time to media_in.
	let media_in = clip.core.media_time(local) - (time - host.in_());
	Some((filename, stream_index, media_in))
}

/// Build the bottom-to-top video montage and adjustment spans for `time`.
///
/// `project` supplies the graph, `sequence` is the sequence node, and `time` is
/// the timeline position. Returns `(clips, adjustments)`: one [`MontageClip`]
/// per visible video clip across the sequence's video tracks (ordered
/// bottom-to-top) and one [`AdjustmentSpan`] per enabled adjustment block
/// covering `time` (its `track_index` records the number of clips below it).
/// Both vectors are empty when `sequence` is stale or not a sequence node.
pub(crate) fn video_montage_with_adjustments(
	project: &Project,
	sequence: NodeId,
	time: Rational,
) -> (Vec<MontageClip>, Vec<AdjustmentSpan>) {
	let mut clips = Vec::new();
	let mut adjustments = Vec::new();
	let Some(sequence) = project
		.graph
		.get(sequence)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<SequenceBehavior>())
	else {
		return (clips, adjustments);
	};
	for list_id in &sequence.track_lists {
		let Some(list) = project
			.graph
			.get(*list_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<TrackListBehavior>())
		else {
			continue;
		};
		if list.kind != TrackType::Video {
			continue;
		}
		for track_id in &list.tracks {
			let Some(track) = project
				.graph
				.get(*track_id)
				.and_then(|entry| entry.behavior.as_any())
				.and_then(|behavior| behavior.downcast_ref::<TrackBehavior>())
			else {
				continue;
			};
			if track.muted {
				continue;
			}
			if let Some(span) =
				covering_adjustment(project, sequence, &track.blocks, time, clips.len())
			{
				adjustments.push(span);
				continue;
			}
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
				if !clip.core.enabled || time < in_time || time >= out_time {
					continue;
				}
				let (filename, stream_index, media_in) =
					match multicam_source(&project.graph, *block_id) {
						Some(multicam) => {
							let Some(media) = multicam_media(project, multicam, &clip.core, time)
							else {
								continue;
							};
							media
						}
						None => {
							let Some(footage_id) =
								ops::find_input_footage(&project.graph, *block_id)
							else {
								continue;
							};
							let Some(footage) = ops::footage_behavior(&project.graph, footage_id)
							else {
								continue;
							};
							let Some((filename, stream_index)) = preview_media(footage) else {
								continue;
							};
							(filename, stream_index, clip.core.media_in)
						}
					};
				let audio = MontageAudio::from_block_core(&clip.core);
				clips.push(MontageClip {
					filename,
					stream_index,
					in_time,
					out_time,
					media_in,
					gain: audio.gain,
					pan: audio.pan,
					fade_in: audio.fade_in,
					fade_out: audio.fade_out,
					nested_clock: None,
					fade_span: None,
					gain_keyframes: audio.gain_keyframes,
					effects: clip_effects(project, sequence, *block_id, time),
					routing: None,
					audio_effects: audio.effects,
				});
			}
		}
	}
	(clips, adjustments)
}

fn needs_effect_graph(project: &Project, block: NodeId) -> bool {
	use quercus_node::nodes::plugin::PluginNode;
	use quercus_ofx_plugin::node_factory;

	// A flattened montage always resizes footage to its output dimensions.
	if ops::clip_behavior(&project.graph, block).is_some_and(|c| c.core.still_extent.is_some()) {
		return true;
	}
	effect::full_chain(&project.graph, block)
		.into_iter()
		.any(|id| {
			let Some(entry) = project.graph.get(id) else {
				return false;
			};
			if !effect::is_enabled(&project.graph, id) {
				return false;
			}
			// A multi-input source terminates the linear chain. Following a
			// footage ancestor would silently discard the other branches.
			if entry.core.inputs.iter().any(|input| {
				input.value_type == ValueType::Texture
					&& (entry.core.effect_input.is_empty()
						|| (input.id != entry.core.effect_input
							&& project.graph.is_input_connected(id, &input.id, -1)))
			}) {
				return true;
			}
			let Some(plugin) = entry
				.behavior
				.as_any()
				.and_then(|a| a.downcast_ref::<PluginNode>())
			else {
				// The montage compositor implements only opacity natively.
				// Other built-ins require their graph shader, not OFX lookup.
				return !entry.core.effect_input.is_empty()
					&& entry.behavior.type_id() != "org.olivevideoeditor.Olive.opacity";
			};
			// Worker-only instances may have no descriptor in this process.
			node_factory::instance_from_id(plugin.instance_handle().0)
				.is_none_or(|instance| instance.value.uses_temporal_access())
				|| project.graph.get(id).is_some_and(|entry| {
					entry
						.core
						.keyframes
						.iter()
						.any(|(_, _, track)| !track.keys().is_empty())
						|| entry.core.inputs.iter().any(|input| {
							if input
								.properties
								.iter()
								.any(|(key, _)| key == "ofx_native_raster")
							{
								return true;
							}
							input.properties.iter().any(|(key, _)| key == "ofx_mask")
								&& project.graph.is_input_connected(id, &input.id, -1)
						})
				})
		})
}

/// A montage snapshots effect parameters only at the requested time.
pub(super) fn temporal_angle(project: &Project, track: NodeId, time: Rational) -> bool {
	let Some(t) = project
		.graph
		.get(track)
		.and_then(|e| e.behavior.as_any())
		.and_then(|a| a.downcast_ref::<TrackBehavior>())
	else {
		return false;
	};
	!t.muted
		&& t.blocks.iter().any(|block| {
			project
				.graph
				.get(*block)
				.and_then(|e| e.behavior.as_any())
				.and_then(|a| a.downcast_ref::<ClipBlockBehavior>())
				.is_some_and(|clip| {
					clip.core.enabled
						&& time >= clip.core.in_()
						&& time < clip.core.out()
						&& needs_effect_graph(project, *block)
				})
		})
}

/// Whether this sequence needs node-graph rendering at `time`: an active
/// clip has a texture source but no footage ancestor (text generators,
/// nested sequences, and other generated content). Such a clip is omitted
/// by the media montage and must not fall through to an empty frame.
/// Temporal adjustments sample across cuts. Temporal clips must also evaluate
/// upstream animated effects at each sample time, not reuse a montage snapshot.
pub(crate) fn requires_graph_mode(project: &Project, sequence: NodeId, time: Rational) -> bool {
	let Some(sequence) = project
		.graph
		.get(sequence)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<SequenceBehavior>())
	else {
		return false;
	};
	for list_id in &sequence.track_lists {
		let Some(list) = project
			.graph
			.get(*list_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<TrackListBehavior>())
		else {
			continue;
		};
		if list.kind == TrackType::Subtitle && !list.tracks.is_empty() {
			return true;
		}
		if list.kind != TrackType::Video {
			continue;
		}
		for track_id in &list.tracks {
			let Some(track) = project
				.graph
				.get(*track_id)
				.and_then(|entry| entry.behavior.as_any())
				.and_then(|behavior| behavior.downcast_ref::<TrackBehavior>())
			else {
				continue;
			};
			if track.muted {
				continue;
			}
			for block_id in &track.blocks {
				// A montage samples just one clip per track. A transition needs both
				// neighbors (or transparent black at an open edge).
				if project
					.graph
					.get(*block_id)
					.and_then(|entry| entry.behavior.as_any())
					.and_then(|a| a.downcast_ref::<quercus_node::block::TransitionBlockBehavior>())
					.is_some_and(|t| t.core.enabled && time >= t.core.in_() && time < t.core.out())
				{
					return true;
				}
				if let Some(adjustment) = project
					.graph
					.get(*block_id)
					.and_then(|entry| entry.behavior.as_any())
					.and_then(|a| a.downcast_ref::<AdjustmentBlockBehavior>())
				{
					if adjustment.core.enabled
						&& time >= adjustment.core.in_()
						&& time < adjustment.core.out()
						&& needs_effect_graph(project, *block_id)
					{
						return true;
					}
					continue;
				}
				let Some(clip) = project
					.graph
					.get(*block_id)
					.and_then(|entry| entry.behavior.as_any())
					.and_then(|behavior| behavior.downcast_ref::<ClipBlockBehavior>())
				else {
					continue;
				};
				if !clip.core.enabled || time < clip.core.in_() || time >= clip.core.out() {
					continue;
				}
				if needs_effect_graph(project, *block_id) {
					return true;
				}
				// A montage flattens a camera to its footage path and carries
				// only the host effects. Preserve the active angle's own stack
				// (including opacity) by evaluating the graph in source time.
				if let Some(camera) = multicam_source(&project.graph, *block_id)
					&& let Some(angle) =
						active_sequence_clip(&project.graph, camera, clip.core.media_time(time))
					&& (!effect::chain(&project.graph, angle).is_empty()
						|| needs_effect_graph(project, angle))
				{
					return true;
				}
				let has_texture_source = project
					.graph
					.connected_output(*block_id, clip_input::TEXTURE_INPUT, -1)
					.is_some();
				if has_texture_source
					&& multicam_source(&project.graph, *block_id).is_none()
					&& ops::find_input_footage(&project.graph, *block_id).is_none()
				{
					return true;
				}
			}
		}
	}
	false
}

/// Build a montage containing only video track `track` of `sequence`.
///
/// `project` supplies the graph; `sequence` and `track` are node ids; `time` is
/// the timeline position. Returns an empty vector when the sequence is stale,
/// `track` is not a video track belonging to the sequence, the track is muted,
/// or no clip covers `time`. Used for multicam angle previews.
pub(crate) fn single_track_video_montage(
	project: &Project,
	sequence: NodeId,
	track: NodeId,
	time: Rational,
) -> Vec<MontageClip> {
	let mut clips = Vec::new();
	let Some(sequence) = project
		.graph
		.get(sequence)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<SequenceBehavior>())
	else {
		return clips;
	};
	let belongs_to_sequence = sequence.track_lists.iter().any(|list_id| {
		project
			.graph
			.get(*list_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<TrackListBehavior>())
			.is_some_and(|list| list.kind == TrackType::Video && list.tracks.contains(&track))
	});
	if !belongs_to_sequence {
		return clips;
	}
	let Some(track) = project
		.graph
		.get(track)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<TrackBehavior>())
	else {
		return clips;
	};
	if track.muted {
		return clips;
	}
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
		if time < in_time || time >= out_time {
			continue;
		}
		let Some(footage_id) = ops::find_input_footage(&project.graph, *block_id) else {
			continue;
		};
		let Some(footage) = ops::footage_behavior(&project.graph, footage_id) else {
			continue;
		};
		let Some((filename, stream_index)) = preview_media(footage) else {
			continue;
		};
		let audio = MontageAudio::from_block_core(&clip.core);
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
			effects: clip_effects(project, sequence, *block_id, time),
			routing: None,
			audio_effects: audio.effects,
		});
	}
	clips
}

/// Native pixel resolution of a footage's proxy media.
///
/// `footage` supplies the custom proxy parameters (falling back to the global
/// proxy config) and the source video stream. Returns `(width, height)` from the
/// proxy params when positive, otherwise the source dimensions divided by
/// `divider` (rounded down, minimum 2); `None` when there is no video stream.
fn proxy_resolution(footage: &FootageBehavior) -> Option<(i32, i32)> {
	let params = footage
		.custom_proxy_params
		.clone()
		.unwrap_or_else(|| proxymanager::ProxyManager::proxy_params_from_config());
	if params.width > 0 && params.height > 0 {
		return Some((params.width, params.height));
	}
	let source = footage
		.streams
		.iter()
		.find(|stream| stream.is_video)?
		.video
		.as_ref()?;
	let divider = params.divider.max(1) as u32;
	Some((
		(source.width as u32 / divider).max(2) as i32,
		(source.height as u32 / divider).max(2) as i32,
	))
}

/// Clamp a render size to the native resolution of active proxies.
///
/// `project`, `sequence` and `time` select the visible clips; `width`/`height`
/// are the requested render dimensions. For every visible clip currently using
/// its proxy, the result is scaled down by the smallest proxy/requested ratio
/// (preserving aspect ratio), rounded and floored at 2 px; if no proxy is active
/// (or the scale is >= 1) the input size is returned unchanged. Only video
/// tracks are considered.
pub(crate) fn clamp_render_size(
	project: &Project,
	sequence: NodeId,
	time: Rational,
	width: i32,
	height: i32,
) -> (i32, i32) {
	let Some(sequence) = project
		.graph
		.get(sequence)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<SequenceBehavior>())
	else {
		return (width, height);
	};
	let mut limits = Vec::new();
	for list_id in &sequence.track_lists {
		let Some(list) = project
			.graph
			.get(*list_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<TrackListBehavior>())
		else {
			continue;
		};
		if list.kind != TrackType::Video {
			continue;
		}
		for track_id in &list.tracks {
			let Some(track) = project
				.graph
				.get(*track_id)
				.and_then(|entry| entry.behavior.as_any())
				.and_then(|behavior| behavior.downcast_ref::<TrackBehavior>())
			else {
				continue;
			};
			for block_id in &track.blocks {
				let Some(clip) = project
					.graph
					.get(*block_id)
					.and_then(|entry| entry.behavior.as_any())
					.and_then(|behavior| behavior.downcast_ref::<ClipBlockBehavior>())
				else {
					continue;
				};
				if time < clip.core.in_() || time >= clip.core.out() {
					continue;
				}
				let Some(footage_id) = ops::find_input_footage(&project.graph, *block_id) else {
					continue;
				};
				let Some(footage) = ops::footage_behavior(&project.graph, footage_id) else {
					continue;
				};
				if preview_media(footage).map(|media| media.0) != Some(footage.proxy.clone()) {
					continue;
				}
				if let Some(limit) = proxy_resolution(footage) {
					limits.push(limit);
				}
			}
		}
	}
	let mut scale = 1.0f64;
	for (limit_width, limit_height) in limits {
		if limit_width > 0 && limit_height > 0 {
			scale = scale
				.min(limit_width as f64 / width as f64)
				.min(limit_height as f64 / height as f64);
		}
	}
	if scale >= 1.0 {
		(width, height)
	} else {
		(
			((width as f64 * scale).round() as i32).max(2),
			((height as f64 * scale).round() as i32).max(2),
		)
	}
}
