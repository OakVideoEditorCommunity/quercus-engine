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

//! Stage 6a end-to-end: OFX plugin → node factory → node graph → rendered
//! frame.
//!
//! Chain: `scan_path` (minimal test plugin, cbits/quercus_test_plugin.c) →
//! `node_factory::register_plugin_nodes` (dynamic registration) →
//! `Factory::create_any` (the input table of parameter translation) → Graph
//! connected to a constant texture source → `Traverser::evaluate` +
//! `RenderEvalHooks` (resolves PluginJobPayload and renders a frame through
//! render_driver) → pixel assertions.
//!
//! All tests skip when the test plugin is not built (the common convention).
//! The host singleton is serialized through `common::with_host`.

use quercus_node::handle;
use quercus_node::input;
use quercus_node::nodes;
use quercus_ofx_plugin::node_factory;
use quercus_ofx_plugin::param;
use quercus_ofx_plugin::render_driver;
use quercus_render::eval;
mod common;

use quercus_core::texture::Texture;
use quercus_core::{PixelFormat, Rational};
use quercus_node::factory::Factory;
use quercus_node::graph::Graph;
use quercus_node::node::{NodeBehavior, NodeCore};
use quercus_node::project::Project;
use quercus_node::traverser::{EvalRequest, Traverser};
use quercus_node::value::{NodeValue, ValueType};
use quercus_ofx_plugin::host::Host;

const PLUGIN_ID: &str = "org.quercus.test-plugin";
const IDENTITY_ID: &str = "org.quercus.test-plugin.identity";

/// Constant texture source node: pushes one F32 frame filled with a solid
/// color (test-only behavior).
struct ConstSource {
	rgba: [f32; 4],
	size: (i32, i32),
}

impl NodeBehavior for ConstSource {
	fn name(&self) -> &str {
		"ConstSource"
	}

	fn type_id(&self) -> &str {
		"test.const-source"
	}

	fn duplicate(&self, _core: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
		Some(Box::new(ConstSource {
			rgba: self.rgba,
			size: self.size,
		}))
	}

	fn value(
		&self,
		_core: &NodeCore,
		_inputs: &quercus_node::value::NodeValueRow,
		time: Rational,
		table: &mut quercus_node::value::NodeValueTable,
	) {
		let mut frame = eval::generate_frame(time, self.size, PixelFormat::F32).unwrap();
		for pixel in frame.data.as_chunks_mut::<16>().0 {
			for (i, v) in self.rgba.iter().enumerate() {
				pixel[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
			}
		}
		table.push(
			ValueType::Texture,
			NodeValue::Texture(handle::make_owned(Texture::wrap_frame(frame))),
			None,
		);
	}
}

/// Scans and registers (idempotent; returns false = skip when the host is
/// unavailable).
fn scan_and_register() -> bool {
	let Some(dir) = common::test_plugin_scan_dir() else {
		common::skip("minimal test plugin not built");
		return false;
	};
	if Host::global().cache.scan_path(&dir).is_err() {
		common::skip("test plugin scan failed");
		return false;
	}
	node_factory::register_plugin_nodes();
	true
}

/// Takes the render texture out of the output table (the real texture box
/// after resolve).
fn rendered_texture(table: &quercus_node::value::NodeValueTable) -> Texture {
	let NodeValue::Texture(handle) = table
		.get(ValueType::Texture)
		.expect("root output should have a texture")
	else {
		panic!("texture slot is not a Texture value");
	};
	unsafe { handle::get_checked::<Texture>(handle) }
		.cloned()
		.expect("texture box must be the render product (PluginJobPayload already resolved)")
}

fn first_pixel(texture: &Texture) -> [f32; 4] {
	let Texture::Cpu(frame) = texture else {
		panic!("expected a CPU frame");
	};
	let mut out = [0f32; 4];
	for i in 0..4 {
		out[i] = f32::from_le_bytes(frame.data[i * 4..i * 4 + 4].try_into().unwrap());
	}
	out
}

/// Registration + parameter translation: dynamic entries, input
/// type/default/display name/hidden flag/combo options/effect_input (mirrors
/// the plugin.cpp constructor).
#[test]
fn plugin_nodes_register_with_translated_inputs() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}

		let entries = Factory::global().dynamic_entries();
		assert!(
			entries.iter().any(|m| m.type_id == PLUGIN_ID),
			"CPU variant should be registered as a dynamic node"
		);
		assert!(
			entries.iter().any(|m| m.type_id == IDENTITY_ID),
			"identity variant should be registered as a dynamic node"
		);
		let meta = entries.iter().find(|m| m.type_id == PLUGIN_ID).unwrap();
		assert_eq!(meta.sub_category, "Filter");
		assert_eq!(meta.categories, vec![quercus_node::node::Category::OpenFx]);

		let (core, behavior) = Factory::global()
			.create_any(PLUGIN_ID)
			.expect("create_any should create the plugin node");

		// gain: Double → Float, default 0.0, display name Gain, with display
		// min/max properties (-2/2).
		let gain = core.get_input("gain").expect("gain input");
		assert_eq!(gain.value_type, ValueType::Float);
		assert_eq!(gain.default, NodeValue::Float(0.0));
		assert_eq!(gain.display_name, "Gain");
		// The C++ only sets min/max/tooltip properties for colour inputs
		// (the k_color branch in plugin.cpp:407-430); Double parameters have none.
		assert!(gain
			.properties
			.iter()
			.all(|(k, _)| k != "min" && k != "max"));

		// animatedGain: Double → Float, default 0.0, display name "Animated
		// Gain"; instance parameter props: animates=1, default=0, display
		// -2..2.
		let animated = core.get_input("animatedGain").expect("animatedGain input");
		assert_eq!(animated.value_type, ValueType::Float);
		assert_eq!(animated.default, NodeValue::Float(0.0));
		assert_eq!(animated.display_name, "Animated Gain");
		let inst = Host::global()
			.create_instance(PLUGIN_ID, None)
			.expect("instance");
		let props = &inst.value.params.find("animatedGain").unwrap().props;
		let int = |n: &str| match props.get(n, 0) {
			Some(quercus_ofx_plugin::property::Value::Int(v)) => v,
			other => panic!("{n} should be Int, got {other:?}"),
		};
		let dbl = |n: &str| match props.get(n, 0) {
			Some(quercus_ofx_plugin::property::Value::Double(v)) => v,
			other => panic!("{n} should be Double, got {other:?}"),
		};
		assert_eq!(int("OfxParamPropAnimates"), 1);
		assert_eq!(dbl("OfxParamPropDefault"), 0.0);
		assert_eq!(dbl("OfxParamPropDisplayMin"), -2.0);
		assert_eq!(dbl("OfxParamPropDisplayMax"), 2.0);

		// mode: Choice → Combo, two options Fast/High.
		let mode = core.get_input("mode").expect("mode input");
		assert_eq!(mode.value_type, ValueType::Combo);
		let options: Vec<String> = mode
			.properties
			.iter()
			.filter(|(k, _)| k == "combo_option")
			.map(|(_, v)| match v {
				NodeValue::Text(s) => s.clone(),
				_ => panic!("combo_option should be Text"),
			})
			.collect();
		assert_eq!(options, vec!["Fast".to_string(), "High".to_string()]);

		// debug: secret → hidden.
		let debug = core.get_input("debug").expect("debug input");
		assert!(
			debug.flags & input::flags::HIDDEN != 0,
			"secret parameter should be hidden"
		);

		// label: String → Text.
		let label = core.get_input("label").expect("label input");
		assert_eq!(label.value_type, ValueType::Text);

		// Source clip → texture input; effect_input selects Source.
		let source = core.get_input("Source").expect("Source input");
		assert_eq!(source.value_type, ValueType::Texture);
		assert_eq!(core.effect_input, "Source");

		// The behavior is a PluginNode holding a real instance handle.
		let plugin = behavior
			.as_any()
			.and_then(|a| a.downcast_ref::<nodes::plugin::PluginNode>())
			.expect("behavior should be a PluginNode");
		assert!(!plugin.instance_handle().is_null());

		Host::global().shutdown();
	});
}

/// CPU end-to-end: constant source → plugin node (render fills constant
/// 0.5/alpha 1) → pixel assertions on the output frame.
#[test]
fn plugin_renders_constant_frame_end_to_end() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}
		let (core, behavior) = Factory::global().create_any(PLUGIN_ID).expect("create_any");

		let mut graph = Graph::new();
		let src_id = graph.add_node(
			NodeCore::new(),
			Box::new(ConstSource {
				rgba: [0.2, 0.4, 0.6, 1.0],
				size: (4, 4),
			}),
		);
		let plug_id = graph.add_node(core, behavior);
		graph
			.connect(src_id, plug_id, "Source", -1)
			.expect("Source connection");

		let mut traverser = Traverser::new();
		let mut hooks = eval::RenderEvalHooks::new();
		let table = traverser
			.evaluate(
				&graph,
				&EvalRequest::new(plug_id, Rational::new(0, 1)),
				&mut hooks,
			)
			.expect("evaluate should succeed");

		let texture = rendered_texture(&table);
		assert_eq!(texture.size(), (4, 4));
		// The test plugin's render ignores its inputs and fills the constant 0.5 (alpha=1).
		assert_eq!(first_pixel(&texture), [0.5, 0.5, 0.5, 1.0]);

		Host::global().shutdown();
	});
}

/// Renders a 2x2 frame on `inst` at `time` with the given `animatedGain`
/// override (None = no override) and returns the first pixel.
fn render_animated_gain(
	inst: &quercus_ofx_plugin::instance::Instance,
	time: f64,
	gain: Option<f64>,
) -> [f32; 4] {
	let values = gain
		.map(|g| {
			vec![(
				"animatedGain".to_string(),
				quercus_ofx_plugin::node::Value::float(g),
			)]
		})
		.unwrap_or_default();
	let dst = eval::generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
	let src = eval::generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
	let job = render_driver::RenderJob {
		time,
		dst: Texture::wrap_frame(dst),
		src: Some(Texture::wrap_frame(src)),
		effect_input_id: Some("Source".into()),
		inputs: Vec::new(),
		values,
		..Default::default()
	};
	let (out, _) = render_driver::render_frame(inst, &job).expect("render_frame should succeed");
	first_pixel(&out)
}

/// animatedGain is read through the param suite at the action time:
/// 0.5 + animatedGain; the host has no keyframes yet, so the value is the
/// static one for every time.
#[test]
fn bound_plugin_suite_writes_node_and_detach_rebinds() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}
		quercus_undo::global::clear().unwrap();
		let (core, behavior) = Factory::global().create_any(PLUGIN_ID).expect("create_any");
		let project = Project::new();
		let node_id = project.lock().unwrap().graph.add_node(core, behavior);
		let handle = project
			.lock()
			.unwrap()
			.graph
			.get(node_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<quercus_node::nodes::plugin::PluginNode>())
			.map(|plugin| plugin.instance_handle())
			.expect("plugin instance handle");

		assert!(quercus_ofx_plugin::node::bind_ofx_node(
			project.clone(),
			node_id
		));
		let instance = node_factory::instance_from_id(handle.0).expect("registered instance");
		let bridge_key = instance
			.value
			.node_identity
			.load(std::sync::atomic::Ordering::Relaxed) as u64;
		let instance_handle = quercus_ofx_plugin::suites::tag::make(
			&instance.value.props as *const quercus_ofx_plugin::property::PropertySet,
			quercus_ofx_plugin::suites::tag::INSTANCE,
		);
		let suite = quercus_ofx_plugin::suites::param::suite_v1();
		let name = std::ffi::CString::new("animatedGain").unwrap();
		let mut param = std::ptr::null_mut();
		unsafe {
			assert_eq!(
				(suite.param_get_handle)(
					instance_handle,
					name.as_ptr(),
					&mut param,
					std::ptr::null_mut()
				),
				0
			);
			assert_eq!((suite.param_set_value_at_time)(param, -0.5, 0.25_f64), 0);
		}
		{
			let guard = project.lock().unwrap();
			let track = guard
				.graph
				.get(node_id)
				.and_then(|entry| entry.core.keyframe_track("animatedGain", -1))
				.expect("real node track");
			assert_eq!(track.keys().len(), 1);
			assert_eq!(track.keys()[0].time, Rational::new(-1, 2));
		}

		quercus_undo::global::undo().unwrap();
		let mut value_after_undo = -1.0_f64;
		unsafe {
			assert_eq!(
				(suite.param_get_value_at_time)(param, -0.5, &mut value_after_undo),
				0
			);
		}
		assert_eq!(value_after_undo, 0.0);
		assert!(project
			.lock()
			.unwrap()
			.graph
			.get(node_id)
			.and_then(|entry| entry.core.keyframe_track("animatedGain", -1))
			.is_none_or(|track| track.keys().is_empty()));
		quercus_undo::global::redo().unwrap();
		assert_eq!(
			project
				.lock()
				.unwrap()
				.graph
				.get(node_id)
				.and_then(|entry| entry.core.keyframe_track("animatedGain", -1))
				.map(|track| track.keys().len()),
			Some(1)
		);
		let mut value_after_redo = -1.0_f64;
		unsafe {
			assert_eq!(
				(suite.param_get_value_at_time)(param, -0.5, &mut value_after_redo),
				0
			);
		}
		assert_eq!(value_after_redo, 0.25);

		unsafe {
			assert_eq!((suite.param_set_value)(param, 0.5_f64), 0);
		}
		assert_eq!(
			project
				.lock()
				.unwrap()
				.graph
				.get(node_id)
				.map(|entry| entry.core.standard_value("animatedGain", -1)),
			Some(NodeValue::Float(0.5))
		);
		let render_guard = instance.value.render_lock.lock().unwrap();
		unsafe {
			assert_eq!(
				(suite.param_set_value_at_time)(param, 0.0, 0.75_f64),
				quercus_ofx_plugin::suites::status::ERR_UNSUPPORTED
			);
			assert_eq!(
				(suite.param_set_value)(param, 0.75_f64),
				quercus_ofx_plugin::suites::status::ERR_UNSUPPORTED
			);
		}
		drop(render_guard);
		let mut current_value = -1.0_f64;
		unsafe {
			assert_eq!((suite.param_get_value)(param, &mut current_value), 0);
		}
		assert_eq!(current_value, 0.5);

		assert!(quercus_ofx_plugin::node::detach_ofx_instance(
			node_id, handle
		));
		assert!(quercus_ofx_plugin::node::node_from_identity(bridge_key as usize).is_none());
		assert_eq!(
			instance
				.value
				.node_identity
				.load(std::sync::atomic::Ordering::Relaxed),
			0
		);
		assert_eq!(
			quercus_ofx_plugin::node::rebind_ofx_nodes(project.clone()),
			1
		);
		let rebound_key = instance
			.value
			.node_identity
			.load(std::sync::atomic::Ordering::Relaxed);
		assert_ne!(rebound_key as u64, bridge_key);
		let rebound_node = quercus_ofx_plugin::node::node_from_identity(rebound_key)
			.expect("new binding token resolves");
		assert_eq!(rebound_node.id, node_id);
		assert!(std::sync::Arc::ptr_eq(&rebound_node.project, &project));
		assert!(quercus_ofx_plugin::node::detach_ofx_node(
			project.clone(),
			node_id
		));
		node_factory::unregister_instance(handle.0);
		quercus_undo::global::clear().unwrap();
		Host::global().shutdown();
	});
}

#[test]
fn identical_node_ids_in_two_projects_keep_bindings_isolated() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}
		quercus_undo::global::clear().unwrap();
		let first = Project::new();
		let second = Project::new();
		let (first_core, first_behavior) = Factory::global().create_any(PLUGIN_ID).unwrap();
		let (second_core, second_behavior) = Factory::global().create_any(PLUGIN_ID).unwrap();
		let first_id = first
			.lock()
			.unwrap()
			.graph
			.add_node(first_core, first_behavior);
		let second_id = second
			.lock()
			.unwrap()
			.graph
			.add_node(second_core, second_behavior);
		assert_eq!(first_id, second_id);

		let first_handle = first
			.lock()
			.unwrap()
			.graph
			.get(first_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<quercus_node::nodes::plugin::PluginNode>())
			.map(|plugin| plugin.instance_handle())
			.unwrap();
		let second_handle = second
			.lock()
			.unwrap()
			.graph
			.get(second_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<quercus_node::nodes::plugin::PluginNode>())
			.map(|plugin| plugin.instance_handle())
			.unwrap();
		let first_instance = node_factory::instance_from_id(first_handle.0).unwrap();
		let second_instance = node_factory::instance_from_id(second_handle.0).unwrap();
		let first_token = first_instance
			.value
			.node_identity
			.load(std::sync::atomic::Ordering::Relaxed);
		let second_token = second_instance
			.value
			.node_identity
			.load(std::sync::atomic::Ordering::Relaxed);
		assert_ne!(first_token, second_token);
		let first_node = quercus_ofx_plugin::node::node_from_identity(first_token).unwrap();
		let second_node = quercus_ofx_plugin::node::node_from_identity(second_token).unwrap();
		assert!(std::sync::Arc::ptr_eq(&first_node.project, &first));
		assert!(std::sync::Arc::ptr_eq(&second_node.project, &second));

		assert!(quercus_ofx_plugin::node::detach_ofx_instance(
			second_id,
			second_handle
		));
		assert!(quercus_ofx_plugin::node::node_from_identity(second_token).is_none());
		assert!(std::sync::Arc::ptr_eq(
			&quercus_ofx_plugin::node::node_from_identity(first_token)
				.unwrap()
				.project,
			&first
		));

		let suite = quercus_ofx_plugin::suites::param::suite_v1();
		let name = std::ffi::CString::new("animatedGain").unwrap();
		let instance_handle = quercus_ofx_plugin::suites::tag::make(
			&first_instance.value.props as *const quercus_ofx_plugin::property::PropertySet,
			quercus_ofx_plugin::suites::tag::INSTANCE,
		);
		let mut parameter = std::ptr::null_mut();
		unsafe {
			assert_eq!(
				(suite.param_get_handle)(
					instance_handle,
					name.as_ptr(),
					&mut parameter,
					std::ptr::null_mut(),
				),
				0
			);
			assert_eq!((suite.param_set_value)(parameter, 0.75_f64), 0);
		}
		assert_eq!(
			first
				.lock()
				.unwrap()
				.graph
				.get(first_id)
				.unwrap()
				.core
				.standard_value("animatedGain", -1),
			NodeValue::Float(0.75)
		);
		assert_eq!(
			second
				.lock()
				.unwrap()
				.graph
				.get(second_id)
				.unwrap()
				.core
				.standard_value("animatedGain", -1),
			NodeValue::Float(0.0)
		);

		node_factory::unregister_instance(first_handle.0);
		node_factory::unregister_instance(second_handle.0);
		quercus_undo::global::clear().unwrap();
		Host::global().shutdown();
	});
}

#[test]
fn user_and_time_change_notifications_reach_plugin() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}
		let (core, behavior) = Factory::global().create_any(PLUGIN_ID).expect("create_any");
		let project = Project::new();
		let node_id = project.lock().unwrap().graph.add_node(core, behavior);
		assert!(quercus_ofx_plugin::node::bind_ofx_node(
			project.clone(),
			node_id
		));
		let handle = project
			.lock()
			.unwrap()
			.graph
			.get(node_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<quercus_node::nodes::plugin::PluginNode>())
			.map(|plugin| plugin.instance_handle())
			.expect("plugin instance handle");
		let marker =
			std::env::temp_dir().join(format!("quercus-ofx-changes-{}.log", std::process::id()));
		let _ = std::fs::remove_file(&marker);
		unsafe { std::env::set_var("QUERCUS_TEST_PLUGIN_CHANGE_MARKER", &marker) };

		quercus_ofx_plugin::node::notify_ofx_user_edit(project.clone(), node_id, "gain", 1.25)
			.expect("user edit notification");
		let instance = node_factory::instance_from_id(handle.0).expect("registered instance");
		let _ = render_animated_gain(&instance.value, 1.25, None);
		let log = std::fs::read_to_string(&marker).expect("change trace");
		assert!(
			log.contains("instanceChanged begin name=gain reason=OfxChangeUserEdited time=1.25")
		);
		assert!(log.contains("instanceChanged begin name=gain reason=OfxChangeTime time=1.25"));
		assert_eq!(log.matches("reason=OfxChangeUserEdited").count(), 1);
		assert_eq!(log.matches("reason=OfxChangeTime").count(), 1);

		let gain = instance.value.params.find("gain").unwrap();
		let gain_handle = quercus_ofx_plugin::suites::tag::make(
			&gain.props as *const quercus_ofx_plugin::property::PropertySet,
			quercus_ofx_plugin::suites::tag::PARAM_INSTANCE,
		);
		unsafe {
			assert_eq!(
				(quercus_ofx_plugin::suites::param::suite_v1().param_set_value)(
					gain_handle,
					0.5_f64,
				),
				0
			);
		}
		std::fs::write(&marker, "").unwrap();
		quercus_undo::global::undo().unwrap();
		let undo_log = std::fs::read_to_string(&marker).expect("undo change trace");
		assert!(undo_log.contains("name=gain reason=OfxChangeUserEdited"));
		assert!(!undo_log.contains("reason=OfxChangePluginEdited"));

		unsafe { std::env::remove_var("QUERCUS_TEST_PLUGIN_CHANGE_MARKER") };
		let _ = std::fs::remove_file(marker);
		assert!(quercus_ofx_plugin::node::detach_ofx_node(
			project.clone(),
			node_id
		));
		node_factory::unregister_instance(handle.0);
		quercus_undo::global::clear().unwrap();
		Host::global().shutdown();
	});
}

#[test]
fn dynamic_properties_sync_metadata_without_rebuilding_node() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}
		quercus_undo::global::clear().unwrap();
		let (mut core, behavior) = Factory::global().create_any(PLUGIN_ID).expect("create_any");
		core.set_standard_value("gain", -1, NodeValue::Float(0.25));
		core.keyframe_track_mut("gain", -1)
			.set_key(quercus_node::keyframe::Keyframe {
				time: Rational::new(1, 4),
				value: NodeValue::Float(0.25),
				interpolation: quercus_node::keyframe::Interpolation::Linear,
				bezier_in: (0.0, 0.0),
				bezier_out: (0.0, 0.0),
			});
		let project = Project::new();
		let source_id = project.lock().unwrap().graph.add_node(
			NodeCore::new(),
			Box::new(ConstSource {
				rgba: [0.5, 0.5, 0.5, 1.0],
				size: (2, 2),
			}),
		);
		let node_id = project.lock().unwrap().graph.add_node(core, behavior);
		project
			.lock()
			.unwrap()
			.graph
			.connect(source_id, node_id, "Source", -1)
			.expect("Source connection");
		assert!(quercus_ofx_plugin::node::bind_ofx_node(
			project.clone(),
			node_id
		));
		let (other_core, other_behavior) = Factory::global()
			.create_any(PLUGIN_ID)
			.expect("second plugin node");
		let other_node_id = project
			.lock()
			.unwrap()
			.graph
			.add_node(other_core, other_behavior);
		assert!(quercus_ofx_plugin::node::bind_ofx_node(
			project.clone(),
			other_node_id
		));
		let other_handle = project
			.lock()
			.unwrap()
			.graph
			.get(other_node_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<quercus_node::nodes::plugin::PluginNode>())
			.map(|plugin| plugin.instance_handle())
			.expect("second plugin instance handle");
		let handle = project
			.lock()
			.unwrap()
			.graph
			.get(node_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<quercus_node::nodes::plugin::PluginNode>())
			.map(|plugin| plugin.instance_handle())
			.expect("plugin instance handle");
		let instance = node_factory::instance_from_id(handle.0).expect("registered instance");
		let instance_handle = quercus_ofx_plugin::suites::tag::make(
			&instance.value.props as *const quercus_ofx_plugin::property::PropertySet,
			quercus_ofx_plugin::suites::tag::INSTANCE,
		);
		let params = quercus_ofx_plugin::suites::param::suite_v1();
		let properties = quercus_ofx_plugin::suites::property::suite_v1();
		let group = std::ffi::CString::new("Dynamic metadata").unwrap();
		let undo_base = quercus_undo::global::count().unwrap();
		unsafe {
			assert_eq!(
				(params.param_edit_begin)(instance_handle, group.as_ptr()),
				0
			);
			for (name, value) in [("OfxParamPropSecret", 1), ("OfxParamPropEnabled", 0)] {
				let name = std::ffi::CString::new(name).unwrap();
				let param = instance.value.params.find("gain").unwrap();
				let handle = quercus_ofx_plugin::suites::tag::make(
					&param.props as *const quercus_ofx_plugin::property::PropertySet,
					quercus_ofx_plugin::suites::tag::PARAM_INSTANCE,
				);
				assert_eq!((properties.set_int)(handle, name.as_ptr(), 0, value), 0);
			}
			for (name, value) in [
				("OfxPropLabel", "Dynamic Gain"),
				("OfxParamPropHint", "Dynamic hint"),
			] {
				let name = std::ffi::CString::new(name).unwrap();
				let value = std::ffi::CString::new(value).unwrap();
				let param = instance.value.params.find("gain").unwrap();
				let handle = quercus_ofx_plugin::suites::tag::make(
					&param.props as *const quercus_ofx_plugin::property::PropertySet,
					quercus_ofx_plugin::suites::tag::PARAM_INSTANCE,
				);
				assert_eq!(
					(properties.set_string)(handle, name.as_ptr(), 0, value.as_ptr()),
					0
				);
			}
			for (name, value) in [
				("OfxParamPropMin", -3.0),
				("OfxParamPropMax", 3.0),
				("OfxParamPropDisplayMin", -2.0),
				("OfxParamPropDisplayMax", 2.0),
			] {
				let name = std::ffi::CString::new(name).unwrap();
				let param = instance.value.params.find("gain").unwrap();
				let handle = quercus_ofx_plugin::suites::tag::make(
					&param.props as *const quercus_ofx_plugin::property::PropertySet,
					quercus_ofx_plugin::suites::tag::PARAM_INSTANCE,
				);
				assert_eq!((properties.set_double)(handle, name.as_ptr(), 0, value), 0);
			}
			let choice_name = std::ffi::CString::new("OfxParamPropChoiceOption").unwrap();
			let choice = instance.value.params.find("mode").unwrap();
			let choice_handle = quercus_ofx_plugin::suites::tag::make(
				&choice.props as *const quercus_ofx_plugin::property::PropertySet,
				quercus_ofx_plugin::suites::tag::PARAM_INSTANCE,
			);
			let options = [
				std::ffi::CString::new("One").unwrap(),
				std::ffi::CString::new("Two").unwrap(),
				std::ffi::CString::new("Three").unwrap(),
			];
			let option_ptrs = options
				.iter()
				.map(|option| option.as_ptr())
				.collect::<Vec<_>>();
			assert_eq!(
				(properties.set_string_n)(
					choice_handle,
					choice_name.as_ptr(),
					3,
					option_ptrs.as_ptr()
				),
				0
			);
			assert_eq!((params.param_edit_end)(instance_handle), 0);
		}
		assert_eq!(quercus_undo::global::count().unwrap(), undo_base + 1);

		let assert_state = |dynamic: bool| {
			let guard = project.lock().unwrap();
			let entry = guard.graph.get(node_id).expect("node identity preserved");
			let gain = entry.core.get_input("gain").expect("gain input");
			assert_eq!(
				gain.flags & quercus_node::input::flags::HIDDEN != 0,
				dynamic
			);
			assert_eq!(
				gain.display_name,
				if dynamic { "Dynamic Gain" } else { "Gain" }
			);
			assert_eq!(
				entry.core.standard_value("gain", -1),
				NodeValue::Float(0.25)
			);
			assert_eq!(
				entry.core.keyframe_track("gain", -1).unwrap().keys().len(),
				1
			);
			assert_eq!(guard.graph.input_connections(node_id).len(), 1);
			let property = |name: &str| {
				gain.properties
					.iter()
					.find(|(key, _)| key == name)
					.map(|(_, value)| value.clone())
			};
			assert_eq!(
				property("enabled"),
				dynamic.then_some(NodeValue::Boolean(false))
			);
			assert_eq!(
				property("tooltip"),
				dynamic.then_some(NodeValue::Text("Dynamic hint".into()))
			);
			assert_eq!(property("min"), dynamic.then_some(NodeValue::Float(-3.0)));
			assert_eq!(property("max"), dynamic.then_some(NodeValue::Float(3.0)));
			assert_eq!(
				property("display_min"),
				dynamic.then_some(NodeValue::Float(-2.0))
			);
			assert_eq!(
				property("display_max"),
				dynamic.then_some(NodeValue::Float(2.0))
			);
			let mode = entry.core.get_input("mode").unwrap();
			let options = mode
				.properties
				.iter()
				.filter(|(key, _)| key == "combo_option")
				.map(|(_, value)| match value {
					NodeValue::Text(value) => value.clone(),
					_ => panic!("choice option should be text"),
				})
				.collect::<Vec<_>>();
			if dynamic {
				assert_eq!(options, ["One", "Two", "Three"]);
			} else {
				assert_eq!(options, ["Fast", "High"]);
			}
		};
		assert_state(true);
		{
			let guard = project.lock().unwrap();
			let other = guard
				.graph
				.get(other_node_id)
				.and_then(|entry| entry.core.get_input("gain"))
				.expect("second instance gain");
			assert_eq!(other.display_name, "Gain");
			assert_eq!(other.flags & quercus_node::input::flags::HIDDEN, 0);
			assert!(other.properties.iter().all(|(key, _)| key != "enabled"));
		}
		quercus_undo::global::undo().unwrap();
		assert_state(false);
		quercus_undo::global::redo().unwrap();
		assert_state(true);

		assert!(quercus_ofx_plugin::node::detach_ofx_node(
			project.clone(),
			node_id
		));
		node_factory::unregister_instance(handle.0);
		assert!(quercus_ofx_plugin::node::detach_ofx_node(
			project.clone(),
			other_node_id
		));
		node_factory::unregister_instance(other_handle.0);
		quercus_undo::global::clear().unwrap();
		Host::global().shutdown();
	});
}

#[test]
fn animated_gain_offsets_constant_output() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}
		let inst = Host::global()
			.create_instance(PLUGIN_ID, None)
			.expect("instance");
		let id = node_factory::register_instance(inst.clone());
		assert_eq!(
			render_animated_gain(&inst.value, 0.0, Some(0.25)),
			[0.75, 0.75, 0.75, 1.0]
		);
		// No keyframes: any time yields the same static value.
		assert_eq!(
			render_animated_gain(&inst.value, 12.0, Some(0.25)),
			[0.75, 0.75, 0.75, 1.0]
		);
		node_factory::unregister_instance(id);

		// Fresh instance, no override → unchanged 0.5.
		let fresh = Host::global()
			.create_instance(PLUGIN_ID, None)
			.expect("instance");
		let id = node_factory::register_instance(fresh.clone());
		assert_eq!(
			render_animated_gain(&fresh.value, 0.0, None),
			[0.5, 0.5, 0.5, 1.0]
		);
		node_factory::unregister_instance(id);
		Host::global().shutdown();
	});
}

/// Ordinary node keyframes on `animatedGain` (Linear and Bezier) drive both
/// `Traverser::evaluate` and `render_driver::render_frame`, agree with
/// `paramGetValueAtTime`, restore instance animation state on drop, and stay
/// isolated from `OfxParametricParameterSuite`.
#[test]
fn animated_gain_node_keyframes_render_and_agree_with_param_suite() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}
		let (mut core, behavior) = Factory::global().create_any(PLUGIN_ID).expect("create_any");

		// Linear keyframes: 0.0 -> 0.0, 1.0 -> 1.0.
		{
			let track = core.keyframe_track_mut("animatedGain", -1);
			track.set_key(quercus_node::keyframe::Keyframe {
				time: Rational::new(0, 1),
				value: NodeValue::Float(0.0),
				interpolation: quercus_node::keyframe::Interpolation::Linear,
				bezier_in: (0.0, 0.0),
				bezier_out: (0.0, 0.0),
			});
			track.set_key(quercus_node::keyframe::Keyframe {
				time: Rational::new(1, 1),
				value: NodeValue::Float(1.0),
				interpolation: quercus_node::keyframe::Interpolation::Linear,
				bezier_in: (0.0, 0.0),
				bezier_out: (0.0, 0.0),
			});
		}
		let linear_track = core.keyframe_track("animatedGain", -1).unwrap().clone();

		let mut graph = Graph::new();
		let src_id = graph.add_node(
			NodeCore::new(),
			Box::new(ConstSource {
				rgba: [0.1, 0.2, 0.3, 1.0],
				size: (2, 2),
			}),
		);
		let plug_id = graph.add_node(core, behavior);
		graph
			.connect(src_id, plug_id, "Source", -1)
			.expect("Source connection");

		let mut traverser = Traverser::new();
		let mut hooks = eval::RenderEvalHooks::new();
		for (time, expected_gain) in [
			(Rational::new(0, 1), 0.0_f32),
			(Rational::new(1, 2), 0.5_f32),
			(Rational::new(1, 1), 1.0_f32),
			(Rational::new(2, 1), 1.0_f32),
		] {
			let table = traverser
				.evaluate(&graph, &EvalRequest::new(plug_id, time), &mut hooks)
				.expect("evaluate animated plugin");
			let tex = rendered_texture(&table);
			let px = first_pixel(&tex);
			let expected = 0.5 + expected_gain;
			assert!(
				(px[0] - expected).abs() < 1e-5 && (px[3] - 1.0).abs() < 1e-5,
				"time={time:?}: pixel={px:?}, expected rgb={expected}"
			);
		}

		// Render-driver snapshot isolation + paramGetValueAtTime agreement
		// (including Bezier curve midpoint).
		let inst = Host::global()
			.create_instance(PLUGIN_ID, None)
			.expect("instance");
		let id = node_factory::register_instance(inst.clone());
		let mut bezier_track = quercus_node::keyframe::KeyframeTrack::default();
		bezier_track.set_key(quercus_node::keyframe::Keyframe {
			time: Rational::new(0, 1),
			value: NodeValue::Float(0.0),
			interpolation: quercus_node::keyframe::Interpolation::Bezier,
			bezier_in: (0.0, 0.0),
			bezier_out: (0.4, 0.8),
		});
		bezier_track.set_key(quercus_node::keyframe::Keyframe {
			time: Rational::new(1, 1),
			value: NodeValue::Float(1.0),
			interpolation: quercus_node::keyframe::Interpolation::Bezier,
			bezier_in: (-0.4, -0.2),
			bezier_out: (0.0, 0.0),
		});
		let expected_bezier = bezier_track
			.value_at(Rational::new(1, 2))
			.unwrap()
			.to_double() as f32;

		let dst = eval::generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
		let src = eval::generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
		let job = render_driver::RenderJob {
			time: 0.5,
			dst: Texture::wrap_frame(dst),
			src: Some(Texture::wrap_frame(src)),
			effect_input_id: Some("Source".into()),
			inputs: Vec::new(),
			values: Vec::new(),
			animations: vec![("animatedGain".to_string(), bezier_track)],
			..Default::default()
		};
		let (out, _) = render_driver::render_frame(&inst.value, &job).expect("render_frame");
		let px = first_pixel(&out);
		assert!(
			(px[0] - (0.5 + expected_bezier)).abs() < 1e-5,
			"bezier midpoint render mismatch: px={px:?}, expected {}",
			0.5 + expected_bezier
		);

		// Guard restored instance state after render_frame returned (no leak).
		assert!(matches!(
			inst.value
				.params
				.find("animatedGain")
				.unwrap()
				.props
				.get("OfxParamPropIsAnimating", 0),
			Some(quercus_ofx_plugin::property::Value::Int(0))
		));

		// paramGetValueAtTime matches linear_track directly when installed.
		let param_suite = quercus_ofx_plugin::suites::param::suite_v1();
		let ih = quercus_ofx_plugin::suites::tag::make(
			&inst.value.props as *const quercus_ofx_plugin::property::PropertySet,
			quercus_ofx_plugin::suites::tag::INSTANCE,
		);
		let mut ph: *mut std::ffi::c_void = std::ptr::null_mut();
		let name = std::ffi::CString::new("animatedGain").unwrap();
		unsafe {
			assert_eq!(
				(param_suite.param_get_handle)(ih, name.as_ptr(), &mut ph, std::ptr::null_mut()),
				0
			);
			assert_eq!((param_suite.param_set_value_at_time)(ph, 0.0, 0.0_f64), 0);
			assert_eq!((param_suite.param_set_value_at_time)(ph, 1.0, 1.0_f64), 0);
			let mut v_mid = -1.0_f64;
			assert_eq!(
				(param_suite.param_get_value_at_time)(ph, 0.5, &mut v_mid),
				0
			);
			let expected_linear = linear_track
				.value_at(Rational::new(1, 2))
				.unwrap()
				.to_double();
			assert!((v_mid - expected_linear).abs() < 1e-9);
			// Ordinary keyframes are distinct from OfxParametricParameterSuite.
			let par_suite = quercus_ofx_plugin::suites::parametric::suite_v1();
			let mut n_ctrl = -1;
			assert_eq!(
				(par_suite.parametric_param_get_n_control_points)(ph, 0, 0.5, &mut n_ctrl),
				quercus_ofx_plugin::suites::status::ERR_BAD_HANDLE
			);
		}

		// Static `job.values` override must shadow any prior local track during render_frame,
		// then restore the local track once render_frame completes.
		assert_eq!(
			render_animated_gain(&inst.value, 0.5, Some(0.1)),
			[0.6, 0.6, 0.6, 1.0]
		);
		unsafe {
			let mut v_mid = -1.0_f64;
			assert_eq!(
				(param_suite.param_get_value_at_time)(ph, 0.5, &mut v_mid),
				0
			);
			assert!((v_mid - 0.5).abs() < 1e-9);
		}

		node_factory::unregister_instance(id);
		Host::global().shutdown();
	});
}

/// isIdentity pass-through: the identity variant declares it always passes
/// Source through → the output should equal the input frame (render_driver's
/// passthrough short-circuit).
#[test]
fn identity_variant_passes_source_through() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}
		let (core, behavior) = Factory::global()
			.create_any(IDENTITY_ID)
			.expect("create_any(identity)");

		let mut graph = Graph::new();
		let src_id = graph.add_node(
			NodeCore::new(),
			Box::new(ConstSource {
				rgba: [0.25, 0.75, 0.5, 1.0],
				size: (2, 2),
			}),
		);
		let plug_id = graph.add_node(core, behavior);
		graph
			.connect(src_id, plug_id, "Source", -1)
			.expect("Source connection");

		let mut traverser = Traverser::new();
		let mut hooks = eval::RenderEvalHooks::new();
		let table = traverser
			.evaluate(
				&graph,
				&EvalRequest::new(plug_id, Rational::new(0, 1)),
				&mut hooks,
			)
			.expect("evaluate should succeed");

		let texture = rendered_texture(&table);
		assert_eq!(first_pixel(&texture), [0.25, 0.75, 0.5, 1.0]);

		Host::global().shutdown();
	});
}

/// Parameter override path: Text/StrCombo go through set_ofx, numerics go
/// through POD — after a set the instance parameter values can be read back
/// (regression protection for the translation injection).
#[test]
fn param_overrides_reach_instance() {
	common::with_host(|| {
		if !scan_and_register() {
			return;
		}
		let inst = Host::global()
			.create_instance(PLUGIN_ID, None)
			.expect("instance");
		let id = node_factory::register_instance(inst.clone());

		// Numeric override (gain = 1.25).
		let job_values = [(
			"gain".to_string(),
			quercus_node::value::NodeValue::Float(1.25),
		)];
		let pod: Vec<(String, quercus_ofx_plugin::node::Value)> = job_values
			.iter()
			.filter_map(|(k, v)| {
				quercus_ofx_plugin::node::Value::from_node_value(v).map(|p| (k.clone(), p))
			})
			.collect();
		let dst = eval::generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
		let src = eval::generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
		let job = render_driver::RenderJob {
			time: 0.0,
			dst: Texture::wrap_frame(dst),
			src: Some(Texture::wrap_frame(src)),
			effect_input_id: Some("Source".into()),
			inputs: Vec::new(),
			values: pod,
			..Default::default()
		};
		render_driver::render_frame(&inst.value, &job).expect("render_frame should succeed");
		let gain = inst.value.params.find("gain").unwrap().get();
		assert_eq!(gain, param::ParamValue::Double([1.25, 0.0, 0.0], 1));

		// NaN override falls back to the default (gain defaults to 0.0).
		let pod_nan = vec![(
			"gain".to_string(),
			quercus_ofx_plugin::node::Value::float(f64::NAN),
		)];
		let dst = eval::generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
		let src = eval::generate_frame(Rational::new(0, 1), (2, 2), PixelFormat::F32).unwrap();
		let job = render_driver::RenderJob {
			time: 0.0,
			dst: Texture::wrap_frame(dst),
			src: Some(Texture::wrap_frame(src)),
			effect_input_id: Some("Source".into()),
			inputs: Vec::new(),
			values: pod_nan,
			..Default::default()
		};
		render_driver::render_frame(&inst.value, &job).expect("NaN override should not fail");
		assert_eq!(
			inst.value.params.find("gain").unwrap().get(),
			param::ParamValue::Double([0.0, 0.0, 0.0], 1)
		);

		node_factory::unregister_instance(id);
		Host::global().shutdown();
	});
}
