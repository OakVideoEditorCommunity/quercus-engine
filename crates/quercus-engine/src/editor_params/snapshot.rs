//! Domain-side capture of declared parameters and their animation data.

use quercus_node::id::NodeId;
use quercus_node::input;
use quercus_node::keyframe;
use quercus_node::node::ENABLED_INPUT;
use quercus_node::value::{NodeValue, QuercusNodeValue, ValueType};
use quercus_undo::global;

use crate::coretypes::QuercusRational;
use crate::editor_commands::ProjectRef;
use crate::handle::NativeMirror;

/// POD and string representations of one value. Non-POD types use `text`.
#[derive(Clone, Debug, Default)]
pub struct ParamValue {
	pub pod: Option<QuercusNodeValue>,
	pub text: Option<String>,
}

/// One named input property, including combo options and UI grouping metadata.
#[derive(Clone, Debug)]
pub struct ParamProperty {
	pub key: String,
	pub value: ParamValue,
}

/// One keyframe on an (input, element) track.
#[derive(Clone, Debug)]
pub struct ParamKeyframe {
	pub time: QuercusRational,
	pub value: ParamValue,
	/// 0 = hold, 1 = linear, 2 = cubic bezier.
	pub interpolation: i32,
	pub bezier_in: (f64, f64),
	pub bezier_out: (f64, f64),
}

/// One declared parameter and all of its current values and animation tracks.
#[derive(Clone, Debug)]
pub struct Param {
	pub input_id: String,
	pub label: String,
	pub value_type: i32,
	pub flags: u32,
	pub properties: Vec<ParamProperty>,
	pub values: Vec<(i32, ParamValue)>,
	pub tracks: Vec<(i32, Vec<ParamKeyframe>)>,
}

/// Immutable parameter state for one node at one undo revision.
#[derive(Clone, Debug)]
pub(crate) struct ParamSnapshot {
	pub revision: i64,
	pub params: Vec<Param>,
}

/// Converts a domain value without erasing string-carried values.
fn value(declared: ValueType, value: &NodeValue) -> ParamValue {
	let text = match value {
		NodeValue::Text(value) | NodeValue::StrCombo(value) => Some(value.clone()),
		_ => None,
	};
	ParamValue {
		pod: QuercusNodeValue::from_node_value(declared, value).ok(),
		text,
	}
}

pub(super) fn capture_key(declared: ValueType, key: &keyframe::Keyframe) -> ParamKeyframe {
	ParamKeyframe {
		time: QuercusRational::from_native(&key.time),
		value: self::value(declared, &key.value),
		interpolation: match key.interpolation {
			keyframe::Interpolation::Hold => 0,
			keyframe::Interpolation::Linear => 1,
			keyframe::Interpolation::Bezier => 2,
		},
		bezier_in: key.bezier_in,
		bezier_out: key.bezier_out,
	}
}

/// Capture only the requested scalar track, including an empty track for a
/// valid static target. No static or evaluated value is synthesized.
pub(super) fn build_clip_audio_keyframes(
	project: &ProjectRef,
	clip: NodeId,
	effect_index: Option<usize>,
	input_id: &str,
) -> Option<ParamSnapshot> {
	let input_id = input_id.trim();
	let revision = global::index().unwrap_or(0);
	let guard = crate::editor_commands::lock(project);
	let keys =
		crate::editor_commands::clip_audio_keyframes(&guard.graph, clip, effect_index, input_id)?;
	let keys = keys
		.iter()
		.map(|key| capture_key(ValueType::Float, key))
		.collect();
	Some(ParamSnapshot {
		revision,
		params: vec![Param {
			input_id: input_id.into(),
			label: input_id.into(),
			value_type: ValueType::Float.to_cpp_discriminant(),
			flags: 0,
			properties: Vec::new(),
			values: Vec::new(),
			tracks: vec![(-1, keys)],
		}],
	})
}

/// Captures visible parameters, excluding stream inputs, hidden inputs and the
/// structural enabled toggle. Behavior labels and combo strings are preserved;
/// application language-pack substitution remains an app concern.
pub(crate) fn build(project: &ProjectRef, node: NodeId) -> Option<ParamSnapshot> {
	let revision = global::index().unwrap_or(0);
	let guard = project.lock().unwrap_or_else(|e| e.into_inner());
	let entry = guard.graph.get(node)?;
	let behavior = &entry.behavior;
	let core = &entry.core;
	let params = core
		.inputs
		.iter()
		.filter(|input| {
			(input.properties.iter().any(|(name, _)| name == "ofx_mask")
				|| !matches!(
					input.value_type,
					ValueType::Texture | ValueType::Samples | ValueType::Matrix
				))
				&& input.flags & input::flags::HIDDEN == 0
				&& input.id != ENABLED_INPUT
		})
		.map(|input| {
			let behavior_name = behavior.input_name(&input.id);
			let label = if behavior_name != input.id {
				behavior_name.to_string()
			} else {
				input.display_name.clone()
			};
			let mut properties: Vec<ParamProperty> = input
				.properties
				.iter()
				.map(|(key, value)| ParamProperty {
					key: key.clone(),
					value: self::value(value.value_type(), value),
				})
				.collect();
			if input.value_type == ValueType::Texture {
				if let Some(source) = guard.graph.connected_output(node, &input.id, -1) {
					properties.push(ParamProperty {
						key: "ofx_mask_source".into(),
						value: ParamValue {
							text: Some(source.identity().to_string()),
							pod: None,
						},
					});
				}
			}
			if input.value_type == ValueType::Combo
				&& !properties
					.iter()
					.any(|property| property.key == "combo_option")
			{
				properties.extend(behavior.input_combo_strings(&input.id).into_iter().map(
					|option| ParamProperty {
						key: "combo_option".into(),
						value: ParamValue {
							pod: None,
							text: Some(option.to_string()),
						},
					},
				));
			}
			if let Some((_, _, track)) = core
				.keyframes
				.iter()
				.find(|(id, element, _)| id == &input.id && *element == -1)
				.or_else(|| core.keyframes.iter().find(|(id, _, _)| id == &input.id))
			{
				if track.behavior.pre != keyframe::ExtrapolationMode::Hold {
					properties.push(ParamProperty {
						key: "pre_extrapolation".into(),
						value: ParamValue {
							pod: QuercusNodeValue::from_node_value(
								ValueType::Int,
								&NodeValue::Int(u8::from(track.behavior.pre) as i64),
							)
							.ok(),
							text: None,
						},
					});
				}
				if track.behavior.post != keyframe::ExtrapolationMode::Hold {
					properties.push(ParamProperty {
						key: "post_extrapolation".into(),
						value: ParamValue {
							pod: QuercusNodeValue::from_node_value(
								ValueType::Int,
								&NodeValue::Int(u8::from(track.behavior.post) as i64),
							)
							.ok(),
							text: None,
						},
					});
				}
			}
			let mut values: Vec<(i32, ParamValue)> = core
				.standard_values
				.iter()
				.filter(|((id, _), _)| id == &input.id)
				.map(|((_, element), value)| (*element, self::value(input.value_type, value)))
				.collect();
			if !values.iter().any(|(element, _)| *element == -1) {
				values.push((-1, self::value(input.value_type, &input.default)));
			}
			values.sort_by_key(|(element, _)| *element);
			let tracks = core
				.keyframes
				.iter()
				.filter(|(id, _, _)| id == &input.id)
				.map(|(_, element, track)| {
					let keys = track
						.keys()
						.iter()
						.map(|key| capture_key(input.value_type, key))
						.collect();
					(*element, keys)
				})
				.collect();
			Param {
				input_id: input.id.clone(),
				label,
				value_type: match input.value_type {
					ValueType::NodeRef => 23,
					ValueType::Parametric => 24,
					other => other.to_cpp_discriminant(),
				},
				flags: input.flags,
				properties,
				values,
				tracks,
			}
		})
		.collect();
	Some(ParamSnapshot { revision, params })
}

#[cfg(test)]
mod tests {
	use super::*;
	use quercus_node::node::NodeCore;
	use quercus_node::project::Project;

	#[test]
	fn properties_use_their_own_types_and_scalar_track_behavior() {
		let project = Project::new();
		let node = {
			let mut guard = project.lock().unwrap();
			let mut core = NodeCore::empty();
			let mut declared =
				input::Input::new("color", ValueType::Color, NodeValue::Color([0.0; 4]));
			declared.properties = vec![
				("enabled".into(), NodeValue::Boolean(false)),
				("tooltip".into(), NodeValue::Text("Hint".into())),
				("min".into(), NodeValue::Color([0.0, 0.0, 0.0, 1.0])),
				("max".into(), NodeValue::Color([1.0, 1.0, 1.0, 1.0])),
			];
			core.add_input(declared);
			let mut element = keyframe::KeyframeTrack::default();
			element.behavior.pre = keyframe::ExtrapolationMode::Relative;
			core.keyframes.push(("color".into(), 0, element));
			let mut scalar = keyframe::KeyframeTrack::default();
			scalar.behavior.pre = keyframe::ExtrapolationMode::Loop;
			core.keyframes.push(("color".into(), -1, scalar));
			guard
				.graph
				.add_node(core, Box::new(quercus_node::nodes::EmptyBehavior))
		};

		let snapshot = build(&project, node).unwrap();
		let properties = &snapshot.params[0].properties;
		let property = |name| {
			properties
				.iter()
				.find(|property| property.key == name)
				.unwrap()
		};
		assert_eq!(property("enabled").value.pod.unwrap().kind, 3);
		assert_eq!(property("tooltip").value.text.as_deref(), Some("Hint"));
		assert!(property("tooltip").value.pod.is_none());
		assert_eq!(property("min").value.pod.unwrap().kind, 5);
		assert_eq!(property("max").value.pod.unwrap().kind, 5);
		assert_eq!(property("pre_extrapolation").value.pod.unwrap().num, 1);
	}
}
