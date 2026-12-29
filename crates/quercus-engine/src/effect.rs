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

//! C ABI for the effect system (prefix `quercus_effect_*`): the node factory
//! table (the effect library's data source) and the undoable effect-chain
//! operations (walk / insert / remove / move / enable).
//!
//! The chain semantics mirror `quercus-app`'s `quercusui::effectchain` exactly —
//! chain order is closest-to-source first, insertion indices clamp to the
//! ends, reorder takes an insertion index after removal — and every edit
//! is one undo row on the global stack ("Add Effect" / "Remove Effect" /
//! "Reorder Effect" / "Toggle Effect"). These are the operations the
//! retired facade exported as `quercusengine_node_effect_*`; sunk into the
//! engine, they no longer depend on app-side composition.

use crate::editor_commands;
use quercus_node::factory::Factory;
use quercus_node::graph::Graph;
use quercus_node::id::NodeId;
use quercus_node::node::ENABLED_INPUT;
use quercus_node::nodes;
use quercus_node::project;
use quercus_node::value::NodeValue;
use quercus_undo::global;
use quercus_undo::undocommand::UndoCommand;
use std::sync;

use crate::codec::{copy_str_out, str_arg};
use crate::node::{ProjectHandle, QUERCUS_NODE_ID_INVALID};

// ---------------------------------------------------------------------------
// Pure graph helpers (the chain walk)
// ---------------------------------------------------------------------------

/// The effect-input id of `node`, or `None` when the node cannot host
/// effects (C++ `Node::GetEffectInputID`).
pub(crate) fn effect_input_of(g: &Graph, node: NodeId) -> Option<String> {
	let id = &g.get(node)?.core.effect_input;
	if id.is_empty() {
		None
	} else {
		Some(id.clone())
	}
}

/// The node feeding `node`'s input `input_id`, or `None` when the input
/// is unconnected.
fn connected_node(g: &Graph, node: NodeId, input_id: &str) -> Option<NodeId> {
	g.connected_output(node, input_id, -1)
}

/// The effect chain of `host`, **closest-to-source first** (signal order:
/// the first element feeds the media side, the last feeds `host`'s effect
/// input). The walk follows each node's effect input upstream until an
/// unconnected input or a node without an effect input; a `seen` guard
/// protects against malformed cycles.
pub(crate) fn full_chain(g: &Graph, host: NodeId) -> Vec<NodeId> {
	let mut nodes = chain(g, host);
	let first = nodes.first().copied().unwrap_or(host);
	if let Some(source) =
		effect_input_of(g, first).and_then(|input| connected_node(g, first, &input))
	{
		if source != host && !nodes.contains(&source) {
			nodes.insert(0, source);
		}
	}
	nodes
}

/// Editable positions exclude the terminal source.
pub(crate) fn chain(g: &Graph, host: NodeId) -> Vec<NodeId> {
	let mut chain = Vec::new();
	let mut cur = host;
	let mut seen: Vec<NodeId> = Vec::new();
	loop {
		if seen.contains(&cur) {
			break;
		}
		seen.push(cur);
		let Some(input) = effect_input_of(g, cur) else {
			break;
		};
		let Some(up) = connected_node(g, cur, &input) else {
			break;
		};
		if effect_input_of(g, up).is_none() || seen.contains(&up) {
			break;
		}
		chain.push(up);
		cur = up;
	}
	chain.reverse();
	chain
}

/// Whether `node` is enabled (the `enabled_in` standard value; the effect
/// stack's enable toggle).
pub(crate) fn is_enabled(g: &Graph, node: NodeId) -> bool {
	g.get(node)
		.map(|e| {
			matches!(
				e.core.standard_value(ENABLED_INPUT, -1),
				NodeValue::Boolean(true)
			)
		})
		.unwrap_or(false)
}

/// Copies a node's effect-input ID using the bounded-string convention.
/// Returns `-1` for a null project, stale node or node without an effect input.
///
/// # Arguments
///
/// * `project` - engine project handle that owns `node`.
/// * `node` - identity token of the node to inspect.
/// * `buf` - output buffer; may be null with `buf_len == 0` to query the
///   required size.
/// * `buf_len` - capacity of `buf` in bytes; the id is NUL-terminated when
///   there is room.
///
/// # Returns
///
/// The full id byte length (excluding the NUL), or `-1` on failure. A return
/// value `>= buf_len` means the copied id was truncated; a return of `0`
/// means an empty id.
///
/// # Safety
///
/// `project` must be null or a valid pointer to a live [`ProjectHandle`]
/// created by this engine; `buf` must be null or writable for `buf_len`
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_effect_input_id(
	project: *const ProjectHandle,
	node: u64,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	if project.is_null() {
		return -1;
	}
	let Some(node) = NodeId::from_identity(node) else {
		return -1;
	};
	crate::node::with_project(project, |p| effect_input_of(&p.graph, node))
		.flatten()
		.map(|id| copy_str_out(&id, buf, buf_len))
		.unwrap_or(-1)
}

/// The neighbors of chain position `pos` in `chain`: `(upstream,
/// downstream)` — the chain source is `None`, the host closes the chain.
fn neighbors(g: &Graph, host: NodeId, chain: &[NodeId], pos: usize) -> (Option<NodeId>, NodeId) {
	let len = chain.len();
	if pos == 0 {
		if len == 0 {
			(
				effect_input_of(g, host).and_then(|i| connected_node(g, host, &i)),
				host,
			)
		} else {
			let d = chain[0];
			let up = effect_input_of(g, d).and_then(|i| connected_node(g, d, &i));
			(up, d)
		}
	} else if pos >= len {
		(Some(chain[len - 1]), host)
	} else {
		(Some(chain[pos - 1]), chain[pos])
	}
}

// ---------------------------------------------------------------------------
// Undo plumbing (quercus-app's graphops helpers, engine-local)
// ---------------------------------------------------------------------------

type ProjectRef = sync::Arc<sync::Mutex<project::Project>>;

fn lock(p: &ProjectRef) -> sync::MutexGuard<'_, project::Project> {
	p.lock().unwrap_or_else(|e| e.into_inner())
}

/// Pushes `cmd` onto the process-global undo stack under `name`, executing it
/// immediately (C++ push semantics). The stack is process-wide, so callers
/// use [`grouped`] when several pushes must undo as one row.
///
/// # Arguments
///
/// * `cmd` - the command to execute and own; consumed.
/// * `name` - human-readable undo-row label.
///
/// # Errors
///
/// Returns the undo stack's error text when it rejects the command.
fn push(cmd: UndoCommand, name: &str) -> Result<(), String> {
	global::push(cmd, name).map_err(|e| e.to_string())
}

/// Runs `f` as one undo group: begins a named group, then commits it when `f`
/// returns `Ok` and aborts it when `f` returns `Err`, so a failed edit leaves
/// no partial undo row.
///
/// # Arguments
///
/// * `name` - undo-row label for the group.
/// * `f` - the edit to run; must do all of its pushes while the group is
///   open.
///
/// # Errors
///
/// Propagates `f`'s error (after aborting the group); a failing
/// `group_begin`/`group_end` is converted to a `String` as well.
fn grouped<T>(name: &str, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
	global::group_begin(name).map_err(|e| e.to_string())?;
	match f() {
		Ok(v) => {
			global::group_end().map_err(|e| e.to_string())?;
			Ok(v)
		}
		Err(e) => {
			let _ = global::group_abort();
			Err(e)
		}
	}
}

/// An undoable edge add: validated at creation (existence, connectability,
/// not already connected); the redo connects, the undo disconnects.
///
/// # Arguments
///
/// * `p` - project reference; cloned into the returned command's closures.
/// * `from` - upstream node whose output feeds `to`.
/// * `to` - downstream node receiving the edge.
/// * `input_id` - the input id on `to` that the edge feeds.
///
/// # Errors
///
/// Returns `Err` when either node is unknown, `to` has no input `input_id`,
/// that input is not connectable, or it is already connected.
fn connect_command(
	p: &ProjectRef,
	from: NodeId,
	to: NodeId,
	input_id: &str,
) -> Result<UndoCommand, String> {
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
		if g.graph.connected_output(to, input_id, -1).is_some() {
			return Err(format!(
				"connect: input \"{input_id}\" is already connected"
			));
		}
	}
	let (p1, p2) = (p.clone(), p.clone());
	let (id1, id2) = (input_id.to_string(), input_id.to_string());
	Ok(UndoCommand::from_closures(
		move || {
			let mut g = lock(&p1);
			let _ = g.graph.connect(from, to, &id1, -1);
		},
		move || {
			let mut g = lock(&p2);
			g.graph.disconnect_input(to, &id2, -1);
		},
	))
}

/// An undoable edge remove: succeeds even when nothing is connected; the
/// undo re-connects the edge captured at construction.
///
/// # Arguments
///
/// * `p` - project reference; cloned into the returned command's closures.
/// * `to` - identity token of the node whose input is disconnected.
/// * `input_id` - the input id on `to`.
///
/// # Errors
///
/// Returns `Err` when `to` does not exist or has no input named `input_id`
/// (the disconnect itself always succeeds, even with nothing connected).
fn disconnect_command(p: &ProjectRef, to: NodeId, input_id: &str) -> Result<UndoCommand, String> {
	disconnect_element(p, to, input_id, -1)
}
fn disconnect_element(
	p: &ProjectRef,
	to: NodeId,
	input_id: &str,
	element: i32,
) -> Result<UndoCommand, String> {
	let source = {
		let g = lock(p);
		let has_input = g
			.graph
			.get(to)
			.map(|e| e.core.has_input(input_id))
			.unwrap_or(false);
		if !has_input {
			return Err(format!("disconnect: no input \"{input_id}\""));
		}
		g.graph.connected_output(to, input_id, element)
	};
	let (p1, p2) = (p.clone(), p.clone());
	let (id1, id2) = (input_id.to_string(), input_id.to_string());
	Ok(UndoCommand::from_closures(
		move || {
			let mut g = lock(&p1);
			g.graph.disconnect_input(to, &id1, element);
		},
		move || {
			if let Some(from) = source {
				let mut g = lock(&p2);
				let _ = g.graph.connect(from, to, &id2, element);
			}
		},
	))
}

/// The shared state of an add-node command: the entry awaiting its first
/// redo, and the live id once assigned.
type AddNodeState =
	sync::Arc<sync::Mutex<(Option<quercus_node::graph::NodeEntry>, Option<NodeId>)>>;

/// An undoable node add: the redo moves the entry into the graph
/// (re-adding under the same id on re-redo), the undo takes it back out.
/// The new id lands in the returned state for follow-up wiring.
fn add_node_command(
	p: &ProjectRef,
	entry: quercus_node::graph::NodeEntry,
) -> (UndoCommand, AddNodeState) {
	let reservation = sync::Arc::new(());
	let state: AddNodeState = sync::Arc::new(sync::Mutex::new((Some(entry), None)));
	let (s1, s2) = (state.clone(), state.clone());
	let (p1, p2) = (p.clone(), p.clone());
	(
		UndoCommand::from_closures(
			move || {
				let mut st = s1.lock().unwrap_or_else(|e| e.into_inner());
				let Some(entry) = st.0.take() else {
					return;
				};
				let mut g = lock(&p1);
				let node_id = match st.1 {
					Some(id) => g.graph.add_entry(entry, id),
					None => g.graph.add_node(entry.core, entry.behavior),
				};
				st.1 = Some(node_id);
			},
			move || {
				let mut st = s2.lock().unwrap_or_else(|e| e.into_inner());
				let Some(id) = st.1 else {
					return;
				};
				let mut g = lock(&p2);
				st.0 = g.graph.take_for_undo(id, &reservation);
			},
		),
		state,
	)
}

/// A clipboard snapshot owns parameter values, never a live plugin instance.
#[derive(Clone)]
pub(crate) struct CopiedEffect {
	name: String,
	core: quercus_node::node::NodeCore,
	auxiliary: Vec<(NodeId, String, i32)>,
}

impl std::fmt::Debug for CopiedEffect {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.name)
	}
}

pub(crate) fn chain_source(graph: &Graph, clip: NodeId) -> Option<NodeId> {
	let first = chain(graph, clip).first().copied().unwrap_or(clip);
	connected_node(graph, first, &effect_input_of(graph, first)?)
}

/// Text generators expose an optional background socket, so the editable
/// chain can include the generator itself. Clipboard and subtitle operations
/// need the actual source without changing effect insertion indices.
pub(crate) fn media_source(graph: &Graph, clip: NodeId) -> Option<NodeId> {
	chain_source(graph, clip).or_else(|| {
		chain(graph, clip).first().copied().filter(|&id| {
			graph.get(id).is_some_and(|entry| {
				entry
					.behavior
					.categories()
					.contains(&quercus_node::node::Category::Generator)
			})
		})
	})
}

pub(crate) fn snapshot_chain(graph: &Graph, clip: NodeId) -> Vec<CopiedEffect> {
	full_chain(graph, clip)
		.into_iter()
		.skip(1)
		.filter_map(|id| {
			let entry = graph.get(id)?;
			let mut core = entry.core.clone();
			core.links.clear();
			let auxiliary = graph
				.input_connections(id)
				.into_iter()
				.filter(|(_, input, _)| input != &core.effect_input)
				.collect();
			Some(CopiedEffect {
				name: entry.behavior.type_id().to_owned(),
				core,
				auxiliary,
			})
		})
		.collect()
}

type PreparedEffect = (quercus_node::graph::NodeEntry, Vec<(NodeId, String, i32)>);

/// Preflight all factories before placing any clip or creating history.
pub(crate) fn prepare_chain(
	p: &ProjectRef,
	item: &editor_commands::ClipboardClip,
	start: f64,
	end: f64,
) -> Result<Vec<PreparedEffect>, String> {
	if !lock(p).graph.is_valid(item.footage) {
		return Err("The copied source is no longer available".into());
	}
	if item.effects.is_empty() {
		return Ok(Vec::new());
	}
	let project = quercus_ofx_plugin::host::current_project_metadata();
	let mut metadata = {
		let g = lock(p);
		if item
			.effects
			.iter()
			.flat_map(|e| &e.auxiliary)
			.any(|(id, _, _)| !g.graph.is_valid(*id))
		{
			return Err("An auxiliary effect input is no longer available".into());
		}
		quercus_render::eval::ClipMetadata::for_insert(
			&g.graph,
			item.footage,
			Some(item.footage),
			project.frame_rate,
		)
	};
	metadata.interval = Some([start, end]);
	item.effects
		.iter()
		.map(|effect| {
			let (_, behavior) =
				quercus_ofx_plugin::host::with_clip_metadata(metadata.clone(), || {
					Factory::global().create_any(&effect.name)
				})
				.ok_or_else(|| {
					format!(
						"Cannot copy {}. Check plugin availability and instance limits.",
						effect.name
					)
				})?;
			Ok((
				quercus_node::graph::NodeEntry {
					core: effect.core.clone(),
					behavior,
					generation: 0,
					vacant: false,
				},
				effect.auxiliary.clone(),
			))
		})
		.collect()
}

/// Effects receive fresh identities on first redo and keep them across undo.
pub(crate) fn paste_chain(
	p: &ProjectRef,
	source: NodeId,
	clip: NodeId,
	effects: Vec<PreparedEffect>,
) -> UndoCommand {
	let commands: Vec<_> = effects
		.into_iter()
		.map(|(entry, aux)| {
			let input = entry.core.effect_input.clone();
			let (command, state) = add_node_command(p, entry);
			(command, state, input, aux)
		})
		.collect();
	let commands = sync::Arc::new(sync::Mutex::new(commands));
	let undo = commands.clone();
	let p = p.clone();
	UndoCommand::from_closures(
		move || {
			let mut upstream = source;
			for (cmd, state, input, aux) in commands
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.iter_mut()
			{
				cmd.redo_now();
				let id = state.lock().unwrap_or_else(|e| e.into_inner()).1.unwrap();
				let mut g = lock(&p);
				let _ = g.graph.connect(upstream, id, input, -1);
				for (from, key, index) in aux.iter() {
					let _ = g.graph.connect(*from, id, key, *index);
				}
				upstream = id;
			}
			let _ = lock(&p).graph.connect(
				upstream,
				clip,
				quercus_node::block::clip_input::TEXTURE_INPUT,
				-1,
			);
		},
		move || {
			for (cmd, _, _, _) in undo
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.iter_mut()
				.rev()
			{
				cmd.undo_now();
			}
		},
	)
}

pub(crate) fn create_impl(
	p: &ProjectRef,
	context: NodeId,
	type_id: &str,
	x: f64,
	y: f64,
) -> Result<NodeId, String> {
	if !lock(p).graph.is_valid(context) {
		return Err("set position: node not found".to_string());
	}
	let Some((mut core, behavior)) = Factory::global().create_any(type_id) else {
		if Factory::global().find_dynamic(type_id).is_some() {
			return Err(format!(
				"Plugin {type_id} refused creation. Check its instance limit or configuration."
			));
		}
		return Err(format!("unknown node type id \"{type_id}\""));
	};
	// The new entry owns its initial position. Taking the entry out on
	// undo also removes that position, so this is one command even when
	// the caller groups node creation with timeline placement.
	core.set_context_position(context, x, y, false);
	let entry = quercus_node::graph::NodeEntry {
		core,
		behavior,
		generation: 0,
		vacant: false,
	};
	let (add, state) = add_node_command(p, entry);
	push(add, "Add Node")?;
	state
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.1
		.ok_or_else(|| "the add-node command produced no id".to_string())
}

// ---------------------------------------------------------------------------
// The undoable chain edits
// ---------------------------------------------------------------------------

/// Undoable insertion of a new effect of `type_id` at chain position
/// `index` (0 = closest to the source; out-of-range indices clamp to the
/// ends). One undo row ("Add Effect"). Returns the new node's id.
pub(crate) fn insert_impl(
	p: &ProjectRef,
	host: NodeId,
	index: usize,
	type_id: &str,
) -> Result<NodeId, String> {
	let (chain_vec, new_entry, new_input) = {
		let g = lock(p);
		if effect_input_of(&g.graph, host).is_none() {
			return Err("node cannot host effects (no effect input)".to_string());
		}
		let chain_vec = chain(&g.graph, host);
		let (upstream, _) = neighbors(&g.graph, host, &chain_vec, index.min(chain_vec.len()));
		let metadata = quercus_render::eval::ClipMetadata::for_insert(
			&g.graph,
			host,
			upstream,
			quercus_ofx_plugin::host::current_project_metadata().frame_rate,
		);
		let Some((core, behavior)) = quercus_ofx_plugin::host::with_clip_metadata(metadata, || {
			Factory::global().create_any(type_id)
		}) else {
			if Factory::global().find_dynamic(type_id).is_some() {
				return Err(format!(
					"Plugin {type_id} refused creation. Check its instance limit or configuration."
				));
			}
			return Err(format!("unknown node type id \"{type_id}\""));
		};
		if core.effect_input.is_empty() {
			return Err("node type has no effect input; cannot be chained".to_string());
		}
		let new_input = core.effect_input.clone();
		let entry = quercus_node::graph::NodeEntry {
			core,
			behavior,
			generation: 0,
			vacant: false,
		};
		(chain_vec, entry, new_input)
	};
	let pos = index.min(chain_vec.len());
	let (upstream, downstream) = {
		let g = lock(p);
		neighbors(&g.graph, host, &chain_vec, pos)
	};
	let downstream_input = {
		let g = lock(p);
		effect_input_of(&g.graph, downstream).unwrap_or_default()
	};

	grouped("Add Effect", || {
		let (add, state) = add_node_command(p, new_entry);
		push(add, "Add Effect")?;
		let fresh = state
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.1
			.ok_or_else(|| "the add-node command produced no id".to_string())?;
		if upstream.is_some() {
			push(
				disconnect_command(p, downstream, &downstream_input)?,
				"Add Effect",
			)?;
		}
		push(
			connect_command(p, fresh, downstream, &downstream_input)?,
			"Add Effect",
		)?;
		if let Some(upstream) = upstream {
			push(
				connect_command(p, upstream, fresh, &new_input)?,
				"Add Effect",
			)?;
		}
		Ok(fresh)
	})
}

/// Undoable removal of `effect`: unhook both edges and bridge the gap,
/// one undo row ("Remove Effect"). Detach unshared instances into history.
pub(crate) fn remove_impl(p: &ProjectRef, host: NodeId, effect: NodeId) -> Result<(), String> {
	let (chain_vec, pos) = {
		let g = lock(p);
		let chain_vec = chain(&g.graph, host);
		let Some(pos) = chain_vec.iter().position(|&c| c == effect) else {
			return Err("remove effect: the node is not in the chain".to_string());
		};
		(chain_vec, pos)
	};
	let (upstream, downstream) = {
		let g = lock(p);
		let upstream = if pos == 0 {
			effect_input_of(&g.graph, chain_vec[0])
				.and_then(|i| connected_node(&g.graph, chain_vec[0], &i))
		} else {
			Some(chain_vec[pos - 1])
		};
		let downstream = if pos + 1 == chain_vec.len() {
			host
		} else {
			chain_vec[pos + 1]
		};
		(upstream, downstream)
	};
	let downstream_input =
		effect_input_of(&lock(p).graph, downstream).ok_or("Missing effect input")?;
	let unshared = {
		let g = lock(p);
		g.graph.output_connections(effect).len() == 1 && g.graph.links_of(effect).is_empty()
	};
	let inputs = lock(p).graph.input_connections(effect);
	grouped("Remove Effect", || {
		if unshared {
			for (_, input, element) in &inputs {
				push(
					disconnect_element(p, effect, input, *element)?,
					"Remove Effect",
				)?;
			}
		}
		push(
			disconnect_command(p, downstream, &downstream_input)?,
			"Remove Effect",
		)?;
		if let Some(upstream) = upstream {
			push(
				connect_command(p, upstream, downstream, &downstream_input)?,
				"Remove Effect",
			)?;
		}
		if unshared {
			editor_commands::remove_node(p, effect)?;
		}
		Ok(())
	})
}

/// Undoable reorder of `effect` to chain position `new_index` (an
/// insertion index **after** removal; `0..=len-1` where `len` is the
/// post-removal chain length). One undo row ("Reorder Effect").
pub(crate) fn move_impl(
	p: &ProjectRef,
	host: NodeId,
	effect: NodeId,
	new_index: usize,
) -> Result<(), String> {
	let (chain_vec, from) = {
		let g = lock(p);
		let chain_vec = chain(&g.graph, host);
		let Some(from) = chain_vec.iter().position(|&c| c == effect) else {
			return Err("reorder effect: the node is not in the chain".to_string());
		};
		(chain_vec, from)
	};
	let len = chain_vec.len();
	let to = new_index.min(len - 1);
	if from == to {
		return Ok(());
	}

	let (upstream, downstream, eff_input, downstream_input) = {
		let g = lock(p);
		let upstream = if from == 0 {
			effect_input_of(&g.graph, chain_vec[0])
				.and_then(|i| connected_node(&g.graph, chain_vec[0], &i))
		} else {
			Some(chain_vec[from - 1])
		};
		let downstream = if from + 1 == len {
			host
		} else {
			chain_vec[from + 1]
		};
		(
			upstream,
			downstream,
			effect_input_of(&g.graph, effect).unwrap_or_default(),
			effect_input_of(&g.graph, downstream).unwrap_or_default(),
		)
	};
	// The post-removal chain and the reinsertion neighbors: position `to`
	// sits between index `to - 1` and `to` of the remaining list, where
	// index `-1` is the chain source and index `len-1` is the host.
	let remaining: Vec<NodeId> = chain_vec
		.iter()
		.enumerate()
		.filter(|(i, _)| *i != from)
		.map(|(_, &c)| c)
		.collect();
	let (up2, down2) = {
		let g = lock(p);
		let rlen = remaining.len();
		if to == 0 {
			if rlen == 0 {
				(None, host)
			} else {
				let d = remaining[0];
				let up = effect_input_of(&g.graph, d).and_then(|i| connected_node(&g.graph, d, &i));
				(up, d)
			}
		} else if to >= rlen {
			(Some(remaining[rlen - 1]), host)
		} else {
			(Some(remaining[to - 1]), remaining[to])
		}
	};
	let down2_input = {
		let g = lock(p);
		effect_input_of(&g.graph, down2).unwrap_or_default()
	};

	grouped("Reorder Effect", || {
		// Unhook the effect from its current neighbors and bridge the gap…
		if upstream.is_some() {
			push(disconnect_command(p, effect, &eff_input)?, "Reorder Effect")?;
		}
		push(
			disconnect_command(p, downstream, &downstream_input)?,
			"Reorder Effect",
		)?;
		if let Some(upstream) = upstream {
			push(
				connect_command(p, upstream, downstream, &downstream_input)?,
				"Reorder Effect",
			)?;
		}
		// …then wire it between its new neighbors.
		push(
			disconnect_command(p, down2, &down2_input)?,
			"Reorder Effect",
		)?;
		push(
			connect_command(p, effect, down2, &down2_input)?,
			"Reorder Effect",
		)?;
		if let Some(up2) = up2 {
			push(
				connect_command(p, up2, effect, &eff_input)?,
				"Reorder Effect",
			)?;
		}
		Ok(())
	})
}

/// Undoable enable toggle of an effect node ("Toggle Effect"; the
/// `enabled_in` flag).
pub(crate) fn set_enabled_impl(
	p: &ProjectRef,
	effect: NodeId,
	enabled: bool,
) -> Result<(), String> {
	let old = {
		let g = lock(p);
		if !g.graph.is_valid(effect) {
			return Err("toggle effect: node not found".to_string());
		}
		is_enabled(&g.graph, effect)
	};
	let (p1, p2) = (p.clone(), p.clone());
	push(
		UndoCommand::from_closures(
			move || {
				let mut g = lock(&p1);
				if let Some(e) = g.graph.get_mut(effect) {
					e.core
						.set_standard_value(ENABLED_INPUT, -1, NodeValue::Boolean(enabled));
				}
			},
			move || {
				let mut g = lock(&p2);
				if let Some(e) = g.graph.get_mut(effect) {
					e.core
						.set_standard_value(ENABLED_INPUT, -1, NodeValue::Boolean(old));
				}
			},
		),
		"Toggle Effect",
	)
}

// ---------------------------------------------------------------------------
// C ABI: the factory table
// ---------------------------------------------------------------------------

/// Number of static (built-in) factory entries.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_factory_count() -> i32 {
	Factory::global().entries().len() as i32
}

/// The type id of the static entry at `index`, snprintf-style; -1 when
/// out of range.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_factory_type_id_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let entries = Factory::global().entries();
	if index < 0 || index as usize >= entries.len() {
		return -1;
	}
	copy_str_out(entries[index as usize].type_id, buf, buf_len)
}

/// The display name of the static entry at `index`, snprintf-style; -1
/// when out of range.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_factory_name_at(index: i32, buf: *mut u8, buf_len: usize) -> i32 {
	let entries = Factory::global().entries();
	if index < 0 || index as usize >= entries.len() {
		return -1;
	}
	copy_str_out(entries[index as usize].name, buf, buf_len)
}

/// The flags of the static entry at `index` (quercus-node's `node::flags`:
/// VIDEO_EFFECT = 0x2, DONT_SHOW_IN_CREATE_MENU = 0x8, …). Reading the
/// flags needs a scratch instance — the factory metadata carries no flag
/// copy (C++ parity). 0 when out of range.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_factory_flags_at(index: i32) -> u64 {
	let entries = Factory::global().entries();
	if index < 0 || index as usize >= entries.len() {
		return 0;
	}
	let (core, _behavior) = (entries[index as usize].create)();
	core.flags
}

/// The first category of the static entry at `index`, as the C++
/// `Node::CategoryID` ordinal (Output=0, Effect=1, Generator=2, Input=3,
/// Math=4, Color=5, Distort=6, Filter=7, Keying=8, OpenFx=9, Timeline=10,
/// Group=11); -1 when the entry has no category or is out of range.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_factory_category_at(index: i32) -> i32 {
	let entries = Factory::global().entries();
	if index < 0 || index as usize >= entries.len() {
		return -1;
	}
	entries[index as usize]
		.categories
		.first()
		.map(|c| *c as i32)
		.unwrap_or(-1)
}

/// Number of runtime-registered (OpenFX plugin) factory entries.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_factory_dynamic_count() -> i32 {
	Factory::global().dynamic_entries().len() as i32
}

/// The type id (the plugin identifier) of the dynamic entry at `index`,
/// snprintf-style; -1 when out of range.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_factory_dynamic_type_id_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let entries = Factory::global().dynamic_entries();
	if index < 0 || index as usize >= entries.len() {
		return -1;
	}
	copy_str_out(&entries[index as usize].type_id, buf, buf_len)
}

/// The display name (the plugin descriptor's label) of the dynamic entry
/// at `index`, snprintf-style; -1 when out of range.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_factory_dynamic_name_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let entries = Factory::global().dynamic_entries();
	if index < 0 || index as usize >= entries.len() {
		return -1;
	}
	copy_str_out(&entries[index as usize].name, buf, buf_len)
}

/// Copy the OpenFX descriptor grouping path at a dynamic factory index.
/// Returns the full UTF-8 byte count, zero for ungrouped, or -1 for an
/// invalid index. A null buffer queries the required length.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_factory_dynamic_grouping_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let entries = Factory::global().dynamic_entries();
	let Some(entry) = entries.get(index as usize) else {
		return -1;
	};
	let path = quercus_ofx_plugin::node_factory::plugin_grouping(&entry.type_id);
	copy_str_out(&path, buf, buf_len)
}

/// The sub-category (the OFX context display name, e.g. "Filter") of the
/// dynamic entry at `index`, snprintf-style; -1 when out of range.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_factory_dynamic_sub_category_at(
	index: i32,
	buf: *mut u8,
	buf_len: usize,
) -> i32 {
	let entries = Factory::global().dynamic_entries();
	if index < 0 || index as usize >= entries.len() {
		return -1;
	}
	copy_str_out(&entries[index as usize].sub_category, buf, buf_len)
}

// ---------------------------------------------------------------------------
// C ABI: the chain
// ---------------------------------------------------------------------------

/// The length of `host`'s effect chain (closest-to-source first); 0 when
/// the project/host is unknown or the host cannot host effects.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_chain_count(project: *const ProjectHandle, host: u64) -> i32 {
	let Some(host) = NodeId::from_identity(host) else {
		return 0;
	};
	crate::node::with_project(project, |p| full_chain(&p.graph, host).len() as i32).unwrap_or(0)
}

/// The chain node at `index` (closest-to-source first);
/// `QUERCUS_NODE_ID_INVALID` when out of range.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_chain_at(
	project: *const ProjectHandle,
	host: u64,
	index: i32,
) -> u64 {
	let Some(host) = NodeId::from_identity(host) else {
		return QUERCUS_NODE_ID_INVALID;
	};
	if index < 0 {
		return QUERCUS_NODE_ID_INVALID;
	}
	crate::node::with_project(project, |p| {
		full_chain(&p.graph, host)
			.get(index as usize)
			.map(|id| id.identity())
			.unwrap_or(QUERCUS_NODE_ID_INVALID)
	})
	.unwrap_or(QUERCUS_NODE_ID_INVALID)
}

/// Undoable insert ("Add Effect") of a new effect of `type_id` at chain
/// position `index` (clamped to the ends); returns the new node's id, or
/// `QUERCUS_NODE_ID_INVALID` on failure (unknown project/host/type, or the
/// host/type cannot host effects). The node add and the edge rewires are one
/// undo row.
///
/// # Arguments
///
/// * `project` - engine project handle that owns `host`.
/// * `host` - identity token of the node whose effect chain receives the new
///   effect (e.g. a clip).
/// * `index` - insertion position, 0 = closest to the source; negative values
///   become 0 and values past the chain length clamp to the end.
/// * `type_id` - UTF-8 node type id of the effect to create.
/// * `type_id_len` - byte length of `type_id`.
///
/// # Safety
///
/// `project` must be null or a valid pointer to a live [`ProjectHandle`]
/// created by this engine; `host` must be an identity token from that
/// project; `type_id` must be null or point to `type_id_len` readable bytes
/// (invalid UTF-8 or a null pointer fails the call).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_effect_chain_insert(
	project: *const ProjectHandle,
	host: u64,
	index: i32,
	type_id: *const u8,
	type_id_len: usize,
) -> u64 {
	let (Some(host), Some(type_id)) = (
		NodeId::from_identity(host),
		(unsafe { str_arg(type_id, type_id_len) }),
	) else {
		return QUERCUS_NODE_ID_INVALID;
	};
	if project.is_null() {
		return QUERCUS_NODE_ID_INVALID;
	}
	let inner = unsafe { &*project }.project().clone();
	// The legacy chain ABI includes the media source. Editor commands
	// address effect cards directly. Clamp both sides of the source to
	// the first editable position without trying to wire into footage.
	let offset = usize::from(chain_source(&lock(&inner).graph, host).is_some());
	let index = (index.max(0) as usize).saturating_sub(offset);
	insert_impl(&inner, host, index, type_id)
		.map(|id| id.identity())
		.unwrap_or(QUERCUS_NODE_ID_INVALID)
}

/// Undoable removal ("Remove Effect") of `effect` from `host`'s chain;
/// false on failure.
///
/// # Safety
/// `project` must be null or a valid pointer to a live [`ProjectHandle`]
/// created by this engine.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_effect_chain_remove(
	project: *const ProjectHandle,
	host: u64,
	effect: u64,
) -> bool {
	let (Some(host), Some(effect)) = (NodeId::from_identity(host), NodeId::from_identity(effect))
	else {
		return false;
	};
	if project.is_null() {
		return false;
	}
	let inner = unsafe { &*project }.project().clone();
	remove_impl(&inner, host, effect).is_ok()
}

/// Undoable reorder ("Reorder Effect") of `effect` to chain position
/// `new_index` (an insertion index after removal); false on failure.
///
/// # Safety
/// `project` must be null or a valid pointer to a live [`ProjectHandle`]
/// created by this engine.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_effect_chain_move(
	project: *const ProjectHandle,
	host: u64,
	effect: u64,
	new_index: i32,
) -> bool {
	let (Some(host), Some(effect)) = (NodeId::from_identity(host), NodeId::from_identity(effect))
	else {
		return false;
	};
	if project.is_null() {
		return false;
	}
	let inner = unsafe { &*project }.project().clone();
	let offset = usize::from(chain_source(&lock(&inner).graph, host).is_some());
	let new_index = (new_index.max(0) as usize).saturating_sub(offset);
	move_impl(&inner, host, effect, new_index).is_ok()
}

/// Undoable enable toggle ("Toggle Effect") of an effect node; false on
/// failure.
///
/// # Safety
/// `project` must be null or a valid pointer to a live [`ProjectHandle`]
/// created by this engine.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_effect_set_enabled(
	project: *const ProjectHandle,
	effect: u64,
	enabled: bool,
) -> bool {
	let Some(effect) = NodeId::from_identity(effect) else {
		return false;
	};
	if project.is_null() {
		return false;
	}
	let inner = unsafe { &*project }.project().clone();
	set_enabled_impl(&inner, effect, enabled).is_ok()
}

/// Whether `effect` is enabled (the `enabled_in` standard value); `false`
/// when the project or node is unknown or the value is not a boolean `true`.
/// Read-only counterpart of [`quercus_effect_set_enabled`].
///
/// # Arguments
///
/// * `project` - engine project handle that owns `effect`.
/// * `effect` - identity token of the effect node.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_effect_is_enabled(project: *const ProjectHandle, effect: u64) -> bool {
	let Some(effect) = NodeId::from_identity(effect) else {
		return false;
	};
	crate::node::with_project(project, |p| is_enabled(&p.graph, effect)).unwrap_or(false)
}

/// Returns an OpenFX node's instance registry id (the handle the OFX host
/// registered for this plugin instance), or `0` for built-in/unknown nodes
/// and for plugin nodes without a live instance.
///
/// # Arguments
///
/// * `project` - engine project handle that owns `node`.
/// * `node` - identity token of the node to inspect.
///
/// # Returns
///
/// The plugin instance handle, or `0` when the project is null, the token is
/// stale, the node is not a
/// [`PluginNode`](quercus_node::nodes::plugin::PluginNode), or its instance
/// is null.
///
/// # Safety
///
/// `project` must be null or a valid pointer to a live [`ProjectHandle`]
/// created by this engine; `node` must be an identity token from that
/// project.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_effect_plugin_instance_handle(
	project: *const ProjectHandle,
	node: u64,
) -> u64 {
	let Some(project) = (unsafe { project.as_ref() }) else {
		return 0;
	};
	let Some(node) = NodeId::from_identity(node) else {
		return 0;
	};
	let project = project.project().lock().unwrap_or_else(|e| e.into_inner());
	project
		.graph
		.get(node)
		.and_then(|entry| entry.behavior.as_any())
		.and_then(|behavior| behavior.downcast_ref::<nodes::plugin::PluginNode>())
		.and_then(|plugin| {
			let handle = plugin.instance_handle();
			(!handle.is_null()).then_some(handle.0)
		})
		.unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
	use super::*;

	fn cstr_arg(s: &str) -> (*const u8, usize) {
		(s.as_ptr(), s.len())
	}

	/// The global undo stack is process-wide; serialize these tests.
	fn undo_lock() -> std::sync::MutexGuard<'static, ()> {
		crate::node::UNDO_SERIAL
			.lock()
			.unwrap_or_else(|e| e.into_inner())
	}

	/// A project with one clip node (an effect-chain host: clips carry
	/// the `tex_in` effect input).
	fn project_with_clip() -> (*mut ProjectHandle, u64) {
		let project = crate::node::quercus_project_new();
		assert!(!project.is_null());
		let clip = {
			let inner = unsafe { &*project }.project().clone();
			let mut g = inner.lock().unwrap_or_else(|e| e.into_inner());
			let (core, behavior) = quercus_node::block::clip_create();
			g.graph.add_node(core, behavior).identity()
		};
		(project, clip)
	}

	/// A video-effect type id the factory really registers.
	fn some_effect_type() -> String {
		let count = quercus_effect_factory_count();
		assert!(count > 0, "the factory registers node types");
		let mut buf = [0u8; 256];
		for i in 0..count {
			let flags = quercus_effect_factory_flags_at(i);
			if flags & quercus_node::node::flags::VIDEO_EFFECT != 0
				&& flags & quercus_node::node::flags::DONT_SHOW_IN_CREATE_MENU == 0
			{
				let n = quercus_effect_factory_type_id_at(i, buf.as_mut_ptr(), buf.len());
				assert!(n > 0);
				return std::str::from_utf8(&buf[..n as usize]).unwrap().to_string();
			}
		}
		panic!("the factory registers at least one video effect");
	}

	/// The factory table over the C ABI: counts, strings, flags and
	/// categories all answer and round-trip.
	#[test]
	fn factory_table_enumerates() {
		let count = quercus_effect_factory_count();
		assert!(
			count > 60,
			"the built-in node types are registered ({count})"
		);
		let mut buf = [0u8; 256];
		for i in 0..count {
			let n = quercus_effect_factory_type_id_at(i, buf.as_mut_ptr(), buf.len());
			assert!(n > 0, "entry {i} has a type id");
			let n = quercus_effect_factory_name_at(i, buf.as_mut_ptr(), buf.len());
			assert!(n >= 0, "entry {i} has a name");
			let category = quercus_effect_factory_category_at(i);
			assert!((-2..=11).contains(&category), "entry {i} category in range");
		}
		assert_eq!(
			quercus_effect_factory_type_id_at(-1, buf.as_mut_ptr(), buf.len()),
			-1
		);
		assert_eq!(
			quercus_effect_factory_type_id_at(count, buf.as_mut_ptr(), buf.len()),
			-1
		);
		// Dynamic (OpenFX) entries: none scanned in tests, but the
		// accessors must answer cleanly.
		let dyn_count = quercus_effect_factory_dynamic_count();
		assert!(dyn_count >= 0);
		for index in [-1, dyn_count] {
			assert_eq!(
				quercus_effect_factory_dynamic_grouping_at(index, buf.as_mut_ptr(), buf.len()),
				-1
			);
		}
		assert_eq!(
			quercus_effect_factory_dynamic_type_id_at(0, buf.as_mut_ptr(), buf.len()),
			-1 * (dyn_count == 0) as i32
		);
	}

	#[test]
	fn positioned_node_joins_caller_group_and_preserves_position() {
		let _guard = undo_lock();
		global::clear().unwrap();
		let (project, host) = project_with_clip();
		let p = unsafe { &*project }.project().clone();
		let context = NodeId::from_identity(host).unwrap();
		let ty = some_effect_type();
		let baseline = global::count().unwrap();
		global::group_begin("Place generator").unwrap();
		let first = create_impl(&p, context, &ty, 2., -3.).unwrap();
		let second = create_impl(&p, context, &ty, 4., 0.).unwrap();
		global::group_end().unwrap();
		assert_eq!(global::count().unwrap(), baseline + 1);
		global::undo().unwrap();
		assert!(!lock(&p).graph.is_valid(first));
		assert!(!lock(&p).graph.is_valid(second));
		assert!(create_impl(&p, first, &ty, 0., 0.).is_err());
		global::redo().unwrap();
		assert!(
			lock(&p)
				.graph
				.get(first)
				.unwrap()
				.core
				.context_positions
				.contains(&(context, (2., -3.), false))
		);
		global::group_begin("Cancel").unwrap();
		let cancelled = create_impl(&p, context, &ty, 0., 0.).unwrap();
		global::group_abort().unwrap();
		assert!(!lock(&p).graph.is_valid(cancelled));
		let standalone = create_impl(&p, context, &ty, 0., 0.).unwrap();
		assert_eq!(global::count().unwrap(), baseline + 2);
		global::undo().unwrap();
		assert!(!lock(&p).graph.is_valid(standalone));
		global::clear().unwrap();
		unsafe { crate::node::quercus_project_release(project) };
	}

	/// The chain walk, insert (with clamping), remove, move and enable
	/// over the C ABI — the quercus-app effectchain semantics end to end.
	#[test]
	fn chain_edits_walk_and_undo() {
		let _guard = undo_lock();
		quercus_undo::global::clear().unwrap();
		let (project, host) = project_with_clip();
		let ty = some_effect_type();
		let (t, tl) = cstr_arg(&ty);

		unsafe {
			let first = quercus_effect_chain_insert(project, host, 0, t, tl);
			assert!(
				crate::node::quercus_node_id_is_valid(first),
				"insert into an empty chain"
			);
			assert_eq!(quercus_effect_chain_count(project, host), 1);
			assert_eq!(quercus_effect_chain_at(project, host, 0), first);

			let second = quercus_effect_chain_insert(project, host, 0, t, tl);
			assert_eq!(quercus_effect_chain_count(project, host), 2);
			assert_eq!(
				quercus_effect_chain_at(project, host, 0),
				second,
				"source side"
			);
			assert_eq!(quercus_effect_chain_at(project, host, 1), first);

			let third = quercus_effect_chain_insert(project, host, 99, t, tl);
			assert_eq!(
				quercus_effect_chain_at(project, host, 2),
				third,
				"clamped to the end"
			);

			// One undo row per insert.
			quercus_undo::global::undo().unwrap();
			assert_eq!(quercus_effect_chain_count(project, host), 2);
			quercus_undo::global::undo().unwrap();
			assert_eq!(quercus_effect_chain_count(project, host), 1);
			assert_eq!(quercus_effect_chain_at(project, host, 0), first);
			quercus_undo::global::redo().unwrap();
			assert_eq!(quercus_effect_chain_count(project, host), 2);
			quercus_undo::global::redo().unwrap();
			assert_eq!(quercus_effect_chain_count(project, host), 3);

			// Remove the middle effect: the gap bridges.
			assert!(quercus_effect_chain_remove(project, host, first));
			assert_eq!(quercus_effect_chain_count(project, host), 2);
			assert_eq!(quercus_effect_chain_at(project, host, 0), second);
			assert_eq!(quercus_effect_chain_at(project, host, 1), third);
			quercus_undo::global::undo().unwrap();
			assert_eq!(quercus_effect_chain_count(project, host), 3);
			assert_eq!(quercus_effect_chain_at(project, host, 1), first);

			// Reorder: move the first effect to the end.
			assert!(quercus_effect_chain_move(project, host, second, 2));
			assert_eq!(quercus_effect_chain_at(project, host, 0), first);
			assert_eq!(quercus_effect_chain_at(project, host, 2), second);
			quercus_undo::global::undo().unwrap();
			assert_eq!(quercus_effect_chain_at(project, host, 0), second);

			// Enable toggle.
			assert!(quercus_effect_is_enabled(project, first));
			assert!(quercus_effect_set_enabled(project, first, false));
			assert!(!quercus_effect_is_enabled(project, first));
			quercus_undo::global::undo().unwrap();
			assert!(quercus_effect_is_enabled(project, first));

			// Failure paths.
			assert_eq!(
				quercus_effect_chain_insert(project, host, 0, cstr_arg("no.such.type").0, 12),
				QUERCUS_NODE_ID_INVALID
			);
			assert!(!quercus_effect_chain_remove(project, host, u64::MAX));
			assert!(!quercus_effect_chain_remove(std::ptr::null(), host, first));

			crate::node::quercus_project_release(project);
		}
		quercus_undo::global::clear().unwrap();
	}
}
