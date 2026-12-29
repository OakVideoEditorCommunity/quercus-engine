use super::*;
use std::ffi::CString;
use std::sync::Arc;

use crate::host::Plugin;
use crate::param::{ParamInstance, ParamSetInstance};
use crate::property::PropertySet;

fn cs(s: &str) -> CString {
	CString::new(s).unwrap()
}

fn descriptor_handle(d: &EffectDescriptor) -> *mut c_void {
	tag::make(
		&d.props as *const crate::property::PropertySet,
		tag::DESCRIPTOR,
	)
}

unsafe extern "C" fn dummy_entry(
	_: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	status::OK
}

fn plugin_with_entry(descriptor: EffectDescriptor, entry: crate::host::EntryPoint) -> Arc<Plugin> {
	Arc::new(Plugin {
		identifier: "test.plugin".into(),
		version: (1, 0),
		bundle_path: std::path::PathBuf::new(),
		contexts: vec![],
		descriptor,
		lib: std::ptr::null_mut(),
		entry,
		ofx_plugin: std::ptr::null_mut(),
		unloaded: std::sync::atomic::AtomicBool::new(false),
	})
}

/// Fake plugin (host::Plugin is only constructed to obtain an Arc to feed the
/// Instance; fields other than the descriptor are not touched by this test).
fn dummy_plugin(descriptor: EffectDescriptor) -> Arc<Plugin> {
	plugin_with_entry(descriptor, dummy_entry)
}

fn instance_handle(i: &Instance) -> *mut c_void {
	tag::make(
		&i.props as *const crate::property::PropertySet,
		tag::INSTANCE,
	)
}

fn param_handle(i: &Instance, name: &str) -> *mut c_void {
	let param = i.params.find(name).unwrap();
	tag::make(
		&param.props as *const crate::property::PropertySet,
		tag::PARAM_INSTANCE,
	)
}

/// Build an instance through paramDefine (describe output -> createInstance).
fn make_instance() -> (Arc<Instance>, *mut c_void) {
	make_instance_with_entry(dummy_entry)
}

fn make_instance_with_entry(entry: crate::host::EntryPoint) -> (Arc<Instance>, *mut c_void) {
	let desc = EffectDescriptor::new();
	let s = suite_v1();
	let dhandle = descriptor_handle(&desc);
	unsafe {
		for (t, n) in [
			("OfxParamTypeBytes", "blob"),
			("OfxParamTypeInteger", "gain"),
			("OfxParamTypeInteger2D", "gain2"),
			("OfxParamTypeInteger3D", "gain3"),
			("OfxParamTypeDouble", "opacity"),
			("OfxParamTypeDouble2D", "pos"),
			("OfxParamTypeDouble3D", "pos3"),
			("OfxParamTypeRGB", "color"),
			("OfxParamTypeRGBA", "rgba"),
			("OfxParamTypeBoolean", "enabled"),
			("OfxParamTypeChoice", "choice"),
			("OfxParamTypeString", "label"),
			("OfxParamTypeStrChoice", "strChoice"),
			("OfxParamTypeParametric", "curve"),
			("OfxParamTypeGroup", "group"),
			("OfxParamTypePage", "page"),
			("OfxParamTypeDouble", "staticDouble"),
		] {
			let t = cs(t);
			let n = cs(n);
			let mut ph: *mut c_void = std::ptr::null_mut();
			assert_eq!(
				(s.param_define)(dhandle, t.as_ptr(), n.as_ptr(), &mut ph),
				0
			);
		}
	}
	let params = ParamSetInstance {
		params: desc
			.params
			.iter()
			.map(|d| Box::new(ParamInstance::from_def((**d).clone())))
			.collect(),
	};
	let plugin = plugin_with_entry(desc, entry);
	let inst = Arc::new(Instance {
		props: PropertySet::new(),
		plugin,
		context: "OfxImageEffectContextFilter".into(),
		params,
		clips: vec![],
		node_identity: std::sync::atomic::AtomicUsize::new(0),
		destroyed: std::sync::atomic::AtomicBool::new(false),
		sequence_range: std::sync::Mutex::new(None),
		creation_project: Default::default(),
		cuda_sequence: std::sync::Mutex::new(None),
		progress_cb: std::sync::Mutex::new(None),
		cancel: std::sync::atomic::AtomicBool::new(false),
		edit: std::sync::Mutex::new(crate::instance::EditTransaction::new()),
		lifecycle: std::sync::Mutex::new(crate::instance::LifecycleState::new()),
		render_lock: std::sync::Mutex::new(()),
		interact: std::sync::Mutex::new(None),
	});
	inst.params
		.find("staticDouble")
		.unwrap()
		.props
		.set_one(crate::param::P_ANIMATES, crate::property::Value::Int(0));
	(inst.clone(), instance_handle(&inst))
}

#[test]
fn ordinary_animation_capability_matrix() {
	let (inst, _) = make_instance();
	let cases = [
		("gain", ParamKind::Int, 1, true),
		("gain2", ParamKind::Int2, 2, true),
		("gain3", ParamKind::Int3, 3, true),
		("opacity", ParamKind::Double, 1, true),
		("pos", ParamKind::Double2, 2, true),
		("pos3", ParamKind::Double3, 3, true),
		("color", ParamKind::Rgb, 3, true),
		("rgba", ParamKind::Rgba, 4, true),
		("enabled", ParamKind::Bool, 1, false),
		("choice", ParamKind::Choice, 1, false),
		("label", ParamKind::Str, 1, false),
		("staticDouble", ParamKind::Double, 1, false),
	];
	for (name, kind, dimensions, animates) in cases {
		let param = inst.params.find(name).unwrap();
		assert_eq!(
			crate::param::kind_of_type(&param.def.ofx_type),
			Some((kind, dimensions)),
			"{name}"
		);
		assert_eq!(param.can_animate(), animates, "{name}");
	}
	let curve = inst.params.find("curve").unwrap();
	assert_eq!(curve.def.kind(), None);
	assert!(!curve.can_animate());
}

#[test]
fn string_setter_preserves_str_choice_variant() {
	let (inst, _) = make_instance();
	let handle = param_handle(&inst, "strChoice");
	let text = cs("value");
	assert_eq!(
		unsafe { ofx_param_set_string_impl(handle, text.as_ptr()) },
		status::OK
	);
	assert!(matches!(
		inst.params.find("strChoice").unwrap().get(),
		ParamValue::StrChoice(ref value) if value == &text
	));
}

#[test]
fn container_metadata_does_not_require_a_node_input() {
	let (inst, _) = make_instance();
	let project = quercus_node::project::Project::new();
	let node = project.lock().unwrap().graph.add_node(
		quercus_node::node::NodeCore::empty(),
		Box::new(quercus_node::nodes::EmptyBehavior),
	);
	let node = crate::node::NodeRef { project, id: node };
	for name in ["group", "page"] {
		let param = inst.params.find(name).unwrap();
		assert!(metadata_input(param, &node, crate::param::P_SECRET)
			.unwrap()
			.is_none());
	}
}

#[test]
fn param_owner_cannot_outlive_the_instance() {
	let (inst, _) = make_instance();
	let props = &inst.params.find("gain").unwrap().props as *const PropertySet as usize;
	register_param_owner(props, &inst);
	assert!(owner_instance(props).is_some());
	drop(inst);
	assert!(owner_instance(props).is_none());
}

#[test]
fn write_guard_allows_only_same_instance_non_render_reentry() {
	let (inst, _) = make_instance();
	let props = &inst.params.find("gain").unwrap().props as *const PropertySet as usize;
	register_param_owner(props, &inst);
	let owner = owner_instance(props).unwrap();

	let action = crate::param::lock_instance_action(&inst, false).unwrap();
	assert!(crate::param::node_write_guard(owner.clone()).is_ok());
	drop(action);

	let render = crate::param::lock_instance_action(&inst, true).unwrap();
	assert_eq!(
		crate::param::node_write_guard(owner.clone()).err().unwrap(),
		status::ERR_UNSUPPORTED
	);
	drop(render);

	let foreign_lock = inst.render_lock.lock().unwrap();
	assert_eq!(
		crate::param::node_write_guard(owner).err().unwrap(),
		status::ERR_UNSUPPORTED
	);
	drop(foreign_lock);
}

#[test]
fn render_rejects_synced_properties_before_mutation_but_allows_data_ptr() {
	let (inst, _) = make_instance();
	let handle = param_handle(&inst, "gain");
	let props = &inst.params.find("gain").unwrap().props as *const PropertySet as usize;
	register_param_owner(props, &inst);
	let _render = crate::param::lock_instance_action(&inst, true).unwrap();
	let suite = crate::suites::property::suite_v1();
	unsafe {
		assert_eq!(
			(suite.set_pointer)(
				handle,
				cs(crate::param::P_DATA_PTR).as_ptr(),
				0,
				std::ptr::null_mut(),
			),
			status::OK
		);
		let label = cs("changed");
		assert_eq!(
			(suite.set_string)(
				handle,
				cs(crate::param::PROP_LABEL).as_ptr(),
				0,
				label.as_ptr()
			),
			status::ERR_UNSUPPORTED
		);
		let mut current = std::ptr::null_mut();
		assert_eq!(
			(suite.get_string)(
				handle,
				cs(crate::param::PROP_LABEL).as_ptr(),
				0,
				&mut current,
			),
			status::OK
		);
		assert_eq!(std::ffi::CStr::from_ptr(current).to_bytes(), b"gain");
	}
}

#[test]
fn vector_and_color_keyframe_baseline() {
	let (inst, _) = make_instance();
	let suite = suite_v1();
	let pos3 = param_handle(&inst, "pos3");
	let gain2 = param_handle(&inst, "gain2");
	let gain3 = param_handle(&inst, "gain3");
	let rgba = param_handle(&inst, "rgba");

	unsafe {
		assert_eq!(
			(suite.param_set_value_at_time)(pos3, -0.5, 0.0_f64, 0.0_f64, 0.0_f64),
			status::OK
		);
		assert_eq!(
			(suite.param_set_value_at_time)(pos3, 0.75, 2.0_f64, 4.0_f64, 6.0_f64),
			status::OK
		);
		assert_eq!(
			(suite.param_set_value_at_time)(gain2, -0.5, 0_i32, 0_i32),
			status::OK
		);
		assert_eq!(
			(suite.param_set_value_at_time)(gain2, 0.75, 10_i32, 20_i32),
			status::OK
		);
		assert_eq!(
			(suite.param_set_value_at_time)(gain3, -0.5, 0_i32, 0_i32, 0_i32),
			status::OK
		);
		assert_eq!(
			(suite.param_set_value_at_time)(gain3, 0.75, 10_i32, 20_i32, 30_i32),
			status::OK
		);
		assert_eq!(
			(suite.param_set_value_at_time)(rgba, -0.5, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64),
			status::OK
		);
		assert_eq!(
			(suite.param_set_value_at_time)(rgba, 0.75, 1.0_f64, 2.0_f64, 3.0_f64, 4.0_f64),
			status::OK
		);

		for param in [pos3, gain2, gain3, rgba] {
			let mut count = 0;
			assert_eq!((suite.param_get_num_keys)(param, &mut count), status::OK);
			assert_eq!(count, 2);
			let mut time = 0.0;
			assert_eq!((suite.param_get_key_time)(param, 0, &mut time), status::OK);
			assert_eq!(time, -0.5);
			assert_eq!((suite.param_get_key_time)(param, 1, &mut time), status::OK);
			assert_eq!(time, 0.75);
		}

		let (mut x, mut y, mut z) = (0.0_f64, 0.0_f64, 0.0_f64);
		assert_eq!(
			(suite.param_get_value_at_time)(pos3, 0.125, &mut x, &mut y, &mut z),
			status::OK
		);
		assert_eq!([x, y, z], [1.0, 2.0, 3.0]);

		let (mut ix, mut iy) = (0_i32, 0_i32);
		assert_eq!(
			(suite.param_get_value_at_time)(gain2, 0.125, &mut ix, &mut iy),
			status::OK
		);
		assert_eq!([ix, iy], [5, 10]);

		let (mut ix, mut iy, mut iz) = (0_i32, 0_i32, 0_i32);
		assert_eq!(
			(suite.param_get_value_at_time)(gain3, 0.125, &mut ix, &mut iy, &mut iz),
			status::OK
		);
		assert_eq!([ix, iy, iz], [5, 10, 15]);

		let (mut r, mut g, mut b, mut a) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
		assert_eq!(
			(suite.param_get_value_at_time)(rgba, 0.125, &mut r, &mut g, &mut b, &mut a),
			status::OK
		);
		assert_eq!([r, g, b, a], [0.5, 1.0, 1.5, 2.0]);
	}
}

#[test]
fn non_animatable_parameter_baseline() {
	let (inst, _) = make_instance();
	let suite = suite_v1();
	let enabled = param_handle(&inst, "enabled");
	let choice = param_handle(&inst, "choice");
	let label = param_handle(&inst, "label");
	let curve = param_handle(&inst, "curve");
	let static_double = param_handle(&inst, "staticDouble");

	unsafe {
		assert_eq!((suite.param_set_value)(enabled, 1_i32), status::OK);
		assert_eq!((suite.param_set_value)(choice, 1_i32), status::OK);
		let text = cs("static");
		assert_eq!((suite.param_set_value)(label, text.as_ptr()), status::OK);
		assert_eq!((suite.param_set_value)(static_double, 3.0_f64), status::OK);

		for param in [enabled, choice, label, static_double] {
			let mut count = u32::MAX;
			assert_eq!((suite.param_get_num_keys)(param, &mut count), status::OK);
			assert_eq!(count, 0);
		}
		let mut count = u32::MAX;
		assert_eq!(
			(suite.param_get_num_keys)(curve, &mut count),
			status::ERR_UNSUPPORTED
		);
		assert_eq!(count, u32::MAX);

		let mut boolean = 0;
		assert_eq!(
			(suite.param_get_value_at_time)(enabled, -2.5, &mut boolean),
			status::OK
		);
		assert_eq!(boolean, 1);
		let mut selected = 0;
		assert_eq!(
			(suite.param_get_value_at_time)(choice, 0.125, &mut selected),
			status::OK
		);
		assert_eq!(selected, 1);
		let mut string = std::ptr::null_mut();
		assert_eq!(
			(suite.param_get_value_at_time)(label, 100.0, &mut string),
			status::OK
		);
		assert_eq!(CStr::from_ptr(string).to_bytes(), b"static");
		let mut value = 0.0;
		assert_eq!(
			(suite.param_get_value_at_time)(static_double, -1.0, &mut value),
			status::OK
		);
		assert_eq!(value, 3.0);

		assert_eq!(
			(suite.param_set_value_at_time)(enabled, 0.0, 0_i32),
			status::ERR_UNSUPPORTED
		);
		assert_eq!(
			(suite.param_set_value_at_time)(choice, 0.0, 0_i32),
			status::ERR_UNSUPPORTED
		);
		assert_eq!(
			(suite.param_set_value_at_time)(label, 0.0, text.as_ptr()),
			status::ERR_UNSUPPORTED
		);
		assert_eq!(
			(suite.param_set_value_at_time)(curve, 0.0, 0_i32),
			status::ERR_UNSUPPORTED
		);
		assert_eq!(
			(suite.param_set_value_at_time)(static_double, 0.0, 1.0_f64),
			status::ERR_UNSUPPORTED
		);

		// Static parameters have zero derivative and value-times-duration integral.
		let opacity = param_handle(&inst, "opacity");
		let color = param_handle(&inst, "color");
		let mut derivative = -9.0_f64;
		assert_eq!(
			(suite.param_get_derivative)(opacity, 0.0, &mut derivative),
			status::OK
		);
		assert_eq!(derivative, 0.0);
		let mut integral = -9.0_f64;
		assert_eq!(
			(suite.param_get_integral)(opacity, -1.0, 1.0, &mut integral),
			status::OK
		);
		assert_eq!(integral, 0.0);
		assert_eq!(
			(suite.param_get_integral)(static_double, -1.0, 1.0, &mut integral),
			status::OK
		);
		assert_eq!(integral, 6.0);
		let (mut dr, mut dg, mut db) = (-9.0_f64, -9.0_f64, -9.0_f64);
		assert_eq!(
			(suite.param_get_derivative)(color, 0.0, &mut dr, &mut dg, &mut db),
			status::OK
		);
		assert_eq!([dr, dg, db], [0.0, 0.0, 0.0]);
	}
}

#[test]
fn linear_derivative_integral_and_reverse_suite() {
	let (inst, _) = make_instance();
	let suite = suite_v1();
	let opacity = param_handle(&inst, "opacity");
	unsafe {
		assert_eq!(
			(suite.param_set_value_at_time)(opacity, -1.0, 0.0_f64),
			status::OK
		);
		assert_eq!(
			(suite.param_set_value_at_time)(opacity, 1.0, 2.0_f64),
			status::OK
		);
		let mut value = -9.0_f64;
		assert_eq!(
			(suite.param_get_derivative)(opacity, 0.0, &mut value),
			status::OK
		);
		assert_eq!(value, 1.0);
		assert_eq!(
			(suite.param_get_integral)(opacity, -1.0, 1.0, &mut value),
			status::OK
		);
		assert_eq!(value, 2.0);
		assert_eq!(
			(suite.param_get_integral)(opacity, 1.0, -1.0, &mut value),
			status::OK
		);
		assert_eq!(value, -2.0);
		assert_eq!(
			(suite.param_get_integral)(opacity, -2.0, 2.0, &mut value),
			status::OK
		);
		assert_eq!(value, 4.0);
		{
			let _clock = crate::suites::FrameClock::enter(24.0).unwrap();
			assert_eq!(
				(suite.param_get_derivative)(opacity, 12.0, &mut value),
				status::OK
			);
			assert!((value - 1.0 / 24.0).abs() < 1e-12);
			assert_eq!(
				(suite.param_get_integral)(opacity, -24.0, 24.0, &mut value),
				status::OK
			);
			assert_eq!(value, 48.0);
			assert_eq!(
				(suite.param_get_integral)(opacity, 24.0, 0.0, &mut value),
				status::OK
			);
			assert_eq!(value, -36.0);
		}

		value = -9.0;
		assert_eq!(
			(suite.param_get_derivative)(opacity, f64::NAN, &mut value),
			status::ERR_VALUE
		);
		assert_eq!(value, -9.0);
		assert_eq!(
			(suite.param_get_integral)(opacity, 0.0, f64::INFINITY, &mut value),
			status::ERR_VALUE
		);
		assert_eq!(value, -9.0);

		let position = param_handle(&inst, "pos");
		let (mut x, mut y) = (-9.0_f64, -9.0_f64);
		assert_eq!(
			(suite.param_get_derivative)(position, 0.0, &mut x, &mut y),
			status::ERR_UNSUPPORTED
		);
		assert_eq!([x, y], [-9.0, -9.0]);
	}

	let mut singular = quercus_node::keyframe::KeyframeTrack::default();
	singular.set_key(quercus_node::keyframe::Keyframe {
		time: quercus_core::Rational::new(0, 1),
		value: quercus_node::value::NodeValue::Float(0.0),
		interpolation: quercus_node::keyframe::Interpolation::Bezier,
		bezier_in: (0.0, 0.0),
		bezier_out: (1.0, 1.0),
	});
	singular.set_key(quercus_node::keyframe::Keyframe {
		time: quercus_core::Rational::new(1, 1),
		value: quercus_node::value::NodeValue::Float(1.0),
		interpolation: quercus_node::keyframe::Interpolation::Bezier,
		bezier_in: (-1.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	inst.params
		.find("opacity")
		.unwrap()
		.set_animation_track(Some(singular));
	unsafe {
		let mut value = -9.0_f64;
		assert_eq!(
			(suite.param_get_derivative)(opacity, 0.5, &mut value),
			status::ERR_VALUE
		);
		assert_eq!(value, -9.0);
	}
}

#[test]
fn hold_and_bezier_color_math_suite() {
	let (inst, _) = make_instance();
	let suite = suite_v1();
	let color = inst.params.find("color").unwrap();
	let mut hold = quercus_node::keyframe::KeyframeTrack::default();
	hold.set_key(quercus_node::keyframe::Keyframe {
		time: quercus_core::Rational::new(0, 1),
		value: quercus_node::value::NodeValue::Color([1.0, 2.0, 3.0, 1.0]),
		interpolation: quercus_node::keyframe::Interpolation::Hold,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	hold.set_key(quercus_node::keyframe::Keyframe {
		time: quercus_core::Rational::new(1, 1),
		value: quercus_node::value::NodeValue::Color([5.0, 6.0, 7.0, 1.0]),
		interpolation: quercus_node::keyframe::Interpolation::Linear,
		bezier_in: (0.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	color.set_animation_track(Some(hold));

	let rgba = inst.params.find("rgba").unwrap();
	let mut bezier = quercus_node::keyframe::KeyframeTrack::default();
	bezier.set_key(quercus_node::keyframe::Keyframe {
		time: quercus_core::Rational::new(0, 1),
		value: quercus_node::value::NodeValue::Color([0.0, 0.0, 0.0, 0.0]),
		interpolation: quercus_node::keyframe::Interpolation::Bezier,
		bezier_in: (0.0, 0.0),
		bezier_out: (1.0 / 3.0, 0.0),
	});
	bezier.set_key(quercus_node::keyframe::Keyframe {
		time: quercus_core::Rational::new(1, 1),
		value: quercus_node::value::NodeValue::Color([1.0, 2.0, 3.0, 4.0]),
		interpolation: quercus_node::keyframe::Interpolation::Bezier,
		bezier_in: (-1.0 / 3.0, 0.0),
		bezier_out: (0.0, 0.0),
	});
	rgba.set_animation_track(Some(bezier));

	let color_handle = param_handle(&inst, "color");
	let rgba_handle = param_handle(&inst, "rgba");
	unsafe {
		let (mut red, mut green, mut blue) = (-9.0_f64, -9.0_f64, -9.0_f64);
		assert_eq!(
			(suite.param_get_derivative)(color_handle, 0.5, &mut red, &mut green, &mut blue),
			status::OK
		);
		assert_eq!([red, green, blue], [0.0, 0.0, 0.0]);
		assert_eq!(
			(suite.param_get_integral)(color_handle, 0.25, 0.75, &mut red, &mut green, &mut blue),
			status::OK
		);
		assert_eq!([red, green, blue], [0.5, 1.0, 1.5]);

		let (mut red, mut green, mut blue, mut alpha) = (-9.0_f64, -9.0_f64, -9.0_f64, -9.0_f64);
		assert_eq!(
			(suite.param_get_derivative)(
				rgba_handle,
				0.5,
				&mut red,
				&mut green,
				&mut blue,
				&mut alpha
			),
			status::OK
		);
		for (actual, expected) in [red, green, blue, alpha]
			.into_iter()
			.zip([1.5, 3.0, 4.5, 6.0])
		{
			assert!(
				(actual - expected).abs() < 1e-6,
				"actual={actual}, expected={expected}"
			);
		}
		assert_eq!(
			(suite.param_get_integral)(
				rgba_handle,
				0.0,
				1.0,
				&mut red,
				&mut green,
				&mut blue,
				&mut alpha
			),
			status::OK
		);
		for (actual, expected) in [red, green, blue, alpha]
			.into_iter()
			.zip([0.5, 1.0, 1.5, 2.0])
		{
			assert!(
				(actual - expected).abs() < 1e-6,
				"actual={actual}, expected={expected}"
			);
		}
	}
}

#[test]
fn describe_define_and_get() {
	let desc = EffectDescriptor::new();
	let s = suite_v1();
	let handle = descriptor_handle(&desc);
	let t = cs("OfxParamTypeDouble");
	let n = cs("opacity");

	let mut ph: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!((s.param_define)(handle, t.as_ptr(), n.as_ptr(), &mut ph), 0);
	}
	assert!(!ph.is_null());
	assert_eq!(tag::kind(ph), tag::PARAM_DEF);

	// paramGetValue during describe: default value 0.0.
	let mut v = 99.0;
	unsafe {
		assert_eq!((s.param_get_value)(ph, &mut v), 0);
	}
	assert_eq!(v, 0.0);

	// set during describe → BadHandle (HS: verifyMagic fails for a descriptor).
	unsafe {
		assert_eq!((s.param_set_value)(ph, 42.0), status::ERR_BAD_HANDLE);
	}

	// paramGetHandle by name (props handle has the same value).
	let mut ph2: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.param_get_handle)(handle, n.as_ptr(), &mut ph2, std::ptr::null_mut()),
			0
		);
		assert_eq!(ph, ph2);
	}

	// Not found → ErrUnknown (HS:1758).
	let nope = cs("nope");
	unsafe {
		assert_eq!(
			(s.param_get_handle)(handle, nope.as_ptr(), &mut ph2, std::ptr::null_mut()),
			status::ERR_UNKNOWN
		);
	}

	// Undefined type → ErrUnsupported (HS:1704); parametric → allowed
	// (curve read/write goes through OfxParametricParameterSuite).
	let bad = cs("OfxParamTypeBogus");
	let par = cs("OfxParamTypeParametric");
	unsafe {
		assert_eq!(
			(s.param_define)(handle, bad.as_ptr(), n.as_ptr(), &mut ph2),
			status::ERR_UNSUPPORTED
		);
		assert_eq!(
			(s.param_define)(handle, par.as_ptr(), n.as_ptr(), &mut ph2),
			0
		);
	}
	assert_eq!(tag::kind(ph2), tag::PARAM_DEF);

	// paramDefine during instance phase → BadHandle.
	let (_inst, ih) = make_instance();
	unsafe {
		assert_eq!(
			(s.param_define)(ih, t.as_ptr(), n.as_ptr(), &mut ph2),
			status::ERR_BAD_HANDLE
		);
	}
}

#[test]
fn instance_get_set_variadic_roundtrip() {
	let (_inst, ih) = make_instance();
	let s = suite_v1();

	// Grab each parameter's handle.
	let mut gain: *mut c_void = std::ptr::null_mut();
	let mut opacity: *mut c_void = std::ptr::null_mut();
	let mut pos: *mut c_void = std::ptr::null_mut();
	let mut color: *mut c_void = std::ptr::null_mut();
	let mut enabled: *mut c_void = std::ptr::null_mut();
	let mut label: *mut c_void = std::ptr::null_mut();
	unsafe {
		for (n, out) in [
			("gain", &mut gain),
			("opacity", &mut opacity),
			("pos", &mut pos),
			("color", &mut color),
			("enabled", &mut enabled),
			("label", &mut label),
		] {
			let n = cs(n);
			let r = (s.param_get_handle)(ih, n.as_ptr(), out, std::ptr::null_mut());
			assert_eq!(r, 0, "gethandle {} failed: {}", n.to_str().unwrap(), r);
			assert_eq!(tag::kind(*out), tag::PARAM_INSTANCE);
		}
	}

	// Integer set/get.
	unsafe {
		assert_eq!((s.param_set_value)(gain, 7), 0);
	}
	let mut v = 0;
	unsafe {
		assert_eq!((s.param_get_value)(gain, &mut v), 0);
	}
	assert_eq!(v, 7);

	// Double2D.
	unsafe {
		assert_eq!((s.param_set_value)(pos, 1.5, -2.5), 0);
	}
	let (mut x, mut y) = (0.0, 0.0);
	unsafe {
		assert_eq!((s.param_get_value)(pos, &mut x, &mut y), 0);
	}
	assert_eq!((x, y), (1.5, -2.5));

	// RGB.
	unsafe {
		assert_eq!((s.param_set_value)(color, 0.1, 0.2, 0.3), 0);
	}
	let (mut r, mut g, mut b) = (0.0, 0.0, 0.0);
	unsafe {
		assert_eq!((s.param_get_value)(color, &mut r, &mut g, &mut b), 0);
	}
	assert_eq!((r, g, b), (0.1, 0.2, 0.3));

	// Boolean (int 0/1).
	unsafe {
		assert_eq!((s.param_set_value)(enabled, 1), 0);
	}
	let mut e = 0;
	unsafe {
		assert_eq!((s.param_get_value)(enabled, &mut e), 0);
	}
	assert_eq!(e, 1);

	// String: after set, get returns the interior pointer.
	let hello = cs("hello");
	unsafe {
		assert_eq!((s.param_set_value)(label, hello.as_ptr()), 0);
	}
	let mut p: *mut c_char = std::ptr::null_mut();
	unsafe {
		assert_eq!((s.param_get_value)(label, &mut p), 0);
		assert_eq!(CStr::from_ptr(p).to_bytes(), b"hello");
	}

	// Fresh parameter has 0 keys / BadIndex / Failed(-1).
	let mut nkeys = u32::MAX;
	unsafe {
		assert_eq!((s.param_get_num_keys)(pos, &mut nkeys), 0);
		assert_eq!(nkeys, 0);
		let mut kt = 0.0;
		assert_eq!(
			(s.param_get_key_time)(pos, 0, &mut kt),
			status::ERR_BAD_INDEX
		);
		let mut ki = 0;
		assert_eq!(
			(s.param_get_key_index)(pos, 1.0, 0, &mut ki),
			status::FAILED
		);
		assert_eq!(ki, -1);
	}

	// AtTime writes a keyframe at 12.0 on animatable opacity and updates current value.
	let mut v2 = 0.0;
	unsafe {
		assert_eq!((s.param_get_value_at_time)(opacity, 12.0, &mut v2), 0);
		assert_eq!(v2, 0.0);
		assert_eq!((s.param_set_value_at_time)(opacity, 12.0, 0.75), 0);
		assert_eq!((s.param_get_num_keys)(opacity, &mut nkeys), 0);
		assert_eq!(nkeys, 1);
		let mut kt = 0.0;
		assert_eq!((s.param_get_key_time)(opacity, 0, &mut kt), 0);
		assert!((kt - 12.0).abs() < 1e-6);
	}
	let mut v3 = 0.0;
	unsafe {
		assert_eq!((s.param_get_value)(opacity, &mut v3), 0);
	}
	assert_eq!(v3, 0.75);

	// A single-key track is constant: zero derivative and constant integral.
	let mut dv = 0.0;
	unsafe {
		assert_eq!((s.param_get_derivative)(opacity, 1.0, &mut dv), status::OK);
		assert_eq!(dv, 0.0);
		assert_eq!(
			(s.param_get_integral)(opacity, 0.0, 1.0, &mut dv),
			status::OK
		);
		assert_eq!(dv, 0.75);
	}

	// editBegin/End, deleteKey(s), copy.
	unsafe {
		assert_eq!((s.param_edit_begin)(ih, std::ptr::null()), 0);
		assert_eq!((s.param_edit_end)(ih), 0);
		assert_eq!((s.param_delete_key)(opacity, 1.0), status::ERR_BAD_INDEX);
		assert_eq!((s.param_delete_key)(opacity, 12.0), 0);
		assert_eq!((s.param_delete_all_keys)(opacity), 0);
		assert_eq!((s.param_copy)(opacity, opacity, 1.0, std::ptr::null()), 0);
	}
}

/// paramSetValue -> instanceChanged write-back (C++ paramChangedByPlugin):
/// once the instance is bound to a node, a plugin-side value change locates
/// the instance through PARAM_OWNER, notify_instance_changed produces an undo
/// command and immediately redoes it — the node input is the new value.
static PARAM_ACTIONS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

unsafe extern "C" fn entry_record_param_actions(
	action: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	let action = unsafe { CStr::from_ptr(action) }.to_string_lossy();
	if matches!(
		action.as_ref(),
		crate::host::ACTION_BEGIN_INSTANCE_CHANGED
			| crate::host::ACTION_INSTANCE_CHANGED
			| crate::host::ACTION_END_INSTANCE_CHANGED
			| crate::host::ACTION_BEGIN_INSTANCE_EDIT
			| crate::host::ACTION_END_INSTANCE_EDIT
	) {
		PARAM_ACTIONS
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.push(action.into_owned());
	}
	status::OK
}

fn take_param_actions() -> Vec<String> {
	std::mem::take(&mut *PARAM_ACTIONS.lock().unwrap_or_else(|e| e.into_inner()))
}

#[test]
fn param_set_value_brackets_single_and_batched_changes() {
	// Both callbacks record into PARAM_ACTIONS until take_param_actions drains it.
	let _undo_guard = UNDO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let (inst, ih) = make_instance_with_entry(entry_record_param_actions);
	let inst_props = &inst.props as *const PropertySet as usize;
	for name in ["gain", "opacity"] {
		let param = inst.params.find(name).unwrap();
		register_param_owner(&param.props as *const PropertySet as usize, &inst);
	}
	let s = suite_v1();
	let mut gain = std::ptr::null_mut();
	let mut opacity = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.param_get_handle)(ih, cs("gain").as_ptr(), &mut gain, std::ptr::null_mut()),
			0
		);
		assert_eq!(
			(s.param_get_handle)(
				ih,
				cs("opacity").as_ptr(),
				&mut opacity,
				std::ptr::null_mut()
			),
			0
		);
		assert_eq!((s.param_set_value)(gain, 1_i32), 0);
	}
	assert_eq!(
		take_param_actions(),
		vec![
			crate::host::ACTION_BEGIN_INSTANCE_CHANGED,
			crate::host::ACTION_INSTANCE_CHANGED,
			crate::host::ACTION_END_INSTANCE_CHANGED,
		]
	);

	{
		let _batch = inst
			.instance_changed_scope(ChangeReason::PluginEdited)
			.expect("batch scope");
		unsafe {
			assert_eq!((s.param_set_value)(gain, 2_i32), 0);
			assert_eq!((s.param_set_value)(opacity, 1.5_f64), 0);
		}
	}
	assert_eq!(
		take_param_actions(),
		vec![
			crate::host::ACTION_BEGIN_INSTANCE_CHANGED,
			crate::host::ACTION_INSTANCE_CHANGED,
			crate::host::ACTION_INSTANCE_CHANGED,
			crate::host::ACTION_END_INSTANCE_CHANGED,
		]
	);
	unregister_params_of(inst_props);
}

static IN_CHANGE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static RECURSIVE_INSTANCE_CHANGED: std::sync::atomic::AtomicUsize =
	std::sync::atomic::AtomicUsize::new(0);

unsafe extern "C" fn entry_recursive_param_change(
	action: *const c_char,
	handle: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> c_int {
	if unsafe { CStr::from_ptr(action) }.to_bytes()
		!= crate::host::ACTION_INSTANCE_CHANGED.as_bytes()
	{
		return status::OK;
	}
	if IN_CHANGE.swap(true, std::sync::atomic::Ordering::SeqCst) {
		return status::FAILED;
	}
	RECURSIVE_INSTANCE_CHANGED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
	let s = suite_v1();
	let mut gain = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.param_get_handle)(
				handle as *mut c_void,
				cs("gain").as_ptr(),
				&mut gain,
				std::ptr::null_mut()
			),
			0
		);
		assert_eq!((s.param_set_value)(gain, 7_i32), 0);
		IN_CHANGE.store(false, std::sync::atomic::Ordering::SeqCst);
	}
	status::OK
}

#[test]
fn recursive_param_change_does_not_reenter_instance_changed() {
	RECURSIVE_INSTANCE_CHANGED.store(0, std::sync::atomic::Ordering::SeqCst);
	let (inst, ih) = make_instance_with_entry(entry_recursive_param_change);
	let inst_props = &inst.props as *const PropertySet as usize;
	let param = inst.params.find("gain").unwrap();
	register_param_owner(&param.props as *const PropertySet as usize, &inst);
	let s = suite_v1();
	let mut gain = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.param_get_handle)(ih, cs("gain").as_ptr(), &mut gain, std::ptr::null_mut()),
			0
		);
		assert_eq!((s.param_set_value)(gain, 5_i32), 0);
	}
	assert_eq!(
		RECURSIVE_INSTANCE_CHANGED.load(std::sync::atomic::Ordering::SeqCst),
		2 // original edit and the queued update, never on the same call stack
	);
	assert!(matches!(
		inst.params.find("gain").unwrap().get(),
		ParamValue::Int([7, _, _], 1)
	));
	unregister_params_of(inst_props);
}

// These callbacks share the process-wide undo stack.
static UNDO_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn set_value_writes_back_to_bound_node() {
	let _undo_guard = UNDO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	quercus_undo::global::clear().unwrap();
	let (inst, ih) = make_instance_with_entry(entry_record_param_actions);
	let s = suite_v1();
	let mut gain: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.param_get_handle)(ih, cs("gain").as_ptr(), &mut gain, std::ptr::null_mut()),
			0
		);
	}

	// Host-side registration: param → instance (production does this in the createInstance path),
	// instance → quercusnode node (done at facade assembly time).
	let project = quercus_node::project::Project::new();
	let node_id = {
		let mut guard = project.lock().unwrap_or_else(|e| e.into_inner());
		let id = guard.graph.add_node(
			quercus_node::node::NodeCore::empty(),
			Box::new(quercus_node::nodes::EmptyBehavior),
		);
		guard
			.graph
			.get_mut(id)
			.unwrap()
			.core
			.add_input(quercus_node::input::Input::new(
				"gain",
				quercus_node::value::ValueType::Int,
				quercus_node::value::NodeValue::Int(0),
			));
		id
	};
	let identity = crate::node::register_node(project.clone(), node_id);
	inst.bind_node(identity as usize);
	let param_addr = tag::strip(gain) as usize;
	register_param_owner(param_addr, &inst);

	take_param_actions();
	let base_undo = quercus_undo::global::count().unwrap();
	let edit_session = inst.instance_edit_scope().expect("interactive edit");
	unsafe {
		assert_eq!((s.param_edit_begin)(ih, std::ptr::null()), 0);
		assert_eq!((s.param_set_value)(gain, 5_i32), 0);
		assert_eq!((s.param_set_value)(gain, 6_i32), 0);
		assert_eq!((s.param_edit_end)(ih), 0);
	}
	edit_session.finish().expect("interactive edit closes");
	assert_eq!(
		take_param_actions(),
		vec![
			crate::host::ACTION_BEGIN_INSTANCE_EDIT,
			crate::host::ACTION_BEGIN_INSTANCE_CHANGED,
			crate::host::ACTION_INSTANCE_CHANGED,
			crate::host::ACTION_END_INSTANCE_CHANGED,
			crate::host::ACTION_BEGIN_INSTANCE_CHANGED,
			crate::host::ACTION_INSTANCE_CHANGED,
			crate::host::ACTION_END_INSTANCE_CHANGED,
			crate::host::ACTION_END_INSTANCE_EDIT,
		]
	);
	assert_eq!(quercus_undo::global::count().unwrap(), base_undo + 1);
	let stored = project
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.graph
		.get(node_id)
		.unwrap()
		.core
		.standard_value("gain", -1);
	assert_eq!(
		stored,
		quercus_node::value::NodeValue::Int(6),
		"plugin value change must write back to node input via instanceChanged"
	);
	quercus_undo::global::undo().unwrap();
	assert_eq!(
		project
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.graph
			.get(node_id)
			.unwrap()
			.core
			.standard_value("gain", -1),
		quercus_node::value::NodeValue::Int(0)
	);
	quercus_undo::global::redo().unwrap();
	assert_eq!(
		project
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.graph
			.get(node_id)
			.unwrap()
			.core
			.standard_value("gain", -1),
		quercus_node::value::NodeValue::Int(6)
	);
	use quercus_node::value::{NodeValue, ValueType};
	project
		.lock()
		.unwrap()
		.graph
		.get_mut(node_id)
		.unwrap()
		.core
		.add_input(quercus_node::input::Input::new(
			"blob",
			ValueType::Binary,
			NodeValue::Binary(vec![]),
		));
	let param = inst.params.find("blob").unwrap();
	register_param_owner(tag::strip(param_handle(&inst, "blob")) as usize, &inst);
	let bytes = vec![0, 255, 0, 3];
	set_and_notify(param, ParamValue::Bytes(bytes.clone())).unwrap();
	let read = || {
		project
			.lock()
			.unwrap()
			.graph
			.get(node_id)
			.unwrap()
			.core
			.standard_value("blob", -1)
	};
	assert_eq!(read(), NodeValue::Binary(bytes.clone()));
	quercus_undo::global::undo().unwrap();
	assert_eq!(read(), NodeValue::Binary(vec![]));
	quercus_undo::global::redo().unwrap();
	let fresh = ParamInstance::from_def(ParamDef::new("blob", crate::param::TYPE_BYTES));
	assert_eq!(
		fresh.value_from_node_value(&read()),
		Some(ParamValue::Bytes(bytes))
	);
	unregister_params_of(&inst.props as *const PropertySet as usize);
	crate::node::unregister_node(identity);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn callback_failure_is_a_post_commit_error_without_local_rollback() {
	unsafe extern "C" fn fail_changed(
		action: *const c_char,
		_: *const c_void,
		_: *mut c_void,
		_: *mut c_void,
	) -> c_int {
		if !action.is_null()
			&& unsafe { std::ffi::CStr::from_ptr(action) }.to_bytes()
				== crate::host::ACTION_INSTANCE_CHANGED.as_bytes()
		{
			status::FAILED
		} else {
			status::OK
		}
	}

	let _undo_guard = UNDO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	quercus_undo::global::clear().unwrap();
	let (mut inst, ih) = make_instance();
	Arc::get_mut(&mut inst).unwrap().plugin =
		plugin_with_entry(EffectDescriptor::new(), fail_changed);
	let s = suite_v1();
	let mut gain: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.param_get_handle)(ih, cs("gain").as_ptr(), &mut gain, std::ptr::null_mut()),
			0
		);
	}
	let project = quercus_node::project::Project::new();
	let node_id = {
		let mut guard = project.lock().unwrap();
		let id = guard.graph.add_node(
			quercus_node::node::NodeCore::empty(),
			Box::new(quercus_node::nodes::EmptyBehavior),
		);
		guard
			.graph
			.get_mut(id)
			.unwrap()
			.core
			.add_input(quercus_node::input::Input::new(
				"gain",
				quercus_node::value::ValueType::Int,
				quercus_node::value::NodeValue::Int(0),
			));
		id
	};
	let identity = crate::node::register_node(project.clone(), node_id);
	inst.bind_node(identity as usize);
	register_param_owner(tag::strip(gain) as usize, &inst);

	let history = quercus_undo::global::count().unwrap();
	unsafe {
		assert_eq!((s.param_set_value)(gain, 5), status::FAILED);
	}
	assert_eq!(
		inst.params.find("gain").unwrap().get(),
		ParamValue::Int([5, 0, 0], 1)
	);
	assert_eq!(
		project
			.lock()
			.unwrap()
			.graph
			.get(node_id)
			.unwrap()
			.core
			.standard_value("gain", -1),
		quercus_node::value::NodeValue::Int(5)
	);
	assert_eq!(quercus_undo::global::count().unwrap(), history + 1);

	unregister_params_of(&inst.props as *const PropertySet as usize);
	crate::node::unregister_node(identity);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn bound_node_keyframe_ops_types_undo_and_errors() {
	let _undo_guard = UNDO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	quercus_undo::global::clear().unwrap();

	let desc = EffectDescriptor::new();
	let s = suite_v1();
	let dhandle = descriptor_handle(&desc);
	unsafe {
		for (t, n) in [
			("OfxParamTypeDouble", "opacity"),
			("OfxParamTypeDouble", "opacityCopy"),
			("OfxParamTypeDouble", "staticDouble"),
			("OfxParamTypeInteger", "gain"),
			("OfxParamTypeDouble2D", "pos"),
			("OfxParamTypeRGB", "color"),
			("OfxParamTypeBoolean", "enabled"),
			("OfxParamTypeString", "label"),
			("OfxParamTypeParametric", "curve"),
			("OfxParamTypePushButton", "btn"),
		] {
			let tc = cs(t);
			let nc = cs(n);
			let mut ph: *mut c_void = std::ptr::null_mut();
			assert_eq!(
				(s.param_define)(dhandle, tc.as_ptr(), nc.as_ptr(), &mut ph),
				0
			);
		}
	}
	let params = ParamSetInstance {
		params: desc
			.params
			.iter()
			.map(|d| Box::new(ParamInstance::from_def((**d).clone())))
			.collect(),
	};
	params
		.find("staticDouble")
		.unwrap()
		.props
		.set_one(crate::param::P_ANIMATES, crate::property::Value::Int(0));

	let plugin = dummy_plugin(desc);
	let inst = Arc::new(Instance {
		props: PropertySet::new(),
		plugin,
		context: "OfxImageEffectContextFilter".into(),
		params,
		clips: vec![],
		node_identity: std::sync::atomic::AtomicUsize::new(0),
		destroyed: std::sync::atomic::AtomicBool::new(false),
		sequence_range: std::sync::Mutex::new(None),
		creation_project: Default::default(),
		cuda_sequence: std::sync::Mutex::new(None),
		progress_cb: std::sync::Mutex::new(None),
		cancel: std::sync::atomic::AtomicBool::new(false),
		edit: std::sync::Mutex::new(crate::instance::EditTransaction::new()),
		lifecycle: std::sync::Mutex::new(crate::instance::LifecycleState::new()),
		render_lock: std::sync::Mutex::new(()),
		interact: std::sync::Mutex::new(None),
	});
	let ih = instance_handle(&inst);

	let project = quercus_node::project::Project::new();
	let node_id = {
		use quercus_node::input::Input;
		use quercus_node::value::{NodeValue as NV, ValueType as VT};
		let mut guard = project.lock().unwrap_or_else(|e| e.into_inner());
		let id = guard.graph.add_node(
			quercus_node::node::NodeCore::empty(),
			Box::new(quercus_node::nodes::EmptyBehavior),
		);
		let core = &mut guard.graph.get_mut(id).unwrap().core;
		core.add_input(Input::new("opacity", VT::Float, NV::Float(0.0)));
		core.add_input(Input::new("opacityCopy", VT::Float, NV::Float(0.0)));
		core.add_input(Input::new("staticDouble", VT::Float, NV::Float(0.5)));
		core.add_input(Input::new("gain", VT::Int, NV::Int(0)));
		core.add_input(Input::new("pos", VT::Vec2, NV::Vec2([0.0, 0.0])));
		core.add_input(Input::new(
			"color",
			VT::Color,
			NV::Color([0.0, 0.0, 0.0, 1.0]),
		));
		core.add_input(Input::new("enabled", VT::Boolean, NV::Boolean(false)));
		core.add_input(Input::new("label", VT::Text, NV::Text(String::new())));
		id
	};
	let identity = crate::node::register_node(project.clone(), node_id);
	inst.bind_node(identity as usize);
	let inst_props = &inst.props as *const PropertySet as usize;
	for p in &inst.params.params {
		register_param_owner(&p.props as *const PropertySet as usize, &inst);
	}

	let handle = |name: &str| -> *mut c_void {
		let mut h: *mut c_void = std::ptr::null_mut();
		let n = cs(name);
		unsafe {
			assert_eq!(
				(s.param_get_handle)(ih, n.as_ptr(), &mut h, std::ptr::null_mut()),
				0
			);
		}
		h
	};
	let opacity = handle("opacity");
	let opacity_copy = handle("opacityCopy");
	let static_dbl = handle("staticDouble");
	let gain = handle("gain");
	let pos = handle("pos");
	let color = handle("color");
	let enabled = handle("enabled");
	let label = handle("label");
	let curve = handle("curve");
	let btn = handle("btn");

	let base_undo = quercus_undo::global::count().unwrap();

	// Group multiple keyframe writes across scalar/vector/color into ONE undo entry.
	unsafe {
		let grp_name = cs("Animate OFX params");
		assert_eq!((s.param_edit_begin)(ih, grp_name.as_ptr()), 0);
		assert_eq!((s.param_set_value_at_time)(opacity, 0.0, 0.0_f64), 0);
		assert_eq!((s.param_set_value_at_time)(opacity, 2.0, 1.0_f64), 0);
		assert_eq!((s.param_set_value_at_time)(opacity, 4.0, 0.0_f64), 0);
		assert_eq!((s.param_set_value_at_time)(gain, 0.0, 0_i32), 0);
		assert_eq!((s.param_set_value_at_time)(gain, 2.0, 10_i32), 0);
		assert_eq!((s.param_set_value_at_time)(pos, 0.0, 0.0_f64, 0.0_f64), 0);
		assert_eq!((s.param_set_value_at_time)(pos, 2.0, 10.0_f64, -4.0_f64), 0);
		assert_eq!(
			(s.param_set_value_at_time)(color, 0.0, 0.0_f64, 0.2_f64, 0.4_f64),
			0
		);
		assert_eq!(
			(s.param_set_value_at_time)(color, 2.0, 1.0_f64, 0.8_f64, 0.6_f64),
			0
		);
		assert_eq!((s.param_edit_end)(ih), 0);
	}
	assert_eq!(
		quercus_undo::global::count().unwrap(),
		base_undo + 1,
		"editBegin/End must collapse multiple keyframe writes into one undo entry"
	);
	assert!(matches!(
		inst.params
			.find("opacity")
			.unwrap()
			.props
			.get(crate::param::P_IS_ANIMATING, 0),
		Some(crate::property::Value::Int(1))
	));
	assert_eq!(
		inst.params
			.find("opacity")
			.unwrap()
			.animation_track()
			.map(|track| track.keys().len()),
		Some(3)
	);

	// Key count, times, neighbor search, and interpolated evaluation.
	unsafe {
		let mut n = u32::MAX;
		assert_eq!((s.param_get_num_keys)(opacity, &mut n), 0);
		assert_eq!(n, 3);
		let mut kt = -1.0;
		assert_eq!((s.param_get_key_time)(opacity, 1, &mut kt), 0);
		assert!((kt - 2.0).abs() < 1e-9);
		assert_eq!(
			(s.param_get_key_time)(opacity, 3, &mut kt),
			status::ERR_BAD_INDEX
		);
		assert_eq!(
			(s.param_get_key_time)(opacity, u32::MAX, &mut kt),
			status::ERR_BAD_INDEX
		);

		let mut idx = -99;
		assert_eq!((s.param_get_key_index)(opacity, 2.0, 0, &mut idx), 0);
		assert_eq!(idx, 1);
		assert_eq!((s.param_get_key_index)(opacity, 2.0, 1, &mut idx), 0);
		assert_eq!(idx, 2);
		assert_eq!((s.param_get_key_index)(opacity, 2.0, -1, &mut idx), 0);
		assert_eq!(idx, 0);
		assert_eq!(
			(s.param_get_key_index)(opacity, 1.0, 0, &mut idx),
			status::FAILED
		);
		assert_eq!(idx, -1);
		assert_eq!(
			(s.param_get_key_index)(opacity, 4.0, 1, &mut idx),
			status::FAILED
		);
		assert_eq!(idx, -1);

		let mut dv = 0.0_f64;
		assert_eq!((s.param_get_value_at_time)(opacity, -1.0, &mut dv), 0);
		assert!((dv - 0.0).abs() < 1e-9);
		assert_eq!((s.param_get_value_at_time)(opacity, 1.0, &mut dv), 0);
		assert!((dv - 0.5).abs() < 1e-9);
		assert_eq!((s.param_get_value_at_time)(opacity, 5.0, &mut dv), 0);
		assert!((dv - 0.0).abs() < 1e-9);

		// Integer parameters are discrete (hold previous key between keyframes,
		// matching `ValueType::Int::can_interpolate() == false`).
		let mut iv = -1;
		assert_eq!((s.param_get_value_at_time)(gain, 1.0, &mut iv), 0);
		assert_eq!(iv, 0);
		assert_eq!((s.param_get_value_at_time)(gain, 2.0, &mut iv), 0);
		assert_eq!(iv, 10);

		let (mut x, mut y) = (0.0_f64, 0.0_f64);
		assert_eq!((s.param_get_value_at_time)(pos, 1.0, &mut x, &mut y), 0);
		assert!((x - 5.0).abs() < 1e-9 && (y + 2.0).abs() < 1e-9);

		let (mut r, mut g, mut b) = (0.0_f64, 0.0_f64, 0.0_f64);
		assert_eq!(
			(s.param_get_value_at_time)(color, 1.0, &mut r, &mut g, &mut b),
			0
		);
		assert!((r - 0.5).abs() < 1e-9 && (g - 0.5).abs() < 1e-9 && (b - 0.5).abs() < 1e-9);
	}

	// Copy with range filter + time offset, and self-copy.
	unsafe {
		let range = crate::instance::OfxRangeD { min: 1.5, max: 4.5 };
		assert_eq!((s.param_copy)(opacity_copy, opacity, 1.0, &range), 0);
		let mut n = u32::MAX;
		assert_eq!((s.param_get_num_keys)(opacity_copy, &mut n), 0);
		assert_eq!(n, 2);
		let mut kt = 0.0;
		assert_eq!((s.param_get_key_time)(opacity_copy, 0, &mut kt), 0);
		assert!((kt - 3.0).abs() < 1e-9);
		assert_eq!((s.param_get_key_time)(opacity_copy, 1, &mut kt), 0);
		assert!((kt - 5.0).abs() < 1e-9);

		// Self-copy with offset 0.0 preserves keys.
		assert_eq!(
			(s.param_copy)(opacity_copy, opacity_copy, 0.0, std::ptr::null()),
			0
		);
		assert_eq!((s.param_get_num_keys)(opacity_copy, &mut n), 0);
		assert_eq!(n, 2);

		// Type mismatch -> ERR_VALUE.
		assert_eq!(
			(s.param_copy)(gain, opacity, 0.0, std::ptr::null()),
			status::ERR_VALUE
		);
	}

	// Delete single key + delete all keys, then undo/redo back.
	unsafe {
		assert_eq!((s.param_delete_key)(opacity, 2.0), 0);
		let mut n = u32::MAX;
		assert_eq!((s.param_get_num_keys)(opacity, &mut n), 0);
		assert_eq!(n, 2);
		assert_eq!((s.param_delete_key)(opacity, 2.0), status::ERR_BAD_INDEX);

		quercus_undo::global::undo().unwrap();
		assert_eq!((s.param_get_num_keys)(opacity, &mut n), 0);
		assert_eq!(n, 3);
		quercus_undo::global::redo().unwrap();
		assert_eq!((s.param_get_num_keys)(opacity, &mut n), 0);
		assert_eq!(n, 2);

		assert_eq!((s.param_delete_all_keys)(opacity), 0);
		assert_eq!((s.param_get_num_keys)(opacity, &mut n), 0);
		assert_eq!(n, 0);
	}
	assert!(inst
		.params
		.find("opacity")
		.unwrap()
		.animation_track()
		.is_none());
	assert!(matches!(
		inst.params
			.find("opacity")
			.unwrap()
			.props
			.get(crate::param::P_IS_ANIMATING, 0),
		Some(crate::property::Value::Int(0))
	));

	// Undo all steps back to base_undo: all node keyframe tracks cleared.
	while quercus_undo::global::count().unwrap() > base_undo && quercus_undo::global::can_undo() {
		if quercus_undo::global::index().unwrap() <= base_undo {
			break;
		}
		quercus_undo::global::undo().unwrap();
	}
	unsafe {
		let mut n = u32::MAX;
		assert_eq!((s.param_get_num_keys)(opacity, &mut n), 0);
		assert_eq!(n, 0);
		assert_eq!((s.param_get_num_keys)(gain, &mut n), 0);
		assert_eq!(n, 0);
	}

	// Non-animatable / static / unsupported types & invalid inputs never panic.
	unsafe {
		assert_eq!(
			(s.param_set_value_at_time)(enabled, 1.0, 1_i32),
			status::ERR_UNSUPPORTED
		);
		let hello = cs("hi");
		assert_eq!(
			(s.param_set_value_at_time)(label, 1.0, hello.as_ptr()),
			status::ERR_UNSUPPORTED
		);
		assert_eq!(
			(s.param_set_value_at_time)(static_dbl, 1.0, 2.0_f64),
			status::ERR_UNSUPPORTED
		);

		let mut n = u32::MAX;
		assert_eq!(
			(s.param_get_num_keys)(curve, &mut n),
			status::ERR_UNSUPPORTED
		);
		assert_eq!((s.param_get_num_keys)(btn, &mut n), status::ERR_UNSUPPORTED);
		assert_eq!(
			(s.param_get_value_at_time)(curve, 0.5, &mut n),
			status::ERR_UNSUPPORTED
		);
		assert_eq!(
			(s.param_set_value_at_time)(opacity, f64::NAN, 1.0_f64),
			status::ERR_VALUE
		);
		assert_eq!(
			(s.param_set_value_at_time)(opacity, f64::INFINITY, 1.0_f64),
			status::ERR_VALUE
		);
		assert_eq!(
			(s.param_set_value_at_time)(opacity, 1e12, 1.0_f64),
			status::ERR_VALUE
		);
		assert_eq!(
			(s.param_get_value_at_time)(opacity, 1e12, &mut 0.0_f64),
			status::ERR_VALUE
		);
		assert_eq!(
			(s.param_get_value_at_time)(opacity, f64::NAN, &mut 0.0_f64),
			status::ERR_VALUE
		);
		assert_eq!(
			(s.param_get_num_keys)(std::ptr::null_mut(), &mut n),
			status::ERR_BAD_HANDLE
		);
		assert_eq!(
			(s.param_get_derivative)(std::ptr::null_mut(), 0.0, &mut 0.0_f64),
			status::ERR_BAD_HANDLE
		);
		let mut integral = -1.0_f64;
		assert_eq!(
			(s.param_get_integral)(opacity, 0.0, 1.0, &mut integral),
			status::OK
		);
		assert!(integral.is_finite());
	}

	unregister_params_of(inst_props);
	crate::node::unregister_node(identity);
	quercus_undo::global::clear().unwrap();
}

#[test]
fn inspector_keys_use_project_seconds_and_inherit_nested_render_clock() {
	unsafe extern "C" fn edit(
		action: *const c_char,
		handle: *const c_void,
		_: *mut c_void,
		_: *mut c_void,
	) -> c_int {
		if unsafe { std::ffi::CStr::from_ptr(action) }.to_bytes()
			!= crate::host::ACTION_INSTANCE_CHANGED.as_bytes()
		{
			return status::REPLY_DEFAULT;
		}
		let suite = suite_v1();
		let mut param = std::ptr::null_mut();
		let result = unsafe {
			(suite.param_get_handle)(
				handle.cast_mut(),
				cs("opacity").as_ptr(),
				&mut param,
				std::ptr::null_mut(),
			)
		};
		if result != status::OK {
			return result;
		}
		unsafe { (suite.param_set_value_at_time)(param, 25., 0.75) }
	}
	let (mut instance, handle) = make_instance();
	let inst = Arc::get_mut(&mut instance).unwrap();
	inst.creation_project.frame_rate = 25.;
	Arc::get_mut(&mut inst.plugin).unwrap().entry = edit;
	let notify = || {
		inst.instance_changed(
			"opacity",
			crate::param::ChangeReason::UserEdited,
			0.,
			crate::instance::RenderScale { x: 1., y: 1. },
		)
		.unwrap()
	};
	notify();
	let _render = crate::suites::FrameClock::enter(50.).unwrap();
	notify();
	let suite = suite_v1();
	let mut param = std::ptr::null_mut();
	let mut key = 0.;
	unsafe {
		assert_eq!(
			(suite.param_get_handle)(
				handle,
				cs("opacity").as_ptr(),
				&mut param,
				std::ptr::null_mut()
			),
			status::OK
		);
		for (index, expected) in [(0, 25.), (1, 50.)] {
			assert_eq!(
				(suite.param_get_key_time)(param, index, &mut key),
				status::OK
			);
			assert_eq!(key, expected);
		}
	}
}
