//! Session-aware recovery snapshots for external editor hosts.

use super::{EditorSessionHandle, sync_auxiliary_to_settings};
use quercus_storage::error;

/// Serializes an editor session to UTF-8 OVE XML, including markers and the work area.
///
/// Synchronizes session metadata into the project's settings, as editor save
/// does, without writing a file, changing the project filename or marking the
/// project clean. Returns the full byte count excluding the terminating NUL.
/// A null buffer or zero capacity queries the size. When the return value is
/// at least the capacity, the output was truncated and must not be persisted.
/// Negative results are storage errors.
///
/// # Safety
///
/// The session must be null or live. Serialize access to the session and
/// project, including aliases and undo/redo, across the size query and copy.
/// The buffer must be null or writable for the supplied capacity.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_editor_save_to_bytes(
	session: *const EditorSessionHandle,
	buf: *mut u8,
	cap: usize,
) -> i32 {
	let Some(session) = (unsafe { session.as_ref() }) else {
		return error::QUERCUSSTORAGE_E_INVALID;
	};
	sync_auxiliary_to_settings(session);
	let project = unsafe { super::quercus_editor_project(session) };
	let size = unsafe { crate::node::quercus_project_save_to_bytes(project, buf, cap) };
	unsafe { crate::node::quercus_project_release(project) };
	size
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{editor, node};
	use std::ptr;

	#[test]
	fn recovery_preserves_markers_without_changing_save_target_or_dirty_flag() {
		unsafe {
			assert!(quercus_editor_save_to_bytes(ptr::null(), ptr::null_mut(), 0) < 0);
			let session = editor::quercus_editor_new();
			assert!(!session.is_null());
			let project = (*session).project();
			{
				let mut guard = project.lock().unwrap();
				guard.modified = true;
				guard.filename = "original.ove".into();
			}
			editor::auxiliary::add_marker_for_test(session, "章节一");
			let size = quercus_editor_save_to_bytes(session, ptr::null_mut(), 0);
			assert!(size > 0);
			let mut tiny = [42; 2];
			assert_eq!(
				quercus_editor_save_to_bytes(session, tiny.as_mut_ptr(), 1),
				size
			);
			assert_eq!(tiny, [0, 42]);
			let mut bytes = vec![0; size as usize + 1];
			assert_eq!(
				quercus_editor_save_to_bytes(session, bytes.as_mut_ptr(), bytes.len()),
				size
			);
			{
				let guard = project.lock().unwrap();
				assert!(guard.modified);
				assert_eq!(guard.filename, "original.ove");
			}
			editor::quercus_editor_release(session);
			let (mut version, mut error) = (0, 0);
			let restored = node::quercus_project_load_from_bytes(
				bytes.as_ptr(),
				size as usize,
				&mut version,
				&mut error,
			);
			assert!(!restored.is_null());
			let copy = editor::quercus_editor_from_project_handle(restored);
			assert_eq!(editor::auxiliary::quercus_editor_marker_count(copy), 1);
			editor::quercus_editor_release(copy);
		}
	}
}
