//! Static and animated parameter edits with exact per-track undo restoration.

use quercus_core::Rational;
use quercus_node::id::NodeId;
use quercus_node::keyframe::{Interpolation, Keyframe, KeyframeTrack};
use quercus_node::value::QuercusNodeValue;

use super::prelude::*;
use super::{project::lock, push, push_command};

/// Looks up the declared value type of a node input.
///
/// `p` is the project to read (its graph is locked for the lookup), `node` the
/// node owning the input and `input` the input key. Callers pass the result to
/// `QuercusNodeValue::to_node_value` to convert a POD value into the declared
/// representation, so a payload of the wrong type is rejected instead of
/// stored.
///
/// # Errors
///
/// Returns a message when the node is unknown or does not declare `input`.
fn input_type(
	p: &ProjectRef,
	node: NodeId,
	input: &str,
) -> Result<quercus_node::value::ValueType, String> {
	let guard = lock(p);
	guard
		.graph
		.get(node)
		.and_then(|entry| entry.core.input_data_type(input))
		.ok_or_else(|| format!("parameter: node or input \"{input}\" not found"))
}

/// Replaces one `(input, element)` track on undo. A previously absent track is
/// restored as empty instead of deleting the node or unrelated parameter data.
fn restore_track_command(
	p: &ProjectRef,
	node: NodeId,
	input: &str,
	element: i32,
	old: Option<KeyframeTrack>,
	new: KeyframeTrack,
	label: &'static str,
) -> Result<(), String> {
	let redo_project = p.clone();
	let undo_project = p.clone();
	let redo_input = input.to_string();
	let undo_input = input.to_string();
	push_command(
		quercus_undo::undocommand::UndoCommand::from_closures(
			move || {
				if let Some(entry) = lock(&redo_project).graph.get_mut(node) {
					*entry.core.keyframe_track_mut(&redo_input, element) = new.clone();
				}
			},
			move || {
				if let Some(entry) = lock(&undo_project).graph.get_mut(node) {
					*entry.core.keyframe_track_mut(&undo_input, element) =
						old.clone().unwrap_or_default();
				}
			},
		),
		label,
	)
}

/// Inserts or replaces a complete keyframe, including interpolation and both
/// relative Bezier handles. POD value conversion uses the declared input type.
pub fn upsert_keyframe(
	p: &ProjectRef,
	node: NodeId,
	input: &str,
	element: i32,
	time: Rational,
	value: QuercusNodeValue,
	interpolation: Interpolation,
	bezier_in: (f64, f64),
	bezier_out: (f64, f64),
) -> Result<(), String> {
	let declared = input_type(p, node, input)?;
	let value = value
		.to_node_value(declared)
		.map_err(|_| "keyframe: incompatible POD value".to_string())?;
	let old = lock(p)
		.graph
		.get(node)
		.and_then(|entry| entry.core.keyframe_track(input, element))
		.cloned();
	let mut new = old.clone().unwrap_or_default();
	new.set_key(Keyframe {
		time,
		value,
		interpolation,
		bezier_in,
		bezier_out,
	});
	restore_track_command(p, node, input, element, old, new, "Set Keyframe")?;
	quercus_ofx_plugin::node::notify_ofx_user_edit(p.clone(), node, input, time.to_f64())?;
	Ok(())
}

/// Removes the keyframe at an exact rational time. Missing tracks or keys are
/// errors; undo restores the complete prior track, including handles.
pub fn remove_keyframe(
	p: &ProjectRef,
	node: NodeId,
	input: &str,
	element: i32,
	time: Rational,
) -> Result<(), String> {
	let old = lock(p)
		.graph
		.get(node)
		.and_then(|entry| entry.core.keyframe_track(input, element))
		.cloned();
	let Some(old) = old else {
		return Err("keyframe: track not found".into());
	};
	if !old.keys().iter().any(|key| key.time == time) {
		return Err("keyframe: no key at that time".into());
	}
	let mut new = old.clone();
	if !new.remove_key(time) {
		return Err("keyframe: no key at that time".into());
	}
	restore_track_command(p, node, input, element, Some(old), new, "Remove Keyframe")?;
	quercus_ofx_plugin::node::notify_ofx_user_edit(p.clone(), node, input, time.to_f64())?;
	Ok(())
}

/// Sets a value at `time` using quercus-node's standard/keyframed mutation rules.
/// Existing tracks insert or replace keys; unanimated inputs set standard value.
pub fn set_value_at_time(
	p: &ProjectRef,
	node: NodeId,
	input: &str,
	element: i32,
	time: Rational,
	value: QuercusNodeValue,
) -> Result<(), String> {
	let declared = input_type(p, node, input)?;
	let value = value
		.to_node_value(declared)
		.map_err(|_| "parameter: incompatible POD value".to_string())?;
	let command = {
		let guard = lock(p);
		quercus_node::ops::set_value_at_time_command(
			p,
			&guard.graph,
			node,
			input,
			element,
			time,
			&value,
		)
		.map_err(|e| e.to_string())?
	};
	push(command, "Set Parameter at Time")?;
	quercus_ofx_plugin::node::notify_ofx_user_edit(p.clone(), node, input, time.to_f64())?;
	Ok(())
}

/// Triggers a push-button parameter on an OFX plugin node.
///
/// Built-in nodes and unknown/non-button parameters return an error. OFX button
/// actions are not undoable: the plugin may update other parameters, so a
/// successful session notification tells consumers to refresh their snapshots.
pub fn push_button(p: &ProjectRef, node: NodeId, input: &str) -> Result<(), String> {
	let instance = {
		let guard = lock(p);
		guard
			.graph
			.get(node)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<quercus_node::nodes::plugin::PluginNode>())
			.map(|plugin| plugin.instance_handle().0)
	};
	let Some(instance) = instance else {
		return Err("push button: node is not an OFX plugin".into());
	};
	if quercus_ofx_plugin::node_factory::push_button_clicked(instance, input) {
		Ok(())
	} else {
		Err(format!("push button: \"{input}\" is not a plugin button"))
	}
}

/// Sets a string-carried static input while preserving its declared text subtype.
/// Non-string inputs are rejected; undo restores the previous value verbatim.
pub fn set_text_value(
	p: &ProjectRef,
	node: NodeId,
	input: &str,
	element: i32,
	value: &str,
) -> Result<(), String> {
	let declared = input_type(p, node, input)?;
	if !declared.is_string() {
		return Err(format!("set parameter: \"{input}\" is not string-valued"));
	}
	let old = lock(p)
		.graph
		.get(node)
		.map(|entry| entry.core.standard_value(input, element))
		.unwrap_or(quercus_node::value::NodeValue::None);
	let redo_project = p.clone();
	let undo_project = p.clone();
	let redo_input = input.to_string();
	let undo_input = input.to_string();
	let value = value.to_string();
	push_command(
		quercus_undo::undocommand::UndoCommand::from_closures(
			move || {
				if let Some(entry) = lock(&redo_project).graph.get_mut(node) {
					let value = if declared == quercus_node::value::ValueType::StrCombo {
						quercus_node::value::NodeValue::StrCombo(value.clone())
					} else {
						quercus_node::value::NodeValue::Text(value.clone())
					};
					entry.core.set_standard_value(&redo_input, element, value);
				}
			},
			move || {
				if let Some(entry) = lock(&undo_project).graph.get_mut(node) {
					entry
						.core
						.set_standard_value(&undo_input, element, old.clone());
				}
			},
		),
		"Set Parameter",
	)?;
	quercus_ofx_plugin::node::notify_ofx_user_edit(p.clone(), node, input, 0.0)?;
	Ok(())
}
