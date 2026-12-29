//! Merge a detached timeline loader result without replacing the active project.
use super::*;
use quercus_node::folder::FolderBehavior;

/// Returns the new folder identity, or QUERCUS_NODE_ID_INVALID before mutation
/// if the source has no sequences or the target folder no longer exists.
///
/// # Safety
/// Both handles must be live and distinct. The caller must exclusively own the
/// temporary source, release it after this call and supply readable UTF-8 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_import_sequences(
	session: *const EditorSessionHandle,
	source: *const EditorSessionHandle,
	parent: u64,
	name: *const u8,
	name_len: usize,
) -> u64 {
	let (Some(dst), Some(src), Some(name)) = (
		unsafe { session.as_ref() },
		unsafe { source.as_ref() },
		unsafe { str_arg(name, name_len) },
	) else {
		return QUERCUS_NODE_ID_INVALID;
	};
	let project = dst.project();
	let input = src.project();
	if Arc::ptr_eq(&project, &input) || name.trim().is_empty() {
		return QUERCUS_NODE_ID_INVALID;
	}
	let mut state = dst.inner.lock().unwrap_or_else(|e| e.into_inner());
	let source_state = src.inner.lock().unwrap_or_else(|e| e.into_inner());
	let parent = {
		let p = project.lock().unwrap_or_else(|e| e.into_inner());
		let id = if parent == QUERCUS_NODE_ID_INVALID {
			p.root
		} else if let Some(id) = NodeId::from_identity(parent) {
			id
		} else {
			return QUERCUS_NODE_ID_INVALID;
		};
		if !editor_commands::is_folder(&p.graph, id) {
			return QUERCUS_NODE_ID_INVALID;
		}
		id
	};
	editor_commands::ensure_sequences_mounted(&input);
	let mut src = input.lock().unwrap_or_else(|e| e.into_inner());
	if !editor_commands::is_folder(&src.graph, src.root)
		|| editor_commands::sequence_ids(&src).is_empty()
	{
		return QUERCUS_NODE_ID_INVALID;
	}
	editor_commands::create_bin_edit(&project, parent, "Import Sequences", || {
		let mut dst = project.lock().unwrap_or_else(|e| e.into_inner());
		let root = src.root.identity();
		let map = quercus_node::serializer::import_graph(&mut dst.graph, &mut src.graph);
		let id = map[&root];
		let entry = dst.graph.get_mut(id).unwrap();
		entry.core.label = name.to_owned();
		entry.core.bin_folder = Some(parent);
		entry
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<FolderBehavior>()
			.unwrap()
			.name = name.to_owned();
		dst.graph
			.get_mut(parent)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<FolderBehavior>()
			.unwrap()
			.add_child(id);
		drop(dst);
		for (old, seq) in &source_state.sequences {
			if let Some(&new) = map.get(&old.identity()) {
				state.sequences.insert(new, seq.clone());
			}
		}
		for &new in map.values() {
			quercus_ofx_plugin::node::bind_ofx_node(project.clone(), new);
		}
		Ok(id)
	})
	.map_or(QUERCUS_NODE_ID_INVALID, NodeId::identity)
}

#[test]
fn import_remaps_markers_without_switching_sequences() {
	let _undo_lock = editor_commands::test_lock();
	unsafe {
		let dst = quercus_editor_new();
		let src = quercus_editor_new();
		let original = quercus_editor_create_sequence(dst, b"A".as_ptr(), 1);
		quercus_editor_create_sequence(src, b"B".as_ptr(), 1);
		auxiliary::add_marker_for_test(src, "Imported");
		assert_ne!(
			quercus_editor_import_sequences(dst, src, QUERCUS_NODE_ID_INVALID, b"Bin".as_ptr(), 3),
			QUERCUS_NODE_ID_INVALID
		);
		quercus_editor_release(src);
		assert_eq!(quercus_editor_current_sequence(dst), original);
		assert_eq!(auxiliary::quercus_editor_marker_count(dst), 0);
		let project = (*dst).project();
		let ids = editor_commands::sequence_ids(&project.lock().unwrap());
		assert_eq!(ids.len(), 2);
		let copy = ids
			.into_iter()
			.find(|id| id.identity() != original)
			.unwrap();
		assert!(quercus_editor_set_current_sequence(dst, copy.identity()));
		assert_eq!(auxiliary::quercus_editor_marker_count(dst), 1);
		quercus_editor_release(dst);
	}
}
