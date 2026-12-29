//! Reuse scene-linear output of time-invariant layers across playback frames.
//! Never bake the underlying composite into the cache: cuts and animation below
//! the layer must remain live.
use super::*;
use quercus_node::{graph::Graph, id::NodeId, traverser::Traverser};
use std::collections::VecDeque;

#[derive(PartialEq)]
struct Key {
	epoch: u64,
	clip: NodeId,
	size: (i32, i32),
	canvas: Option<(i32, i32)>,
	project: ProjectMetadata,
	preview: bool,
	legacy: bool,
}

struct Layer {
	key: Key,
	image: Texture,
	bytes: usize,
}

const BUDGET: usize = 384 * 1024 * 1024;
static CACHE: Mutex<VecDeque<Layer>> = Mutex::new(VecDeque::new());

pub(crate) fn clear() {
	let old = std::mem::take(&mut *CACHE.lock().unwrap_or_else(|e| e.into_inner()));
	drop(old);
}

// Only known spatial operators with one input. Unknown nodes, forks, animated
// text designs, nested sequences, OFX and time-varying controls stay live.
fn invariant(graph: &Graph, mut node: NodeId) -> bool {
	for _ in 0..32 {
		let Some(entry) = graph.get(node) else {
			return false;
		};
		if entry
			.core
			.keyframes
			.iter()
			.any(|(_, _, keys)| keys.keys().len() > 1)
		{
			return false;
		}
		let inputs = graph.input_connections(node);
		match entry
			.behavior
			.type_id()
			.strip_prefix("org.olivevideoeditor.Olive.")
		{
			Some("clipblock" | "transform" | "chromakey" | "stroke" | "dropshadow" | "opacity") => {
				let [(upstream, port, -1)] = inputs.as_slice() else {
					return false;
				};
				if port != "tex_in" {
					return false;
				}
				node = *upstream;
			}
			Some("text3") => {
				return inputs.is_empty()
					&& matches!(
						entry
							.core
							.value_at_time("caption_motion_in", -1, Rational::new(0, 1)),
						NodeValue::None | NodeValue::Combo(0) | NodeValue::Int(0)
					)
					&& !matches!(
						entry.core.value_at_time("caption_design_v1", -1, Rational::new(0, 1)),
						NodeValue::Text(ref design) if !design.is_empty()
					);
			}
			Some("footage") => {
				let Some(f) = entry
					.behavior
					.as_any()
					.and_then(|v| v.downcast_ref::<quercus_node::footage::FootageBehavior>())
				else {
					return false;
				};
				let [stream] = f.streams.as_slice() else {
					return false;
				};
				let Some(video) = &stream.video else {
					return false;
				};
				let extension = std::path::Path::new(&f.filename)
					.extension()
					.and_then(|v| v.to_str())
					.unwrap_or_default()
					.to_ascii_lowercase();
				return inputs.is_empty()
					&& !f.proxy_enabled
					&& matches!(
						extension.as_str(),
						"jpeg" | "jpg" | "png" | "bmp" | "tiff" | "tif"
					)
					&& (stream.duration == Rational::new(0, 1)
						|| stream.duration * video.frame_rate == Rational::new(1, 1));
			}
			_ => return false,
		}
	}
	false
}

pub(super) fn render(
	graph: &Graph,
	traverser: &mut Traverser,
	hooks: &mut RenderEvalHooks,
	clip: NodeId,
	time: Rational,
) -> Result<Option<Texture>> {
	if PREVIEW_HDR.get() == Some(true) || !invariant(graph, clip) {
		return evaluate_block_frame(graph, traverser, hooks, clip, time);
	}
	let size = hooks.frame_size.unwrap_or_default();
	let key = Key {
		epoch: graph.render_epoch(),
		clip,
		size,
		canvas: hooks.sequence_size,
		project: ProjectMetadata {
			effect_duration: block_effect_duration(graph, clip, hooks.project.effect_duration),
			..hooks.project
		},
		preview: PREVIEW_HDR.get().is_some(),
		legacy: quercus_core::color::pipeline_working_space()
			== quercus_core::colormath::WorkingColorSpace::SrgbLegacy,
	};
	let Some(ctx) = quercus_core::backend::GpuContext::shared() else {
		return evaluate_block_frame(graph, traverser, hooks, clip, time);
	};
	{
		let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
		if let Some(i) = cache.iter().position(|v| {
			v.key == key && matches!(&v.image, Texture::Gpu { token, ctx: owner,.. } if std::ptr::addr_eq(Arc::as_ptr(owner), Arc::as_ptr(&ctx)) && ctx.has_texture(*token))
		}) {
			let layer = cache.remove(i).unwrap();
			let texture = layer.image.clone().with_timestamp(time);
			cache.push_back(layer);
			return Ok(Some(texture));
		}
	}
	let Some(mut image) = evaluate_block_frame(graph, traverser, hooks, clip, time)? else {
		return Ok(None);
	};
	let bytes = (size.0 as usize)
		.saturating_mul(size.1 as usize)
		.saturating_mul(16);
	if bytes > BUDGET || image.size() != size || PREVIEW_HDR.get() == Some(true) {
		return Ok(Some(image));
	}
	if let Texture::Cpu(frame) = &image {
		if frame.params.interlacing != 0 {
			return Ok(Some(image));
		}
		if let Ok(token) = ctx.create_texture(size.0, size.1) {
			if ctx.upload(token, frame).is_ok() {
				image = Texture::gpu(ctx.clone(), token, size.0, size.1, PixelFormat::F32)
					.with_timestamp(time);
			} else {
				ctx.destroy_texture(token);
			}
		}
	}
	if matches!(
		&image,
		Texture::Gpu {
			format: PixelFormat::F32,
			..
		}
	) {
		let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
		while cache.len() >= 24 || cache.iter().map(|v| v.bytes).sum::<usize>() + bytes > BUDGET {
			cache.pop_front();
		}
		cache.push_back(Layer {
			key,
			bytes,
			image: image.clone(),
		});
	}
	Ok(Some(image))
}

#[cfg(test)]
mod tests {
	use super::*;
	use quercus_node::keyframe::{Interpolation, Keyframe};

	#[test]
	fn cache_identity_changes_on_edits_and_animation_bypasses_reuse() {
		let mut graph = Graph::new();
		let (core, behavior) = quercus_node::factory::Factory::global()
			.create_any("org.olivevideoeditor.Olive.text3")
			.unwrap();
		let title = graph.add_node(core, behavior);
		let (core, behavior) = quercus_node::block::clip_create();
		let clip = graph.add_node(core, behavior);
		assert!(!invariant(&graph, clip));
		let before = graph.render_epoch();
		graph.connect(title, clip, "tex_in", -1).unwrap();
		assert_ne!(before, graph.render_epoch());
		assert!(invariant(&graph, clip));
		graph.get_mut(title).unwrap().core.set_standard_value(
			"caption_motion_in",
			-1,
			NodeValue::Combo(1),
		);
		assert!(!invariant(&graph, clip));
		graph.get_mut(title).unwrap().core.set_standard_value(
			"caption_motion_in",
			-1,
			NodeValue::Combo(0),
		);
		assert!(invariant(&graph, clip));
		let attached = graph.render_epoch();
		for n in 0..2 {
			graph
				.get_mut(title)
				.unwrap()
				.core
				.keyframe_track_mut("font_size_in", -1)
				.set_key(Keyframe {
					time: Rational::new(n, 1),
					value: NodeValue::Float(30. + n as f64),
					interpolation: Interpolation::Linear,
					bezier_in: (0., 0.),
					bezier_out: (0., 0.),
				});
			assert_eq!(invariant(&graph, clip), n == 0);
		}
		assert_ne!(attached, graph.render_epoch());
		let modified = graph.render_epoch();
		graph.disconnect(title, clip, "tex_in", -1);
		assert_ne!(modified, graph.render_epoch());
		assert_ne!(graph.render_epoch(), Graph::new().render_epoch());
	}
}
