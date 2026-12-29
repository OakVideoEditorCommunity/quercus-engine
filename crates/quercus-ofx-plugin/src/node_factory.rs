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

//! OFX plugin → node factory wiring (stage 6a).
//!
//! Corresponds to the C++ `NodeFactory::register_plugin_nodes`
//! (factory.cpp:148-186) plus the parameter-translation constructor of
//! `PluginNode::PluginNode(Instance*)` (engine/node/plugins/plugin.cpp:274-514).
//! OFX types exist only in this crate, so the translation lives here; the
//! quercusnode side carries only the behavior
//! ([`quercus_node::nodes::plugin::PluginNode`]) — this split is forced by
//! the dependency direction (quercusplugin → quercusrender → quercusnode).
//!
//! Responsibilities:
//! - **Instance registry**: the node holds a
//!   [`quercus_node::nodes::plugin::PluginInstanceHandle`] (u64 key), while
//!   this crate holds an `Arc<RefBox<Instance>>` (C++ factory instances live
//!   for the lifetime of the library entry; the Rust equivalent keeps them
//!   alive for the process lifetime via the registry).
//! - **Parameter translation**: 15 classes of OFX parameters → quercusnode
//!   inputs (the type table mirrors plugin.cpp:340-378 verbatim), default
//!   value caching, color-semantics heuristics, combo ordering,
//!   secret→hidden, ui_group/ui_page, clip→texture input, effect_input
//!   selection (plugin.cpp:494-514).
//! - **Render executor**: [`install_render_executor`] installs the
//!   render_driver into quercusrender's executor slot (dependency inversion;
//!   quercusrender cannot see this crate) and into quercusnode's duplicator
//!   slot.
//!
//! For other app injection points see [`crate::progress::set_reporter_factory`]
//! (progress UI) and [`crate::suites::timeline::set_active_viewer_provider`]
//! (the timeline suite's fallback time source).

use std::collections::HashMap;
use std::ffi::CString;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use quercus_node::factory::{DynNodeConstructor, DynamicNodeMeta};
use quercus_node::id::NodeId;
use quercus_node::input::{flags as input_flags, Input};
use quercus_node::node::{Category, NodeBehavior, NodeCore};
use quercus_node::nodes::plugin::{PluginInstanceHandle, PluginNode, SOURCE_CLIP, TEXTURE_INPUT};
use quercus_node::project::Project;
use quercus_node::value::{NodeValue, ValueType};

use crate::handle::RefBox;
use crate::host::Host;
use crate::instance::Instance;
use crate::param::{self as ofx, ParamDef, ParamValue};
use crate::property::{PropertySet, Value as PropValue};

/// kOfxPropPluginDescription (descriptor root property).
const PROP_PLUGIN_DESCRIPTION: &str = "OfxPropPluginDescription";

// ---------------------------------------------------------------------------
// Instance registry
// ---------------------------------------------------------------------------

static INSTANCES: OnceLock<Mutex<HashMap<u64, Arc<RefBox<Instance>>>>> = OnceLock::new();
static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

fn instances() -> &'static Mutex<HashMap<u64, Arc<RefBox<Instance>>>> {
	INSTANCES.get_or_init(|| Mutex::new(HashMap::new()))
}

// Resolve a borrowed OFX effect handle without dereferencing plug-in input.
// The registry ID is never reused, even if the same address is recycled.
pub(crate) fn registered_effect_id(handle: *mut std::ffi::c_void) -> Option<u64> {
	use crate::suites::tag;
	instances().lock().unwrap_or_else(|e| e.into_inner()).iter().find_map(|(&id, inst)| {
		(tag::make(&inst.value.props, tag::INSTANCE) == handle).then_some(id)
	})
}

/// Registers an instance and returns a non-zero handle key (the identity of
/// the C++ `Instance*` pointer).
/// The instance lives for the process lifetime (matching the C++ factory's
/// ownership; `Drop` sends destroyInstance).
pub fn register_instance(inst: Arc<RefBox<Instance>>) -> u64 {
	let id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
	instances()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.insert(id, inst);
	id
}

/// Looks up the instance registry by handle key and returns the shared
/// instance reference.
///
/// Returns `None` when the lookup fails (not registered, already
/// [`unregister_instance`]d, or key 0). The returned `Arc` keeps the instance
/// alive for as long as the caller holds it and can be used across `Host`
/// calls. Corresponds to the C++ factory's `Instance*` pointer identity.
///
/// # Arguments
///
/// * `id` - Non-zero handle key allocated by [`register_instance`].
pub fn instance_from_id(id: u64) -> Option<Arc<RefBox<Instance>>> {
	instances()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&id)
		.cloned()
}

/// Removes `id` from the instance registry (node-destruction path).
///
/// Afterwards [`instance_from_id`] can no longer find the key; existing `Arc`
/// references stay valid and the `Instance`'s `Drop` (which sends
/// destroyInstance) runs only when the last reference is released. An
/// unregistered key is a no-op and does not report an error.
///
/// # Arguments
///
/// * `id` - Handle key to remove.
pub fn unregister_instance(id: u64) {
	let removed = instances()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&id);
	drop(removed);
}

/// Synchronize one bound instance from its node after a history or project edit.
///
/// This only refreshes the local parameter mirror; it never creates an undo
/// command or calls back into the plugin.
pub(crate) fn sync_ofx_node_instance(project: Arc<Mutex<Project>>, node_id: NodeId) -> bool {
	let Some(instance) = instance_from_node(&project, node_id) else {
		return false;
	};
	let Ok(_guard) = instance.value.render_lock.try_lock() else {
		return false;
	};
	sync_ofx_node_instance_changes_unlocked(project, node_id, &instance.value).is_ok()
}

pub(crate) fn sync_ofx_node_instance_changes(
	project: Arc<Mutex<Project>>,
	node_id: NodeId,
) -> Result<Vec<String>, String> {
	let instance = instance_from_node(&project, node_id)
		.ok_or_else(|| "OFX instance is not registered".to_string())?;
	let _guard = crate::param::lock_instance_action(&instance.value, false)
		.map_err(|_| "OFX instance lock is poisoned".to_string())?;
	sync_ofx_node_instance_changes_unlocked(project, node_id, &instance.value)
}

fn instance_from_node(
	project: &Arc<Mutex<Project>>,
	node_id: NodeId,
) -> Option<Arc<RefBox<Instance>>> {
	let handle = {
		let guard = project.lock().ok()?;
		guard
			.graph
			.get(node_id)
			.and_then(|entry| entry.behavior.as_any())
			.and_then(|behavior| behavior.downcast_ref::<PluginNode>())
			.map(|plugin| plugin.instance_handle())
	};
	instance_from_id(handle?.0)
}

pub(crate) fn sync_ofx_node_instance_changes_unlocked(
	project: Arc<Mutex<Project>>,
	node_id: NodeId,
	instance: &crate::instance::Instance,
) -> Result<Vec<String>, String> {
	let guard = project
		.lock()
		.map_err(|_| "OFX project lock is poisoned".to_string())?;
	let entry = guard
		.graph
		.get(node_id)
		.ok_or_else(|| "OFX node is stale".to_string())?;
	let mut changed = Vec::new();
	for param in &instance.params.params {
		if let Some(input) = entry.core.get_input(&param.def.name) {
			sync_metadata_properties(param, input);
		}
		let node_value = entry.core.standard_value(&param.def.name, -1);
		if let Some(value) = param.value_from_node_value(&node_value) {
			if param.get() != value {
				param.set_ofx(value);
				changed.push(param.def.name.clone());
			}
		} else if param.def.ofx_type == ofx::TYPE_PARAMETRIC {
			if let NodeValue::Text(ref text) = node_value {
				let previous = param.get();
				set_text_param(instance, &param.def.name, &text);
				if param.get() != previous {
					changed.push(param.def.name.clone());
				}
			}
		}
		let track = entry
			.core
			.keyframe_track(&param.def.name, -1)
			.cloned()
			.filter(|track| !track.keys().is_empty());
		if param.animation_track() != track && !changed.contains(&param.def.name) {
			changed.push(param.def.name.clone());
		}
		param.set_animation_track(track);
	}
	Ok(changed)
}

fn property_values_equal(left: &[PropValue], right: &[PropValue]) -> bool {
	left.len() == right.len()
		&& left
			.iter()
			.zip(right)
			.all(|(left, right)| match (left, right) {
				(PropValue::Int(left), PropValue::Int(right)) => left == right,
				(PropValue::Double(left), PropValue::Double(right)) => {
					left.to_bits() == right.to_bits()
				}
				(PropValue::String(left), PropValue::String(right)) => {
					left.as_bytes() == right.as_bytes()
				}
				(PropValue::Pointer(left), PropValue::Pointer(right)) => left == right,
				_ => false,
			})
}

fn replace_property(props: &PropertySet, name: &str, values: Vec<PropValue>) -> bool {
	let current = props
		.snapshot()
		.into_iter()
		.find(|property| property.name == name)
		.map(|property| property.values);
	if current
		.as_deref()
		.is_some_and(|current| property_values_equal(current, &values))
		|| (current.is_none() && values.is_empty())
	{
		return false;
	}
	props.define(name, values);
	true
}

fn string_property(text: &str) -> Vec<PropValue> {
	vec![PropValue::String(CString::new(text).unwrap_or_default())]
}

fn default_property(param: &crate::param::ParamInstance, name: &str) -> Vec<PropValue> {
	param
		.def
		.props
		.snapshot()
		.into_iter()
		.find(|property| property.name == name)
		.map(|property| property.values)
		.unwrap_or_default()
}

fn sync_metadata_properties(param: &crate::param::ParamInstance, input: &Input) -> bool {
	let mut changed = false;
	changed |= replace_property(
		&param.props,
		ofx::P_SECRET,
		vec![PropValue::Int(
			(input.flags & input_flags::HIDDEN != 0) as i32,
		)],
	);
	let enabled = input
		.properties
		.iter()
		.find(|(name, _)| name == "enabled")
		.is_none_or(|(_, value)| !matches!(value, NodeValue::Boolean(false)));
	changed |= replace_property(
		&param.props,
		ofx::P_ENABLED,
		vec![PropValue::Int(enabled as i32)],
	);
	changed |= replace_property(
		&param.props,
		ofx::PROP_LABEL,
		string_property(&input.display_name),
	);
	let hint = input
		.properties
		.iter()
		.find(|(name, _)| name == "tooltip")
		.and_then(|(_, value)| match value {
			NodeValue::Text(text) => Some(text.as_str()),
			_ => None,
		})
		.unwrap_or("");
	changed |= replace_property(&param.props, ofx::P_HINT, string_property(hint));

	for (property_name, input_name) in [
		(ofx::P_MIN, "min"),
		(ofx::P_MAX, "max"),
		(ofx::P_DISPLAY_MIN, "display_min"),
		(ofx::P_DISPLAY_MAX, "display_max"),
	] {
		let value = input
			.properties
			.iter()
			.find(|(name, _)| name == input_name)
			.map(|(_, value)| value);
		let values = match value {
			Some(NodeValue::Int(value)) => vec![PropValue::Int(*value as i32)],
			Some(value) => {
				let mut components = value.split_into_tracks(value.value_type());
				if param.def.ofx_type == crate::param::TYPE_RGB {
					components.truncate(3);
				}
				components
					.iter()
					.map(|component| match param.def.ofx_type.as_str() {
						crate::param::TYPE_INTEGER
						| crate::param::TYPE_INTEGER2D
						| crate::param::TYPE_INTEGER3D => PropValue::Int(component.to_double() as i32),
						_ => PropValue::Double(component.to_double()),
					})
					.collect()
			}
			None => default_property(param, property_name),
		};
		changed |= replace_property(&param.props, property_name, values);
	}

	let labels = input
		.properties
		.iter()
		.filter(|(name, _)| name == "combo_option")
		.filter_map(|(_, value)| match value {
			NodeValue::Text(text) => Some(string_property(text)),
			_ => None,
		})
		.flatten()
		.collect::<Vec<_>>();
	let values = input
		.properties
		.iter()
		.filter(|(name, _)| name == "combo_value")
		.filter_map(|(_, value)| match value {
			NodeValue::Text(text) => Some(string_property(text)),
			_ => None,
		})
		.flatten()
		.collect::<Vec<_>>();
	changed |= replace_property(&param.props, ofx::P_CHOICE_OPTION, labels.clone());
	if !values.is_empty() || param.def.ofx_type == crate::param::TYPE_STRCHOICE {
		let values = if values.is_empty() {
			labels.clone()
		} else {
			values
		};
		changed |= replace_property(&param.props, ofx::P_CHOICE_ENUM, values);
	}
	if param.props.dimension(ofx::P_CHOICE_ORDER) > 0 {
		changed |= replace_property(
			&param.props,
			ofx::P_CHOICE_ORDER,
			(0..labels.len())
				.map(|index| PropValue::Int(index as i32))
				.collect(),
		);
	}
	changed
}

/// Current registration count (tests/diagnostics).
pub fn registered_instance_count() -> usize {
	instances().lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Triggers a push-button parameter; called by the inspector's button widget.
/// OFX push buttons carry no value: the host's press signal is a single
/// set on the parameter, then the press is routed to the plugin as
/// `kOfxActionInstanceChanged` (UserEdited) so the plugin reacts in its
/// own instanceChanged action (the OFX contract, ofxCore.h:405-435;
/// real plugins such as CImg depend on that action). Unknown parameters and
/// action failures are errors; the already-set value is not rolled back.
pub fn push_button_clicked(instance: u64, param_name: &str) -> Result<(), String> {
	let Some(inst) = instance_from_id(instance) else {
		return Err(format!(
			"push button: \"{param_name}\" is not a plugin button"
		));
	};
	let Some(p) = inst.value.params.find(param_name) else {
		return Err(format!(
			"push button: \"{param_name}\" is not a plugin button"
		));
	};
	if p.def.ofx_type != ofx::TYPE_PUSHBUTTON {
		return Err(format!(
			"push button: \"{param_name}\" is not a plugin button"
		));
	}
	let _write_guard = crate::suites::param::instance_node_write_guard(&inst)
		.map_err(|_| "push button: OFX instance is busy or its lock is poisoned".to_string())?;
	// The properties and values changed by one button click belong to
	// one undo step, including changes from nested plugin edits.
	struct Finish<'a>(&'a Instance);
	impl Drop for Finish<'_> {
		fn drop(&mut self) {
			self.0.edit_end();
		}
	}
	let _scope = inst.value.instance_edit_scope().map_err(|e| e.to_string())?;
	inst.value.edit_begin_with_label(Some(param_name));
	let _finish = Finish(&inst.value);
	p.set_ofx(ParamValue::PushButton);
	// The current render context supplies the time / render scale when the
	// press happens during a render; outside one, time 0 and scale 1:1.
	let (time, scale) = crate::suites::render_ctx()
		.map(|ctx| (ctx.time, ctx.scale))
		.unwrap_or((0.0, crate::instance::RenderScale { x: 1.0, y: 1.0 }));
	if let Err(e) = inst.value.instance_changed(
		param_name,
		crate::param::ChangeReason::UserEdited,
		time,
		scale,
	) {
		eprintln!("push_button_clicked: instanceChanged failed for \"{param_name}\": {e}");
		return Err(format!(
			"push button: instanceChanged failed for \"{param_name}\": {e}"
		));
	}
	Ok(())
}

// ---------------------------------------------------------------------------
// Project extent (conversion base for normalised-coordinate defaults → canonical)
// ---------------------------------------------------------------------------
//
// C++ get_project_extent reads Current::current_video_params
// (plugin.cpp:45-50); this crate has no project context, so the app injects it
// via set_project_extent; if not injected, the HD default is used.

/// Injects the project extent, used to convert default values of normalised
/// coordinates into canonical values.
///
/// When an OFX parameter declares
/// `kOfxParamPropDefaultCoordinateSystem = normalised`, its default value is
/// converted using the extent (see [`default_value_for_param`] and
/// [`to_canonical`]). When no extent is injected the HD default 1920×1080 is
/// used; this crate does not hold project context, so the app calls this when
/// opening a project or switching sequences.
///
/// # Arguments
///
/// * `width` / `height` - Project canvas size (pixels, i.e. canonical units).
pub fn set_project_extent(width: f64, height: f64) {
	let mut project = crate::host::current_project_metadata();
	project.width = width;
	project.height = height;
	project.extent_width = width;
	project.extent_height = height;
	crate::host::set_project_metadata(project);
}

fn project_extent() -> (f64, f64) {
	let project = crate::host::current_project_metadata();
	(project.extent_width, project.extent_height)
}

/// Converts normalised coordinates (0..1 values relative to the extent) into
/// canonical pixel values.
///
/// When `extent > 0` returns `normalised * extent`; otherwise (extent not
/// injected or 0) returns the input unchanged, avoiding division by zero and
/// NaN. Corresponds to the C++ function of the same name (plugin.cpp:52-55).
///
/// # Arguments
///
/// * `normalised` - Normalised coordinate, usually 0..1 but out-of-range
///   values are allowed.
/// * `extent` - Extent size of that axis (pixels).
fn to_canonical(normalised: f64, extent: f64) -> f64 {
	if extent > 0.0 {
		normalised * extent
	} else {
		normalised
	}
}

// ---------------------------------------------------------------------------
// Property read helpers
// ---------------------------------------------------------------------------

/// Reads the string value of the `index`-th same-named property in a property
/// set.
///
/// Returns an empty `String` when the value type is not String or the
/// property is missing (the common fallback for absent OFX properties); uses
/// a lossy conversion, so non-UTF-8 bytes are replaced.
///
/// # Arguments
///
/// * `props` - Property set of the parameter/descriptor.
/// * `name` - OFX property name (e.g. `OfxPropLabel`).
/// * `index` - Index of the same-named multi-value property, starting at 0.
fn prop_str(props: &PropertySet, name: &str, index: usize) -> String {
	match props.get(name, index) {
		Some(PropValue::String(s)) => s.to_string_lossy().into_owned(),
		_ => String::new(),
	}
}

/// Reads the floating-point value of the `index`-th same-named property in a
/// property set.
///
/// Returns a Double directly and widens an Int to f64; returns 0.0 when the
/// property is missing or has another type. Used for numeric properties such
/// as default/display-min/display-max.
///
/// # Arguments
///
/// * `props` - Property set.
/// * `name` - OFX property name.
/// * `index` - Index of the same-named multi-value property, starting at 0.
fn prop_double(props: &PropertySet, name: &str, index: usize) -> f64 {
	match props.get(name, index) {
		Some(PropValue::Double(v)) => v,
		Some(PropValue::Int(v)) => v as f64,
		_ => 0.0,
	}
}

/// Reads the integer value of the `index`-th same-named property in a property
/// set.
///
/// Returns an Int directly and truncates a Double to i32; returns 0 when the
/// property is missing or has another type.
///
/// # Arguments
///
/// * `props` - Property set of the parameter/descriptor.
/// * `name` - OFX property name.
/// * `index` - Index of the same-named multi-value property, starting at 0.
fn prop_int(props: &PropertySet, name: &str, index: usize) -> i32 {
	match props.get(name, index) {
		Some(PropValue::Int(v)) => v,
		Some(PropValue::Double(v)) => v as i32,
		_ => 0,
	}
}

fn is_normalised_coord_system(def: &ParamDef) -> bool {
	prop_str(&def.props, ofx::P_DEFAULT_COORD_SYS, 0) == ofx::V_COORD_NORMALISED
}

// ---------------------------------------------------------------------------
// Default values (plugin.cpp default_value_for_param, :57-131)
// ---------------------------------------------------------------------------

/// Builds the node default value for a parameter according to its OFX type.
///
/// The numeric family reads `kOfxParamPropDefault`: Integer→Int,
/// Choice→Combo, Boolean→`!=0`, Double→Float (normalised coordinates are
/// converted to canonical using the project extent); String/StrChoice→Text,
/// Custom→Binary (raw bytes preserved); RGB/RGBA read 3/4 components (alpha
/// defaults to 1.0); Double2D/3D and Integer2D/3D become Vec2/Vec3;
/// Bytes→empty Binary; Parametric→deterministic JSON text of the
/// `def.default` curve (node inputs have no curve type). PushButton/Group/Page
/// and unknown types have no default value and return `None`.
///
/// # Arguments
///
/// * `def` - Parameter description (type, property set, describe-time default
///   value).
pub(crate) fn default_value_for_param(def: &ParamDef) -> Option<NodeValue> {
	let props = &def.props;
	match def.ofx_type.as_str() {
		ofx::TYPE_INTEGER => Some(NodeValue::Int(prop_int(props, ofx::P_DEFAULT, 0) as i64)),
		ofx::TYPE_CHOICE => Some(NodeValue::Combo(prop_int(props, ofx::P_DEFAULT, 0) as i64)),
		ofx::TYPE_BOOLEAN => Some(NodeValue::Boolean(prop_int(props, ofx::P_DEFAULT, 0) != 0)),
		ofx::TYPE_DOUBLE => {
			let mut val = prop_double(props, ofx::P_DEFAULT, 0);
			if is_normalised_coord_system(def) {
				let (x_size, _) = project_extent();
				val = to_canonical(val, x_size);
			}
			Some(NodeValue::Float(val))
		}
		ofx::TYPE_STRING | ofx::TYPE_STRCHOICE => {
			Some(NodeValue::Text(prop_str(props, ofx::P_DEFAULT, 0)))
		}
		ofx::TYPE_CUSTOM => {
			// C++ also reads the default as a string (plugin.cpp:83-87); node
			// inputs are binary, preserved byte-for-byte.
			Some(NodeValue::Binary(match props.get(ofx::P_DEFAULT, 0) {
				Some(crate::property::Value::String(text)) => text.as_bytes().to_vec(),
				_ => Vec::new(),
			}))
		}
		ofx::TYPE_RGB | ofx::TYPE_RGBA => {
			let count = if def.ofx_type == ofx::TYPE_RGBA { 4 } else { 3 };
			let mut values = [0.0, 0.0, 0.0, 1.0];
			for i in 0..count {
				values[i] = prop_double(props, ofx::P_DEFAULT, i);
			}
			let alpha = if count == 4 { values[3] } else { 1.0 };
			Some(NodeValue::Color([values[0], values[1], values[2], alpha]))
		}
		ofx::TYPE_DOUBLE2D | ofx::TYPE_DOUBLE3D | ofx::TYPE_INTEGER2D | ofx::TYPE_INTEGER3D => {
			let is_double = matches!(
				def.ofx_type.as_str(),
				ofx::TYPE_DOUBLE2D | ofx::TYPE_DOUBLE3D
			);
			let count = if matches!(
				def.ofx_type.as_str(),
				ofx::TYPE_DOUBLE2D | ofx::TYPE_INTEGER2D
			) {
				2
			} else {
				3
			};
			let mut values = [0.0f64; 3];
			if is_double {
				for i in 0..count {
					values[i] = prop_double(props, ofx::P_DEFAULT, i);
				}
				if is_normalised_coord_system(def) {
					let (x_size, y_size) = project_extent();
					values[0] = to_canonical(values[0], x_size);
					values[1] = to_canonical(values[1], y_size);
					if count == 3 {
						values[2] = to_canonical(values[2], x_size);
					}
				}
			} else {
				for i in 0..count {
					values[i] = prop_int(props, ofx::P_DEFAULT, i) as f64;
				}
			}
			if count == 2 {
				Some(NodeValue::Vec2([values[0], values[1]]))
			} else {
				Some(NodeValue::Vec3([values[0], values[1], values[2]]))
			}
		}
		ofx::TYPE_BYTES => Some(NodeValue::Binary(Vec::new())),
		// parametric: value = deterministic JSON of the default curve (node
		// inputs have no curve model, carried as Text; undo/project
		// serialization comes for free with standard values). The default curve
		// comes from def.default (the default the plugin modified via the
		// parametric suite at describe time), not the P_DEFAULT property
		// (parametric has no scalar default).
		ofx::TYPE_PARAMETRIC => match &def.default {
			ParamValue::Parametric(curves) => {
				Some(NodeValue::Text(crate::param_curve::curves_to_json(curves)))
			}
			// Defensive: type_default always yields Parametric; this is only a fallback.
			_ => None,
		},
		// PushButton/Group/Page/unknown → invalid (C++ ends with
		// return QVariant()).
		_ => None,
	}
}

pub(crate) fn numeric_input_property(
	props: &PropertySet,
	name: &str,
	value_type: ValueType,
) -> Option<NodeValue> {
	let double = |index| prop_double(props, name, index);
	match value_type {
		ValueType::Int => Some(NodeValue::Int(prop_int(props, name, 0) as i64)),
		ValueType::Float => Some(NodeValue::Float(double(0))),
		ValueType::Vec2 => Some(NodeValue::Vec2([double(0), double(1)])),
		ValueType::Vec3 => Some(NodeValue::Vec3([double(0), double(1), double(2)])),
		ValueType::Color => Some(NodeValue::Color([
			double(0),
			double(1),
			double(2),
			if props.get(name, 3).is_some() {
				double(3)
			} else {
				1.0
			},
		])),
		_ => None,
	}
}

pub(crate) fn choice_input_properties(
	props: &PropertySet,
	value_type: ValueType,
) -> Vec<(String, NodeValue)> {
	let mut option_labels = Vec::new();
	let mut option_values = Vec::new();
	for index in 0..props.dimension(ofx::P_CHOICE_OPTION) {
		option_labels.push(prop_str(props, ofx::P_CHOICE_OPTION, index));
	}
	for index in 0..props.dimension(ofx::P_CHOICE_ENUM) {
		option_values.push(prop_str(props, ofx::P_CHOICE_ENUM, index));
	}
	let option_labels_defined = props
		.snapshot()
		.iter()
		.any(|property| property.name == ofx::P_CHOICE_OPTION);
	if option_labels.is_empty() && !option_values.is_empty() && !option_labels_defined {
		option_labels = option_values.clone();
	}
	if option_values.is_empty() && !option_labels.is_empty() {
		option_values = option_labels.clone();
	}

	let order_count = props.dimension(ofx::P_CHOICE_ORDER);
	if order_count == option_labels.len() && option_labels.len() == option_values.len() {
		let mut indices: Vec<usize> = (0..option_labels.len()).collect();
		indices.sort_by_key(|index| prop_int(props, ofx::P_CHOICE_ORDER, *index));
		option_labels = indices
			.iter()
			.map(|index| option_labels[*index].clone())
			.collect();
		option_values = indices
			.iter()
			.map(|index| option_values[*index].clone())
			.collect();
	}

	let mut properties = Vec::new();
	for label in option_labels {
		properties.push(("combo_option".to_string(), NodeValue::Text(label)));
	}
	if value_type == ValueType::StrCombo {
		for value in option_values {
			properties.push(("combo_value".to_string(), NodeValue::Text(value)));
		}
	}
	properties
}

/// Per-plugin default-value cache (C++ g_plugin_param_defaults, plugin.cpp:37).
static DEFAULTS: OnceLock<Mutex<HashMap<String, HashMap<String, NodeValue>>>> = OnceLock::new();

fn defaults_slot() -> &'static Mutex<HashMap<String, HashMap<String, NodeValue>>> {
	DEFAULTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns the parameter default-value table for a plugin (process-level
/// cache), built on first access.
///
/// The cache key includes the plugin identifier and project extent; when building, Group/Page/PushButton
/// and empty-name parameters are skipped and all others are written through
/// [`default_value_for_param`] as `parameter name → NodeValue`. Returns a clone,
/// which the caller may modify freely. Concurrent first access is serialised by
/// a mutex (`OnceLock<Mutex<…>>`).
///
/// # Arguments
///
/// * `plugin_id` - Plugin identifier (cache key).
/// * `params` - That instance's parameter set; used only when building on first
///   access.
fn cached_defaults(
	plugin_id: &str,
	params: &crate::param::ParamSetInstance,
) -> HashMap<String, NodeValue> {
	let (width, height) = project_extent();
	let key = format!("{plugin_id}:{}:{}", width.to_bits(), height.to_bits());

	{
		let cache = defaults_slot().lock().unwrap_or_else(|e| e.into_inner());
		if let Some(hit) = cache.get(&key) {
			return hit.clone();
		}
	}
	let mut defaults = HashMap::new();
	for p in &params.params {
		let ofx_type = p.def.ofx_type.as_str();
		if ofx_type == ofx::TYPE_GROUP
			|| ofx_type == ofx::TYPE_PAGE
			|| ofx_type == ofx::TYPE_PUSHBUTTON
		{
			continue;
		}
		if p.def.name.is_empty() {
			continue;
		}
		if let Some(v) = default_value_for_param(&p.def) {
			defaults.insert(p.def.name.clone(), v);
		}
	}
	defaults_slot()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.insert(key, defaults.clone());
	defaults
}

// ---------------------------------------------------------------------------
// Color-semantics heuristics (plugin.cpp deduce_color_semantic, :133-222)
// ---------------------------------------------------------------------------

/// Decides whether an RGB/RGBA parameter is a color picker (`"color"`) or a
/// per-channel scalar group (`"scalar"`).
///
/// Applies the heuristics in order: label/hint/name containing color keywords
/// (color/colour/fill/tint/key) → color; containing scalar keywords
/// (gamma/contrast/gain/offset/…) → scalar; display min/max clearly outside
/// [0,1] → scalar; all channel defaults equal → scalar; parent group name or
/// group label containing scalar keywords → scalar; otherwise color. For
/// non-RGB/RGBA types returns "color" directly (callers only use this on Color
/// inputs).
///
/// # Arguments
///
/// * `def` - Parameter description (type + property set).
/// * `group_labels` - Group parameter name → display label (collected in the
///   first pass), used for the parent-group check in rule 5.
fn deduce_color_semantic(def: &ParamDef, group_labels: &HashMap<String, String>) -> &'static str {
	const COLOR_KEYWORDS: &[&str] = &["color", "colour", "fill", "tint", "key"];
	const SCALAR_KEYWORDS: &[&str] = &[
		"gamma",
		"contrast",
		"gain",
		"offset",
		"saturation",
		"exposure",
		"brightness",
		"lift",
		"multiply",
		"scale",
		"pivot",
	];

	if def.ofx_type != ofx::TYPE_RGB && def.ofx_type != ofx::TYPE_RGBA {
		return "color";
	}

	let label = prop_str(&def.props, ofx::PROP_LABEL, 0).to_lowercase();
	let hint = prop_str(&def.props, ofx::P_HINT, 0).to_lowercase();
	let name = def.name.to_lowercase();

	// Rule 1: explicit color keyword → color.
	for kw in COLOR_KEYWORDS {
		if label.contains(kw) || hint.contains(kw) || name.contains(kw) {
			return "color";
		}
	}

	// Rule 2: explicit scalar/grading keyword → scalar.
	for kw in SCALAR_KEYWORDS {
		if label.contains(kw) || hint.contains(kw) || name.contains(kw) {
			return "scalar";
		}
	}

	// Rule 3: display range clearly outside [0,1] → scalar.
	let dim = if def.ofx_type == ofx::TYPE_RGBA { 4 } else { 3 };
	for i in 0..dim {
		let dmin = prop_double(&def.props, ofx::P_DISPLAY_MIN, i);
		let dmax = prop_double(&def.props, ofx::P_DISPLAY_MAX, i);
		if dmin < -0.01 || dmax > 1.01 {
			return "scalar";
		}
	}

	// Rule 4: all default values equal → scalar (lean).
	let mut defs = [0.0f64; 4];
	for i in 0..dim {
		defs[i] = prop_double(&def.props, ofx::P_DEFAULT, i);
	}
	let all_equal = (1..dim).all(|i| defs[i] == defs[0]);
	if all_equal {
		return "scalar";
	}

	// Rule 5: parent group name contains a scalar keyword → scalar.
	let parent = prop_str(&def.props, ofx::P_PARENT, 0).to_lowercase();
	if !parent.is_empty() {
		let group_label = group_labels
			.get(&prop_str(&def.props, ofx::P_PARENT, 0))
			.map(|s| s.to_lowercase())
			.unwrap_or_default();
		for kw in SCALAR_KEYWORDS {
			if parent.contains(kw) || group_label.contains(kw) {
				return "scalar";
			}
		}
	}

	// Fallback.
	"color"
}

// ---------------------------------------------------------------------------
// clip display name (plugin.cpp clip_label_for_name, :248-270)
// ---------------------------------------------------------------------------

/// Computes the display name of a clip (texture input) on a node.
///
/// Transition-specific clip names are mapped first: `Source`→"Source",
/// `SourceFrom`→"From", `SourceTo`→"To"; otherwise the clip property
/// `OfxPropLabel` is preferred, falling back to the clip name itself when that
/// is empty. Corresponds to C++ `clip_label_for_name` (plugin.cpp:248-270).
///
/// # Arguments
///
/// * `name` - OFX clip name.
/// * `clip_props` - The clip's property set; pass `None` when it has no
///   properties.
fn clip_label_for_name(name: &str, clip_props: Option<&PropertySet>) -> String {
	// Transition-context clip names (ofxImageEffect.h:1435-1441).
	if name == SOURCE_CLIP {
		return "Source".to_string();
	}
	if name == "SourceFrom" {
		return "From".to_string();
	}
	if name == "SourceTo" {
		return "To".to_string();
	}
	if let Some(props) = clip_props {
		let label = prop_str(props, ofx::PROP_LABEL, 0);
		if !label.is_empty() {
			return label;
		}
	}
	name.to_string()
}

// ---------------------------------------------------------------------------
// Parameter translation: OFX parameters → node inputs (plugin.cpp:331-490)
// ---------------------------------------------------------------------------

/// Maps an OFX type → node input value type (the type table in
/// plugin.cpp:340-378; Group/Page and unknown types (k_none) have no input →
/// None and are skipped).
fn input_type_for(ofx_type: &str) -> Option<ValueType> {
	Some(match ofx_type {
		ofx::TYPE_INTEGER => ValueType::Int,
		ofx::TYPE_DOUBLE => ValueType::Float,
		ofx::TYPE_BOOLEAN => ValueType::Boolean,
		ofx::TYPE_STRING => ValueType::Text,
		ofx::TYPE_RGB | ofx::TYPE_RGBA => ValueType::Color,
		ofx::TYPE_CHOICE => ValueType::Combo,
		ofx::TYPE_DOUBLE2D | ofx::TYPE_INTEGER2D => ValueType::Vec2,
		ofx::TYPE_DOUBLE3D | ofx::TYPE_INTEGER3D => ValueType::Vec3,
		ofx::TYPE_STRCHOICE => ValueType::StrCombo,
		ofx::TYPE_BYTES | ofx::TYPE_CUSTOM => ValueType::Binary,
		ofx::TYPE_PUSHBUTTON => ValueType::PushButton,
		// parametric: value = JSON text of the default curve (see
		// [`crate::param_curve::curves_to_json`]).
		ofx::TYPE_PARAMETRIC => ValueType::Parametric,
		_ => return None,
	})
}

/// Builds the plugin's node input table (`NodeCore`) from a descriptor
/// instance.
///
/// Scans the parameters in two passes: the first collects group labels and the
/// page→parameter mapping; the second translates every value parameter into an
/// input (defaults from [`cached_defaults`], secret→HIDDEN, label→display_name,
/// the `ui_group`/`ui_page` properties, the parametric dimensions/domain/UI
/// color properties, Color's `color_semantic`+min/max+tooltip, and
/// Combo/StrCombo's `combo_option`/`combo_value` with a stable sort by
/// ChoiceOrder). Then turns every clip (except "Output") into a Texture input,
/// and finally decides effect_input: prefer the `Source` clip, else an existing
/// `Texture` input, otherwise add a `Texture` input when other clips exist and
/// select it.
///
/// # Arguments
///
/// * `inst` - Plugin instance that has been created and described.
///
/// The returned core is taken over by `PluginNode::new`; this function does not
/// register an instance.
fn build_core(inst: &Instance) -> NodeCore {
	let mut core = NodeCore::new();

	let defaults = crate::host::with_project_metadata(inst.creation_project, || {
		cached_defaults(
			&format!("{}:{}", inst.plugin.identifier, inst.context),
			&inst.params,
		)
	});

	// Pass 1: group/page labels and param→page mapping (plugin.cpp:300-330).
	let mut group_labels: HashMap<String, String> = HashMap::new();
	let mut page_for_param: HashMap<String, String> = HashMap::new();
	for p in &inst.params.params {
		let def = &p.def;
		match def.ofx_type.as_str() {
			ofx::TYPE_GROUP => {
				let label = prop_str(&def.props, ofx::PROP_LABEL, 0);
				group_labels.insert(
					def.name.clone(),
					if label.is_empty() {
						def.name.clone()
					} else {
						label
					},
				);
			}
			ofx::TYPE_PAGE => {
				let label = prop_str(&def.props, ofx::PROP_LABEL, 0);
				let page_label = if label.is_empty() {
					def.name.clone()
				} else {
					label
				};
				let count = def.props.dimension(ofx::P_PAGE_CHILD);
				for i in 0..count {
					let child = prop_str(&def.props, ofx::P_PAGE_CHILD, i);
					if child == ofx::PAGE_SKIP_ROW || child == ofx::PAGE_SKIP_COLUMN {
						continue;
					}
					page_for_param.insert(child, page_label.clone());
				}
			}
			_ => {}
		}
	}

	// Pass 2: value parameters → inputs (plugin.cpp:331-490).
	for p in &inst.params.params {
		let def = &p.def;
		let Some(value_type) = input_type_for(&def.ofx_type) else {
			continue;
		};
		let input_id = def.name.clone();
		if input_id.is_empty() {
			continue;
		}

		let is_secret = prop_int(&def.props, ofx::P_SECRET, 0) != 0;

		// Default value (cache table; C++ defaults.value(input_id)).
		let mut input = match defaults.get(&input_id) {
			Some(default_value) => {
				let input = Input::new(&input_id, value_type, default_value.clone());
				if !matches!(value_type, ValueType::PushButton) {
					core.set_standard_value(&input_id, 0, default_value.clone());
				}
				input
			}
			None => Input::new(&input_id, value_type, NodeValue::None),
		};

		// Persistant (OFX spelling) defaults to true. Only an explicit
		// zero excludes the value from project and recovery snapshots.
		if matches!(def.props.get(ofx::P_PERSISTANT, 0), Some(PropValue::Int(0))) {
			input.flags |= input_flags::TRANSIENT;
		}
		if is_secret {
			input.flags |= input_flags::HIDDEN;
		}
		if inst.context == crate::host::RETIMER && input_id == "SourceTime" {
			input
				.properties
				.push(("ofx_source_time".into(), NodeValue::Boolean(true)));
		}
		if def.ofx_type == ofx::TYPE_CUSTOM {
			input
				.properties
				.push(("ofx_custom".into(), NodeValue::Boolean(true)));
		}
		if matches!(def.props.get(ofx::P_INTERACT_V1,0),Some(PropValue::Pointer(ptr)) if !ptr.is_null())
		{
			input
				.properties
				.push(("ofx_interact".into(), NodeValue::Boolean(true)));
		}
		let label = prop_str(&def.props, ofx::PROP_LABEL, 0);
		input.display_name = if label.is_empty() {
			input_id.clone()
		} else {
			label
		};

		let parent = prop_str(&def.props, ofx::P_PARENT, 0);
		if !parent.is_empty() {
			let group = group_labels.get(&parent).cloned().unwrap_or(parent.clone());
			input
				.properties
				.push(("ui_group".to_string(), NodeValue::Text(group)));
		}
		if let Some(page) = page_for_param.get(&input_id) {
			input
				.properties
				.push(("ui_page".to_string(), NodeValue::Text(page.clone())));
		}

		for (key, property) in [
			("min", ofx::P_MIN),
			("max", ofx::P_MAX),
			("display_min", ofx::P_DISPLAY_MIN),
			("display_max", ofx::P_DISPLAY_MAX),
		] {
			if def.props.dimension(property) > 0 {
				if let Some(value) = numeric_input_property(&def.props, property, value_type) {
					input.properties.push((key.to_string(), value));
				}
			}
		}
		let hint = prop_str(&def.props, ofx::P_HINT, 0);
		if !hint.is_empty() {
			input
				.properties
				.push(("tooltip".to_string(), NodeValue::Text(hint)));
		}

		// Parametric-specific properties (consumer = inspector curve editor;
		// values moved over from the OfxParametricParameterSuite property
		// table):
		// - "parametric_dimension": int, dimension count;
		// - "parametric_range": Vec2, domain (lo, hi);
		// - "parametric_ui_colour": one per dimension (repeated key, matching
		//   the combo_option convention), Color([r,g,b,1]), taken from the
		//   double×3N property; not carried when unconfigured.
		// No parameter animation (phase 1) → not keyframable.
		if matches!(value_type, ValueType::Parametric) {
			input.flags |= input_flags::NOT_KEYFRAMABLE;
			let dim = prop_int(&def.props, ofx::P_PARAMETRIC_DIMENSION, 0).max(1);
			input.properties.push((
				"parametric_dimension".to_string(),
				NodeValue::Int(dim as i64),
			));
			input.properties.push((
				"parametric_range".to_string(),
				NodeValue::Vec2([
					prop_double(&def.props, ofx::P_PARAMETRIC_RANGE, 0),
					prop_double(&def.props, ofx::P_PARAMETRIC_RANGE, 1),
				]),
			));
			let colour_dim = def.props.dimension(ofx::P_PARAMETRIC_UI_COLOUR);
			for i in 0..dim as usize {
				if i * 3 + 2 >= colour_dim {
					break;
				}
				input.properties.push((
					"parametric_ui_colour".to_string(),
					NodeValue::Color([
						prop_double(&def.props, ofx::P_PARAMETRIC_UI_COLOUR, i * 3),
						prop_double(&def.props, ofx::P_PARAMETRIC_UI_COLOUR, i * 3 + 1),
						prop_double(&def.props, ofx::P_PARAMETRIC_UI_COLOUR, i * 3 + 2),
						1.0,
					]),
				));
			}
		}

		if matches!(value_type, ValueType::Color) {
			if def.ofx_type == ofx::TYPE_RGB {
				input
					.properties
					.push(("ofx_rgb".into(), NodeValue::Boolean(true)));
			}
			let semantic = deduce_color_semantic(def, &group_labels);
			input.properties.push((
				"color_semantic".to_string(),
				NodeValue::Text(semantic.to_string()),
			));
		}

		if matches!(value_type, ValueType::Combo | ValueType::StrCombo) {
			input
				.properties
				.extend(choice_input_properties(&def.props, value_type));
		}

		core.add_input(input);
	}

	// clip → texture input (plugin.cpp:492-501).
	let mut has_texture_input = false;
	for clip in &inst.clips {
		if clip.name == "Output" {
			continue;
		}
		let mut input = Input::new(&clip.name, ValueType::Texture, NodeValue::None);
		input.display_name = clip_label_for_name(&clip.name, Some(&clip.props));
		if clip.optional_mask() {
			input.flags |= input_flags::NOT_KEYFRAMABLE;
			input
				.properties
				.push(("ofx_mask".into(), NodeValue::Boolean(true)));
		}
		core.add_input(input);
		has_texture_input = true;
	}

	// effect_input selection (plugin.cpp:503-514).
	let primary = |name: &str| {
		core.get_input(name).is_some_and(|i| {
			i.value_type == ValueType::Texture && !i.properties.iter().any(|(k, _)| k == "ofx_mask")
		})
	};
	if primary(SOURCE_CLIP) {
		core.effect_input = SOURCE_CLIP.into();
	} else if primary(TEXTURE_INPUT) {
		core.effect_input = TEXTURE_INPUT.into();
	} else if has_texture_input {
		// General effects may name the optional mask Source or tex_in.
		// Reserve their actual image input for the chain in that case.
		let collision = core.has_input(SOURCE_CLIP) || core.has_input(TEXTURE_INPUT);
		if let Some(clip) = inst.clips.iter().find(|c| {
			collision
				&& c.name != "Output"
				&& !c.optional_mask()
				&& prop_int(&c.props, crate::descriptor::CLIP_OPTIONAL, 0) == 0
		}) {
			core.effect_input = clip.name.clone();
		} else {
			let mut name = TEXTURE_INPUT.to_string();
			while core.has_input(&name) {
				name.push('_');
			}
			let mut input = Input::new(&name, ValueType::Texture, NodeValue::None);
			input.display_name = "Texture".into();
			core.add_input(input);
			core.effect_input = name;
		}
	}

	if matches!(
		inst.plugin
			.descriptor
			.props
			.get("OfxImageEffectPropSupportsMultiResolution", 0),
		Some(crate::property::Value::Int(0))
	) {
		if let Some(input) = core.get_input_mut(quercus_node::node::ENABLED_INPUT) {
			input
				.properties
				.push(("ofx_native_raster".into(), NodeValue::Boolean(true)));
		}
	}
	core
}

fn explicit_contexts() -> [(&'static str, &'static str); 3] {
	[
		("ofx:retimer:", crate::host::RETIMER),
		("ofx:tracker:", crate::host::TRACKER),
		("ofx:paint:", crate::host::PAINT),
	]
}

/// Return the plug-in's authored menu hierarchy without conflating it
/// with the render context. Explicit context aliases use the same descriptor.
pub fn plugin_grouping(type_id: &str) -> String {
	let identifier = explicit_contexts()
		.into_iter()
		.find_map(|(prefix, _)| type_id.strip_prefix(prefix))
		.unwrap_or(type_id);
	let Some(plugin) = Host::global().cache.find(identifier) else {
		return String::new();
	};
	match plugin.descriptor.props.get("OfxImageEffectPluginPropGrouping", 0) {
		Some(PropValue::String(text)) => text.to_string_lossy().into_owned(),
		_ => String::new(),
	}
}

/// Maps an OFX image-effect context to the factory's display sub-category.
///
/// `OfxImageEffectContextFilter/Generator/Transition` map to
/// Filter/Generator/Transition respectively, and everything else (General and
/// unknown contexts) maps to "General". The result is written to
/// `DynamicNodeMeta::sub_category` and determines the grouping in the create
/// menu.
///
/// # Arguments
///
/// * `context` - OFX context string.
fn sub_category_for(context: &str) -> &'static str {
	match context {
		crate::host::RETIMER => "Retimer",
		crate::host::TRACKER => "Tracker",
		crate::host::PAINT => "Paint",
		"OfxImageEffectContextFilter" => "Filter",
		"OfxImageEffectContextGenerator" => "Generator",
		"OfxImageEffectContextTransition" => "Transition",
		_ => "General",
	}
}

/// The plugin's display name in the create menu.
///
/// Takes the descriptor's `OfxPropLabel`; when that is empty it falls back to
/// the plugin identifier so the menu entry is never empty. Corresponds to C++
/// `PluginNode::name` (plugin.cpp:517-524).
///
/// # Arguments
///
/// * `inst` - Plugin instance (reads `inst.plugin.descriptor.props`).
fn plugin_display_name(inst: &Instance) -> String {
	let label = prop_str(&inst.plugin.descriptor.props, ofx::PROP_LABEL, 0);
	if label.is_empty() {
		inst.plugin.identifier.clone()
	} else {
		label
	}
}

/// The description text of the plugin descriptor.
///
/// Reads the `OfxPropPluginDescription` property; returns an empty string when
/// the plugin does not provide it (not `None`; callers use it directly as an
/// empty description). Corresponds to C++ `PluginNode::description`
/// (plugin.cpp:531-538).
///
/// # Arguments
///
/// * `inst` - Plugin instance (reads the descriptor property set).
fn plugin_description(inst: &Instance) -> String {
	prop_str(&inst.plugin.descriptor.props, PROP_PLUGIN_DESCRIPTION, 0)
}

// ---------------------------------------------------------------------------
// Node construction (a fresh instance per graph build—the C++ library entry
// sharing one instance is the Qt parent/child ownership model; on the Rust side
// each node owning an exclusive instance is required for duplicate and
// concurrent rendering)
// ---------------------------------------------------------------------------

/// Creates a new plugin instance for `(identifier, context)` and wraps it as a
/// node.
///
/// Creates the instance through `Host::global().create_instance`, lets
/// [`build_core`] produce the input table, reads the display name/description/
/// sub-category, registers the instance in the registry, then wraps it with
/// `PluginNode::new` and returns `(core, behavior)`. Returns `None` when
/// instance creation fails (e.g. the plugin does not support that context), and
/// the caller falls back to an empty plugin node.
///
/// # Arguments
///
/// * `identifier` - Plugin identifier (also used as the factory type id).
/// * `context` - OFX image-effect context string; determines the display
///   sub-category.
fn create_plugin_node(
	type_id: &str,
	identifier: &str,
	context: &str,
) -> Option<(NodeCore, Box<dyn NodeBehavior>)> {
	let inst = Host::global()
		.create_instance(identifier, Some(context))
		.ok()?;
	let core = build_core(&inst.value);
	let name = plugin_display_name(&inst.value);
	let description = plugin_description(&inst.value);
	let sub_category = sub_category_for(context).to_string();
	let id = register_instance(inst);
	let node = PluginNode::new(
		PluginInstanceHandle(id),
		name,
		type_id.to_string(),
		description,
		sub_category,
	);
	Some((core, Box::new(node)))
}

mod loading;

/// Scans the host's plugin cache and registers dynamic entries with the node
/// factory (C++ `NodeFactory::register_plugin_nodes`, factory.cpp:148-186).
/// Returns the list of newly registered type ids; existing ids are skipped
/// (register_dynamic de-duplicates, matching the C++ existing_ids check).
pub fn register_plugin_nodes() -> Vec<String> {
	install_render_executor();

	let host = Host::global();
	let mut registered = Vec::new();
	for (plugin, hidden) in host.cache.plugins_for_registration() {
		// Metadata instance (name/description; discarded after creation).
		// Context selection: filter first, falling back in order when
		// instantiation fails (createInstance of plugins like TrackerPM only
		// runs under tracker/general/paint). A plugin where every context fails
		// cannot be instantiated (common for vendor-suite-only plugins such as
		// Vegas stereo)—log the reason, do not skip silently.
		let (context, inst) = match host.create_instance_preferred(&plugin.identifier) {
			Ok(pair) => pair,
			Err(e) => {
				eprintln!("[ofx] {}: instance creation failed: {e}", plugin.identifier);
				continue;
			}
		};
		// Keep the legacy ID for existing projects. An explicit context ID
		// must never reopen as General when the plug-in supports both.
		let mut register = |type_id: String, context: String, inst: &Instance, hidden: bool| {
			let name = plugin_display_name(inst);
			let description = plugin_description(inst);
			let sub_category = sub_category_for(&context).to_string();
			loading::remember_schema(&type_id, build_core(inst));
			let identifier = plugin.identifier.clone();
			// Normalize even a legacy bare-ID load to its resolved context.
			let key = explicit_contexts()
				.into_iter()
				.find(|(_, name)| *name == context)
				.map(|(prefix, _)| format!("{prefix}{identifier}"))
				.unwrap_or_else(|| type_id.clone());
			let create: DynNodeConstructor =
				Arc::new(move || create_plugin_node(&key, &identifier, &context));
			let meta = DynamicNodeMeta {
				hidden,
				type_id: type_id.clone(),
				name,
				categories: vec![Category::OpenFx],
				sub_category,
				description,
				create,
			};
			if quercus_node::factory::Factory::global().register_dynamic(meta) && !hidden {
				registered.push(type_id);
			}
		};
		let specialized = explicit_contexts().iter().any(|(_, name)| *name == context);
		register(
			plugin.identifier.clone(),
			context.clone(),
			&inst.value,
			hidden || specialized,
		);
		if let Some((prefix, _)) = explicit_contexts()
			.into_iter()
			.find(|(_, name)| *name == context)
		{
			register(
				format!("{prefix}{}", plugin.identifier),
				context.clone(),
				&inst.value,
				hidden,
			);
		}
		drop(inst);
		for (prefix, name) in explicit_contexts() {
			let type_id = format!("{prefix}{}", plugin.identifier);
			if context != name && plugin.contexts.iter().any(|c| c == name) {
				match host.create_instance(&plugin.identifier, Some(name)) {
					Ok(other) => register(type_id, name.into(), &other.value, hidden),
					Err(error) => {
						eprintln!("[ofx] {}: {name} unavailable: {error}", plugin.identifier)
					}
				}
			}
		}
	}
	registered
}

// ---------------------------------------------------------------------------
// Render executor + duplicator (the quercusplugin-side half of dependency
// inversion)
// ---------------------------------------------------------------------------

/// Writes text-family parameters back to the plugin instance (POD value
/// overrides cannot express strings, so `set_ofx` is used directly).
///
/// Dispatches on the parameter's OFX type: String → `ParamValue::String`,
/// StrChoice → `ParamValue::StrChoice` (text containing NUL is rejected; a
/// failing `CString::new` is ignored), Parametric → parses the JSON into a
/// curve set and writes it back as `ParamValue::Parametric` (format described
/// in [`crate::param_curve::curves_from_json`]). A missing parameter,
/// mismatched type, or invalid JSON is silently ignored.
///
/// # Arguments
///
/// * `inst` - Target plugin instance.
/// * `key` - Parameter name (OFX parameter identifier).
/// * `text` - Text form of the new value; curve JSON for Parametric
///   parameters.
fn set_text_param(inst: &Instance, key: &str, text: &str) {
	let Some(p) = inst.params.find(key) else {
		return;
	};
	match p.def.ofx_type.as_str() {
		ofx::TYPE_STRING => {
			let Ok(cs) = CString::new(text) else {
				return;
			};
			p.set_ofx(ParamValue::String(cs));
		}
		ofx::TYPE_STRCHOICE => {
			let Ok(cs) = CString::new(text) else {
				return;
			};
			p.set_ofx(ParamValue::StrChoice(cs));
		}
		ofx::TYPE_PARAMETRIC => {
			if let Some(curves) = crate::param_curve::curves_from_json(text) {
				p.set_ofx(ParamValue::Parametric(curves));
			}
		}
		_ => {}
	}
}

// Both temporal planning and execution read these values under the instance lock.
fn install_non_pod(inst: &Instance, key: &str, nv: &NodeValue) {
	match nv {
		NodeValue::Binary(_) => {
			if let Some(param) = inst.params.find(key) {
				if let Some(value) = param.value_from_node_value(nv) {
					param.set_ofx(value);
				}
			}
		}
		NodeValue::Text(s) | NodeValue::StrCombo(s) => set_text_param(inst, key, s),
		_ => {}
	}
}

fn plugin_frames_needed(
	payload: &quercus_node::nodes::plugin::PluginJobPayload,
	project: quercus_render::eval::ProjectMetadata,
	metadata: &quercus_render::eval::ClipMetadata,
	inputs: &[(String, crate::render::Texture)],
) -> quercus_render::error::Result<Vec<(String, Vec<(f64, f64)>)>> {
	let inst = instance_from_id(payload.instance.0)
		.ok_or_else(|| quercus_render::error::Error::NotFound)?;
	if !inst.value.uses_temporal_access() {
		return Ok(Vec::new());
	}
	let mut values = Vec::new();
	for (key, value) in payload.values.iter() {
		if let Some(value) = crate::node::Value::from_node_value(value) {
			values.push((key.clone(), value));
		}
	}
	let _sequence_lock = crate::param::lock_instance_action(&inst.value, true)
		.map_err(|_| quercus_render::error::Error::State)?;
	for (key, nv) in &payload.values {
		install_non_pod(&inst.value, key, nv);
	}
	crate::render_driver::frames_needed_for_job(
		&inst.value,
		&values,
		&payload.animations,
		payload.time.to_f64(),
		project,
		metadata,
		inputs,
	)
	.map_err(|error| quercus_render::error::Error::Failed(error.to_string()))
}

/// Render-executor slot implementation: hands a `PluginJobRequest` to the
/// plugin render path.
///
/// Handles only `JobSpec::Plugin`: looks up the registry by `instance`; writes
/// the text/StrChoice/curves in `values` back to the instance
/// ([`set_text_param`]) and collects POD values as numeric overrides for
/// `render_driver`; creates the output texture at the input texture size (for
/// GPU inputs with `QUERCUS_OFX_GL` + GL zero-copy, uses a GPU texture from the
/// same `GpuContext`, otherwise CPU F32; creation failure also falls back to
/// CPU); finally calls `render_driver::render_frame` and returns the output
/// texture.
///
/// # Arguments
///
/// * `req` - Render request: `spec` (plugin instance id, time, effect input,
///   input table, parameter overrides) and `src` (the evaluated input texture,
///   which must not be a dummy).
///
/// # Errors
///
/// * `Error::Invalid`: `spec` is not `JobSpec::Plugin`.
/// * `Error::Failed`: the instance is not registered (already released), the
///   input is a dummy, output frame allocation fails, or the plugin render
///   fails.
fn execute_plugin_job(
	req: &quercus_render::eval::PluginJobRequest<'_>,
) -> quercus_render::error::Result<quercus_core::texture::Texture> {
	use quercus_render::error::Error;

	let quercus_render::eval::JobSpec::Plugin {
		instance,
		type_id: _,
		time,
		effect_input_id,
		inputs,
		temporal_inputs,
		metadata,
		values,
		animations,
		project,
	} = req.spec
	else {
		return Err(Error::Invalid);
	};

	let inst = instance_from_id(*instance).ok_or_else(|| {
		Error::Failed(format!(
			"plugin instance {instance} is not registered (instance already released?)"
		))
	})?;

	let generator = inst.value.context == "OfxImageEffectContextGenerator" && req.src.is_dummy();
	if req.src.is_dummy() && !generator {
		return Err(Error::Failed(
			"plugin job has no available input texture".into(),
		));
	}

	// Parameter injection: the numeric family goes through render_driver's POD
	// overrides; the string/curve family has no POD representation, so
	// set_ofx is called directly here (matching pluginrenderer.cpp's
	// StringInstance::set branch + parametric JSON write-back).
	let mut pod_values = Vec::new();
	for (key, nv) in values {
		match nv {
			NodeValue::Text(_) | NodeValue::StrCombo(_) => {}
			NodeValue::PushButton | NodeValue::None => {}
			other => {
				if let Some(v) = crate::node::Value::from_node_value(other) {
					pod_values.push((key.clone(), v));
				}
			}
		}
	}

	// Output texture: same size as the input. For GPU inputs with backend
	// OpenFX GL zero-copy support, the output must also be a GPU texture on the
	// same GpuContext; otherwise keep CPU F32 (the old path). Creation failure
	// falls back to CPU without blocking the plugin.
	let (w, h) = if generator {
		project.generator_size()
	} else {
		req.src.size()
	};
	let dst = match &req.src {
		quercus_core::texture::Texture::Gpu { ctx, .. } => {
			let gpu = ctx
				.as_any()
				.and_then(|a| a.downcast_ref::<quercus_core::backend::GpuContext>());
			match gpu {
				// CPU-only OFX renders must not target a GPU texture: the
				// CPU image would be uploaded and then downloaded again,
				// which has been losing the Vulkan device on the graph path.
				Some(gpu)
					if gpu.supports_gl_zerocopy()
						&& std::env::var_os("QUERCUS_OFX_GL").is_some() =>
				{
					match gpu.create_texture(w, h) {
						Ok(token) => quercus_core::texture::Texture::gpu(
							ctx.clone(),
							token,
							w,
							h,
							quercus_core::PixelFormat::F32,
						),
						Err(err) => {
							eprintln!("[ofx] GPU output texture unavailable, CPU fallback: {err}");
							quercus_core::texture::Texture::wrap_frame(
								quercus_render::eval::generate_frame(
									quercus_core::Rational::from_double(*time),
									(w, h),
									quercus_core::PixelFormat::F32,
								)?,
							)
						}
					}
				}
				_ => quercus_core::texture::Texture::wrap_frame(
					quercus_render::eval::generate_frame(
						quercus_core::Rational::from_double(*time),
						(w, h),
						quercus_core::PixelFormat::F32,
					)?,
				),
			}
		}
		_ => quercus_core::texture::Texture::wrap_frame(quercus_render::eval::generate_frame(
			quercus_core::Rational::from_double(*time),
			(w, h),
			quercus_core::PixelFormat::F32,
		)?),
	};
	let job = crate::render_driver::RenderJob {
		time: *time,
		dst,
		src: (!generator).then(|| req.src.clone()),
		effect_input_id: effect_input_id.clone(),
		inputs: inputs.clone(),
		temporal_inputs: temporal_inputs.clone(),
		metadata: metadata.clone(),
		values: pod_values,
		animations: animations.clone(),
		project: *project,
		// GL render path: OpenGL-only plugins (CImg suite) return
		// kOfxStatErrMissingHostFeature directly in isIdentity on the CPU path
		// (the purple-frame root cause). The marker context only serves
		// use_opengl kind determination; real GL rendering goes through
		// gl_bridge's offscreen context (also available in the headless
		// quercus-worker process).
		renderer: Some(std::sync::Arc::new(crate::render::GlKindMarker)),
		clear_destination: false,
		interactive: project.interactive,
	};
	let _sequence_lock =
		crate::param::lock_instance_action(&inst.value, true).map_err(|_| Error::State)?;
	// String and curve storage is read through raw OFX pointers during the
	// action. Replace it only after excluding every other render on this
	// instance, and keep the lock through begin/render/end.
	for (key, nv) in values {
		install_non_pod(&inst.value, key, nv);
	}
	let _clock = crate::suites::FrameClock::enter(job.project.sanitized().frame_rate)
		.map_err(|_| Error::Invalid)?;
	let _scale = crate::render_driver::GraphScale::enter(&job);
	inst.value.set_project_metadata(job.project);
	crate::render_driver::prepare_clips(&inst.value, &job);
	let half = inst
		.value
		.lifecycle
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.half_step;
	let range = crate::instance::OfxRangeD {
		min: *time,
		max: *time
			+ if half {
				0.5 / job.project.sanitized().frame_rate
			} else {
				0.
			},
	};
	if inst.value.requires_order() {
		return crate::ordered::execute(*instance, &inst, &job);
	}
	let sequence_started =
		match crate::render_driver::begin_sequence_locked(&inst.value, range, job.renderer.clone())
		{
			Ok(()) => true,
			Err(err)
				if err.ofx_status() == Some(crate::suites::status::ERR_MISSING_HOST_FEATURE) =>
			{
				false
			}
			Err(err) => {
				return Err(Error::Failed(format!(
					"beginSequenceRender failed: {err:?}"
				)))
			}
		};
	let render_result = crate::render_driver::render_frame_locked(&inst.value, &job);
	let end_result = if sequence_started {
		crate::render_driver::end_sequence_locked(&inst.value, range)
	} else {
		Ok(())
	};
	let (out, _rois) = match (render_result, end_result) {
		(Err(err), _) => {
			return Err(Error::Failed(format!("plugin render failed: {err:?}")));
		}
		(Ok(_), Err(err)) => {
			return Err(Error::Failed(format!("endSequenceRender failed: {err:?}")));
		}
		(Ok(result), Ok(())) => result,
	};
	Ok(out)
}

/// Duplicator slot implementation: creates a **new** plugin instance for a
/// duplicated node.
///
/// Looks up the old handle to get the identifier and context, calls
/// createInstance again through `Host`, then registers the new instance in the
/// registry and returns the new handle. Returns `None` when the old instance is
/// not found or the new one cannot be created; `PluginNode::duplicate` then
/// also returns `None` (duplication failed). Each node owns an exclusive
/// instance, so duplicated nodes do not share parameter state with the node
/// they were copied from.
///
/// # Arguments
///
/// * `old` - Instance handle of the node being duplicated.
fn duplicate_instance(old: PluginInstanceHandle) -> Option<PluginInstanceHandle> {
	let inst = instance_from_id(old.0)?;
	let identifier = inst.value.plugin.identifier.clone();
	let context = inst.value.context.clone();
	let new_inst = Host::global()
		.create_instance(&identifier, Some(&context))
		.ok()?;
	Some(PluginInstanceHandle(register_instance(new_inst)))
}

static EXECUTOR_INSTALLED: OnceLock<()> = OnceLock::new();

/// Installs the render executor into quercusrender's executor slot and the
/// duplicator into quercusnode (idempotent). [`register_plugin_nodes`] already
/// includes this; the app may also call it directly when initialising the
/// render pipeline on its own.
pub fn install_render_executor() {
	EXECUTOR_INSTALLED.get_or_init(|| {
		crate::node::install_graph_lifecycle_observer();
		quercus_node::nodes::plugin::set_plugin_destructor(Some(Arc::new(
			crate::node::destroy_ofx_instance,
		)));
		quercus_render::eval::set_plugin_executor(Some(Arc::new(execute_plugin_job)));
		quercus_render::eval::set_plugin_frames_needed(Some(Arc::new(plugin_frames_needed)));
		quercus_render::eval::set_plugin_temporal_query(|id, name| {
			instance_from_id(id)
				.filter(|inst| inst.value.plugin.identifier == name)
				.is_none_or(|inst| inst.value.uses_temporal_access())
		});
		quercus_render::eval::set_plugin_instance_factory(Some(Arc::new(shared_plugin_instance)));
		quercus_render::eval::set_plugin_gpu_query(Some(Arc::new(|identifier: &str| {
			if std::env::var_os("QUERCUS_OFX_GL").is_none() {
				return false;
			}
			let Some(id) = shared_plugin_instance(identifier, 0) else {
				return false;
			};
			instance_from_id(id)
				.map(|inst| crate::render_driver::plugin_supports_opengl(&inst.value))
				.unwrap_or(false)
		})));
		quercus_node::nodes::plugin::set_plugin_duplicator(Some(Arc::new(duplicate_instance)));
	});
}

// ---------------------------------------------------------------------------
// Shared instances for the montage render path (the render process lazily
// creates per plugin identifier + process-level cache)
// ---------------------------------------------------------------------------

/// A montage effect stack carries a plugin identifier and a stable instance key
/// (zero when the caller has no node-specific key). The render process creates
/// instances on demand and caches them by `(type_id, instance_key)`, so two OFX
/// nodes using the same plugin never share private state.
fn shared_plugin_instance(identifier: &str, instance_key: u64) -> Option<u64> {
	static SHARED: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
	let cache = SHARED.get_or_init(|| Mutex::new(HashMap::new()));
	let cache_key = format!("{identifier}#{instance_key}");
	if let Some(&id) = cache
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&cache_key)
	{
		return Some(id);
	}
	let host = Host::global();
	let inst = if let Some((id, name)) = explicit_contexts()
		.into_iter()
		.find_map(|(prefix, name)| identifier.strip_prefix(prefix).map(|id| (id, name)))
	{
		host.create_instance(id, Some(name)).ok()?
	} else {
		host.create_instance_preferred(identifier).ok()?.1
	};
	let id = register_instance(inst);
	cache
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.insert(cache_key, id);
	Some(id)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests;
