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

//! Timeline transitions on the graph render path: an enabled transition
//! block covering the request time replaces the plain clip read with a
//! blend of the two clips it joins, driven by the block's style combo and
//! its position across the block's own span. Outside the span the render
//! is byte-identical to the same project without the transition.

use quercus_codec::testmedia;
use quercus_core::backend;
use quercus_core::color;
use quercus_core::colormath;
use quercus_node::value;
use quercus_render::eval;
use std::env;
use std::fs;
use std::path;
use std::process;
use std::sync::{Arc, Mutex};

use quercus_core::texture::Texture;
use quercus_core::{PixelFormat, Rational, TimeRange};
use quercus_node::block::{ClipBlockBehavior, TransitionBlockBehavior};
use quercus_node::footage::FootageBehavior;
use quercus_node::id::NodeId;
use quercus_node::node::NodeCore;
use quercus_node::project::Project;
use quercus_node::sequence::SequenceBehavior;
use quercus_node::track::{TrackBehavior, TrackListBehavior};

mod common;

/// Unique temp path per test (the process id disambiguates parallel test
/// binaries; the tag separates tests inside one binary).
fn clip_path(tag: &str) -> path::PathBuf {
	env::temp_dir().join(format!("quercusrender_trans_{tag}_{}.mp4", process::id()))
}

/// The transition mechanics are color-space independent, so pin the
/// working space to the legacy sRGB pass-through like the adjustment
/// layer tests do and compare decoded pixel values directly.
fn pin_legacy_working_space() {
	color::set_pipeline_color_settings(
		colormath::WorkingColorSpace::SrgbLegacy,
		colormath::OutputColorSpec::default(),
	);
}

/// V1 (a single track carrying `clips`, in order) plus an optional
/// transition block. `transition` is `(seam, in_offset, out_offset)`: the
/// block is created with `[seam - in_offset, seam + out_offset]` and
/// inserted on the track between the first two clips, its two inputs
/// wired to them (`out_block_in` from the first clip, `in_block_in` from
/// the second). Returns the transition block's id so a test can flip its
/// style combo.
fn build_project(
	clips: &[(&str, Rational, Rational)],
	transition: Option<(Rational, Rational, Rational)>,
) -> (Arc<Mutex<Project>>, NodeId, Option<NodeId>) {
	pin_legacy_working_space();
	let project = Project::new();
	let mut transition_id = None;
	let seq;
	{
		let mut p = project.lock().unwrap();
		let (score, sbehavior) = SequenceBehavior::create();
		seq = p.graph.add_node(score, sbehavior);

		let (tcore, tbehavior) = TrackListBehavior::create();
		let tl = p.graph.add_node(tcore, tbehavior);

		let (tcore, tbehavior) = TrackBehavior::create();
		let v1 = p.graph.add_node(tcore, tbehavior);

		let mut clip_ids: Vec<NodeId> = Vec::new();
		for &(path, in_, out) in clips {
			let mut footage = FootageBehavior::new(path);
			footage.probe().expect("probe the generated clip");
			let footage = p.graph.add_node(NodeCore::new(), Box::new(footage));

			let (ccore, cbehavior) = quercus_node::block::clip_create();
			let clip = p.graph.add_node(ccore, cbehavior);
			p.graph
				.connect(
					footage,
					clip,
					quercus_node::block::clip_input::TEXTURE_INPUT,
					-1,
				)
				.expect("connect footage to clip");

			p.graph
				.get_mut(clip)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<ClipBlockBehavior>()
				.expect("clip block")
				.core
				.range = TimeRange::new(in_, out);

			clip_ids.push(clip);
		}

		if let Some((seam, in_offset, out_offset)) = transition {
			let (tcore, tbehavior) = quercus_node::block::transition_create();
			let block = p.graph.add_node(tcore, tbehavior);
			p.graph
				.get_mut(block)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TransitionBlockBehavior>()
				.expect("transition block")
				.core
				.range = TimeRange::new(seam - in_offset, seam + out_offset);
			{
				let behavior = p
					.graph
					.get_mut(block)
					.unwrap()
					.behavior
					.as_any_mut()
					.unwrap()
					.downcast_mut::<TransitionBlockBehavior>()
					.expect("transition block");
				behavior.in_offset = in_offset;
				behavior.out_offset = out_offset;
			}
			p.graph
				.connect(
					clip_ids[0],
					block,
					quercus_node::block::transition_input::OUT_BLOCK,
					-1,
				)
				.expect("connect the outgoing clip to the transition");
			p.graph
				.connect(
					clip_ids[1],
					block,
					quercus_node::block::transition_input::IN_BLOCK,
					-1,
				)
				.expect("connect the incoming clip to the transition");
			transition_id = Some(block);

			// Track order: the outgoing clip, the transition, the incoming
			// clip — the order `transition_commands` builds.
			let track = p
				.graph
				.get_mut(v1)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.expect("video track");
			track.append_block(clip_ids[0]);
			track.append_block(block);
			track.append_block(clip_ids[1]);
		} else {
			let track = p
				.graph
				.get_mut(v1)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<TrackBehavior>()
				.expect("video track");
			for &clip in &clip_ids {
				track.append_block(clip);
			}
		}

		p.graph
			.get_mut(tl)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<TrackListBehavior>()
			.expect("video track list")
			.tracks
			.push(v1);

		p.graph
			.get_mut(seq)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<SequenceBehavior>()
			.expect("sequence")
			.track_lists
			.push(tl);
	}
	(project, seq, transition_id)
}

/// Flip the transition block's style combo (index into
/// `quercus_node::nodes::transitions::TYPE_NAMES`).
fn set_style(project: &Arc<Mutex<Project>>, block: NodeId, style: i64) {
	project
		.lock()
		.unwrap()
		.graph
		.get_mut(block)
		.unwrap()
		.core
		.set_standard_value(
			quercus_node::block::transition_input::TYPE_INPUT,
			-1,
			value::NodeValue::Combo(style),
		);
}

/// The raw CPU frame bytes of a rendered texture.
/// The raw frame bytes of a rendered texture (GPU textures are read back
/// for the assertion; the playback path itself never downloads).
fn frame_data(texture: &Texture) -> Vec<u8> {
	texture.to_frame().expect("graph frame readback").data
}

/// Render one 64x64 F32 frame of `seq` at `time` and return its bytes.
fn render_frame(project: &Arc<Mutex<Project>>, seq: NodeId, time: Rational) -> Vec<u8> {
	let texture = eval::render_graph_frame(project, seq, time, (64, 64), PixelFormat::F32)
		.expect("graph render");
	frame_data(&texture)
}

/// The F32 RGBA channel of a 64x64 frame at `(x, y)`.
fn channel(data: &[u8], x: usize, y: usize, c: usize) -> f32 {
	let off = (y * 64 + x) * 16 + c * 4;
	f32::from_le_bytes(data[off..off + 4].try_into().unwrap())
}

/// The mean of channel `c` over `xs` x `ys` (8..56 both ways: away from
/// the encoder's frame borders).
fn channel_mean(data: &[u8], c: usize, xs: &[usize], ys: &[usize]) -> f32 {
	let mut sum = 0.0;
	let mut n = 0;
	for &y in ys {
		for &x in xs {
			sum += channel(data, x, y, c);
			n += 1;
		}
	}
	sum / n as f32
}

/// Two solid clips abut at t=1/2; a transition spanning [1/4, 3/4] mixes
/// them across the cut. At the seam (progress 0.5) a cross dissolve must
/// show the average of the two sides, while outside the span the render
/// is byte-identical to the same project without the transition.
///
/// Skipped (with a note) when no GPU adapter exists.
#[test]
fn cross_dissolve_blends_the_two_sides_of_a_cut() {
	if backend::shared_gpu_or_skip("cross_dissolve_blends_the_two_sides_of_a_cut").is_none() {
		return;
	}
	let red = clip_path("dissolve_red");
	let blue = clip_path("dissolve_blue");
	testmedia::write_test_clip_solid(&red, 64, 64, 10, 10, [0.9, 0.1, 0.1, 1.0])
		.expect("red clip generation");
	testmedia::write_test_clip_solid(&blue, 64, 64, 10, 10, [0.1, 0.1, 0.9, 1.0])
		.expect("blue clip generation");
	let red_path = red.to_string_lossy().to_string();
	let blue_path = blue.to_string_lossy().to_string();
	let clips: Vec<(&str, Rational, Rational)> = vec![
		(&red_path, Rational::new(0, 1), Rational::new(1, 2)),
		(&blue_path, Rational::new(1, 2), Rational::new(1, 1)),
	];
	let plain = build_project(&clips, None);
	let dissolved = build_project(
		&clips,
		Some((
			Rational::new(1, 2),
			Rational::new(1, 4),
			Rational::new(1, 4),
		)),
	);
	let transition = dissolved.2.expect("the transition block");

	// The two sides, rendered by the same project without the transition.
	let plain_red = render_frame(&plain.0, plain.1, Rational::new(1, 4));
	let plain_blue = render_frame(&plain.0, plain.1, Rational::new(5, 8));
	assert!(
		channel_mean(
			&plain_red,
			0,
			&(8..56).collect::<Vec<_>>(),
			&(8..56).collect::<Vec<_>>()
		) > 0.5,
		"the outgoing reference must be the red clip"
	);
	assert!(
		channel_mean(
			&plain_blue,
			0,
			&(8..56).collect::<Vec<_>>(),
			&(8..56).collect::<Vec<_>>()
		) < 0.5,
		"the incoming reference must be the blue clip"
	);

	// At the exact seam the block is halfway through its span, so a cross
	// dissolve shows the average of the two sides. Sample away from the
	// frame borders (MPEG-2 chroma bleed lives at the edges).
	let seam = render_frame(&dissolved.0, dissolved.1, Rational::new(1, 2));
	let xs: Vec<usize> = (8..56).collect();
	let ys: Vec<usize> = (8..56).collect();
	for c in 0..3 {
		let expected =
			0.5 * (channel_mean(&plain_red, c, &xs, &ys) + channel_mean(&plain_blue, c, &xs, &ys));
		let got = channel_mean(&seam, c, &xs, &ys);
		assert!(
			(got - expected).abs() < 0.02,
			"channel {c} at the seam must be the average of the two sides: expected {expected}, got {got}"
		);
	}

	// Outside the block's span the render is byte-identical to the plain
	// project: the transition is inert there.
	for time in [Rational::new(1, 8), Rational::new(7, 8)] {
		assert_eq!(
			render_frame(&dissolved.0, dissolved.1, time),
			render_frame(&plain.0, plain.1, time),
			"t={time:?} is outside the transition's span and must render unchanged"
		);
	}

	// The blend is the block's own output: the plain clip read is replaced,
	// not added under it. Drop the block's style back to a fade and the
	// seam goes through black (the fade's midpoint), proving the style
	// rides on this block.
	set_style(&dissolved.0, transition, 1);
	let fade = render_frame(&dissolved.0, dissolved.1, Rational::new(1, 2));
	assert!(
		channel_mean(&fade, 0, &xs, &ys) < 0.1 && channel_mean(&fade, 2, &xs, &ys) < 0.1,
		"a fade at progress 0.5 is fully in the fade color (black), got r={} b={}",
		channel_mean(&fade, 0, &xs, &ys),
		channel_mean(&fade, 2, &xs, &ys)
	);

	let _ = fs::remove_file(&red);
	let _ = fs::remove_file(&blue);
}

/// The block's style combo selects the shader: a wipe at progress 0.5
/// puts the incoming clip on the left of the sweeping boundary and the
/// outgoing one on the right (the outgoing image leads the sweep).
#[test]
fn wipe_style_splits_the_frame_at_the_boundary() {
	if backend::shared_gpu_or_skip("wipe_style_splits_the_frame_at_the_boundary").is_none() {
		return;
	}
	let red = clip_path("wipe_red");
	let blue = clip_path("wipe_blue");
	testmedia::write_test_clip_solid(&red, 64, 64, 10, 10, [0.9, 0.1, 0.1, 1.0])
		.expect("red clip generation");
	testmedia::write_test_clip_solid(&blue, 64, 64, 10, 10, [0.1, 0.1, 0.9, 1.0])
		.expect("blue clip generation");
	let red_path = red.to_string_lossy().to_string();
	let blue_path = blue.to_string_lossy().to_string();
	let clips: Vec<(&str, Rational, Rational)> = vec![
		(&red_path, Rational::new(0, 1), Rational::new(1, 2)),
		(&blue_path, Rational::new(1, 2), Rational::new(1, 1)),
	];
	let project = build_project(
		&clips,
		Some((
			Rational::new(1, 2),
			Rational::new(1, 4),
			Rational::new(1, 4),
		)),
	);
	set_style(&project.0, project.2.expect("the transition block"), 2);
	let wipe = render_frame(&project.0, project.1, Rational::new(1, 2));

	// Left of the boundary (x=32 at progress 0.5) trails the sweep and
	// shows the incoming (blue) clip; right of it the outgoing (red) one.
	// Keep 4 px clear of the boundary's soft edge (`soft = 0.02` of the
	// width). Green is 0.1 in both clips, so only the red and blue
	// channels tell the two sides apart.
	let left = (8..28).collect::<Vec<_>>();
	let right = (36..56).collect::<Vec<_>>();
	let ys: Vec<usize> = (8..56).collect();
	let (l_red, r_red) = (
		channel_mean(&wipe, 0, &left, &ys),
		channel_mean(&wipe, 0, &right, &ys),
	);
	let (l_blue, r_blue) = (
		channel_mean(&wipe, 2, &left, &ys),
		channel_mean(&wipe, 2, &right, &ys),
	);
	assert!(
		l_red < 0.5 && l_blue > 0.5,
		"left of the boundary must be the incoming clip (blue): r={l_red} b={l_blue}"
	);
	assert!(
		r_red > 0.5 && r_blue < 0.5,
		"right of the boundary must be the outgoing clip (red): r={r_red} b={r_blue}"
	);

	let _ = fs::remove_file(&red);
	let _ = fs::remove_file(&blue);
}

/// Single-sided transitions (PR-style edge transitions): a head
/// transition wired only `in_block_in` fades the clip in from black, a
/// tail transition wired only `out_block_in` fades it out to black — the
/// same shader with the open side generated transparent.
#[test]
fn single_sided_transitions_fade_from_and_to_black() {
	if backend::shared_gpu_or_skip("single_sided_transitions_fade_from_and_to_black").is_none() {
		return;
	}
	let has_ocio = color::set_up_default_config().is_ok();
	let red = clip_path("edge_red");
	testmedia::write_test_clip_solid(&red, 64, 64, 10, 10, [0.9, 0.1, 0.1, 1.0])
		.expect("red clip generation");
	let red_path = red.to_string_lossy().to_string();
	let blue = clip_path("edge_blue");
	testmedia::write_test_clip_solid(&blue, 64, 64, 20, 10, [0.1, 0.1, 0.9, 1.0])
		.expect("blue clip generation");
	let blue_path = blue.to_string_lossy().to_string();
	let xs: Vec<usize> = (8..56).collect();
	let ys: Vec<usize> = (8..56).collect();

	let green = clip_path("edge_green");
	testmedia::write_test_clip_solid(&green, 64, 64, 10, 10, [0.0, 1.0, 0.0, 1.0])
		.expect("green clip generation");
	let green_path = green.to_string_lossy().to_string();
	let build = |start_edge: bool, background: bool, key_green: bool| {
		pin_legacy_working_space();
		let project = Project::new();
		let seq;
		let block;
		{
			let mut p = project.lock().unwrap();
			let (score, sbehavior) = SequenceBehavior::create();
			seq = p.graph.add_node(score, sbehavior);
			let (tcore, tbehavior) = TrackListBehavior::create();
			let tl = p.graph.add_node(tcore, tbehavior);
			let (tcore, tbehavior) = TrackBehavior::create();
			let v1 = p.graph.add_node(tcore, tbehavior);

			// Full-length blue clip on a lower track, when requested.
			let bg_track = background.then(|| {
				let mut footage = FootageBehavior::new(&blue_path);
				footage.probe().expect("probe the background clip");
				let footage = p.graph.add_node(NodeCore::new(), Box::new(footage));
				let (ccore, cbehavior) = quercus_node::block::clip_create();
				let clip = p.graph.add_node(ccore, cbehavior);
				p.graph
					.connect(
						footage,
						clip,
						quercus_node::block::clip_input::TEXTURE_INPUT,
						-1,
					)
					.expect("connect footage to background clip");
				p.graph
					.get_mut(clip)
					.unwrap()
					.behavior
					.as_any_mut()
					.unwrap()
					.downcast_mut::<ClipBlockBehavior>()
					.expect("clip block")
					.core
					.range = TimeRange::new(Rational::new(0, 1), Rational::new(2, 1));
				let (tcore, tbehavior) = TrackBehavior::create();
				let bg = p.graph.add_node(tcore, tbehavior);
				p.graph
					.get_mut(bg)
					.unwrap()
					.behavior
					.as_any_mut()
					.unwrap()
					.downcast_mut::<TrackBehavior>()
					.expect("video track")
					.append_block(clip);
				bg
			});

			let mut footage = FootageBehavior::new(if key_green { &green_path } else { &red_path });
			footage.probe().expect("probe the generated clip");
			let footage = p.graph.add_node(NodeCore::new(), Box::new(footage));
			let footage = if key_green {
				let (core, behavior) = quercus_node::factory::Factory::global()
					.create_any("org.olivevideoeditor.Olive.chromakey")
					.unwrap();
				let effect = p.graph.add_node(core, behavior);
				// Keep the compressed green plate within the fully transparent region.
				for (input, limit) in [("lower_tolerance_in", 12.0), ("upper_tolerance_in", 20.0)] {
					p.graph.get_mut(effect).unwrap().core.set_standard_value(
						input,
						-1,
						value::NodeValue::Float(limit),
					);
				}
				p.graph.connect(footage, effect, "tex_in", -1).unwrap();
				p.graph.get_mut(effect).unwrap().core.set_standard_value(
					"color_key",
					-1,
					value::NodeValue::Color([0.0, 1.0, 0.0, 1.0]),
				);
				effect
			} else {
				footage
			};
			let (ccore, cbehavior) = quercus_node::block::clip_create();
			let clip = p.graph.add_node(ccore, cbehavior);
			p.graph
				.connect(
					footage,
					clip,
					quercus_node::block::clip_input::TEXTURE_INPUT,
					-1,
				)
				.expect("connect footage to clip");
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

			let (tcore, tbehavior) = quercus_node::block::transition_create();
			block = p.graph.add_node(tcore, tbehavior);
			{
				let t = p
					.graph
					.get_mut(block)
					.unwrap()
					.behavior
					.as_any_mut()
					.unwrap()
					.downcast_mut::<TransitionBlockBehavior>()
					.expect("transition block");
				if start_edge {
					t.core.range = TimeRange::new(Rational::new(0, 1), Rational::new(1, 2));
					t.in_offset = Rational::new(0, 1);
					t.out_offset = Rational::new(1, 2);
				} else {
					t.core.range = TimeRange::new(Rational::new(1, 2), Rational::new(1, 1));
					t.in_offset = Rational::new(1, 2);
					t.out_offset = Rational::new(0, 1);
				}
			}
			p.graph
				.connect(
					clip,
					block,
					if start_edge {
						quercus_node::block::transition_input::IN_BLOCK
					} else {
						quercus_node::block::transition_input::OUT_BLOCK
					},
					-1,
				)
				.expect("wire the clip to the transition");
			{
				let track = p
					.graph
					.get_mut(v1)
					.unwrap()
					.behavior
					.as_any_mut()
					.unwrap()
					.downcast_mut::<TrackBehavior>()
					.expect("video track");
				if start_edge {
					track.append_block(block);
					track.append_block(clip);
				} else {
					track.append_block(clip);
					track.append_block(block);
				}
			}
			{
				let tracks = &mut p
					.graph
					.get_mut(tl)
					.unwrap()
					.behavior
					.as_any_mut()
					.unwrap()
					.downcast_mut::<TrackListBehavior>()
					.expect("video track list")
					.tracks;
				// The background track is listed first (bottom); v1 renders
				// over it.
				if let Some(bg) = bg_track {
					tracks.push(bg);
				}
				tracks.push(v1);
			}
			p.graph
				.get_mut(seq)
				.unwrap()
				.behavior
				.as_any_mut()
				.unwrap()
				.downcast_mut::<SequenceBehavior>()
				.expect("sequence")
				.track_lists
				.push(tl);
		}
		(project, seq, block)
	};

	// Head (fade-in): progress 0 = black, 0.5 = the half blend, 1 = the
	// clip (and the plain clip beyond the span).
	let (project, seq, _) = build(true, false, false);
	let full = render_frame(&project, seq, Rational::new(3, 4));
	assert!(
		channel_mean(&full, 0, &xs, &ys) > 0.5,
		"past the span the plain clip shows"
	);
	let start = render_frame(&project, seq, Rational::new(0, 1));
	assert!(
		channel_mean(&start, 0, &xs, &ys) < 0.02,
		"the fade-in starts at black, got {}",
		channel_mean(&start, 0, &xs, &ys)
	);
	let mid = render_frame(&project, seq, Rational::new(1, 4));
	// The pipeline's composite convention (the same one the opacity
	// stack carries): the half blend carries half alpha, and the
	// alpha-over composite applies that alpha once more, so the
	// midpoint reads a quarter of the clip's channels.
	let expected = 0.25 * channel_mean(&full, 0, &xs, &ys);
	let got = channel_mean(&mid, 0, &xs, &ys);
	assert!(
		(got - expected).abs() < 0.02,
		"fade-in midpoint must be the half blend composited: expected {expected}, got {got}"
	);

	// Tail (fade-out): progress 0 = the clip, 0.5 = the half blend, 1 =
	// black.
	let (project, seq, _) = build(false, false, false);
	let full = render_frame(&project, seq, Rational::new(1, 4));
	assert!(
		channel_mean(&full, 0, &xs, &ys) > 0.5,
		"before the span the plain clip shows"
	);
	let mid = render_frame(&project, seq, Rational::new(3, 4));
	// Same composite convention as the fade-in: half blend, alpha
	// applied again, a quarter of the clip at the midpoint.
	let expected = 0.25 * channel_mean(&full, 0, &xs, &ys);
	let got = channel_mean(&mid, 0, &xs, &ys);
	assert!(
		(got - expected).abs() < 0.02,
		"fade-out midpoint must be the half blend composited: expected {expected}, got {got}"
	);
	let end = render_frame(&project, seq, Rational::new(1, 1));
	assert!(
		channel_mean(&end, 0, &xs, &ys) < 0.02,
		"the fade-out ends at black, got {}",
		channel_mean(&end, 0, &xs, &ys)
	);

	// Style 1 (Fade) single-sided head/tail over a full blue background
	// track: the fade is transparent at its open end (the blue track stays
	// visible), straight-alpha at the midpoint (half of each side shows),
	// and continuous at both edges.
	let blue_only = build_project(
		&[(&blue_path, Rational::new(0, 1), Rational::new(2, 1))],
		None,
	);
	let blue_ref = render_frame(&blue_only.0, blue_only.1, Rational::new(1, 4));
	let check = |data: &[u8], foreground: f32, tick: i64| {
		for c in 0..3 {
			let expected = foreground * channel_mean(&full, c, &xs, &ys)
				+ (1.0 - foreground) * channel_mean(&blue_ref, c, &xs, &ys);
			let got = channel_mean(data, c, &xs, &ys);
			assert!(
				(got - expected).abs() < 0.03,
				"edge fade t={tick}/100 channel {c}: expected {expected}, got {got}"
			);
		}
	};

	for head in [true, false] {
		let (project, seq, block) = build(head, true, false);
		set_style(&project, block, 1);
		for tick in [0, 1, 25, 49, 50, 51, 75, 99, 100] {
			if head && tick == 100 {
				continue;
			}
			let frame = render_frame(&project, seq, Rational::new(tick, 100));
			let position = if head { tick } else { 100 - tick };
			check(&frame, (position as f32 / 50.0).min(1.0), tick);
		}
	}

	// Fully keyed pixels must leave the underlying plate untouched throughout.
	if has_ocio {
		let (project, seq, block) = build(false, true, true);
		set_style(&project, block, 1);
		for tick in [25, 51, 62, 75, 99] {
			let keyed = render_frame(&project, seq, Rational::new(tick, 100));
			check(&keyed, 0.0, tick);
		}
	} else {
		eprintln!("skipping keyed fade check: no OCIO config");
	}

	let _ = fs::remove_file(&red);
	let _ = fs::remove_file(&blue);
	let _ = fs::remove_file(&green);
}
