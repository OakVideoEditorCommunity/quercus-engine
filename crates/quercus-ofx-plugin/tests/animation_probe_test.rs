mod common;

use quercus_ofx_plugin::host::Host;
use quercus_ofx_plugin::node_factory;
use quercus_ofx_plugin::property::{PropertySet, Value};
use quercus_ofx_plugin::suites::status;
use std::env;
use std::fs;
use std::process;

const PLUGIN_ID: &str = "org.quercus.test-plugin.animation";

fn int_property(props: &PropertySet, name: &str) -> i32 {
	match props.get(name, 0) {
		Some(Value::Int(value)) => value,
		other => panic!("{name} should be Int, got {other:?}"),
	}
}

fn double_property(props: &PropertySet, name: &str) -> f64 {
	match props.get(name, 0) {
		Some(Value::Double(value)) => value,
		other => panic!("{name} should be Double, got {other:?}"),
	}
}

#[test]
fn animation_probe_records_capability_matrix_and_action_order() {
	common::with_host(|| {
		let marker = env::temp_dir().join(format!("quercus-animation-probe-{}.log", process::id()));
		let _ = fs::remove_file(&marker);
		env::set_var("QUERCUS_TEST_PLUGIN_ANIMATION_MARKER", &marker);

		let Some(dir) = common::test_plugin_scan_dir() else {
			env::remove_var("QUERCUS_TEST_PLUGIN_ANIMATION_MARKER");
			common::skip("minimal test plugin not built");
			return;
		};
		if Host::global().cache.scan_path(&dir).is_err() {
			env::remove_var("QUERCUS_TEST_PLUGIN_ANIMATION_MARKER");
			common::skip("test plugin scan failed");
			return;
		}
		let inst = Host::global()
			.create_instance(PLUGIN_ID, None)
			.expect("animation probe instance");
		let id = node_factory::register_instance(inst.clone());

		for (name, ofx_type) in [
			("probeDouble", "OfxParamTypeDouble"),
			("probeDouble2D", "OfxParamTypeDouble2D"),
			("probeDouble3D", "OfxParamTypeDouble3D"),
			("probeInteger", "OfxParamTypeInteger"),
			("probeInteger2D", "OfxParamTypeInteger2D"),
			("probeInteger3D", "OfxParamTypeInteger3D"),
			("probeRGB", "OfxParamTypeRGB"),
			("probeRGBA", "OfxParamTypeRGBA"),
			("probeBool", "OfxParamTypeBoolean"),
			("probeChoice", "OfxParamTypeChoice"),
			("probeString", "OfxParamTypeString"),
			("probeParametric", "OfxParamTypeParametric"),
		] {
			assert_eq!(inst.value.params.find(name).unwrap().def.ofx_type, ofx_type);
		}

		assert!(node_factory::push_button_clicked(id, "animationProbe"));
		assert!(node_factory::push_button_clicked(id, "dynamicProbe"));

		let log = fs::read_to_string(&marker).expect("animation probe trace");
		for expected in [
			"value probeDouble status=0",
			"value probeDouble3D status=0",
			"value probeInteger2D status=0",
			"value probeInteger3D status=0",
			"value probeRGBA status=0",
			"value probeBool status=0",
			"value probeChoice status=0",
			"value probeString status=0",
			"set probeDouble status=0",
			"set probeDouble2D status=0",
			"set probeDouble3D status=0",
			"set probeInteger status=0",
			"set probeInteger2D status=0",
			"set probeInteger3D status=0",
			"set probeRGB status=0",
			"set probeRGBA status=0",
			"keys-after-set probeDouble status=0 count=1",
			"keys-after-set probeRGBA status=0 count=1",
			&format!("set probeBool status={}", status::ERR_UNSUPPORTED),
			&format!("set probeChoice status={}", status::ERR_UNSUPPORTED),
			&format!("set probeString status={}", status::ERR_UNSUPPORTED),
			&format!("set probeStaticDouble status={}", status::ERR_UNSUPPORTED),
			&format!("keys probeParametric status={}", status::ERR_UNSUPPORTED),
			"derivative probeDouble status=0 value=0",
			"integral probeDouble status=0 value=1.25",
			"derivative probeRGB status=0 value=0",
			"integral probeRGB status=0 value=1.25",
			"dynamic Secret status=0",
			"dynamic Enabled status=0",
			"dynamic Label status=0",
			"dynamic Hint status=0",
			"dynamic Min status=0",
			"dynamic Max status=0",
			"dynamic ChoiceOption status=0",
		] {
			assert!(log.contains(expected), "missing `{expected}` in:\n{log}");
		}

		assert_eq!(log.matches("instanceChanged begin").count(), 10);
		assert_eq!(log.matches("instanceChanged begin name=probe").count(), 8);
		let animation_begin = log
			.find("instanceChanged begin name=animationProbe")
			.unwrap();
		let first_query = log.find("keys probeDouble").unwrap();
		let animation_end = log.find("instanceChanged end name=animationProbe").unwrap();
		let dynamic_begin = log.find("instanceChanged begin name=dynamicProbe").unwrap();
		assert!(animation_begin < first_query && first_query < animation_end);
		assert!(animation_end < dynamic_begin);
		assert!(log.contains(
			"instanceChanged begin name=animationProbe reason=OfxChangeUserEdited time=0"
		));

		let scalar = inst.value.params.find("probeDouble").unwrap();
		assert_eq!(int_property(&scalar.props, "OfxParamPropSecret"), 1);
		assert_eq!(int_property(&scalar.props, "OfxParamPropEnabled"), 0);
		assert_eq!(double_property(&scalar.props, "OfxParamPropMin"), -4.0);
		assert_eq!(double_property(&scalar.props, "OfxParamPropMax"), 4.0);
		match scalar.props.get("OfxPropLabel", 0) {
			Some(Value::String(value)) => assert_eq!(value.to_str().unwrap(), "Dynamic Gain"),
			other => panic!("label should be String, got {other:?}"),
		}
		match scalar.props.get("OfxParamPropHint", 0) {
			Some(Value::String(value)) => assert_eq!(value.to_str().unwrap(), "Dynamic hint"),
			other => panic!("hint should be String, got {other:?}"),
		}

		let choice = inst.value.params.find("probeChoice").unwrap();
		assert_eq!(choice.props.dimension("OfxParamPropChoiceOption"), 3);
		for (index, expected) in ["One", "Two", "Three"].into_iter().enumerate() {
			match choice.props.get("OfxParamPropChoiceOption", index) {
				Some(Value::String(value)) => assert_eq!(value.to_str().unwrap(), expected),
				other => panic!("choice option should be String, got {other:?}"),
			}
		}

		env::remove_var("QUERCUS_TEST_PLUGIN_ANIMATION_MARKER");
		let _ = fs::remove_file(&marker);
		node_factory::unregister_instance(id);
		Host::global().shutdown();
	});
}
