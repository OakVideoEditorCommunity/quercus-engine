use super::{EditorSessionHandle, str_arg};
use quercus_core::pathmapping;
use quercus_node::footage::FootageBehavior;
use quercus_node::value::NodeValue;
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct Mapping {
	#[serde(alias = "Source")]
	source: String,
	#[serde(alias = "Target")]
	target: String,
}

/// Replaces the process-local external path mapping table with a JSON array of
/// `{source,target}` absolute path prefixes. An empty array clears the table.
///
/// # Safety
///
/// `json` must point to `json_len` readable UTF-8 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_set_path_mappings(
	json: *const u8,
	json_len: usize,
) -> bool {
	let Some(json) = (unsafe { str_arg(json, json_len) }) else {
		return false;
	};
	let Ok(mappings) = serde_json::from_str::<Vec<Mapping>>(json) else {
		return false;
	};
	pathmapping::set_path_mappings(
		mappings
			.into_iter()
			.map(|mapping| (PathBuf::from(mapping.source), PathBuf::from(mapping.target)))
			.collect(),
	);
	true
}

/// Rewrites footage filenames and text-valued external parameters at a complete
/// path-component boundary. This updates the project itself and is intended for
/// local libraries; remote libraries should use path mappings instead.
///
/// # Safety
///
/// `session` must be a live editor handle, and both paths must be readable
/// UTF-8 absolute path prefixes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_relocate_path_prefix(
	session: *const EditorSessionHandle,
	source: *const u8,
	source_len: usize,
	target: *const u8,
	target_len: usize,
) -> bool {
	let (Some(session), Some(source), Some(target)) = (
		(unsafe { session.as_ref() }),
		(unsafe { str_arg(source, source_len) }),
		(unsafe { str_arg(target, target_len) }),
	) else {
		return false;
	};
	let source = Path::new(source);
	let target = Path::new(target);
	if !source.is_absolute() || !target.is_absolute() {
		return false;
	}
	let project = session.project();
	let mut project = project.lock().unwrap_or_else(|e| e.into_inner());
	let mut changed = false;
	for id in project.graph.node_ids() {
		let Some(entry) = project.graph.get_mut(id) else {
			continue;
		};
		if let Some(footage) = entry
			.behavior
			.as_any_mut()
			.and_then(|behavior| behavior.downcast_mut::<FootageBehavior>())
		{
			if let Some(mapped) =
				pathmapping::remap_prefix(Path::new(&footage.filename), source, target)
			{
				footage.filename = mapped.to_string_lossy().into_owned();
				changed = true;
			}
		}
		for value in entry.core.standard_values.values_mut() {
			if let NodeValue::Text(text) = value {
				if let Some(mapped) = pathmapping::remap_prefix(Path::new(text), source, target) {
					*text = mapped.to_string_lossy().into_owned();
					changed = true;
				}
			}
		}
	}
	if changed {
		project.modified = true;
	}
	changed
}

#[cfg(test)]
mod tests {
	use super::*;
	use quercus_node::project::Project;

	#[test]
	fn relocates_footage_and_external_text_parameters() {
		let project = Project::new();
		let (mut core, mut behavior) = FootageBehavior::create();
		behavior
			.as_any_mut()
			.and_then(|behavior| behavior.downcast_mut::<FootageBehavior>())
			.unwrap()
			.filename = "/media/lut.cube".into();
		core.set_standard_value("lut", -1, NodeValue::Text("/media/lut.cube".into()));
		let footage = project.lock().unwrap().graph.add_node(core, behavior);
		let session = crate::editor::session_from_project_arc(project);
		assert!(unsafe {
			quercus_editor_relocate_path_prefix(session, "/media".as_ptr(), 6, "/local".as_ptr(), 6)
		});
		let project = unsafe { &*session }.project();
		let project = project.lock().unwrap();
		let entry = project.graph.get(footage).unwrap();
		let footage = entry
			.behavior
			.as_any()
			.and_then(|behavior| behavior.downcast_ref::<FootageBehavior>())
			.unwrap();
		assert_eq!(footage.filename, "/local/lut.cube");
		assert!(
			entry.core.standard_values.values().any(|value| {
				matches!(value, NodeValue::Text(text) if text == "/local/lut.cube")
			})
		);
		unsafe { crate::editor::quercus_editor_release(session) };
	}
}
