//! Media import, timeline auxiliary handles and project-library storage helpers.
//!
//! The module bridges domain objects to probing, marker/work-area and storage
//! APIs. Functions returning project nodes or library data own the higher-level
//! validation; low-level handle helpers explicitly document their lifetime and
//! no-op behavior. Live editor sessions may instead use Arc-backed auxiliaries.

#![allow(unused_imports)]
use super::prelude::*;
use super::{
	editing::*, generators::*, library::*, moving::*, project::*, sequence::*, tracks::*,
	transitions::*,
};

/// Import a media file into the project's root folder (the facade's
/// `quercusengine_project_import_footage`: the node is created in the graph
/// and one undoable "Import Footage" entry adds it to the root folder).
/// Media that fails the probe (missing, corrupt, or undecodable) is
/// rejected before it ever enters the graph — the facade's validity
/// rejection, which the C API skips.
pub fn import_footage(project: &ProjectRef, path: &Path) -> Result<NodeId, String> {
	if !path.exists() {
		return Err(format!("file does not exist: {}", path.display()));
	}
	let filename = path.to_string_lossy().into_owned();
	let (root, id) = {
		let mut guard = lock(project);
		if !guard.root.valid() {
			return Err("the project has no root folder".to_string());
		}
		let (mut core, mut behavior) = FootageBehavior::create();
		core.set_standard_value(
			"file_in",
			-1,
			quercus_node::value::NodeValue::Text(filename.clone()),
		);
		let Some(f) = behavior
			.as_any_mut()
			.and_then(|a| a.downcast_mut::<FootageBehavior>())
		else {
			return Err(
				"internal error: footage node created without footage behavior".to_string(),
			);
		};
		f.filename = filename.clone();
		// Probe before the node enters the graph so a failed probe leaves
		// no orphan behind (and nothing lands on the undo stack).
		f.probe()
			.map_err(|e| format!("failed to probe \"{}\": {e}", filename))?;
		let id = guard.graph.add_node(core, behavior);
		let label = path
			.file_name()
			.map(|f| f.to_string_lossy().into_owned())
			.unwrap_or_else(|| filename.clone());
		if let Some(e) = guard.graph.get_mut(id) {
			e.core.label = label;
		}
		(guard.root, id)
	};
	let cmd = quercus_task::nodeops::folder_add_child_command(
		(project.clone(), root),
		(project.clone(), id),
	);
	quercus_undo::global::push(cmd, "Import Footage").map_err(|e| e.to_string())?;
	Ok(id)
}

/// Replaces a footage node's media path and reprobes it as one undoable edit.
///
/// The new path is probed before the graph is changed. On success, all proxy,
/// custom-generation and source-time settings are retained while streams,
/// decoder and timestamp follow the new file. Undo restores the complete prior
/// behavior, including the old path and probe state. Failure leaves the graph
/// and undo stack untouched.
pub fn replace_footage(project: &ProjectRef, footage: NodeId, path: &Path) -> Result<(), String> {
	if !path.is_file() {
		return Err(format!("file does not exist: {}", path.display()));
	}
	let (old, mut new) = {
		let guard = lock(project);
		let old = footage_behavior(&guard.graph, footage)
			.ok_or_else(|| "entry is not footage".to_string())?
			.clone();
		let mut new = old.clone();
		new.filename = path.to_string_lossy().into_owned();
		(old, new)
	};
	new.probe()
		.map_err(|e| format!("failed to probe \"{}\": {e}", path.display()))?;
	let redo_project = project.clone();
	let undo_project = project.clone();
	push_command(
		quercus_undo::undocommand::UndoCommand::from_closures(
			move || {
				if let Some(entry) = lock(&redo_project).graph.get_mut(footage) {
					entry.behavior = Box::new(new.clone());
				}
			},
			move || {
				if let Some(entry) = lock(&undo_project).graph.get_mut(footage) {
					entry.behavior = Box::new(old.clone());
				}
			},
		),
		"Replace Footage",
	)
}

fn folder_view(graph: &Graph, id: NodeId) -> Option<&FolderBehavior> {
	graph.get(id)?.behavior.as_any()?.downcast_ref()
}

/// Change only the project tree. Keep the graph node and all timeline references.
pub fn move_entry(project: &ProjectRef, node: NodeId, folder: NodeId) -> Result<(), String> {
	let (source, slot) = {
		let guard = lock(project);
		let graph = &guard.graph;
		let source = graph
			.get(node)
			.and_then(|e| e.core.bin_folder)
			.ok_or("Item not mounted")?;
		let slot = folder_view(graph, source)
			.and_then(|f| f.index_of_child(node))
			.ok_or("Missing folder slot")?;
		if source == folder {
			return Ok(());
		}
		let mut cursor = folder;
		let mut seen = std::collections::HashSet::new();
		loop {
			if cursor == node || !seen.insert(cursor) || !is_folder(graph, cursor) {
				return Err("Invalid destination or folder cycle".into());
			}
			if cursor == guard.root {
				break;
			}
			cursor = graph
				.get(cursor)
				.and_then(|e| e.core.bin_folder)
				.ok_or("Detached folder")?;
		}
		(source, slot)
	};
	fn transfer(project: &ProjectRef, node: NodeId, from: NodeId, to: NodeId, index: usize) {
		let mut guard = lock(project);
		let graph = &mut guard.graph;
		if !is_folder(graph, to) || graph.get(node).and_then(|e| e.core.bin_folder) != Some(from) {
			return;
		}
		let Some(old) = graph
			.get_mut(from)
			.and_then(|e| e.behavior.as_any_mut())
			.and_then(|a| a.downcast_mut::<FolderBehavior>())
		else {
			return;
		};
		if !old.remove_child(node) {
			return;
		}
		let new = graph
			.get_mut(to)
			.unwrap()
			.behavior
			.as_any_mut()
			.unwrap()
			.downcast_mut::<FolderBehavior>()
			.unwrap();
		new.children.insert(index.min(new.children.len()), node);
		graph.get_mut(node).unwrap().core.bin_folder = Some(to);
	}
	let redo = project.clone();
	let undo = project.clone();
	push_command(
		quercus_undo::undocommand::UndoCommand::from_closures(
			move || transfer(&redo, node, source, folder, usize::MAX),
			move || transfer(&undo, node, folder, source, slot),
		),
		"Move Entry",
	)
}

/// Deletes a project-bin entry, including its folder mount, as one undoable
/// "Delete Entry" command. Undo restores the graph node and original folder slot.
pub fn delete_entry(project: &ProjectRef, node: NodeId) -> Result<(), String> {
	{
		let guard = lock(project);
		let graph = &guard.graph;
		if node == guard.root || graph.get(node).and_then(|e| e.core.bin_folder).is_none() {
			return Err("Not a mounted bin item".into());
		}
		if folder_view(graph, node).is_some_and(|f| !f.children.is_empty()) {
			return Err("Folder is not empty".into());
		}
		if graph
			.output_connections(node)
			.iter()
			.any(|(to, input, _)| input != "child_in" || !is_folder(graph, *to))
		{
			return Err("Project item is in use".into());
		}
	}
	push_command(
		quercus_task::nodeops::remove_node_command(project.clone(), node),
		"Delete Entry",
	)
}

/// Replaces or clears a footage node's custom proxy generation parameters as
/// one undoable edit. The previous override is restored on undo.
pub fn set_footage_proxy_params(
	project: &ProjectRef,
	footage: NodeId,
	params: Option<quercus_codec::proxymanager::ProxyParams>,
) -> Result<(), String> {
	let (old, mut new) = {
		let guard = lock(project);
		let old = footage_behavior(&guard.graph, footage)
			.ok_or_else(|| "entry is not footage".to_string())?
			.clone();
		let mut new = old.clone();
		new.custom_proxy_params = params;
		(old, new)
	};
	let label = if new.custom_proxy_params.is_some() {
		"Set Custom Proxy Parameters"
	} else {
		"Clear Custom Proxy Parameters"
	};
	let redo_project = project.clone();
	let undo_project = project.clone();
	push_command(
		quercus_undo::undocommand::UndoCommand::from_closures(
			move || {
				if let Some(entry) = lock(&redo_project).graph.get_mut(footage) {
					entry.behavior = Box::new(new.clone());
				}
			},
			move || {
				if let Some(entry) = lock(&undo_project).graph.get_mut(footage) {
					entry.behavior = Box::new(old.clone());
				}
			},
		),
		label,
	)
}

/// The [`FootageBehavior`] of `footage` as a mutable reference, for in-place
/// edits.
///
/// Returns `None` when the node id is unknown or the node is not footage; the
/// mutable counterpart of `footage_behavior`.
fn footage_behavior_mut(
	graph: &mut quercus_node::graph::Graph,
	footage: NodeId,
) -> Option<&mut FootageBehavior> {
	graph
		.get_mut(footage)
		.and_then(|entry| entry.behavior.as_any_mut())
		.and_then(|behavior| behavior.downcast_mut::<FootageBehavior>())
}

/// Deletes the recorded proxy and its working file, then clears the footage's
/// proxy association.
///
/// This is intentionally not an undo command: undo cannot restore deleted file
/// contents. The caller must reject deletion while a generation task is active;
/// otherwise that worker could recreate the file after this operation returns.
pub fn delete_proxy(project: &ProjectRef, footage: NodeId) -> Result<(), String> {
	let proxy_path = {
		let guard = lock(project);
		footage_behavior(&guard.graph, footage)
			.ok_or_else(|| "entry is not footage".to_string())?
			.proxy
			.clone()
	};
	if proxy_path.is_empty() {
		return Ok(());
	}
	if std::path::Path::new(&proxy_path).exists() {
		std::fs::remove_file(&proxy_path)
			.map_err(|e| format!("failed to delete proxy \"{proxy_path}\": {e}"))?;
	}
	if let Ok(working) =
		quercus_codec::proxymanager::ProxyManager::get_working_filename(&proxy_path)
	{
		if std::path::Path::new(&working).exists() {
			std::fs::remove_file(&working)
				.map_err(|e| format!("failed to delete working proxy \"{working}\": {e}"))?;
		}
	}
	let mut guard = lock(project);
	footage_behavior_mut(&mut guard.graph, footage)
		.ok_or_else(|| "entry is not footage".to_string())?
		.clear_proxy();
	Ok(())
}

/// Changes whether decoding may use an existing proxy.
///
/// Like other playback policy flags, this per-footage switch is not an editing
/// history entry. Generation itself remains asynchronous and is started by the
/// session API rather than by this mutation.
pub fn set_proxy_enabled(
	project: &ProjectRef,
	footage: NodeId,
	enabled: bool,
) -> Result<(), String> {
	let mut guard = lock(project);
	footage_behavior_mut(&mut guard.graph, footage)
		.ok_or_else(|| "entry is not footage".to_string())?
		.proxy_enabled = enabled;
	Ok(())
}

/// Creates a sequence using the footage's first video-stream format. Audio-only
/// footage keeps the engine defaults. Sequence creation itself is not undoable,
/// matching the existing sequence factory.
pub fn create_sequence_from_footage(
	project: &ProjectRef,
	footage: NodeId,
	name: &str,
) -> Result<NodeId, String> {
	let params = {
		let guard = lock(project);
		let footage = footage_behavior(&guard.graph, footage)
			.ok_or_else(|| "entry is not footage".to_string())?;
		footage.video_params(0).map(|vp| {
			(
				vp.width.max(1),
				vp.height.max(1),
				quercus_core::Rational::new(
					vp.frame_rate.numerator().max(1),
					vp.frame_rate.denominator().max(1),
				),
				vp.interlaced,
			)
		})
	};
	Ok(create_sequence_with_params(project, name, params))
}

// ---------------------------------------------------------------------------
// Marker list / workarea auxiliaries
//
// The module's sequences never initialize their own marker/workarea state
// (`SequenceBehavior` defaults both to empty handles), so the app — like
// the facade before it — materializes one of each per open sequence. The
// engine owns the handles and releases them before the project drops.
// ---------------------------------------------------------------------------

/// Create a marker-list handle (owned, refcount 1).
pub fn marker_list_create() -> CHandle {
	quercus_timeline::handle::make_owned(quercus_timeline::marker::TimelineMarkerList::new())
}

/// Create a workarea handle (owned, refcount 1).
pub fn workarea_create() -> CHandle {
	quercus_timeline::handle::make_owned(quercus_timeline::workarea::TimelineWorkArea::new())
}

/// Release an owned marker-list / workarea handle (NULL-safe; the handle
/// is dead afterwards).
pub fn release_handle(h: &mut CHandle) {
	if let Some(release) = h.release {
		// SAFETY: `h` is an owned handle from `marker_list_create` /
		// `workarea_create`; the release runs the box's own destructor once
		// per owned reference, and the caller drops the handle afterwards.
		unsafe { release(h.ctx) };
	}
	h.ctx = std::ptr::null_mut();
}

/// Snapshot every marker in `list` as `(in-point, name, color index)`.
///
/// The list is read under its mutex and the values are copied out, so the
/// result is a detached snapshot; order follows the list's storage order. A
/// null or foreign handle yields an empty vector instead of an error.
pub fn markers_of(list: &CHandle) -> Vec<(Rational, String, i32)> {
	if list.is_null() {
		return Vec::new();
	}
	// SAFETY: `list` boxes a `TimelineMarkerList` (created by
	// `marker_list_create`); the read is shared and brief.
	let Some(l) = (unsafe {
		quercus_timeline::handle::get::<
			std::sync::Arc<std::sync::Mutex<quercus_timeline::marker::TimelineMarkerList>>,
		>(list)
	}) else {
		return Vec::new();
	};
	let l = l.lock().unwrap_or_else(|e| e.into_inner());
	(0..l.size())
		.filter_map(|i| l.at(i))
		.map(|m| (m.time.in_(), m.name.as_str().to_string(), m.color))
		.collect()
}

/// The index of the first marker whose in-point equals `time`, in list order.
///
/// Comparison is exact rational equality, not a range test, so a time between
/// two markers finds neither. Returns `None` for a null/foreign handle or when
/// no marker starts at `time`. Counterpart of [`markers_of`].
pub fn marker_index_at(list: &CHandle, time: Rational) -> Option<usize> {
	if list.is_null() {
		return None;
	}
	// SAFETY: as `markers_of`.
	let l = unsafe {
		quercus_timeline::handle::get::<
			std::sync::Arc<std::sync::Mutex<quercus_timeline::marker::TimelineMarkerList>>,
		>(list)
	}?;
	let l = l.lock().unwrap_or_else(|e| e.into_inner());
	(0..l.size()).find(|&i| l.at(i).map(|m| m.time.in_()) == Some(time))
}

/// Read the workarea's `(enabled, range)` pair.
///
/// The range is the in/out span of the enabled workarea. Returns `None` when
/// `wa` is null or not a workarea handle. Counterpart of [`workarea_set`].
pub fn workarea_state(wa: &CHandle) -> Option<(bool, TimeRange)> {
	if wa.is_null() {
		return None;
	}
	// SAFETY: `wa` boxes a `TimelineWorkArea` (created by
	// `workarea_create`); the read is shared and brief.
	let w = unsafe {
		quercus_timeline::handle::get::<
			std::sync::Arc<std::sync::Mutex<quercus_timeline::workarea::TimelineWorkArea>>,
		>(wa)
	}?;
	let w = w.lock().unwrap_or_else(|e| e.into_inner());
	Some((w.enabled, w.range))
}

/// Overwrite the workarea state in place: enable flag and range.
///
/// This is a live, non-undoable mutation (like the playback policy flags): no
/// history entry is pushed, and the caller drives it from the UI thread, which
/// is the only writer. Null handles are ignored.
pub fn workarea_set(wa: &CHandle, enabled: bool, range: TimeRange) {
	if wa.is_null() {
		return;
	}
	// SAFETY: `wa` boxes a `TimelineWorkArea`; the engine writes it only
	// from the UI thread.
	if let Some(w) = unsafe {
		quercus_timeline::handle::get_mut::<
			std::sync::Arc<std::sync::Mutex<quercus_timeline::workarea::TimelineWorkArea>>,
		>(wa)
	} {
		let mut w = w.lock().unwrap_or_else(|e| e.into_inner());
		w.enabled = enabled;
		w.range = range;
	}
}

// ---------------------------------------------------------------------------
// Project library (M13 D4): the write-through database the manager browses
//
// The facade's library_* exports serialized rows to JSON only because they
// crossed the C ABI; the direct calls below return plain values.
// ---------------------------------------------------------------------------

/// The configured default library as a parsed URI; an error when the
/// write-through backend is disabled or the path does not resolve.
pub(crate) fn library() -> Result<quercus_storage::uri::StorageUri, String> {
	if !quercus_storage::writethrough::storage_enabled() {
		return Err("the project library is not configured".to_string());
	}
	let uri = quercus_storage::writethrough::library_uri()
		.ok_or_else(|| "the project library path does not resolve".to_string())?;
	quercus_storage::uri::StorageUri::parse(&uri).map_err(|e| e.to_string())
}

/// The library URI selecting one row (`…?project=<uuid>`).
pub(crate) fn project_uri(uuid: &str) -> Result<quercus_storage::uri::StorageUri, String> {
	let uri = library()?;
	crate::storage::library_row_uri(&uri, uuid).map_err(|_| "invalid project selector".to_string())
}

/// Creates the legacy project-library client used by the domain facade.
///
/// The manager-style CRUD operations do not open or bind a live project.
/// `library_open` and the storage functions below retain their explicit
/// `ProjectRef`/`CHandle` contracts; new editor-session callers use the
/// corresponding session APIs instead.
pub(crate) fn library_client() -> Result<ProjectLibrary, String> {
	let uri = library()?.to_uri_string();
	ProjectLibrary::new(uri).map_err(|e| e.to_string())
}

/// The library rows, most recently modified first (the project manager's
/// data source). With storage disabled the result is the empty list, not
/// an error (the facade contract).
pub fn library_list() -> Result<Vec<LibraryProject>, String> {
	if !quercus_storage::writethrough::storage_enabled() {
		return Ok(Vec::new());
	}
	let client = library_client()?;
	let infos = client.projects().map_err(|e| e.to_string())?;
	Ok(infos
		.into_iter()
		.map(|info| LibraryProject {
			uuid: info.uuid,
			name: info.name,
			created_at: info.created_at,
			modified_at: info.modified_at,
			duration_ms: info.duration_ms,
			track_count: info.track_count,
			clip_count: info.clip_count,
			footage_count: info.footage_count,
		})
		.collect())
}

/// Create a blank project row named `name`; returns its uuid. The row
/// lands immediately (one `kind='import'` command), so the manager list
/// shows it before the first edit.
pub fn library_create(name: &str) -> Result<String, String> {
	library_client()?.create(name).map_err(|e| e.to_string())
}

/// Delete the library row `uuid` (cascades settings / snapshots /
/// journal).
pub fn library_delete(uuid: &str) -> Result<(), String> {
	if uuid.is_empty() {
		return Err("invalid uuid".to_string());
	}
	library_client()?.delete(uuid).map_err(|e| e.to_string())
}

/// Rename the library row `uuid` to `name` (the label the manager lists).
///
/// `name` is trimmed before the write, so surrounding whitespace is not stored.
///
/// # Errors
///
/// `"invalid uuid or name"` when `uuid` is empty or the trimmed name is empty;
/// otherwise the backend's message.
pub fn library_rename(uuid: &str, name: &str) -> Result<(), String> {
	if uuid.is_empty() || name.trim().is_empty() {
		return Err("invalid uuid or name".to_string());
	}
	library_client()?
		.rename(uuid, name.trim())
		.map_err(|e| e.to_string())
}

/// Duplicate the library row `uuid` (history included) under a fresh
/// uuid; returns the new row's uuid. `None` name defaults to
/// `<name> (copy)` backend-side.
pub fn library_duplicate(uuid: &str) -> Result<String, String> {
	if uuid.is_empty() {
		return Err("invalid uuid".to_string());
	}
	library_client()?.duplicate(uuid).map_err(|e| e.to_string())
}

/// Import a `.ove` / `.otio` / `.fcpxml` project file as a new library
/// row; returns the new row's uuid.
pub fn library_import(path: &Path) -> Result<String, String> {
	library_client()?
		.import(&path.to_string_lossy())
		.map_err(|e| e.to_string())
}

/// Export the library row `uuid` to `path`; the format is dispatched by
/// extension through the quercusstorage registry.
pub fn library_export(uuid: &str, path: &Path) -> Result<(), String> {
	if uuid.is_empty() {
		return Err("invalid uuid".to_string());
	}
	library_client()?
		.export(uuid, &path.to_string_lossy())
		.map_err(|e| e.to_string())
}

/// Load the library row `uuid` as a fresh project (the modified flag is
/// cleared, mirroring the facade's `quercusengine_project_load_library`; the
/// undo-stack clear and the storage bind are the engine adopt path's job).
pub fn library_open(uuid: &str) -> Result<ProjectRef, String> {
	if uuid.is_empty() {
		return Err("invalid uuid".to_string());
	}
	let row = project_uri(uuid)?;
	let text = row.to_uri_string();
	let mut info = 0i32;
	let handle =
		unsafe { crate::storage::quercus_storage_open(text.as_ptr(), text.len(), &mut info) };
	if handle.is_null() {
		return Err(format!(
			"library load of {uuid} returned no project (info code {info})"
		));
	}
	let project = unsafe { &*handle }.project().clone();
	unsafe { crate::node::quercus_project_release(handle) };
	lock(&project).modified = false;
	Ok(project)
}

// ---------------------------------------------------------------------------
// Write-through binding (the engine's per-project session state)
// ---------------------------------------------------------------------------

/// Bind `project` to the configured default library and return the handle
/// the binding was registered under (the caller keeps it for
/// [`storage_bound`] / [`storage_last_error`] queries and releases it with
/// [`storage_unbind`]). No-op (None still returned) semantics mirror the
/// facade: an unconfigured library leaves the project unbound but the
/// handle is still usable for queries.
pub fn storage_bind(project: &ProjectRef) -> CHandle {
	let handle = quercus_storage::nodeutil::make_project_owned(project.clone());
	quercus_storage::writethrough::bind_project(handle);
	handle
}

/// Whether the project behind `handle` is bound to the write-through
/// session (the status bar's write state).
pub fn storage_bound(handle: &CHandle) -> bool {
	quercus_storage::writethrough::is_bound(*handle)
}

/// The last write-through / snapshot error of the project behind
/// `handle`, if any.
pub fn storage_last_error(handle: &CHandle) -> Option<String> {
	quercus_storage::writethrough::last_error(*handle)
}

/// Flush the project's pending writes, drop its binding and release the
/// query handle (the engine's project-close path).
pub fn storage_unbind(handle: CHandle) {
	quercus_storage::writethrough::unbind_project(handle);
	quercus_storage::nodeutil::release_project(handle);
}

/// Flush every bound project and stop the snapshot thread (app exit).
pub fn storage_flush() {
	quercus_storage::writethrough::flush_all();
}

// ---------------------------------------------------------------------------
// Undoable edit primitives
//
// The timeline edits the facade's `quercusengine_sequence_*` / `quercusengine_clip_*`
// exports performed, rebuilt over the quercustimeline command structs and the
// quercusundo global stack's safe [`quercus_undo::global::push`]. Every entry point
// pushes exactly one undo row (composite edits assemble a multi command).
// ---------------------------------------------------------------------------

/// Push `cmd` onto the global undo stack under the display name `name`.
///
/// The command's redo runs first, then it is recorded as the current entry and
/// any redo tail is discarded; an empty multi command is dropped instead of
/// recorded. The stack keeps a bounded history, so the oldest entries are
/// trimmed as new ones arrive. Subscribers are notified so the write-through
/// layer can persist the change.
///
/// # Errors
///
/// A message string when the stack rejects the command.
pub fn push_command(cmd: quercus_undo::undocommand::UndoCommand, name: &str) -> Result<(), String> {
	quercus_undo::global::push(cmd, name).map_err(|e| e.to_string())
}

/// Assemble `children` into ONE multi command and push it (an empty set
/// is a no-op, mirroring the stack's empty-multi discard).
pub fn push_multi_command(
	children: Vec<quercus_undo::undocommand::UndoCommand>,
	name: &str,
) -> Result<(), String> {
	if children.is_empty() {
		return Ok(());
	}
	let mut multi = quercus_undo::undocommand::UndoCommand::multi();
	for child in children {
		multi.multi_add_child(child);
	}
	push_command(multi, name)
}

/// Push one command (private alias).
pub(crate) fn push(cmd: quercus_undo::undocommand::UndoCommand, name: &str) -> Result<(), String> {
	push_command(cmd, name)
}

/// Assemble and push a multi command (private alias).
pub(crate) fn push_multi(
	children: Vec<quercus_undo::undocommand::UndoCommand>,
	name: &str,
) -> Result<(), String> {
	push_multi_command(children, name)
}

/// Build the undoable "add edge" command connecting `from` to `to`'s
/// `input_id`.
///
/// Validation runs eagerly so a bad call fails before the undo stack is
/// touched: both nodes must exist, `input_id` must name an input of `to`, that
/// input must accept connections, and the edge must not create a cycle.
/// Redo replaces a different source, and undo restores the old input. The
/// caller pushes it with [`push_command`] (or as part of a multi command).
///
/// # Errors
///
/// A message string when a node is missing, the input is unknown, not
/// connectable, or the new connection duplicates an edge or creates a cycle.
pub fn connect_command(
	p: &ProjectRef,
	from: NodeId,
	to: NodeId,
	input_id: &str,
) -> Result<quercus_undo::undocommand::UndoCommand, String> {
	{
		let g = lock(p);
		if !g.graph.is_valid(from) || !g.graph.is_valid(to) {
			return Err("connect: node not found".to_string());
		}
		let entry = g.graph.get(to).ok_or("connect: node not found")?;
		let input = entry
			.core
			.get_input(input_id)
			.ok_or_else(|| format!("connect: no input \"{input_id}\""))?;
		if !input.is_connectable() {
			return Err(format!("connect: input \"{input_id}\" is not connectable"));
		}
		if input.properties.iter().any(|(name, _)| name == "ofx_mask") {
			if from == to
				|| !footage_behavior(&g.graph, from)
					.is_some_and(|f| !f.filename.is_empty() && f.streams.iter().any(|s| s.is_video))
			{
				return Err("An OFX mask needs a video or still image from the project bin".into());
			}
		}
		let previous = g.graph.connected_output(to, input_id, -1);
		if previous == Some(from) {
			return Err("Input already connected to this source".into());
		}
		if g.graph.reaches(to, from) {
			return Err("Connection would create a graph cycle".into());
		}
		Ok(super::tracks::rewire(p, to, input_id, previous, Some(from)))
	}
}

/// Build a command while holding the undo lock, before the first redo.
pub(super) fn prepare_edit(
	label: &str,
	prepare: impl FnOnce() -> Result<Option<quercus_undo::undocommand::UndoCommand>, String>,
) -> Result<(), String> {
	quercus_undo::global::push_prepared(label, || {
		prepare().map_err(quercus_undo::error::Error::Failed)
	})
	.map_err(|e| match e {
		quercus_undo::error::Error::Failed(message) => message,
		other => other.to_string(),
	})
}

/// Edit project metadata only. Keep the demuxer's original layout and samples.
pub fn set_audio_routing(
	project: &ProjectRef,
	node: NodeId,
	gains: Vec<f64>,
) -> Result<(), String> {
	let (layout, old) = {
		let p = lock(project);
		let f = footage_behavior(&p.graph, node).ok_or("Not footage")?;
		(
			f.audio_params(0).ok_or("No audio stream")?.channel_layout,
			f.routing.clone(),
		)
	};
	let inputs = layout.count_ones() as usize;
	if inputs == 0
		|| gains.len() > inputs * 8
		|| gains.len() % inputs != 0
		|| gains.iter().any(|v| !v.is_finite() || v.abs() > 4.)
	{
		return Err("Invalid audio channel matrix".into());
	}
	let next = (!gains.is_empty()).then(|| {
		(
			layout,
			gains.into_iter().map(|g| g as f32).collect::<Vec<_>>(),
		)
	});
	if next == old {
		return Ok(());
	}
	let set = move |project: &ProjectRef, value: &Option<(u64, Vec<f32>)>| {
		if let Some(f) = lock(project)
			.graph
			.get_mut(node)
			.and_then(|e| e.behavior.as_any_mut())
			.and_then(|v| v.downcast_mut::<FootageBehavior>())
		{
			f.routing = value.clone();
		}
	};
	let redo = project.clone();
	let undo = project.clone();
	push_command(
		quercus_undo::undocommand::UndoCommand::from_closures(
			move || set(&redo, &next),
			move || set(&undo, &old),
		),
		"Audio Channels",
	)
}
