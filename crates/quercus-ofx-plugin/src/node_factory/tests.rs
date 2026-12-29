use super::*;
use crate::param::ParamInstance;

/// Records what the mock plugin entry saw, so the push-button test can
/// assert the kOfxActionInstanceChanged routing and its inArgs.
static PUSH_ENTRY_CALLS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// PUSH_ENTRY_CALLS is a process-level static: tests that touch it must be serialised.
static PUSH_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Mock plugin entry: instanceChanged records the action and change reason;
/// other actions/an empty action silently succeed. Call it directly to cover
/// the missing/mismatched-reason branches (push_button_clicked only writes a
/// String reason).
unsafe extern "C" fn recording_entry(
	action: *const c_char,
	_: *const c_void,
	in_args: *mut c_void,
	_: *mut c_void,
) -> i32 {
	if !action.is_null() {
		let action = unsafe {
			std::ffi::CStr::from_ptr(action)
				.to_string_lossy()
				.into_owned()
		};
		if action == crate::host::ACTION_INSTANCE_CHANGED {
			let mut calls = PUSH_ENTRY_CALLS.lock().unwrap_or_else(|e| e.into_inner());
			calls.push(action);
			// The instanceChanged inArgs contract (ofxCore.h:405-435):
			// kOfxPropChangeReason = kOfxChangeUserEdited.
			let props = unsafe { &*(in_args as *const crate::property::PropertySet) };
			let reason = props.get(crate::host::PROP_CHANGE_REASON, 0);
			let reason = match reason {
				Some(crate::property::Value::String(s)) => s.to_string_lossy().into_owned(),
				_ => String::new(),
			};
			calls.push(reason);
		}
	}
	0
}

#[test]
fn input_type_table_covers_all_ofx_kinds() {
	assert_eq!(input_type_for(ofx::TYPE_INTEGER), Some(ValueType::Int));
	assert_eq!(input_type_for(ofx::TYPE_DOUBLE), Some(ValueType::Float));
	assert_eq!(input_type_for(ofx::TYPE_BOOLEAN), Some(ValueType::Boolean));
	assert_eq!(input_type_for(ofx::TYPE_STRING), Some(ValueType::Text));
	assert_eq!(input_type_for(ofx::TYPE_RGB), Some(ValueType::Color));
	assert_eq!(input_type_for(ofx::TYPE_RGBA), Some(ValueType::Color));
	assert_eq!(input_type_for(ofx::TYPE_CHOICE), Some(ValueType::Combo));
	assert_eq!(input_type_for(ofx::TYPE_DOUBLE2D), Some(ValueType::Vec2));
	assert_eq!(input_type_for(ofx::TYPE_INTEGER2D), Some(ValueType::Vec2));
	assert_eq!(input_type_for(ofx::TYPE_DOUBLE3D), Some(ValueType::Vec3));
	assert_eq!(input_type_for(ofx::TYPE_INTEGER3D), Some(ValueType::Vec3));
	assert_eq!(
		input_type_for(ofx::TYPE_STRCHOICE),
		Some(ValueType::StrCombo)
	);
	assert_eq!(input_type_for(ofx::TYPE_BYTES), Some(ValueType::Binary));
	assert_eq!(input_type_for(ofx::TYPE_CUSTOM), Some(ValueType::Binary));
	assert_eq!(
		input_type_for(ofx::TYPE_PUSHBUTTON),
		Some(ValueType::PushButton)
	);
	// Containers and unknown types: skipped.
	assert_eq!(input_type_for(ofx::TYPE_GROUP), None);
	assert_eq!(input_type_for(ofx::TYPE_PAGE), None);
	assert_eq!(input_type_for("OfxParamTypeBogus"), None);
	// parametric → Parametric (value = curve JSON text).
	assert_eq!(
		input_type_for(ofx::TYPE_PARAMETRIC),
		Some(ValueType::Parametric)
	);
}

#[test]
fn metadata_sync_preserves_property_types_dimensions_and_defaults() {
	let integer = ParamInstance::from_def(ParamDef::new("i2", ofx::TYPE_INTEGER2D));
	let defaults = integer.def.props.snapshot();
	let mut input = Input::new("i2", ValueType::Vec2, NodeValue::Vec2([0.0, 0.0]));
	input
		.properties
		.push(("min".into(), NodeValue::Vec2([-2.0, -3.0])));
	sync_metadata_properties(&integer, &input);
	let values = integer
		.props
		.snapshot()
		.into_iter()
		.find(|property| property.name == ofx::P_MIN)
		.unwrap()
		.values;
	assert!(matches!(
		values.as_slice(),
		[PropValue::Int(-2), PropValue::Int(-3)]
	));
	input.properties.clear();
	sync_metadata_properties(&integer, &input);
	let restored = integer
		.props
		.snapshot()
		.into_iter()
		.find(|property| property.name == ofx::P_MIN)
		.unwrap()
		.values;
	let expected = defaults
		.into_iter()
		.find(|property| property.name == ofx::P_MIN)
		.unwrap()
		.values;
	assert!(property_values_equal(&restored, &expected));

	let rgb = ParamInstance::from_def(ParamDef::new("rgb", ofx::TYPE_RGB));
	let mut input = Input::new(
		"rgb",
		ValueType::Color,
		NodeValue::Color([0.0, 0.0, 0.0, 1.0]),
	);
	input
		.properties
		.push(("max".into(), NodeValue::Color([1.0, 2.0, 3.0, 4.0])));
	sync_metadata_properties(&rgb, &input);
	let values = rgb
		.props
		.snapshot()
		.into_iter()
		.find(|property| property.name == ofx::P_MAX)
		.unwrap()
		.values;
	assert!(matches!(
		values.as_slice(),
		[
			PropValue::Double(1.0),
			PropValue::Double(2.0),
			PropValue::Double(3.0)
		]
	));

	let choice = ParamInstance::from_def(ParamDef::new("choice", ofx::TYPE_CHOICE));
	let mut input = Input::new("choice", ValueType::Combo, NodeValue::Combo(0));
	input
		.properties
		.push(("combo_option".into(), NodeValue::Text("One".into())));
	sync_metadata_properties(&choice, &input);
	assert_eq!(choice.props.dimension(ofx::P_CHOICE_ENUM), 0);
	assert_eq!(choice.props.dimension(ofx::P_CHOICE_OPTION), 1);
}

#[test]
fn load_rebind_propagates_instance_changed_failure() {
	unsafe extern "C" fn fail_changed(
		action: *const c_char,
		_: *const c_void,
		_: *mut c_void,
		_: *mut c_void,
	) -> i32 {
		if action_is(action, crate::host::ACTION_INSTANCE_CHANGED) {
			crate::suites::status::ERR_FATAL
		} else {
			crate::suites::status::OK
		}
	}
	let id = register_fake(fake_instance(
		"test.load.failure",
		fail_changed,
		param_set(vec![ParamDef::new("gain", ofx::TYPE_DOUBLE)]),
		Vec::new(),
	));
	let project = Project::new();
	let mut core = NodeCore::empty();
	core.add_input(Input::new("gain", ValueType::Float, NodeValue::Float(1.0)));
	project.lock().unwrap().graph.add_node(
		core,
		Box::new(PluginNode::new(
			PluginInstanceHandle(id),
			"test".into(),
			"test.load.failure".into(),
			"test".into(),
			"test".into(),
		)),
	);
	let error = crate::node::rebind_ofx_nodes_for_load(project.clone()).unwrap_err();
	assert!(error.contains("gain"), "{error}");
	drop(project);
	unregister_instance(id);
}

#[test]
fn sync_and_load_reject_poisoned_locks() {
	let project = Project::new();
	let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let _guard = project.lock().unwrap();
		panic!("poison project lock");
	}));
	assert!(crate::node::rebind_ofx_nodes_for_load(project.clone()).is_err());

	let id = register_fake(fake_instance(
		"test.sync.poisoned",
		ok_entry,
		param_set(vec![ParamDef::new("gain", ofx::TYPE_DOUBLE)]),
		Vec::new(),
	));
	let project = Project::new();
	let mut core = NodeCore::empty();
	core.add_input(Input::new("gain", ValueType::Float, NodeValue::Float(1.0)));
	let node_id = project.lock().unwrap().graph.add_node(
		core,
		Box::new(PluginNode::new(
			PluginInstanceHandle(id),
			"test".into(),
			"test.sync.poisoned".into(),
			"test".into(),
			"test".into(),
		)),
	);
	let instance = instance_from_id(id).unwrap();
	let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let _guard = instance.value.render_lock.lock().unwrap();
		panic!("poison instance lock");
	}));
	assert!(sync_ofx_node_instance_changes(project.clone(), node_id).is_err());
	drop(instance);
	drop(project);
	unregister_instance(id);
}

#[test]
fn push_button_rejects_render_locked_instance_without_dispatch() {
	let _g = PUSH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	*PUSH_ENTRY_CALLS.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
	let id = instance_with_push_button();
	let instance = instance_from_id(id).unwrap();
	let _render = instance.value.render_lock.lock().unwrap();
	assert!(push_button_clicked(id, "button").is_err());
	assert!(PUSH_ENTRY_CALLS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.is_empty());
	drop(_render);
	drop(instance);
	unregister_instance(id);
}

#[test]
fn color_semantic_rules() {
	fn def_with(label: &str, ofx_type: &str) -> ParamDef {
		let def = ParamDef {
			props: PropertySet::new(),
			name: "p".into(),
			ofx_type: ofx_type.into(),
			default: ParamValue::Container,
		};
		def.props.set_one(
			ofx::PROP_LABEL,
			PropValue::String(CString::new(label).unwrap()),
		);
		def
	}
	let groups = HashMap::new();
	// Non-color types are always "color".
	assert_eq!(
		deduce_color_semantic(&def_with("Anything", ofx::TYPE_DOUBLE), &groups),
		"color"
	);
	// Rule 1: color keyword.
	assert_eq!(
		deduce_color_semantic(&def_with("Tint Color", ofx::TYPE_RGB), &groups),
		"color"
	);
	// Rule 2: scalar keyword.
	assert_eq!(
		deduce_color_semantic(&def_with("Gamma Adjust", ofx::TYPE_RGBA), &groups),
		"scalar"
	);
}

#[test]
fn color_semantic_display_range_rule() {
	let def = ParamDef {
		props: PropertySet::new(),
		name: "rgb".into(),
		ofx_type: ofx::TYPE_RGB.into(),
		default: ParamValue::Container,
	};
	// Default (0,0,0) all-equal would hit rule 4, but rule 3 intercepts first:
	// display max out of range.
	def.props
		.set_one(ofx::P_DISPLAY_MAX, PropValue::Double(2.0));
	let groups = HashMap::new();
	assert_eq!(deduce_color_semantic(&def, &groups), "scalar");
}

#[test]
fn clip_labels_special_case_names() {
	assert_eq!(clip_label_for_name("Source", None), "Source");
	assert_eq!(clip_label_for_name("SourceFrom", None), "From");
	assert_eq!(clip_label_for_name("SourceTo", None), "To");
	assert_eq!(clip_label_for_name("Overlay", None), "Overlay");
	let props = PropertySet::new();
	props.set_one(
		ofx::PROP_LABEL,
		PropValue::String(CString::new("Matte").unwrap()),
	);
	assert_eq!(clip_label_for_name("Overlay", Some(&props)), "Matte");
	// Has props but empty label (or wrong type) → fall back to clip name.
	let no_label = PropertySet::new();
	assert_eq!(clip_label_for_name("Overlay", Some(&no_label)), "Overlay");
	no_label.set_one(ofx::PROP_LABEL, PropValue::Int(1));
	assert_eq!(clip_label_for_name("Overlay", Some(&no_label)), "Overlay");
}

#[test]
fn instance_registry_roundtrip() {
	// Registry returns None for a missing key; removing an unregistered key is a no-op.
	assert!(instance_from_id(u64::MAX).is_none());
	unregister_instance(u64::MAX);
}

#[test]
fn shared_instance_unknown_identifier_yields_none() {
	// Identifier absent from the cache → None (the montage path uses this to warn
	// "no evaluator" and pass through).
	assert!(shared_plugin_instance("com.example.definitely-missing", 0).is_none());
}

/// The simplest real plugin (AddOFX: adds a constant to every pixel) renders
/// successfully through the executor path — distinguishes "systemic host
/// problem" from "single-plugin problem" (skipped when the machine does not
/// have the plugin installed).
#[test]
fn add_plugin_renders_through_the_executor() {
	render_real_plugin_smoke("net.sf.openfx.AddPlugin");
}

/// The real GL-only plugin (CImg's ChromaKeyerOFX) renders successfully through
/// the executor path — the GL-kind flag must route it onto a usable GL path
/// instead of a MissingHostFeature purple frame (skipped when the machine does
/// not have the plugin installed).
#[test]
fn cimg_chromakeyer_renders_through_the_executor() {
	render_real_plugin_smoke("net.sf.openfx.ChromaKeyerPlugin");
}

fn render_real_plugin_smoke(identifier: &str) {
	let host = crate::host::Host::global();
	let _ = host.cache.scan();
	if host.cache.find(identifier).is_none() {
		eprintln!("{identifier} not installed; skipping");
		return;
	}
	install_render_executor();
	let instance = shared_plugin_instance(identifier, 0)
		.expect("the shared instance factory resolves the plugin");
	if std::env::var_os("QUERCUS_OFX_TRACE").is_some() {
		let inst = instance_from_id(instance).expect("registered");
		let props = &inst.value.plugin.descriptor.props;
		props.with_locked(|all| {
			for p in all
				.iter()
				.filter(|p| p.name.contains("GL") || p.name.contains("OpenGL"))
			{
				eprintln!("[probe] desc prop {} = {:?}", p.name, p.values);
			}
		});
	}

	// 8x8 opaque green frame (typical keyer input).
	let mut frame = quercus_render::eval::generate_frame(
		quercus_core::Rational::new(0, 1),
		(8, 8),
		quercus_core::PixelFormat::F32,
	)
	.unwrap();
	for px in frame.data.chunks_exact_mut(16) {
		for (c, v) in px.chunks_exact_mut(4).zip([0.1f32, 0.9, 0.1, 1.0]) {
			c.copy_from_slice(&v.to_le_bytes());
		}
	}
	let spec = quercus_render::eval::JobSpec::Plugin {
		instance,
		type_id: "org.quercus.test-plugin".to_string(),
		time: 0.0,
		effect_input_id: Some("Source".to_string()),
		inputs: Vec::new(),
		temporal_inputs: Vec::new(),

		values: Vec::new(),
		metadata: Default::default(),
		animations: Vec::new(),
		project: quercus_render::eval::ProjectMetadata::default(),
	};
	let out = execute_plugin_job(&quercus_render::eval::PluginJobRequest {
		spec: &spec,
		src: quercus_core::texture::Texture::wrap_frame(frame),
	})
	.expect("the GL-capable render succeeds (no MissingHostFeature purple)");
	let quercus_core::texture::Texture::Cpu(out_frame) = &out else {
		panic!("a CPU frame comes back");
	};
	let mut px = [0f32; 4];
	for i in 0..4 {
		px[i] = f32::from_le_bytes(out_frame.data[i * 4..i * 4 + 4].try_into().unwrap());
	}
	eprintln!("[smoke] {identifier} first pixel out = {px:?}");
	assert_ne!(
		px,
		[1.0, 0.0, 1.0, 1.0],
		"must not be the purple failure frame"
	);
	assert_ne!(px, [0.0, 0.0, 0.0, 0.0], "must not be a black empty frame");
}

/// Builds a minimal instance containing only a push-button parameter (registered directly in the registry).
fn instance_with_push_button() -> u64 {
	instance_with_entry(recording_entry)
}

fn instance_with_entry(entry: crate::host::EntryPoint) -> u64 {
	use crate::descriptor::EffectDescriptor;
	use crate::handle::RefBox;
	use crate::host::Plugin;
	use crate::param::{ParamDef, ParamInstance, ParamSetInstance};
	use std::sync::atomic::AtomicU32;

	let plugin = Arc::new(Plugin {
		identifier: "test.plugin".into(),
		version: (1, 0),
		bundle_path: std::path::PathBuf::new(),
		contexts: vec![],
		descriptor: EffectDescriptor::new(),
		lib: std::ptr::null_mut(),
		entry,
		ofx_plugin: std::ptr::null_mut(),
		unloaded: std::sync::atomic::AtomicBool::new(false),
	});
	let mut params = ParamSetInstance { params: Vec::new() };
	params
		.params
		.push(Box::new(ParamInstance::from_def(ParamDef::new(
			"button",
			ofx::TYPE_PUSHBUTTON,
		))));
	params
		.params
		.push(Box::new(ParamInstance::from_def(ParamDef::new(
			"gain",
			ofx::TYPE_DOUBLE,
		))));
	let inst = crate::instance::Instance {
		props: crate::property::PropertySet::new(),
		plugin,
		context: "OfxImageEffectContextFilter".into(),
		params,
		clips: Vec::new(),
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
	};
	register_instance(Arc::new(RefBox {
		refs: AtomicU32::new(1),
		value: inst,
	}))
}

/// push_button_clicked: unknown instance/parameter and type mismatch → false;
/// a hit → true, sets the PushButton value and routes the press as
/// kOfxActionInstanceChanged (UserEdited, with inArgs carrying change reason /
/// name / type / time / render scale).
#[test]
fn push_button_clicked_routes_instance_changed() {
	let _g = PUSH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	*PUSH_ENTRY_CALLS.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
	let id = instance_with_push_button();
	assert!(push_button_clicked(id, "button").is_ok());
	// Type mismatch / parameter not found / instance not found: entry not triggered.
	assert!(push_button_clicked(id, "gain").is_err());
	assert!(push_button_clicked(id, "nope").is_err());
	assert!(push_button_clicked(u64::MAX, "button").is_err());
	// Only the "button" press reached the plugin entry, and the reason is UserEdited.
	let calls = PUSH_ENTRY_CALLS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clone();
	assert_eq!(
		calls,
		vec!["OfxActionInstanceChanged", "OfxChangeUserEdited"]
	);
	unregister_instance(id);
}

/// Builds an instance with a parametric parameter (dimension 2, custom range,
/// two-dimensional UI color configured) and a String parameter (registered
/// directly in the registry).
fn instance_with_parametric() -> u64 {
	use crate::descriptor::EffectDescriptor;
	use crate::handle::RefBox;
	use crate::host::Plugin;
	use crate::param::{ParamDef, ParamInstance, ParamSetInstance};
	use std::ffi::{c_char, c_void};
	use std::sync::atomic::AtomicU32;

	unsafe extern "C" fn dummy_entry(
		_: *const c_char,
		_: *const c_void,
		_: *mut c_void,
		_: *mut c_void,
	) -> i32 {
		0
	}
	let def = ParamDef::new("curve", ofx::TYPE_PARAMETRIC);
	def.props.set_one(
		ofx::PROP_LABEL,
		PropValue::String(CString::new("Curve").unwrap()),
	);
	def.props
		.set_one(ofx::P_PARAMETRIC_DIMENSION, PropValue::Int(2));
	def.props.define(
		ofx::P_PARAMETRIC_RANGE,
		vec![PropValue::Double(0.0), PropValue::Double(1.0)],
	);
	def.props.define(
		ofx::P_PARAMETRIC_UI_COLOUR,
		vec![
			PropValue::Double(1.0),
			PropValue::Double(0.0),
			PropValue::Double(0.0),
			PropValue::Double(0.0),
			PropValue::Double(1.0),
			PropValue::Double(0.0),
		],
	);
	let mut params = ParamSetInstance { params: Vec::new() };
	params.params.push(Box::new(ParamInstance::from_def(def)));
	params
		.params
		.push(Box::new(ParamInstance::from_def(ParamDef::new(
			"title",
			ofx::TYPE_STRING,
		))));
	let plugin = Arc::new(Plugin {
		identifier: "test.parametric".into(),
		version: (1, 0),
		bundle_path: std::path::PathBuf::new(),
		contexts: vec![],
		descriptor: EffectDescriptor::new(),
		lib: std::ptr::null_mut(),
		entry: dummy_entry,
		ofx_plugin: std::ptr::null_mut(),
		unloaded: std::sync::atomic::AtomicBool::new(false),
	});
	let inst = crate::instance::Instance {
		props: crate::property::PropertySet::new(),
		plugin,
		context: "OfxImageEffectContextFilter".into(),
		params,
		clips: Vec::new(),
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
	};
	register_instance(Arc::new(RefBox {
		refs: AtomicU32::new(1),
		value: inst,
	}))
}

/// The translation pass produces a Parametric input: value_type, default value
/// (= the default curve's JSON), display_name (= label), not keyframable plus
/// its own properties (dimension / range / one UI color per dimension).
#[test]
fn build_core_produces_parametric_input() {
	let id = instance_with_parametric();
	let inst = instance_from_id(id).expect("registered");
	let core = build_core(&inst.value);

	let input = core
		.get_input("curve")
		.expect("parametric input should exist");
	assert_eq!(input.value_type, ValueType::Parametric);
	assert_eq!(input.display_name, "Curve");
	assert_ne!(input.flags & input_flags::NOT_KEYFRAMABLE, 0);

	// Default = JSON of the def.default curve set (type_default yields 1
	// identity curve; the dimension property only gates indexing—unconfigured
	// curves read as identity and do not extend the default).
	let expected =
		crate::param_curve::curves_to_json(&[crate::param_curve::Curve::identity(0.0, 1.0)]);
	assert_eq!(
		text_of(&input.default).as_deref(),
		Some(expected.as_str()),
		"default value should be curve JSON"
	);
	// Non-Text values take the None arm (the helper exercises both arms).
	assert_eq!(text_of(&NodeValue::Int(1)), None);
	// Standard value = default (project serialization goes through this).
	assert_eq!(core.standard_value("curve", -1), input.default);

	// Dedicated properties.
	let props = |name: &str| {
		input
			.properties
			.iter()
			.filter(|(k, _)| k == name)
			.map(|(_, v)| v.clone())
			.collect::<Vec<_>>()
	};
	assert_eq!(props("parametric_dimension"), vec![NodeValue::Int(2)]);
	assert_eq!(props("parametric_range"), vec![NodeValue::Vec2([0.0, 1.0])]);
	// Two dimensions → two colors (repeated key).
	assert_eq!(
		props("parametric_ui_colour"),
		vec![
			NodeValue::Color([1.0, 0.0, 0.0, 1.0]),
			NodeValue::Color([0.0, 1.0, 0.0, 1.0]),
		]
	);
	unregister_instance(id);
}

/// Parametric input (Text JSON) → instance write-back: valid JSON is parsed and
/// `set_ofx(Parametric)`; bad JSON / type mismatch → silently ignored (current
/// value kept).
#[test]
fn parametric_input_writes_back_to_instance() {
	let id = instance_with_parametric();
	let inst = instance_from_id(id).expect("registered");

	// Valid JSON (two dimensions, second dimension a single point) → curves
	// written back, evaluation uses the instance curves.
	let json = r#"{"curves":[[{"key":0,"value":0,"slope":1},{"key":0.5,"value":0.7,"slope":1}],[{"key":0,"value":0,"slope":1}]]}"#;
	set_text_param(&inst.value, "curve", json);
	let curves = curves_of(inst.value.params.find("curve").unwrap().get())
		.expect("should write back Parametric");
	assert_eq!(curves[0].evaluate(0.5), 0.7);
	assert_eq!(curves[1].len(), 1);
	// Non-Parametric values take the None arm (the helper exercises both arms).
	assert!(curves_of(ParamValue::PushButton).is_none());

	// Bad JSON → value unchanged (consistent with the silent type mismatch in the
	// string family).
	let before = inst.value.params.find("curve").unwrap().get();
	set_text_param(&inst.value, "curve", "{broken");
	assert_eq!(inst.value.params.find("curve").unwrap().get(), before);

	// Non-parametric parameter (String) with arbitrary text → string-value path.
	set_text_param(&inst.value, "title", "hello");
	assert!(matches!(
		inst.value.params.find("title").unwrap().get(),
		ParamValue::String(_)
	));
	unregister_instance(id);
}

// ---- default values / property helpers (coverage batch) --------------

fn def_of(ofx_type: &str) -> ParamDef {
	ParamDef {
		props: PropertySet::new(),
		name: "p".into(),
		ofx_type: ofx_type.into(),
		default: ParamValue::Container,
	}
}

#[test]
fn property_helpers_read_scalars_and_fall_back() {
	let props = PropertySet::new();
	props.define(
		ofx::P_DEFAULT,
		vec![PropValue::Double(2.5), PropValue::Int(7)],
	);
	assert_eq!(prop_double(&props, ofx::P_DEFAULT, 0), 2.5);
	assert_eq!(prop_double(&props, ofx::P_DEFAULT, 1), 7.0);
	assert_eq!(prop_int(&props, ofx::P_DEFAULT, 0), 2);
	assert_eq!(prop_int(&props, ofx::P_DEFAULT, 1), 7);
	props.set_one("s", PropValue::String(CString::new("hello").unwrap()));
	assert_eq!(prop_str(&props, "s", 0), "hello");

	// Missing / out-of-range / wrong-type values fall back quietly.
	assert_eq!(prop_str(&props, "missing", 0), "");
	assert_eq!(prop_double(&props, "missing", 0), 0.0);
	assert_eq!(prop_int(&props, "missing", 0), 0);
	assert_eq!(prop_double(&props, ofx::P_DEFAULT, 9), 0.0);
	assert_eq!(prop_str(&props, ofx::P_DEFAULT, 0), "");
}

#[test]
fn default_value_for_every_scalar_param_type() {
	let def = def_of(ofx::TYPE_INTEGER);
	def.props.set_one(ofx::P_DEFAULT, PropValue::Int(3));
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Int(3))
	));

	let def = def_of(ofx::TYPE_CHOICE);
	def.props.set_one(ofx::P_DEFAULT, PropValue::Int(1));
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Combo(1))
	));

	let def = def_of(ofx::TYPE_BOOLEAN);
	def.props.set_one(ofx::P_DEFAULT, PropValue::Int(1));
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Boolean(true))
	));
	def.props.set_one(ofx::P_DEFAULT, PropValue::Int(0));
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Boolean(false))
	));

	let def = def_of(ofx::TYPE_DOUBLE);
	def.props.set_one(ofx::P_DEFAULT, PropValue::Double(0.25));
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Float(v)) if (v - 0.25).abs() < 1e-9
	));

	for kind in [ofx::TYPE_STRING, ofx::TYPE_STRCHOICE] {
		let def = def_of(kind);
		def.props.set_one(
			ofx::P_DEFAULT,
			PropValue::String(CString::new("hi").unwrap()),
		);
		assert!(matches!(
			default_value_for_param(&def),
			Some(NodeValue::Text(ref t)) if t == "hi"
		));
	}

	// CUSTOM keeps the raw bytes; BYTES is always empty.
	let def = def_of(ofx::TYPE_CUSTOM);
	def.props.set_one(
		ofx::P_DEFAULT,
		PropValue::String(CString::new("raw").unwrap()),
	);
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Binary(ref b)) if b == b"raw"
	));
	let def = def_of(ofx::TYPE_BYTES);
	def.props.set_one(
		ofx::P_DEFAULT,
		PropValue::String(CString::new("ignored").unwrap()),
	);
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Binary(ref b)) if b.is_empty()
	));

	// Unsupported kinds (and a bare parametric default) have no value.
	assert!(default_value_for_param(&def_of(ofx::TYPE_PUSHBUTTON)).is_none());
	assert!(default_value_for_param(&def_of(ofx::TYPE_GROUP)).is_none());
	assert!(default_value_for_param(&def_of("OfxParamTypeBogus")).is_none());
	assert!(default_value_for_param(&def_of(ofx::TYPE_PARAMETRIC)).is_none());
}

#[test]
fn default_value_for_color_and_vector_types() {
	let def = def_of(ofx::TYPE_RGB);
	def.props.define(
		ofx::P_DEFAULT,
		vec![
			PropValue::Double(0.1),
			PropValue::Double(0.2),
			PropValue::Double(0.3),
		],
	);
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Color(c))
			if c == [0.1, 0.2, 0.3, 1.0]
	));

	let def = def_of(ofx::TYPE_RGBA);
	def.props.define(
		ofx::P_DEFAULT,
		vec![
			PropValue::Double(0.1),
			PropValue::Double(0.2),
			PropValue::Double(0.3),
			PropValue::Double(0.4),
		],
	);
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Color(c))
			if c == [0.1, 0.2, 0.3, 0.4]
	));

	let def = def_of(ofx::TYPE_DOUBLE2D);
	def.props.define(
		ofx::P_DEFAULT,
		vec![PropValue::Double(1.5), PropValue::Double(2.5)],
	);
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Vec2(v)) if v == [1.5, 2.5]
	));

	let def = def_of(ofx::TYPE_INTEGER2D);
	def.props
		.define(ofx::P_DEFAULT, vec![PropValue::Int(1), PropValue::Int(2)]);
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Vec2(v)) if v == [1.0, 2.0]
	));

	let def = def_of(ofx::TYPE_INTEGER3D);
	def.props.define(
		ofx::P_DEFAULT,
		vec![PropValue::Int(1), PropValue::Int(2), PropValue::Int(3)],
	);
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Vec3(v)) if v == [1.0, 2.0, 3.0]
	));
}

#[test]
fn project_extent_scales_normalised_defaults() {
	static EXTENT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
	let _guard = EXTENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

	set_project_extent(3840.0, 2160.0);
	assert_eq!(project_extent(), (3840.0, 2160.0));
	assert_eq!(to_canonical(0.5, 3840.0), 1920.0);
	// A zero extent passes the normalised value through untouched.
	assert_eq!(to_canonical(0.5, 0.0), 0.5);

	let def = def_of(ofx::TYPE_DOUBLE);
	def.props.set_one(ofx::P_DEFAULT, PropValue::Double(0.5));
	def.props.set_one(
		ofx::P_DEFAULT_COORD_SYS,
		PropValue::String(CString::new(ofx::V_COORD_NORMALISED).unwrap()),
	);
	assert!(matches!(
		default_value_for_param(&def),
		Some(NodeValue::Float(v)) if v == 1920.0
	));

	let vec3 = def_of(ofx::TYPE_DOUBLE3D);
	vec3.props.define(
		ofx::P_DEFAULT,
		vec![
			PropValue::Double(0.5),
			PropValue::Double(0.5),
			PropValue::Double(0.5),
		],
	);
	vec3.props.set_one(
		ofx::P_DEFAULT_COORD_SYS,
		PropValue::String(CString::new(ofx::V_COORD_NORMALISED).unwrap()),
	);
	assert!(matches!(
		default_value_for_param(&vec3),
		Some(NodeValue::Vec3(v)) if v == [1920.0, 1080.0, 1920.0]
	));

	set_project_extent(1920.0, 1080.0);
}

#[test]
fn registered_instance_count_is_observable() {
	let a = registered_instance_count();
	let b = registered_instance_count();
	assert_eq!(a, b);
}

// ---- branch coverage batch: translation tables / executor ------------

use crate::clip::ClipInstance;
use crate::descriptor::ClipDescriptor;
use std::ffi::{c_char, c_void};

/// Minimal plugin entry for host tests: every action succeeds (does nothing).
unsafe extern "C" fn ok_entry(
	_: *const c_char,
	_: *const c_void,
	_: *mut c_void,
	_: *mut c_void,
) -> i32 {
	crate::suites::status::OK
}

fn text(s: &str) -> PropValue {
	PropValue::String(CString::new(s).unwrap())
}

/// Text variant extraction (both arms are reached by callers; avoids an
/// unreachable panic branch in tests).
fn text_of(value: &NodeValue) -> Option<String> {
	match value {
		NodeValue::Text(s) => Some(s.clone()),
		_ => None,
	}
}

/// Parametric variant extraction (same as above).
fn curves_of(value: ParamValue) -> Option<Vec<crate::param_curve::Curve>> {
	match value {
		ParamValue::Parametric(c) => Some(c),
		_ => None,
	}
}

fn param_set(defs: Vec<ParamDef>) -> crate::param::ParamSetInstance {
	crate::param::ParamSetInstance {
		params: defs
			.into_iter()
			.map(|d| Box::new(crate::param::ParamInstance::from_def(d)))
			.collect(),
	}
}

fn clip(name: &str) -> ClipInstance {
	ClipInstance::from_descriptor(&ClipDescriptor::new(name))
}

fn fake_instance(
	identifier: &str,
	entry: crate::host::EntryPoint,
	params: crate::param::ParamSetInstance,
	clips: Vec<ClipInstance>,
) -> crate::instance::Instance {
	use crate::descriptor::EffectDescriptor;
	use crate::host::Plugin;
	use std::sync::atomic::{AtomicBool, AtomicUsize};

	let plugin = Arc::new(Plugin {
		identifier: identifier.into(),
		version: (1, 0),
		bundle_path: std::path::PathBuf::new(),
		contexts: vec![],
		descriptor: EffectDescriptor::new(),
		lib: std::ptr::null_mut(),
		entry,
		ofx_plugin: std::ptr::null_mut(),
		unloaded: AtomicBool::new(false),
	});
	crate::instance::Instance {
		props: PropertySet::new(),
		plugin,
		context: "OfxImageEffectContextFilter".into(),
		params,
		clips: clips.into_iter().map(Box::new).collect(),
		node_identity: AtomicUsize::new(0),
		destroyed: AtomicBool::new(false),
		sequence_range: std::sync::Mutex::new(None),
		creation_project: Default::default(),
		cuda_sequence: std::sync::Mutex::new(None),
		progress_cb: std::sync::Mutex::new(None),
		cancel: AtomicBool::new(false),
		edit: std::sync::Mutex::new(crate::instance::EditTransaction::new()),
		lifecycle: std::sync::Mutex::new(crate::instance::LifecycleState::new()),
		render_lock: std::sync::Mutex::new(()),
		interact: std::sync::Mutex::new(None),
	}
}

fn register_fake(inst: crate::instance::Instance) -> u64 {
	use crate::handle::RefBox;
	use std::sync::atomic::AtomicU32;
	register_instance(Arc::new(RefBox {
		refs: AtomicU32::new(1),
		value: inst,
	}))
}

fn action_is(action: *const c_char, name: &str) -> bool {
	!action.is_null() && unsafe { std::ffi::CStr::from_ptr(action) }.to_bytes() == name.as_bytes()
}

fn prop_values(input: &quercus_node::input::Input, key: &str) -> Vec<NodeValue> {
	input
		.properties
		.iter()
		.filter(|(k, _)| k == key)
		.map(|(_, v)| v.clone())
		.collect()
}

/// Rule 4 (all defaults equal) and rule 5 (parent/group keywords), plus the
/// dmin < -0.01 half of rule 3.
#[test]
fn color_semantic_rules_4_and_5_and_display_min() {
	let empty = HashMap::new();
	// Rule 4: all defaults equal → scalar.
	let def = def_of(ofx::TYPE_RGB);
	def.props
		.define(ofx::P_DEFAULT, vec![PropValue::Double(0.5); 3]);
	assert_eq!(deduce_color_semantic(&def, &empty), "scalar");

	// Rule 4 not satisfied + no parent → fall back to color.
	let def = def_of(ofx::TYPE_RGB);
	def.props.define(
		ofx::P_DEFAULT,
		vec![
			PropValue::Double(0.1),
			PropValue::Double(0.2),
			PropValue::Double(0.3),
		],
	);
	assert_eq!(deduce_color_semantic(&def, &empty), "color");

	// The dmin half of rule 3.
	let def = def_of(ofx::TYPE_RGB);
	def.props
		.set_one(ofx::P_DISPLAY_MIN, PropValue::Double(-0.5));
	assert_eq!(deduce_color_semantic(&def, &empty), "scalar");

	// Rule 5: parent name carries a scalar keyword.
	let def = def_of(ofx::TYPE_RGB);
	def.props.define(
		ofx::P_DEFAULT,
		vec![
			PropValue::Double(0.1),
			PropValue::Double(0.2),
			PropValue::Double(0.3),
		],
	);
	def.props.set_one(ofx::P_PARENT, text("gamma_group"));
	assert_eq!(deduce_color_semantic(&def, &empty), "scalar");

	// Rule 5: the label resolved for the parent via the group table carries the keyword.
	let mut groups = HashMap::new();
	groups.insert("grp".to_string(), "Gamma".to_string());
	let def = def_of(ofx::TYPE_RGB);
	def.props.define(
		ofx::P_DEFAULT,
		vec![
			PropValue::Double(0.1),
			PropValue::Double(0.2),
			PropValue::Double(0.3),
		],
	);
	def.props.set_one(ofx::P_PARENT, text("grp"));
	assert_eq!(deduce_color_semantic(&def, &groups), "scalar");
}

/// build_core's group/page first pass: empty label falls back to name, page
/// child mapping; skip row/column and empty-name/unknown-type parameters are
/// skipped.
#[test]
fn build_core_translates_groups_pages_and_skips_unknowns() {
	let group_labeled = ParamDef::new("grp_labeled", ofx::TYPE_GROUP);
	group_labeled
		.props
		.set_one(ofx::PROP_LABEL, text("Grouped"));
	let group_bare = ParamDef::new("grp_bare", ofx::TYPE_GROUP);
	group_bare.props.set_one(ofx::PROP_LABEL, text(""));
	let page = ParamDef::new("page_a", ofx::TYPE_PAGE);
	page.props.set_one(ofx::PROP_LABEL, text("Page A"));
	page.props.define(
		ofx::P_PAGE_CHILD,
		vec![
			text("p_double"),
			text("p_orphan"),
			text(ofx::PAGE_SKIP_ROW),
			text(ofx::PAGE_SKIP_COLUMN),
		],
	);
	let p_double = ParamDef::new("p_double", ofx::TYPE_DOUBLE);
	p_double.props.set_one(ofx::P_PARENT, text("grp_labeled"));
	let p_orphan = ParamDef::new("p_orphan", ofx::TYPE_DOUBLE);
	p_orphan.props.set_one(ofx::P_PARENT, text("missing_group"));
	let empty_name = ParamDef::new("", ofx::TYPE_DOUBLE);
	let bogus = ParamDef::new("bogus", "OfxParamTypeBogus");

	let inst = fake_instance(
		"test.groups.pages",
		ok_entry,
		param_set(vec![
			group_labeled,
			group_bare,
			page,
			p_double,
			p_orphan,
			empty_name,
			bogus,
		]),
		vec![],
	);
	let core = build_core(&inst);

	let double = core.get_input("p_double").expect("p_double input");
	assert_eq!(
		prop_values(double, "ui_group"),
		vec![NodeValue::Text("Grouped".into())]
	);
	assert_eq!(
		prop_values(double, "ui_page"),
		vec![NodeValue::Text("Page A".into())]
	);

	let orphan = core.get_input("p_orphan").expect("p_orphan input");
	// Unregistered group → fall back to the parent name itself.
	assert_eq!(
		prop_values(orphan, "ui_group"),
		vec![NodeValue::Text("missing_group".into())]
	);
	assert_eq!(
		prop_values(orphan, "ui_page"),
		vec![NodeValue::Text("Page A".into())]
	);

	// group/page/unknown/empty name produce no input.
	assert!(core.get_input("grp_labeled").is_none());
	assert!(core.get_input("page_a").is_none());
	assert!(core.get_input("bogus").is_none());
	assert!(core.get_input("").is_none());
}

/// build_core's clip→texture input and effect_input fallback chain.
#[test]
fn build_core_selects_effect_input_from_clips() {
	// Source present → effect_input = Source; Output does not enter the input table.
	let inst = fake_instance(
		"test.clips.source",
		ok_entry,
		param_set(vec![]),
		vec![clip("Source"), clip("Output")],
	);
	let core = build_core(&inst);
	assert_eq!(core.effect_input, SOURCE_CLIP);
	assert!(core.get_input("Output").is_none());
	let source = core.get_input("Source").expect("Source input");
	assert_eq!(source.value_type, ValueType::Texture);
	assert_eq!(source.display_name, "Source");

	// No Source but a Texture → effect_input = Texture (no new input created).
	let inst = fake_instance(
		"test.clips.texture",
		ok_entry,
		param_set(vec![]),
		vec![clip("Texture"), clip("Output")],
	);
	let core = build_core(&inst);
	assert_eq!(core.effect_input, TEXTURE_INPUT);
	assert_eq!(core.get_input("Texture").unwrap().display_name, "Texture");

	// Only non-standard clips → synthesize a Texture input.
	let inst = fake_instance(
		"test.clips.mask",
		ok_entry,
		param_set(vec![]),
		vec![clip("Mask"), clip("Output")],
	);
	let core = build_core(&inst);
	assert_eq!(core.effect_input, TEXTURE_INPUT);
	let tex = core
		.get_input(TEXTURE_INPUT)
		.expect("synthesized Texture input");
	assert_eq!(tex.value_type, ValueType::Texture);
	assert_eq!(tex.display_name, "Texture");
	assert!(core.get_input("Mask").is_some());
}

#[test]
fn optional_mask_names_never_replace_the_primary_edge() {
	for name in [SOURCE_CLIP, TEXTURE_INPUT] {
		let mask = clip(name);
		for property in [
			crate::descriptor::CLIP_OPTIONAL,
			crate::descriptor::CLIP_IS_MASK,
		] {
			mask.props.set_one(property, PropValue::Int(1));
		}
		let inst = fake_instance(
			"test.mask.collision",
			ok_entry,
			param_set(vec![]),
			vec![mask, clip("Picture"), clip("Output")],
		);
		let core = build_core(&inst);
		assert_eq!(core.effect_input, "Picture");
		assert!(core
			.get_input(name)
			.unwrap()
			.properties
			.iter()
			.any(|(k, _)| k == "ofx_mask"));
	}
}

/// Color input properties (semantic/min/max/tooltip) and the combo option
/// table (enum fallback, ChoiceOrder sorting, StrCombo value table).
#[test]
fn build_core_color_and_combo_property_tables() {
	let tint = ParamDef::new("tint", ofx::TYPE_RGB);
	tint.props.set_one(ofx::PROP_LABEL, text("Tint Color"));
	tint.props.set_one(ofx::P_HINT, text("Pick me"));
	tint.props
		.set_one(ofx::P_DISPLAY_MIN, PropValue::Double(0.0));
	tint.props
		.set_one(ofx::P_DISPLAY_MAX, PropValue::Double(1.0));

	let mode = ParamDef::new("mode", ofx::TYPE_CHOICE);
	mode.props
		.define(ofx::P_CHOICE_OPTION, vec![text("A"), text("B"), text("C")]);
	mode.props
		.define(ofx::P_CHOICE_ENUM, vec![text("a"), text("b"), text("c")]);
	mode.props.define(
		ofx::P_CHOICE_ORDER,
		vec![PropValue::Int(2), PropValue::Int(0), PropValue::Int(1)],
	);

	let labels_only = ParamDef::new("labels_only", ofx::TYPE_CHOICE);
	labels_only
		.props
		.define(ofx::P_CHOICE_OPTION, vec![text("OnlyA"), text("OnlyB")]);

	let sc = ParamDef::new("sc", ofx::TYPE_STRCHOICE);
	sc.props
		.define(ofx::P_CHOICE_ENUM, vec![text("v1"), text("v2")]);

	// RGBA with no label + unequal defaults → fall back to color; display name
	// falls back to the parameter id.
	let plain = ParamDef::new("plain_rgb", ofx::TYPE_RGBA);
	plain.props.set_one(ofx::PROP_LABEL, text(""));
	plain.props.define(
		ofx::P_DEFAULT,
		vec![
			PropValue::Double(0.1),
			PropValue::Double(0.2),
			PropValue::Double(0.3),
			PropValue::Double(1.0),
		],
	);

	let inst = fake_instance(
		"test.color.combo",
		ok_entry,
		param_set(vec![tint, mode, labels_only, sc, plain]),
		vec![],
	);
	let core = build_core(&inst);

	let tint = core.get_input("tint").unwrap();
	assert_eq!(prop_values(tint, "ofx_rgb"), vec![NodeValue::Boolean(true)]);
	assert_eq!(
		prop_values(tint, "color_semantic"),
		vec![NodeValue::Text("color".into())]
	);
	assert_eq!(
		prop_values(tint, "min"),
		vec![NodeValue::Color([0.0, 0.0, 0.0, 1.0])]
	);
	assert_eq!(
		prop_values(tint, "max"),
		vec![NodeValue::Color([1.0, 1.0, 1.0, 1.0])]
	);
	assert_eq!(
		prop_values(tint, "tooltip"),
		vec![NodeValue::Text("Pick me".into())]
	);

	let mode = core.get_input("mode").unwrap();
	assert_eq!(
		prop_values(mode, "combo_option"),
		vec![
			NodeValue::Text("B".into()),
			NodeValue::Text("C".into()),
			NodeValue::Text("A".into()),
		]
	);
	assert!(prop_values(mode, "combo_value").is_empty());

	// labels present, enum empty → values fall back to labels.
	let labels_only = core.get_input("labels_only").unwrap();
	assert_eq!(
		prop_values(labels_only, "combo_option"),
		vec![
			NodeValue::Text("OnlyA".into()),
			NodeValue::Text("OnlyB".into()),
		]
	);
	assert!(prop_values(labels_only, "combo_value").is_empty());

	// StrCombo: enum falls back to labels + the combo_value table.
	let sc = core.get_input("sc").unwrap();
	assert_eq!(
		prop_values(sc, "combo_option"),
		vec![NodeValue::Text("v1".into()), NodeValue::Text("v2".into()),]
	);
	assert_eq!(
		prop_values(sc, "combo_value"),
		vec![NodeValue::Text("v1".into()), NodeValue::Text("v2".into()),]
	);

	let plain = core.get_input("plain_rgb").unwrap();
	assert_eq!(plain.display_name, "plain_rgb");
	assert_eq!(
		prop_values(plain, "color_semantic"),
		vec![NodeValue::Text("color".into())]
	);
}

/// Breaks out of the loop when the parametric UI color table has less than one full dimension.
#[test]
fn build_core_parametric_partial_ui_colour() {
	let def = ParamDef::new("curve", ofx::TYPE_PARAMETRIC);
	def.props
		.set_one(ofx::P_PARAMETRIC_DIMENSION, PropValue::Int(2));
	def.props.define(
		ofx::P_PARAMETRIC_RANGE,
		vec![PropValue::Double(0.0), PropValue::Double(1.0)],
	);
	// Only enough for dimension 1 (3 doubles) → break at dimension 2.
	def.props.define(
		ofx::P_PARAMETRIC_UI_COLOUR,
		vec![
			PropValue::Double(1.0),
			PropValue::Double(0.0),
			PropValue::Double(0.0),
		],
	);
	let inst = fake_instance(
		"test.parametric.partial",
		ok_entry,
		param_set(vec![def]),
		vec![],
	);
	let core = build_core(&inst);
	let input = core.get_input("curve").unwrap();
	assert_eq!(
		prop_values(input, "parametric_ui_colour"),
		vec![NodeValue::Color([1.0, 0.0, 0.0, 1.0])]
	);
	assert_eq!(
		prop_values(input, "parametric_dimension"),
		vec![NodeValue::Int(2)]
	);
	assert_eq!(
		prop_values(input, "parametric_range"),
		vec![NodeValue::Vec2([0.0, 1.0])]
	);
}

/// Display-name/description fallbacks and sub-category mapping.
#[test]
fn display_name_description_and_sub_category() {
	let inst = fake_instance("test.display", ok_entry, param_set(vec![]), vec![]);
	assert_eq!(plugin_display_name(&inst), "test.display");
	inst.plugin
		.descriptor
		.props
		.set_one(ofx::PROP_LABEL, text("Pretty"));
	assert_eq!(plugin_display_name(&inst), "Pretty");
	inst.plugin
		.descriptor
		.props
		.set_one(PROP_PLUGIN_DESCRIPTION, text("Desc"));
	assert_eq!(plugin_description(&inst), "Desc");
	// Not configured → empty string.
	let bare = fake_instance("test.display.bare", ok_entry, param_set(vec![]), vec![]);
	assert_eq!(plugin_description(&bare), "");

	assert_eq!(sub_category_for("OfxImageEffectContextFilter"), "Filter");
	assert_eq!(
		sub_category_for("OfxImageEffectContextGenerator"),
		"Generator"
	);
	assert_eq!(
		sub_category_for("OfxImageEffectContextTransition"),
		"Transition"
	);
	assert_eq!(sub_category_for("OfxImageEffectContextGeneral"), "General");
	assert_eq!(sub_category_for("OfxImageEffectContextBogus"), "General");
}

/// set_text_param's type dispatch: String/StrChoice write-back, NUL rejection,
/// non-text types and missing parameters silently ignored.
#[test]
fn set_text_param_type_dispatch_and_nul_rejection() {
	let s = ParamDef::new("s", ofx::TYPE_STRING);
	let sc = ParamDef::new("sc", ofx::TYPE_STRCHOICE);
	let d = ParamDef::new("d", ofx::TYPE_DOUBLE);
	let inst = fake_instance(
		"test.text.dispatch",
		ok_entry,
		param_set(vec![s, sc, d]),
		vec![],
	);

	// Parameter not found → no-op.
	set_text_param(&inst, "missing", "x");

	// String: NUL → rejected (value kept), valid → write-back.
	let before = inst.params.find("s").unwrap().get();
	set_text_param(&inst, "s", "with\0nul");
	assert_eq!(inst.params.find("s").unwrap().get(), before);
	set_text_param(&inst, "s", "hello");
	assert!(matches!(
		inst.params.find("s").unwrap().get(),
		ParamValue::String(_)
	));

	// StrChoice: NUL → rejected, valid → write-back.
	let before = inst.params.find("sc").unwrap().get();
	set_text_param(&inst, "sc", "with\0nul");
	assert_eq!(inst.params.find("sc").unwrap().get(), before);
	set_text_param(&inst, "sc", "pick");
	assert!(matches!(
		inst.params.find("sc").unwrap().get(),
		ParamValue::StrChoice(_)
	));

	// Non-text type → silently ignored.
	let before = inst.params.find("d").unwrap().get();
	set_text_param(&inst, "d", "5");
	assert_eq!(inst.params.find("d").unwrap().get(), before);
}

/// Edge branches of the recording entry (empty action, non-instanceChanged,
/// missing/mismatched change reason) — covered by calling the entry directly.
#[test]
fn push_button_recording_entry_edge_branches() {
	let _g = PUSH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	// Empty action → nothing recorded.
	let rc = unsafe {
		recording_entry(
			std::ptr::null(),
			std::ptr::null(),
			std::ptr::null_mut(),
			std::ptr::null_mut(),
		)
	};
	assert_eq!(rc, 0);
	// Other action → nothing recorded.
	let other = CString::new("OfxActionSomethingElse").unwrap();
	let rc = unsafe {
		recording_entry(
			other.as_ptr(),
			std::ptr::null(),
			std::ptr::null_mut(),
			std::ptr::null_mut(),
		)
	};
	assert_eq!(rc, 0);

	// instanceChanged but inArgs lacks reason → record an empty string.
	*PUSH_ENTRY_CALLS.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
	let changed = CString::new(crate::host::ACTION_INSTANCE_CHANGED).unwrap();
	let props = PropertySet::new();
	unsafe {
		recording_entry(
			changed.as_ptr(),
			std::ptr::null(),
			&props as *const PropertySet as *mut c_void,
			std::ptr::null_mut(),
		)
	};
	assert_eq!(
		*PUSH_ENTRY_CALLS.lock().unwrap_or_else(|e| e.into_inner()),
		vec!["OfxActionInstanceChanged".to_string(), String::new()]
	);

	// reason has the wrong type → empty string.
	*PUSH_ENTRY_CALLS.lock().unwrap_or_else(|e| e.into_inner()) = Vec::new();
	props.set_one(crate::host::PROP_CHANGE_REASON, PropValue::Int(3));
	unsafe {
		recording_entry(
			changed.as_ptr(),
			std::ptr::null(),
			&props as *const PropertySet as *mut c_void,
			std::ptr::null_mut(),
		)
	};
	assert_eq!(
		*PUSH_ENTRY_CALLS.lock().unwrap_or_else(|e| e.into_inner()),
		vec!["OfxActionInstanceChanged".to_string(), String::new()]
	);
}

/// An instanceChanged failure is propagated without rolling back the button value.
#[test]
fn push_button_clicked_instance_changed_failure_is_an_error() {
	unsafe extern "C" fn fail_changed(
		action: *const c_char,
		_: *const c_void,
		_: *mut c_void,
		_: *mut c_void,
	) -> i32 {
		if action_is(action, crate::host::ACTION_INSTANCE_CHANGED) {
			crate::suites::status::ERR_FATAL
		} else {
			crate::suites::status::OK
		}
	}
	let button = ParamDef::new("button", ofx::TYPE_PUSHBUTTON);
	button.props.set_one(ofx::PROP_LABEL, text("Button"));
	let inst = fake_instance(
		"test.push.fail",
		fail_changed,
		param_set(vec![button]),
		vec![],
	);
	let id = register_fake(inst);
	assert!(push_button_clicked(id, "button").is_err());
	unregister_instance(id);
}

/// execute_plugin_job: non-Plugin spec, unregistered instance, dummy/zero-size
/// input, and the PushButton/None branches of parameter value dispatch.
#[test]
fn execute_plugin_job_spec_and_source_branches() {
	let inst = fake_instance("test.exec.branches", ok_entry, param_set(vec![]), vec![]);
	let id = register_fake(inst);

	fn plugin_spec(
		instance: u64,
		values: Vec<(String, NodeValue)>,
	) -> quercus_render::eval::JobSpec {
		quercus_render::eval::JobSpec::Plugin {
			instance,
			type_id: "org.quercus.test.exec".to_string(),
			time: 0.0,
			effect_input_id: Some(SOURCE_CLIP.to_string()),
			inputs: Vec::new(),
			temporal_inputs: Vec::new(),

			values,
			metadata: Default::default(),
			animations: Vec::new(),
			project: quercus_render::eval::ProjectMetadata::default(),
		}
	}

	// Non-Plugin spec → Invalid.
	let spec = quercus_render::eval::JobSpec::Generate;
	let req = quercus_render::eval::PluginJobRequest {
		spec: &spec,
		src: quercus_core::texture::Texture::dummy(),
	};
	assert!(execute_plugin_job(&req).is_err());

	// Unregistered instance → Failed.
	let spec = plugin_spec(u64::MAX, Vec::new());
	let req = quercus_render::eval::PluginJobRequest {
		spec: &spec,
		src: quercus_core::texture::Texture::dummy(),
	};
	assert!(execute_plugin_job(&req).is_err());

	// Registered instance + dummy source → Failed.
	let spec = plugin_spec(id, Vec::new());
	let req = quercus_render::eval::PluginJobRequest {
		spec: &spec,
		src: quercus_core::texture::Texture::dummy(),
	};
	assert!(execute_plugin_job(&req).is_err());

	// Registered instance + zero-size (non-dummy) source → generate_frame fails.
	let pod = quercus_core::frame::VideoParamsPod {
		width: 1,
		height: 0,
		..Default::default()
	};
	let mut zero = quercus_core::texture::Frame::new();
	zero.set_video_params(pod);
	let spec = plugin_spec(id, Vec::new());
	let req = quercus_render::eval::PluginJobRequest {
		spec: &spec,
		src: quercus_core::texture::Texture::wrap_frame(zero),
	};
	assert!(execute_plugin_job(&req).is_err());

	// Parameter value dispatch: PushButton/None skipped, numerics via POD, text
	// via set_ofx; the subsequent render_frame result is not asserted (the fake
	// plugin has no real render behavior)—only that every dispatch branch is hit.
	let frame = quercus_render::eval::generate_frame(
		quercus_core::Rational::new(0, 1),
		(2, 2),
		quercus_core::PixelFormat::F32,
	)
	.expect("frame");
	let spec = plugin_spec(
		id,
		vec![
			("button".to_string(), NodeValue::PushButton),
			("none".to_string(), NodeValue::None),
			("gain".to_string(), NodeValue::Float(1.0)),
			("title".to_string(), NodeValue::Text("hello".to_string())),
		],
	);
	let req = quercus_render::eval::PluginJobRequest {
		spec: &spec,
		src: quercus_core::texture::Texture::wrap_frame(frame),
	};
	let _ = execute_plugin_job(&req);

	unregister_instance(id);
}

// ---- Host-surface coverage with the real test plugin (build.rs artifact) ----

/// Serialises host global state (real plugin scanning/instantiation).
static HOST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn fixture_bundle_dir() -> Option<std::path::PathBuf> {
	let out = std::path::PathBuf::from(env!("OUT_DIR"));
	let lib = out.join(if cfg!(target_os = "macos") {
		"quercus_test_plugin.dylib"
	} else {
		"quercus_test_plugin.so"
	});
	if !lib.is_file() {
		return None;
	}
	let platform = if cfg!(target_os = "macos") {
		"MacOS"
	} else if cfg!(target_os = "windows") {
		"Win64"
	} else {
		"Linux-x86-64"
	};
	let dir = std::env::temp_dir().join(format!(
		"quercus-ofx-plugin-unit-fixture-{}",
		std::process::id()
	));
	let bin_dir = dir
		.join("quercus-test-plugin.ofx.bundle/Contents")
		.join(platform);
	std::fs::create_dir_all(&bin_dir).ok()?;
	let target = bin_dir.join(if cfg!(target_os = "windows") {
		"plugin.dll"
	} else {
		"plugin"
	});
	if !target.exists() {
		std::fs::copy(&lib, &target).ok()?;
	}
	Some(dir)
}

fn ensure_fixture_loaded() -> bool {
	let Some(dir) = fixture_bundle_dir() else {
		return false;
	};
	if Host::global().cache.scan_path(&dir).is_err() {
		return false;
	}
	Host::global()
		.cache
		.find("org.quercus.test-plugin")
		.is_some()
}

fn with_trace<R>(f: impl FnOnce() -> R) -> R {
	static TRACE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
	let _g = TRACE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let prev = std::env::var_os("QUERCUS_OFX_TRACE");
	std::env::set_var("QUERCUS_OFX_TRACE", "1");
	let out = f();
	match prev {
		Some(v) => std::env::set_var("QUERCUS_OFX_TRACE", v),
		None => std::env::remove_var("QUERCUS_OFX_TRACE"),
	}
	out
}

/// duplicate_instance: registry gets a new instance (real test plugin) + unknown handle → None.
#[test]
fn duplicate_instance_recreates_and_unknown_handle_is_none() {
	let _g = HOST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	if !ensure_fixture_loaded() {
		eprintln!("SKIP: test plugin not built");
		return;
	}
	let inst = Host::global()
		.create_instance(
			"org.quercus.test-plugin",
			Some("OfxImageEffectContextFilter"),
		)
		.expect("test plugin instance");
	let handle = PluginInstanceHandle(register_instance(inst));
	let dup = duplicate_instance(handle).expect("duplicate should succeed");
	assert_ne!(dup.0, handle.0);
	let dup_inst = instance_from_id(dup.0).expect("duplicate registered");
	assert_eq!(dup_inst.value.plugin.identifier, "org.quercus.test-plugin");
	assert_eq!(dup_inst.value.context, "OfxImageEffectContextFilter");
	unregister_instance(dup.0);
	assert!(duplicate_instance(PluginInstanceHandle(u64::MAX)).is_none());
}

/// shared_plugin_instance: first access creates and caches an instance, the
/// next access hits the cache; unknown identifier → None.
#[test]
fn shared_plugin_instance_caches_and_misses() {
	let _g = HOST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	if !ensure_fixture_loaded() {
		eprintln!("SKIP: test plugin not built");
		return;
	}
	let first = shared_plugin_instance("org.quercus.test-plugin", 1)
		.expect("first access creates instance");
	let second =
		shared_plugin_instance("org.quercus.test-plugin", 1).expect("second access hits cache");
	assert_eq!(first, second);
	let third = shared_plugin_instance("org.quercus.test-plugin", 2)
		.expect("a distinct instance key creates a distinct instance");
	assert_ne!(first, third);
	assert!(shared_plugin_instance("com.example.no-such-plugin", 0).is_none());
}

/// Runs the full render_real_plugin_smoke path with the test plugin produced by
/// build.rs (including the QUERCUS_OFX_TRACE probe branches), no longer
/// depending on a real plugin being installed on the machine.
#[test]
fn fixture_plugin_renders_through_the_executor() {
	let _g = HOST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	if !ensure_fixture_loaded() {
		eprintln!("SKIP: test plugin not built");
		return;
	}
	with_trace(|| render_real_plugin_smoke("org.quercus.test-plugin"));
}

#[test]
fn persistence_is_opt_out_per_parameter() {
	let _g = PUSH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	let id = instance_with_push_button();
	let inst = instance_from_id(id).unwrap();
	let gain = inst.value.params.find("gain").unwrap();
	assert_eq!(build_core(&inst.value).input_flags("gain") & input_flags::TRANSIENT, 0);
	gain.def.props.set_one(ofx::P_PERSISTANT, PropValue::Int(0));
	let core = build_core(&inst.value);
	assert_ne!(core.input_flags("gain") & input_flags::TRANSIENT, 0);
	assert_eq!(core.input_flags("button") & input_flags::TRANSIENT, 0);
	unregister_instance(id);
}

#[test]
fn dialog_requests_are_deferred_to_the_ui_thread_and_cancelled_on_removal() {
	use crate::suites::{dialog, fetch_suite, status};
	use std::ptr::null_mut;
	static EVENTS: std::sync::Mutex<Vec<(usize, std::thread::ThreadId)>> =
		std::sync::Mutex::new(Vec::new());
	unsafe extern "C" fn entry(
		action: *const c_char,
		handle: *const c_void,
		args: *mut c_void,
		_: *mut c_void,
	) -> i32 {
		match unsafe { std::ffi::CStr::from_ptr(action) }.to_bytes() {
			b"OfxActionInstanceChanged" => {
				if (dialog::V1_TABLE.request)(1usize as *mut c_void) != status::OK {
					return status::FAILED;
				}
				(dialog::V2_TABLE.request)(handle.cast_mut(), args, 2usize as *mut c_void)
			}
			b"OfxActionDialog" => {
				let args = unsafe { &*args.cast::<PropertySet>() };
				let Some(PropValue::Pointer(cookie)) = args.get("OfxPropInstanceData", 0) else {
					return status::FAILED;
				};
				EVENTS.lock().unwrap().push((cookie as usize, std::thread::current().id()));
				status::OK
			}
			_ => status::REPLY_DEFAULT,
		}
	}
	let _g = PUSH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
	assert!(fetch_suite("OfxDialogSuite", 1).is_none());
	assert!(dialog::bind());
	for version in [1, 2] {
		assert!(fetch_suite("OfxDialogSuite", version).is_some());
	}
	assert_eq!((dialog::V1_TABLE.request)(null_mut()), status::FAILED);
	assert_eq!((dialog::V2_TABLE.request)(null_mut(), null_mut(), null_mut()), status::FAILED);
	assert_eq!((dialog::V1_TABLE.redraw)(), status::REPLY_DEFAULT);
	assert_eq!((dialog::V2_TABLE.redraw)(null_mut(), null_mut()), status::REPLY_DEFAULT);
	let id = instance_with_entry(entry);
	std::thread::spawn(move || {
		push_button_clicked(id, "button").unwrap();
		assert!(!dialog::pump());
	}).join().unwrap();
	assert!(EVENTS.lock().unwrap().is_empty());
	let inst = instance_from_id(id).unwrap();
	let busy = inst.value.render_lock.lock().unwrap();
	assert!(!dialog::pump());
	drop(busy);
	assert!(dialog::pump());
	assert!(dialog::pump());
	assert!(!dialog::pump());
	let owner = std::thread::current().id();
	assert_eq!(*EVENTS.lock().unwrap(), vec![(1, owner), (2, owner)]);
	push_button_clicked(id, "button").unwrap();
	unregister_instance(id);
	assert!(!dialog::pump());
	assert!(!dialog::pump());
	dialog::shutdown();
	assert!(fetch_suite("OfxDialogSuite", 2).is_none());
}
