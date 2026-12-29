// Quercus Video Editor - Non-Linear Video Editor
// Copyright (C) 2026 Quercus Team
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

//! End-to-end text-generator clip rendering through a real video track.

use std::sync::{Arc, Mutex};

use quercus_core::texture::Texture;
use quercus_core::{PixelFormat, Rational, TimeRange};
use quercus_node::block::ClipBlockBehavior;
use quercus_node::id::NodeId;
use quercus_node::project::Project;
use quercus_node::sequence::SequenceBehavior;
use quercus_node::track::{TrackBehavior, TrackListBehavior};
use quercus_node::value::NodeValue;

fn text_clip_project() -> (Arc<Mutex<Project>>, NodeId) {
	let project = Project::new();
	let mut p = project.lock().unwrap();

	let (core, behavior) = SequenceBehavior::create();
	let sequence = p.graph.add_node(core, behavior);
	let (core, behavior) = TrackListBehavior::create();
	let track_list = p.graph.add_node(core, behavior);
	let (core, behavior) = TrackBehavior::create();
	let track = p.graph.add_node(core, behavior);

	let (core, behavior) = quercus_node::factory::Factory::global()
		.create_any("org.olivevideoeditor.Olive.text3")
		.expect("text3 node type is registered");
	let text = p.graph.add_node(core, behavior);
	{
		let core = &mut p.graph.get_mut(text).unwrap().core;
		core.set_standard_value("plain_text_in", -1, NodeValue::Text("aaa哈".to_string()));
		core.set_standard_value(
			"font_family_in",
			-1,
			NodeValue::Text("FreeMono".to_string()),
		);
		core.set_standard_value("font_size_in", -1, NodeValue::Float(72.0));
		core.set_standard_value("size_in", -1, NodeValue::Vec2([400.0, 300.0]));
	}

	let (core, behavior) = quercus_node::block::clip_create();
	let clip = p.graph.add_node(core, behavior);
	p.graph
		.connect(
			text,
			clip,
			quercus_node::block::clip_input::TEXTURE_INPUT,
			-1,
		)
		.expect("connect the text generator to its timeline clip");
	p.graph
		.get_mut(clip)
		.unwrap()
		.behavior
		.as_any_mut()
		.unwrap()
		.downcast_mut::<ClipBlockBehavior>()
		.expect("clip block")
		.core
		.range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 1));

	p.graph
		.get_mut(track)
		.unwrap()
		.behavior
		.as_any_mut()
		.unwrap()
		.downcast_mut::<TrackBehavior>()
		.expect("video track")
		.append_block(clip);
	p.graph
		.get_mut(track_list)
		.unwrap()
		.behavior
		.as_any_mut()
		.unwrap()
		.downcast_mut::<TrackListBehavior>()
		.expect("video track list")
		.tracks
		.push(track);
	p.graph
		.get_mut(sequence)
		.unwrap()
		.behavior
		.as_any_mut()
		.unwrap()
		.downcast_mut::<SequenceBehavior>()
		.expect("sequence")
		.track_lists
		.push(track_list);

	drop(p);
	(project, sequence)
}

fn render(project: &Arc<Mutex<Project>>, sequence: NodeId, time: Rational) -> Texture {
	quercus_render::eval::render_graph_frame(project, sequence, time, (640, 360), PixelFormat::F32)
		.expect("render the sequence containing the text clip")
}

fn ink_pixels(texture: &Texture) -> usize {
	let frame = texture.to_frame().expect("read back the rendered text");
	let stride = frame.linesize_bytes();
	(0..frame.height as usize)
		.flat_map(|y| {
			let row = &frame.data[y * stride..y * stride + frame.width as usize * 16];
			row.chunks_exact(16)
		})
		.filter(|pixel| {
			let alpha = f32::from_le_bytes(pixel[12..16].try_into().unwrap());
			let red = f32::from_le_bytes(pixel[0..4].try_into().unwrap());
			alpha > 0.05 && red > 0.05
		})
		.count()
}

#[test]
fn timeline_text_clip_rasters_visible_glyph_pixels() {
	if quercus_core::backend::shared_gpu_or_skip("timeline text clip integration").is_none() {
		return;
	}
	quercus_render::textengine::install();
	let (project, sequence) = text_clip_project();

	// Exercise the same XML snapshot round-trip used by process render workers,
	// not only the live graph: text and its clip connection must survive it.
	let xml = {
		let project = project.lock().unwrap();
		quercus_node::serializer::save(&project).expect("serialize the text-clip project")
	};
	let (snapshot, id_map) =
		quercus_node::serializer::load_with_id_map(&xml).expect("load the worker-style snapshot");
	let snapshot_sequence = id_map[&sequence.identity()];
	assert!(xml.contains("aaa哈"), "XML lost the original Unicode text");
	{
		let project = snapshot.lock().unwrap();
		for id in project.graph.node_ids() {
			let node = project.graph.get(id).unwrap();
			if node.behavior.type_id() == "org.olivevideoeditor.Olive.text3" {
				assert_eq!(
					node.core.standard_value("plain_text_in", -1),
					NodeValue::Text("aaa哈".to_string())
				);
			}
		}
	}

	let inside = ink_pixels(&render(&snapshot, snapshot_sequence, Rational::new(1, 2)));
	assert!(
		inside > 20,
		"the text clip must produce visible glyph pixels, got only {inside}"
	);

	let outside = ink_pixels(&render(&snapshot, snapshot_sequence, Rational::new(3, 2)));
	assert_eq!(outside, 0, "the text clip must be absent outside its range");
}

#[test]
fn title_motion_survives_project_reload_and_changes_rendered_pixels() {
	if quercus_core::backend::shared_gpu_or_skip("title motion integration").is_none() {
		return;
	}
	quercus_render::textengine::install();
	let (project, sequence) = text_clip_project();
	// Measure total red energy, its horizontal centroid and blue energy.
	// Unlike an image hash these checks are independent of font fallback.
	let stats = |image: Texture| {
		let frame = image.to_frame().unwrap();
		let mut red = 0.;
		let mut weighted_x = 0.;
		let mut blue = 0.;
		for row in frame
			.data
			.chunks_exact(frame.linesize_bytes())
			.take(frame.height as usize)
		{
			for (x, pixel) in row.chunks_exact(16).take(frame.width as usize).enumerate() {
				let r = f32::from_le_bytes(pixel[0..4].try_into().unwrap()) as f64;
				red += r;
				weighted_x += x as f64 * r;
				blue += f32::from_le_bytes(pixel[8..12].try_into().unwrap()) as f64;
			}
		}
		(red, weighted_x / red.max(1.), blue)
	};
	let full = stats(render(&project, sequence, Rational::new(1, 4)));
	assert!(full.0 > 20.);
	for mode in 1..=4 {
		let xml = {
			let mut p = project.lock().unwrap();
			let node = p
				.graph
				.node_ids()
				.into_iter()
				.find(|id| {
					p.graph.get(*id).unwrap().behavior.type_id()
						== "org.olivevideoeditor.Olive.text3"
				})
				.unwrap();
			let core = &mut p.graph.get_mut(node).unwrap().core;
			core.set_standard_value("caption_motion_in", -1, NodeValue::Combo(mode));
			core.set_standard_value("caption_duration_in", -1, NodeValue::Float(0.75));
			quercus_node::serializer::save(&p).unwrap()
		};
		let (snapshot, ids) = quercus_node::serializer::load_with_id_map(&xml).unwrap();
		let id = ids[&sequence.identity()];
		let partial = stats(render(&snapshot, id, Rational::new(1, 4)));
		match mode {
			1 => assert!(
				(partial.0 / full.0 - 1. / 3.).abs() < 0.02,
				"fade {partial:?}"
			),
			2 => assert!(partial.1 > full.1 + 10., "slide {partial:?}"),
			3 => assert!(partial.0 > 0. && partial.0 < full.0, "reveal {partial:?}"),
			_ => assert!(partial.2 < full.2, "highlight {partial:?}"),
		}
		let held = stats(render(&snapshot, id, Rational::new(7, 8)));
		assert!(
			(held.0 - full.0).abs() < 0.01
				&& (held.1 - full.1).abs() < 0.01
				&& (held.2 - full.2).abs() < 0.01,
			"held mode {mode}: held={held:?}, full={full:?}, partial={partial:?}"
		);
	}
}
