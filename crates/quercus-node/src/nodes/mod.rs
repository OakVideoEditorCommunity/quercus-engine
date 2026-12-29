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

//! Built-in node types. One file per C++ node class, named after it
//! (e.g. `transformdistortnode.rs`, `viewer` stays in
//! [`crate::sequence`]). Each registers with the factory via
//! [`register_all`].

use crate::factory;
pub mod audio_dsp;
mod basiclight;
pub mod blur;
mod checkerboard;
mod chromakey;
mod clamp;
mod colorbars;
mod colorcorrect;
mod colordifferencekey;
mod colormatrix;
pub mod compositesource;
mod composition;
mod compressor;
mod cornerpindistortnode;
mod cropdistortnode;
mod despill;
mod dilate;
mod dirblur;
mod displaytransform;
mod dissolve;
mod dropshadowfilter;
mod ducking;
mod edgedetect;
mod eq;
mod erode;
mod flipdistortnode;
mod gamma;
mod gate;
mod generatorwithmerge;
mod grade;
pub mod graphendpoints;
pub mod group;
mod invert;
mod keymix;
mod limiter;
mod mask;
mod math;
mod mathbase;
mod matrix;
mod merge;
mod mirror;
mod mosaicfilternode;
pub mod multicamnode;
mod noise;
mod ociobase;
mod ociogradingtransformlinear;
mod ociogradingtransformlog;
mod ociolut;
pub mod opacity;
mod pan;
pub mod plugin;
mod polygon;
mod position;
mod premult;
mod ramp;
mod rippledistortnode;
mod saturation;
mod shapenode;
mod shapenodebase;
mod sharpen;
mod solid;
mod stroke;
mod swirldistortnode;
pub mod textbackend;
mod textv1;
mod textv2;
mod textv3;
pub use textv3::TextGeneratorV3;
mod threewaycolor;
mod tiledistortnode;
mod timeformat;
mod timeinput;
mod timeoffsetnode;
mod timeremap;
mod transformdistortnode;
pub mod transitionfx;
pub mod transitions;
mod trigonometry;
mod unpremult;
mod valuenode;
mod volume;
mod wavedistortnode;
mod whitebalance;

use crate::node::{NodeBehavior, NodeCore};

/// A no-op behavior for vacant arena slots (graph internal; never
/// observable through the public API — a vacant slot is only reachable
/// by a stale id, which `Graph::get` rejects).
pub struct EmptyBehavior;

impl NodeBehavior for EmptyBehavior {
	fn name(&self) -> &str {
		""
	}

	fn type_id(&self) -> &str {
		""
	}

	fn duplicate(&self, _core: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
		Some(Box::new(EmptyBehavior))
	}
}

/// Register every built-in node type with the global factory.
/// Registration order matches the C++ menu order
/// (`// CPP-PARITY: factory.cpp`).
pub fn register_all() {
	let mut meta = Vec::new();

	polygon::register(&mut meta);
	matrix::register(&mut meta);
	transformdistortnode::register(&mut meta);
	volume::register(&mut meta);
	pan::register(&mut meta);
	math::register(&mut meta);
	timeinput::register(&mut meta);
	trigonometry::register(&mut meta);
	blur::register(&mut meta);
	solid::register(&mut meta);
	merge::register(&mut meta);
	stroke::register(&mut meta);
	textv1::register(&mut meta);
	textv2::register(&mut meta);
	textv3::register(&mut meta);
	mosaicfilternode::register(&mut meta);
	cropdistortnode::register(&mut meta);
	valuenode::register(&mut meta);
	timeremap::register(&mut meta);
	shapenode::register(&mut meta);
	colordifferencekey::register(&mut meta);
	despill::register(&mut meta);
	group::register(&mut meta);
	opacity::register(&mut meta);
	flipdistortnode::register(&mut meta);
	noise::register(&mut meta);
	timeoffsetnode::register(&mut meta);
	transitions::register(&mut meta);
	transitionfx::register(&mut meta);
	cornerpindistortnode::register(&mut meta);
	displaytransform::register(&mut meta);
	ociogradingtransformlinear::register(&mut meta);
	ociogradingtransformlog::register(&mut meta);
	whitebalance::register(&mut meta);
	ociolut::register(&mut meta);
	threewaycolor::register(&mut meta);
	chromakey::register(&mut meta);
	mask::register(&mut meta);
	dropshadowfilter::register(&mut meta);
	timeformat::register(&mut meta);
	wavedistortnode::register(&mut meta);
	tiledistortnode::register(&mut meta);
	swirldistortnode::register(&mut meta);
	rippledistortnode::register(&mut meta);
	colormatrix::register(&mut meta);
	dilate::register(&mut meta);
	edgedetect::register(&mut meta);
	erode::register(&mut meta);
	// The OpenFX-Misc cleanroom GPU ports (see
	// docs/zh/plans/ofx-misc-gpu-cleanroom.md), registered after the C++
	// menu order ends and before multicam.
	colorcorrect::register(&mut meta);
	gamma::register(&mut meta);
	saturation::register(&mut meta);
	invert::register(&mut meta);
	clamp::register(&mut meta);
	grade::register(&mut meta);
	dirblur::register(&mut meta);
	sharpen::register(&mut meta);
	dissolve::register(&mut meta);
	keymix::register(&mut meta);
	premult::register(&mut meta);
	unpremult::register(&mut meta);
	position::register(&mut meta);
	mirror::register(&mut meta);
	checkerboard::register(&mut meta);
	colorbars::register(&mut meta);
	ramp::register(&mut meta);
	multicamnode::register(&mut meta);

	// Built-in Quercus audio effect nodes beyond Olive's Volume/Pan,
	// registered after the C++ menu order and before the hidden virtual
	// graph endpoints.
	eq::register(&mut meta);
	compressor::register(&mut meta);
	limiter::register(&mut meta);
	gate::register(&mut meta);
	ducking::register(&mut meta);
	basiclight::register(&mut meta);
	composition::register(&mut meta);

	// Quercus-only virtual graph endpoints (see
	// [`graphendpoints`](crate::nodes::graphendpoints)). No C++ menu
	// entry exists; they are appended after the C++ order ends and are
	// hidden from every create menu (`DONT_SHOW_IN_CREATE_MENU`), so the
	// only observable effect on the factory table is two extra entries.
	graphendpoints::register(&mut meta);

	// OpenFX plugins have no static type ids (C++
	// `factory.cpp::register_plugin_nodes`); the registration call is a
	// no-op placeholder for the quercusplugin bridge's runtime discovery.
	plugin::register(&mut meta);

	factory::install_entries(meta);
}
