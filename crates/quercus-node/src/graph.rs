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

//! The graph arena: node storage, edges, traversal order.
//!
//! Replaces the C++ pointer web (`Node::parent_`, output_connections_)
//! with a slab arena + edge set. All structural mutation goes through
//! `&mut Graph` methods; evaluation takes `&Graph`.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::id::NodeId;
use crate::node::{NodeBehavior, NodeCore};
use crate::nodes::plugin::{PluginInstanceHandle, PluginNode};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// One arena slot.
pub struct NodeEntry {
	/// Shared data.
	pub core: NodeCore,
	/// Polymorphic behavior.
	pub behavior: Box<dyn NodeBehavior>,
	/// Generation for stale-id detection.
	pub generation: u32,
	/// True when the slot is free.
	pub vacant: bool,
}

fn plugin_instance(entry: &NodeEntry) -> Option<PluginInstanceHandle> {
	entry
		.behavior
		.as_any()
		.and_then(|behavior| behavior.downcast_ref::<crate::nodes::plugin::PluginNode>())
		.map(|plugin| plugin.instance_handle())
}

/// A directed edge: `from` node's output feeds `to` node's `input`
/// (element for array inputs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
	/// Source node.
	pub from: NodeId,
	/// Destination node.
	pub to: NodeId,
	/// Destination input id hash + element (string stored arena-side).
	pub input_key: u64,
	/// Array element (-1 = scalar input).
	pub element: i32,
}

/// The node graph. Nodes are owned here, exclusively.
pub struct Graph {
	// Shared by frozen render snapshots, never read through the live project lock.
	compositions: Option<std::sync::Arc<str>>,
	render_epoch: OnceLock<u64>,
	entries: Vec<NodeEntry>,
	free_list: Vec<u32>,
	// Undoable removals need the original identity until their commands expire.
	reserved: Vec<(u32, std::sync::Weak<()>)>,
	edges: BTreeSet<Edge>,
	/// Arena-side storage for edge input ids (key = hash into this map).
	input_names: HashMap<u64, String>,
	owner: Option<Weak<Mutex<crate::project::Project>>>,
}

/// Graph mutation delivered to OFX lifecycle subscribers.
#[derive(Clone, Copy)]
pub enum NodeLifecycleKind {
	/// A node entered the graph.
	Added,
	/// A node left the graph but may be restored by Undo.
	Detached,
}

/// One graph mutation and its optional plugin instance handle.
#[derive(Clone, Copy)]
pub struct NodeLifecycleEvent {
	/// Mutation kind.
	pub kind: NodeLifecycleKind,
	/// Node identity in the owning graph.
	pub node_id: NodeId,
	/// Plugin instance handle when the node is an OFX plugin.
	pub instance: Option<PluginInstanceHandle>,
}

type LifecycleCallback =
	dyn Fn(Weak<Mutex<crate::project::Project>>, NodeLifecycleEvent) + Send + Sync;
static LIFECYCLE_CALLBACKS: OnceLock<Mutex<Vec<Arc<LifecycleCallback>>>> = OnceLock::new();

/// Subscribe to graph ownership changes without introducing an OFX dependency.
/// The owning project lock is held while callbacks run; callbacks must not relock it.
pub fn register_node_lifecycle(callback: Arc<LifecycleCallback>) {
	LIFECYCLE_CALLBACKS
		.get_or_init(|| Mutex::new(Vec::new()))
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.push(callback);
}

impl Graph {
	/// The host composition document associated with this exact graph revision.
	pub fn compositions(&self) -> Option<&str> {
		self.compositions.as_deref()
	}

	/// Refresh derived render state after load, edit, undo or redo.
	pub fn set_compositions(&mut self, data: Option<&str>) {
		self.compositions = data.map(Into::into);
		self.render_epoch.take();
	}


	/// Identity of this immutable graph state. A project can be reopened at the
	/// same address with identical node IDs. Never use either as a cache key alone.
	pub fn render_epoch(&self) -> u64 {
		use std::sync::atomic::{AtomicU64, Ordering};
		static NEXT: AtomicU64 = AtomicU64::new(1);
		*self.render_epoch.get_or_init(|| NEXT.fetch_add(1, Ordering::Relaxed))
	}

	/// Empty graph.
	pub fn new() -> Self {
		Graph {
			render_epoch: OnceLock::new(),
			compositions: None,
			entries: Vec::new(),
			free_list: Vec::new(),
			reserved: Vec::new(),
			edges: BTreeSet::new(),
			input_names: HashMap::new(),
			owner: None,
		}
	}

	pub(crate) fn set_owner(&mut self, owner: Weak<Mutex<crate::project::Project>>) {
		self.owner = Some(owner);
	}

	/// Populate a fresh render graph without compacting the source arena.
	/// Undo reservations belong to the original editor only.
	pub(crate) fn snapshot_from(&mut self, source: &Self) -> crate::error::Result<()> {
		debug_assert!(self.entries.is_empty());
		self.entries.reserve(source.entries.len());
		for (index, entry) in source.entries.iter().enumerate() {
			let (core, behavior) = if entry.vacant {
				self.free_list.push(index as u32);
				(
					NodeCore::empty(),
					Box::new(crate::nodes::EmptyBehavior) as Box<dyn NodeBehavior>,
				)
			} else {
				let core = entry.core.clone();
				let behavior = entry
					.behavior
					.duplicate(&core)
					.or_else(|| {
						// Non-duplicable endpoints can be reconstructed. Never substitute
						// a fresh instance for a plugin with private state.
						if entry
							.behavior
							.as_any()
							.is_some_and(|b| b.is::<PluginNode>())
						{
							return None;
						}
						crate::factory::Factory::global()
							.create_any(entry.behavior.type_id())
							.map(|(_, behavior)| behavior)
					})
					.ok_or_else(|| {
						crate::error::Error::Failed(format!(
							"cannot snapshot {}",
							entry.behavior.type_id()
						))
					})?;
				(core, behavior)
			};
			self.entries.push(NodeEntry {
				core,
				behavior,
				generation: entry.generation,
				vacant: entry.vacant,
			});
		}
		self.compositions.clone_from(&source.compositions);
		self.render_epoch = OnceLock::from(source.render_epoch());
		self.edges.clone_from(&source.edges);
		self.input_names.clone_from(&source.input_names);
		for id in self.node_ids() {
			self.notify_lifecycle(
				NodeLifecycleKind::Added,
				id,
				self.get(id).and_then(plugin_instance),
			);
		}
		Ok(())
	}

	pub(crate) fn reset(&mut self) -> Vec<NodeEntry> {
		self.render_epoch.take();
		let mut removed = Vec::new();
		for id in self.node_ids() {
			if let Some(entry) = self.take_node(id) {
				removed.push(entry);
			}
		}
		self.entries.clear();
		self.free_list.clear();
		self.reserved.clear();
		self.edges.clear();
		self.input_names.clear();
		removed
	}

	fn notify_lifecycle(
		&self,
		kind: NodeLifecycleKind,
		node_id: NodeId,
		instance: Option<PluginInstanceHandle>,
	) {
		let Some(project) = self.owner.clone() else {
			return;
		};
		let callbacks = LIFECYCLE_CALLBACKS
			.get_or_init(|| Mutex::new(Vec::new()))
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.clone();
		for callback in callbacks {
			callback(
				project.clone(),
				NodeLifecycleEvent {
					kind,
					node_id,
					instance,
				},
			);
		}
	}

	/// Insert a node built from `core` and `behavior`, returning its fresh
	/// [`NodeId`].
	///
	/// A vacant slot from the free list is reused with an incremented
	/// generation (so ids of the previous occupant never alias the new node);
	/// otherwise a slot is appended. `core` and `behavior` are moved into the
	/// arena and owned by the [`NodeEntry`] until the node is removed. Other
	/// ways in: [`Graph::add_entry`] (identity-preserving re-insertion after
	/// [`Graph::take_node`]) and [`Graph::ensure_endpoints`].
	pub fn add_node(&mut self, core: NodeCore, behavior: Box<dyn NodeBehavior>) -> NodeId {
		self.render_epoch.take();
		let (index, generation) = match self.next_vacancy() {
			Some(i) => {
				// Reuse the slot with a fresh generation (the slot's
				// previous occupant is gone; its generation counter
				// advances so stale ids fail).
				let gen = self.entries[i as usize].generation.wrapping_add(1);
				self.entries[i as usize] = NodeEntry {
					core,
					behavior,
					generation: gen,
					vacant: false,
				};
				(i, gen)
			}
			None => {
				let index = self.entries.len() as u32;
				let entry = NodeEntry {
					core,
					behavior,
					generation: 0,
					vacant: false,
				};
				self.entries.push(entry);
				(index, 0)
			}
		};
		let node_id = NodeId::new(index, generation);
		let instance = self.get(node_id).and_then(plugin_instance);
		self.notify_lifecycle(NodeLifecycleKind::Added, node_id, instance);
		node_id
	}

	/// Insert a previously detached [`NodeEntry`] (from
	/// [`Graph::take_node`]) back into this graph, preserving its identity
	/// when the original slot is free here. `id` is the node's identity
	/// before the detach; it is reused when its slot is vacant. Used by
	/// the project node-transfer paths so a node's stable identity
	/// survives a move.
	pub fn add_entry(&mut self, entry: NodeEntry, id: NodeId) -> NodeId {
		self.render_epoch.take();
		let index = id.index();
		if (index as usize) < self.entries.len() && self.entries[index as usize].vacant {
			// Original slot free: reuse (index, generation) unchanged. The
			// slot was pushed to the free list by `take_node` — reclaim it,
			// or `node_count` keeps undercounting and, worse, the next
			// `add_node` hands the same slot out again and silently
			// clobbers the restored node (the undo/redo divergence).
			self.free_list.retain(|&i| i != index);
			self.reserved.retain(|(i, _)| *i != index);
			let generation = entry.generation;
			self.entries[index as usize] = entry;
			let node_id = NodeId::new(index, generation);
			let instance = self.get(node_id).and_then(plugin_instance);
			self.notify_lifecycle(NodeLifecycleKind::Added, node_id, instance);
			return node_id;
		}
		// Slot occupied (or out of range): allocate fresh.
		match self.next_vacancy() {
			Some(i) => {
				let gen = self.entries[i as usize].generation.wrapping_add(1);
				let new_id = NodeId::new(i, gen);
				self.entries[i as usize] = NodeEntry {
					core: entry.core,
					behavior: entry.behavior,
					generation: gen,
					vacant: false,
				};
				let instance = self.get(new_id).and_then(plugin_instance);
				self.notify_lifecycle(NodeLifecycleKind::Added, new_id, instance);
				new_id
			}
			None => {
				let i = self.entries.len() as u32;
				self.entries.push(NodeEntry {
					core: entry.core,
					behavior: entry.behavior,
					generation: 0,
					vacant: false,
				});
				let node_id = NodeId::new(i, 0);
				let instance = self.get(node_id).and_then(plugin_instance);
				self.notify_lifecycle(NodeLifecycleKind::Added, node_id, instance);
				node_id
			}
		}
	}

	/// Detach a node from the arena, returning its full entry (core +
	/// behavior + generation) and removing all its edges. `None` for a
	/// stale id. Unlike [`Graph::remove_node`] the entry is preserved for
	/// re-insertion elsewhere (project detach/attach moves).
	pub fn take_node(&mut self, id: NodeId) -> Option<NodeEntry> {
		self.render_epoch.take();
		if !self.is_valid(id) {
			return None;
		}
		let idx = id.index() as usize;
		let vacant_entry = NodeEntry {
			core: NodeCore::empty(),
			behavior: Box::new(crate::nodes::EmptyBehavior),
			generation: self.entries[idx].generation,
			vacant: true,
		};
		// Move the real entry out.
		let taken = std::mem::replace(&mut self.entries[idx], vacant_entry);
		self.free_list.push(id.index());
		self.drop_edges_touching(id);
		// Symmetric link cleanup: partners drop their reference to the
		// detached node, so no dangling link outlives it. The taken entry
		// keeps its own links, but `add_entry` (the undo path) does NOT
		// re-establish the partners' back-references — a delete-then-undo
		// leaves the link one-way (known trade-off: a restorable asymmetric
		// link beats a stale reference; `are_linked` reads both ways and
		// `link()` repairs the missing direction).
		for partner in taken.core.links.clone() {
			if let Some(entry) = self.get_mut(partner) {
				entry.core.links.retain(|&l| l != id);
			}
		}
		let instance = plugin_instance(&taken);
		self.notify_lifecycle(NodeLifecycleKind::Detached, id, instance);
		Some(taken)
	}

	/// Remove a node and all its edges (C++: ~Node + set_parent(null)
	/// + disconnect_all side effects — see `// CPP-PARITY: node.cpp`).
	///
	/// Refused (`None`) for the virtual endpoints, which every graph keeps
	/// for its lifetime — removing one would strand the evaluation walk's
	/// anchor ([`Graph::ensure_endpoints`]).
	pub fn remove_node(&mut self, id: NodeId) -> Option<Box<dyn NodeBehavior>> {
		if self.is_endpoint(id) {
			return None;
		}
		let entry = self.take_node(id)?;
		Some(entry.behavior)
	}

	/// Read-only access to the entry of `id`, or `None` when the id is stale.
	///
	/// Same live-slot check as [`Graph::is_valid`]; use it when the caller
	/// needs the core or behavior without a separate validity call. Edges are
	/// not part of the entry — query them with [`Graph::input_connections`] /
	/// [`Graph::output_connections`].
	pub fn get(&self, id: NodeId) -> Option<&NodeEntry> {
		if !self.is_valid(id) {
			return None;
		}
		Some(&self.entries[id.index() as usize])
	}

	/// Mutable access to the entry of `id`, or `None` when the id is stale.
	///
	/// Same live-slot check as [`Graph::is_valid`], returning `&mut NodeEntry`
	/// for in-place edits of the core or behavior. Structural changes (adding
	/// or removing nodes/edges) need the whole `&mut Graph` and cannot run
	/// while the returned borrow is alive.
	pub fn get_mut(&mut self, id: NodeId) -> Option<&mut NodeEntry> {
		self.render_epoch.take();
		if !self.is_valid(id) {
			return None;
		}
		Some(&mut self.entries[id.index() as usize])
	}

	/// True when `id` names a live slot in this graph.
	///
	/// A [`NodeId`] is `(index, generation)`; the check requires an in-range
	/// index, a non-vacant entry and a matching generation, so ids of removed
	/// or slot-reused nodes report `false` instead of aliasing the slot's new
	/// occupant. Every accessor funnels through this test.
	pub fn is_valid(&self, id: NodeId) -> bool {
		id.valid()
			&& (id.index() as usize) < self.entries.len()
			&& !self.entries[id.index() as usize].vacant
			&& self.entries[id.index() as usize].generation == id.generation()
	}

	/// Detach a node without recycling its slot while undo can restore it.
	pub fn take_for_undo(&mut self, id: NodeId, owner: &std::sync::Arc<()>) -> Option<NodeEntry> {
		let entry = self.take_node(id)?;
		self.free_list.retain(|&i| i != id.index());
		self.reserved
			.push((id.index(), std::sync::Arc::downgrade(owner)));
		Some(entry)
	}

	fn next_vacancy(&mut self) -> Option<u32> {
		if self.free_list.is_empty() {
			self.reserved.retain(|(i, owner)| {
				if owner.strong_count() == 0 {
					self.free_list.push(*i);
					false
				} else {
					true
				}
			});
		}
		self.free_list.pop()
	}

	/// Number of live nodes (used by the project node_count family).
	pub fn node_count(&self) -> usize {
		self.entries.len() - self.free_list.len() - self.reserved.len()
	}

	/// Live node ids in slot order (stable within a session).
	pub fn node_ids(&self) -> Vec<NodeId> {
		let mut ids = Vec::with_capacity(self.node_count());
		for (i, e) in self.entries.iter().enumerate() {
			if !e.vacant {
				ids.push(NodeId::new(i as u32, e.generation));
			}
		}
		ids
	}

	/// The graph's virtual endpoint pair `(input, output)`, or `None` when
	/// either is missing. Endpoints are identified by their behavior's
	/// type id (see [`crate::nodes::graphendpoints`]) — no node id is ever
	/// stored for them.
	pub fn endpoints(&self) -> Option<(NodeId, NodeId)> {
		let input = self.endpoint_of_type(crate::nodes::graphendpoints::GRAPH_INPUT_TYPE_ID)?;
		let output = self.endpoint_of_type(crate::nodes::graphendpoints::GRAPH_OUTPUT_TYPE_ID)?;
		Some((input, output))
	}

	/// True when `id` names one of the virtual endpoints (`false` for a
	/// stale id).
	pub fn is_endpoint(&self, id: NodeId) -> bool {
		match self.get(id) {
			Some(entry) => {
				let type_id = entry.behavior.type_id();
				type_id == crate::nodes::graphendpoints::GRAPH_INPUT_TYPE_ID
					|| type_id == crate::nodes::graphendpoints::GRAPH_OUTPUT_TYPE_ID
			}
			None => false,
		}
	}

	/// The first live node, in slot order, whose behavior reports `type_id`;
	/// `None` when no such node exists.
	///
	/// Linear scan over [`Graph::node_ids`]. Used for the singleton virtual
	/// endpoints (see [`Graph::endpoints`] and [`Graph::ensure_endpoints`]) and
	/// for type lookups where at most one node of a type is expected. `type_id`
	/// is the behavior's `type_id()` string (e.g.
	/// `org.olivevideoeditor.Olive.graphinput`), not a node id.
	fn endpoint_of_type(&self, type_id: &str) -> Option<NodeId> {
		self.node_ids().into_iter().find(|&id| {
			self.get(id)
				.map(|e| e.behavior.type_id() == type_id)
				.unwrap_or(false)
		})
	}

	/// Create whichever virtual endpoints the graph is missing and wire the
	/// default `input -> output` edge; returns the `(input, output)` pair.
	///
	/// Idempotent and safe to call on every project load: a graph that
	/// already carries both endpoints is returned untouched, and a project
	/// saved before the endpoints existed gets them here (the migration
	/// path — see [`crate::serializer`]). A graph with only one of the pair
	/// gets the missing node added next to it.
	///
	/// The default edge is only created when `output.tex_in` is free, so an
	/// explicitly wired output is never overridden.
	///
	/// Constructed directly rather than through the factory: these are
	/// built-in graph-internal nodes and must exist even in a process where
	/// the factory table has not been installed yet.
	pub fn ensure_endpoints(&mut self) -> (NodeId, NodeId) {
		let input = match self.endpoint_of_type(crate::nodes::graphendpoints::GRAPH_INPUT_TYPE_ID) {
			Some(id) => id,
			None => {
				let (core, behavior) = crate::nodes::graphendpoints::create_graph_input();
				self.add_node(core, behavior)
			}
		};
		let output = match self.endpoint_of_type(crate::nodes::graphendpoints::GRAPH_OUTPUT_TYPE_ID)
		{
			Some(id) => id,
			None => {
				let (core, behavior) = crate::nodes::graphendpoints::create_graph_output();
				self.add_node(core, behavior)
			}
		};
		if self
			.connected_output(output, crate::nodes::graphendpoints::GRAPH_OUTPUT_INPUT, -1)
			.is_none()
		{
			self.connect(
				input,
				output,
				crate::nodes::graphendpoints::GRAPH_OUTPUT_INPUT,
				-1,
			)
			.ok();
		}
		(input, output)
	}

	/// Test-only: insert an edge with none of [`Graph::connect`]'s
	/// validation, so a test can build the cycle the production paths
	/// reject at connect time.
	#[cfg(test)]
	pub(crate) fn force_connect(&mut self, from: NodeId, to: NodeId, input: &str, element: i32) {
		self.render_epoch.take();
		let key = self.intern_input(input);
		self.edges.insert(Edge {
			from,
			to,
			input_key: key,
			element,
		});
	}

	/// Connect `from`'s output to `to.input[element]`
	/// (C++ `Node::connect_edge` incl. cycle rejection).
	///
	/// Errors: `NotFound` for a stale endpoint or unknown input id;
	/// `Invalid` when the input is not connectable; `State` when the
	/// input is already connected, `from == to`, or the edge would create
	/// a cycle (the Rust design rejects cycles at connect time so the
	/// arena never contains them — `// CPP-PARITY: node.cpp:210`).
	pub fn connect(
		&mut self,
		from: NodeId,
		to: NodeId,
		input: &str,
		element: i32,
	) -> crate::error::Result<()> {
		self.render_epoch.take();
		use crate::error::Error;
		if !self.is_valid(from) || !self.is_valid(to) {
			return Err(Error::NotFound);
		}

		// Input must exist and be connectable (checked before the
		// state-level rejections, matching the C++ c_api precedence:
		// NOT_FOUND > INVALID(not connectable) > STATE).
		let input_flags = {
			let entry = self.get(to).expect("validated above");
			let input = entry.core.get_input(input).ok_or(Error::NotFound)?;
			input.flags
		};
		if input_flags & crate::input::flags::NOT_CONNECTABLE != 0 {
			return Err(Error::Invalid);
		}
		// Array inputs address elements >= 0; scalar inputs only -1.
		let is_array = input_flags & crate::input::flags::ARRAY != 0;
		if !is_array && element != -1 {
			return Err(Error::Invalid);
		}

		if from == to {
			// Self-connection is a trivial cycle.
			return Err(Error::State);
		}

		// Already connected on this input.
		if self.connected_output(to, input, element).is_some() {
			return Err(Error::State);
		}

		// Cycle rejection: adding from->to must not let `to` reach `from`.
		if self.reaches(to, from) {
			return Err(Error::State);
		}

		let key = self.intern_input(input);
		let edge = Edge {
			from,
			to,
			input_key: key,
			element,
		};
		self.edges.insert(edge);
		Ok(())
	}

	/// Remove the edge `from -> to.input[element]` if it exists; no-op
	/// otherwise.
	///
	/// `input` is the input id and `element` the array element (`-1` for
	/// scalar inputs). A missing edge is not an error — the graph is left
	/// unchanged. Use [`Graph::disconnect_input`] to remove whatever feeds an
	/// input and learn the source, or [`Graph::connected_output`] to query
	/// first.
	pub fn disconnect(&mut self, from: NodeId, to: NodeId, input: &str, element: i32) {
		self.render_epoch.take();
		let key = self.input_key(input);
		let edge = Edge {
			from,
			to,
			input_key: key,
			element,
		};
		self.edges.remove(&edge);
	}

	/// Remove the edge feeding `to.input[element]` (returns the source
	/// node id, or `None` when absent).
	pub fn disconnect_input(&mut self, to: NodeId, input: &str, element: i32) -> Option<NodeId> {
		let from = self.connected_output(to, input, element)?;
		self.disconnect(from, to, input, element);
		Some(from)
	}

	/// The source node feeding `to.input[element]`, or `None` when nothing is
	/// connected there (also when `to` is stale or `input` is unknown).
	///
	/// `input` is the input id and `element` the array element (`-1` for
	/// scalar inputs); the search is over the edge set, so a vacant `to` slot
	/// simply finds no edge. Counterpart of [`Graph::disconnect_input`], which
	/// removes the edge this returns.
	pub fn connected_output(&self, to: NodeId, input: &str, element: i32) -> Option<NodeId> {
		let key = self.input_key(input);
		self.edges
			.iter()
			.find(|e| e.to == to && e.input_key == key && e.element == element)
			.map(|e| e.from)
	}

	/// True when `to.input[element]` is fed by some edge.
	///
	/// `input` is the input id and `element` the array element (`-1` for
	/// scalar inputs). A stale `to`, an unknown `input` or a missing edge all
	/// report `false`; thin wrapper over [`Graph::connected_output`].
	pub fn is_input_connected(&self, to: NodeId, input: &str, element: i32) -> bool {
		self.connected_output(to, input, element).is_some()
	}

	/// Incoming edges of `id`: `(source, input_id, element)` — the
	/// edges feeding this node's inputs.
	pub fn input_connections(&self, id: NodeId) -> Vec<(NodeId, String, i32)> {
		self.edges
			.iter()
			.filter(|e| e.to == id)
			.map(|e| {
				(
					e.from,
					self.input_names
						.get(&e.input_key)
						.cloned()
						.unwrap_or_default(),
					e.element,
				)
			})
			.collect()
	}

	/// Outgoing edges of `id`, in stable (edge) order:
	/// `(target, input_id, element)`.
	pub fn output_connections(&self, id: NodeId) -> Vec<(NodeId, String, i32)> {
		self.edges
			.iter()
			.filter(|e| e.from == id)
			.map(|e| {
				(
					e.to,
					self.input_names
						.get(&e.input_key)
						.cloned()
						.unwrap_or_default(),
					e.element,
				)
			})
			.collect()
	}

	/// Every edge in the graph as `(from, to, input_id, element)` (used
	/// by the deep-copy paths).
	pub fn output_connections_all(&self) -> Vec<(NodeId, NodeId, String, i32)> {
		self.edges
			.iter()
			.map(|e| {
				(
					e.from,
					e.to,
					self.input_names
						.get(&e.input_key)
						.cloned()
						.unwrap_or_default(),
					e.element,
				)
			})
			.collect()
	}

	/// Nodes directly feeding `id`: the sources of its incoming edges, sorted
	/// ascending by [`NodeId`] and **not** deduplicated (one entry per edge,
	/// so a source wired to two elements appears twice).
	///
	/// Evaluation-order helper for a single level; use
	/// [`Graph::topological_order`] for a full ordering. Empty for a stale id
	/// or an unconnected node.
	pub fn upstream(&self, id: NodeId) -> Vec<NodeId> {
		let mut v: Vec<NodeId> = self
			.edges
			.iter()
			.filter(|e| e.to == id)
			.map(|e| e.from)
			.collect();
		v.sort_unstable();
		v
	}

	/// Nodes directly fed by `id`: the targets of its outgoing edges, sorted
	/// ascending and deduplicated (one entry per node even when it is wired to
	/// several elements of `id`).
	///
	/// This is the invalidation fan-out. [`Graph::upstream`] is the mirror
	/// image; both are one level deep. Empty for a stale id or a node with no
	/// outgoing edges.
	pub fn downstream(&self, id: NodeId) -> Vec<NodeId> {
		let mut v: Vec<NodeId> = self
			.edges
			.iter()
			.filter(|e| e.from == id)
			.map(|e| e.to)
			.collect();
		v.sort_unstable();
		v.dedup();
		v
	}

	/// True when `from` can reach `to` through existing edges (DFS on
	/// the BTreeSet adjacency).
	pub fn reaches(&self, from: NodeId, to: NodeId) -> bool {
		let mut stack = vec![from];
		let mut seen: HashSet<NodeId> = HashSet::new();
		while let Some(n) = stack.pop() {
			if n == to {
				return true;
			}
			if !seen.insert(n) {
				continue;
			}
			stack.extend(self.edges.iter().filter(|e| e.from == n).map(|e| e.to));
		}
		false
	}

	/// Topological order from sources to sinks (Kahn; cycles are
	/// rejected at connect time so this cannot fail). Deterministic:
	/// ready nodes are taken in ascending [`NodeId`] order.
	pub fn topological_order(&self) -> Vec<NodeId> {
		// In-degree per live node.
		let mut indegree: HashMap<NodeId, usize> = HashMap::new();
		for e in &self.edges {
			*indegree.entry(e.to).or_insert(0) += 1;
			indegree.entry(e.from).or_insert(0);
		}
		let mut ready: BTreeSet<NodeId> = indegree
			.iter()
			.filter(|(_, d)| **d == 0)
			.map(|(n, _)| *n)
			.collect();

		let mut order = Vec::with_capacity(indegree.len());
		while let Some(n) = ready.iter().next().copied() {
			ready.remove(&n);
			order.push(n);
			for e in self.edges.iter().filter(|e| e.from == n) {
				let d = indegree
					.get_mut(&e.to)
					.expect("every edge endpoint is counted");
				*d -= 1;
				if *d == 0 {
					ready.insert(e.to);
				}
			}
		}

		// Isolated nodes (no edges) are absent from `indegree`; append them.
		let mut isolated: Vec<NodeId> = self
			.node_ids()
			.into_iter()
			.filter(|n| !indegree.contains_key(n))
			.collect();
		order.append(&mut isolated);
		order
	}

	/// Intern an input-id string for edge storage, returning its deterministic
	/// key (`u64`); the string itself is stored in `input_names` the first
	/// time it is seen.
	///
	/// Edges keep only this key, so each distinct input id is stored once per
	/// graph and rendered back by [`Graph::input_connections`] and
	/// [`Graph::output_connections`]. Entries are never removed; use
	/// [`Graph::input_key`] for a read-only lookup that must not insert.
	fn intern_input(&mut self, input: &str) -> u64 {
		let key = hash_str(input);
		self.input_names
			.entry(key)
			.or_insert_with(|| input.to_string());
		key
	}

	/// Key for an already-interned (or new) input id; never inserts.
	fn input_key(&self, input: &str) -> u64 {
		hash_str(input)
	}

	/// Link two nodes bidirectionally (C++ `Node::link`); false when
	/// already linked both ways or `a == b`. A one-way link (e.g. left
	/// behind by a delete-then-undo) is repaired: only the missing
	/// direction is added.
	pub fn link(&mut self, a: NodeId, b: NodeId) -> bool {
		self.render_epoch.take();
		if a == b || !self.is_valid(a) || !self.is_valid(b) {
			return false;
		}
		let a_has = self
			.get(a)
			.map(|e| e.core.links.contains(&b))
			.unwrap_or(false);
		let b_has = self
			.get(b)
			.map(|e| e.core.links.contains(&a))
			.unwrap_or(false);
		if a_has && b_has {
			return false;
		}
		let (a_idx, b_idx) = (a.index() as usize, b.index() as usize);
		let a_placeholder = vacant_entry(self.entries[a_idx].generation);
		let b_placeholder = vacant_entry(self.entries[b_idx].generation);
		let mut a_entry = std::mem::replace(&mut self.entries[a_idx], a_placeholder);
		let mut b_entry = std::mem::replace(&mut self.entries[b_idx], b_placeholder);
		if !a_has {
			a_entry.core.links.push(b);
		}
		if !b_has {
			b_entry.core.links.push(a);
		}
		self.entries[a_idx] = a_entry;
		self.entries[b_idx] = b_entry;
		true
	}

	/// Remove the link between `a` and `b` in both directions.
	///
	/// Returns `false` and changes nothing when [`Graph::are_linked`] is false
	/// (not linked either way, or a stale id); returns `true` after clearing
	/// both sides. A one-way link left by a delete-then-undo is cleared on the
	/// side that has it. Counterpart of [`Graph::link`].
	pub fn unlink(&mut self, a: NodeId, b: NodeId) -> bool {
		self.render_epoch.take();
		if !self.are_linked(a, b) {
			return false;
		}
		let (a_idx, b_idx) = (a.index() as usize, b.index() as usize);
		let a_placeholder = vacant_entry(self.entries[a_idx].generation);
		let b_placeholder = vacant_entry(self.entries[b_idx].generation);
		let mut a_entry = std::mem::replace(&mut self.entries[a_idx], a_placeholder);
		let mut b_entry = std::mem::replace(&mut self.entries[b_idx], b_placeholder);
		a_entry.core.links.retain(|n| *n != b);
		b_entry.core.links.retain(|n| *n != a);
		self.entries[a_idx] = a_entry;
		self.entries[b_idx] = b_entry;
		true
	}

	/// True when `a` and `b` are linked in EITHER direction (C++
	/// `Node::are_linked`); the bidirectional read tolerates the one-way
	/// links a delete-then-undo can leave behind.
	pub fn are_linked(&self, a: NodeId, b: NodeId) -> bool {
		self.get(a)
			.map(|e| e.core.links.contains(&b))
			.unwrap_or(false)
			|| self
				.get(b)
				.map(|e| e.core.links.contains(&a))
				.unwrap_or(false)
	}

	/// Linked node ids of `id`, in insertion order; empty for a stale id or a
	/// node without links.
	///
	/// Links are a separate, mostly one-way-tolerant relation from edges (see
	/// [`Graph::link`]). After a delete-then-undo a stored link may be one-way,
	/// so a returned partner need not list `id` back — [`Graph::are_linked`]
	/// reads both directions.
	pub fn links_of(&self, id: NodeId) -> Vec<NodeId> {
		self.get(id)
			.map(|e| e.core.links.clone())
			.unwrap_or_default()
	}

	/// Insert an element into an array input, shifting per-element values,
	/// keyframes and edges (C++ `Node::input_array_insert`).
	pub fn input_array_insert(
		&mut self,
		id: NodeId,
		input: &str,
		index: i32,
	) -> crate::error::Result<()> {
		use crate::error::Error;
		let entry = self.get_mut(id).ok_or(Error::NotFound)?;
		let input_ = entry.core.get_input(input).ok_or(Error::NotFound)?;
		if !input_.is_array() {
			return Err(Error::Invalid);
		}
		let size = input_.array_size;
		if index < 0 || index > size as i32 {
			return Err(Error::Invalid);
		}
		let entry = self.get_mut(id).ok_or(Error::NotFound)?;
		entry.core.input_array_insert(input, index as usize);

		// Move connections down one element.
		let key = self.input_key(input);
		let moves: Vec<Edge> = self
			.edges
			.iter()
			.filter(|e| e.to == id && e.input_key == key && e.element >= index)
			.copied()
			.collect();
		for e in moves {
			self.edges.remove(&e);
			let mut shifted = e;
			shifted.element += 1;
			self.edges.insert(shifted);
		}
		Ok(())
	}

	/// Remove the element at `index` from array input `input` of node `id`,
	/// shifting per-element values, keyframes and connections up by one.
	///
	/// The connection on the removed element is dropped; connections on
	/// elements above it are renumbered to `element - 1`. `input` is the input
	/// id and `index` the element position, which must satisfy
	/// `0 <= index < array_size`.
	///
	/// # Errors
	///
	/// `NotFound` when `id` is stale or the node has no input `input`;
	/// `Invalid` when the input is not an array or `index` is out of range.
	pub fn input_array_remove(
		&mut self,
		id: NodeId,
		input: &str,
		index: i32,
	) -> crate::error::Result<()> {
		use crate::error::Error;
		let entry = self.get_mut(id).ok_or(Error::NotFound)?;
		let input_ = entry.core.get_input(input).ok_or(Error::NotFound)?;
		if !input_.is_array() {
			return Err(Error::Invalid);
		}
		let size = input_.array_size;
		if index < 0 || index >= size as i32 {
			return Err(Error::Invalid);
		}
		let entry = self.get_mut(id).ok_or(Error::NotFound)?;
		entry.core.input_array_remove(input, index as usize);

		// Move connections up one element; drop the connection on the
		// removed element.
		let key = self.input_key(input);
		let moves: Vec<Edge> = self
			.edges
			.iter()
			.filter(|e| e.to == id && e.input_key == key && e.element >= index)
			.copied()
			.collect();
		for e in moves {
			self.edges.remove(&e);
			if e.element > index {
				let mut shifted = e;
				shifted.element -= 1;
				self.edges.insert(shifted);
			}
		}
		Ok(())
	}

	/// Transfer every live node and edge from `other` into `self`,
	/// preserving identities where the slots are free. Returns the
	/// original-id -> new-id mapping. Used when a project adopts a
	/// self-contained subgraph (e.g. a sequence with its track lists).
	pub fn transfer_all(&mut self, other: &mut Graph) -> std::collections::HashMap<NodeId, NodeId> {
		let mut map = std::collections::HashMap::new();
		let ids = other.node_ids();
		for id in ids {
			let entry = match other.take_node(id) {
				Some(e) => e,
				None => continue,
			};
			let new_id = self.add_entry(entry, id);
			map.insert(id, new_id);
		}
		// Re-create edges with remapped endpoints.
		let edges = other.output_connections_all();
		for (from, to, input, element) in edges {
			let from = *map.get(&from).unwrap_or(&from);
			let to = *map.get(&to).unwrap_or(&to);
			self.connect(from, to, &input, element).ok();
		}
		// `take_node`'s symmetric link cleanup stripped the back-references
		// of nodes that were still waiting in `other`; now that every live
		// node moved over, re-establish the missing directions (identities
		// are preserved, so the stored links still name the right nodes).
		let moved: Vec<NodeId> = map.values().copied().collect();
		for id in moved {
			for partner in self.links_of(id) {
				if let Some(entry) = self.get_mut(partner) {
					if !entry.core.links.contains(&id) {
						entry.core.links.push(id);
					}
				}
			}
		}
		map
	}

	/// Copy `root` and its upstream dependency graph into fresh nodes (C++
	/// `Node::copy_node_and_dependency_graph_minus_items`,
	/// `// CPP-PARITY: node.cpp:1141-1229`). "Minus items": nodes carrying
	/// [`crate::node::flags::IS_ITEM`] (folders, footage, sequences) are
	/// shared, not cloned — copied nodes connect straight to them. Each
	/// copy inherits the original's core data and behavior state but NO
	/// links (the C++ `Node::copy()` leaves `links_` empty; the split/link
	/// commands re-link explicitly), and context positions whose context is
	/// itself copied are remapped to the copy. Returns the copy of `root`
	/// plus the old -> new id map (items map to themselves), or `None`
	/// when `root` is stale or a behavior refuses to duplicate.
	pub fn copy_node_and_dependency_graph_minus_items(
		&mut self,
		root: NodeId,
	) -> Option<(NodeId, HashMap<NodeId, NodeId>)> {
		let mut created: HashMap<NodeId, NodeId> = HashMap::new();
		let copy = self.copy_dependency_graph_internal(root, &mut created)?;
		Some((copy, created))
	}

	/// Recursive worker of
	/// [`Graph::copy_node_and_dependency_graph_minus_items`]: duplicate `node`,
	/// then recurse into its upstream sources and reconnect the copies,
	/// returning the copy's id.
	///
	/// `created` is the original -> copy memo (items map to themselves) and
	/// makes the walk terminate on shared upstream nodes; a node already in it
	/// is returned without being copied again. Each copy loses its links and
	/// gets context positions remapped to copies. Returns `None` when `node` is
	/// stale or its behavior's `duplicate` returns `None`; upstream edges that
	/// [`Graph::connect`] rejects (duplicate input, cycle) are skipped.
	fn copy_dependency_graph_internal(
		&mut self,
		node: NodeId,
		created: &mut HashMap<NodeId, NodeId>,
	) -> Option<NodeId> {
		if let Some(&existing) = created.get(&node) {
			return Some(existing);
		}
		// Clone core + behavior up front (the recursive adds below would
		// invalidate any borrow of the entry).
		let (mut core, behavior, is_item) = {
			let entry = self.get(node)?;
			(
				entry.core.clone(),
				entry.behavior.duplicate(&entry.core)?,
				entry.core.flags & crate::node::flags::IS_ITEM != 0,
			)
		};
		if is_item {
			// Items are shared: upstream edges connect to the original.
			created.insert(node, node);
			return Some(node);
		}
		// The C++ copy carries no links (`Node::copy()` leaves `links_`
		// empty).
		core.links.clear();
		// Context positions: a context that is itself copied points at the
		// copy (the C++ maps context children through the created table).
		for (context, _, _) in core.context_positions.iter_mut() {
			if let Some(&mapped) = created.get(context) {
				*context = mapped;
			}
		}
		let copy = self.add_node(core, behavior);
		created.insert(node, copy);
		// Copy the upstream edges, recursing into each source.
		for (from, input, element) in self.input_connections(node) {
			let from_copy = self.copy_dependency_graph_internal(from, created)?;
			// The C++ asserts every reconnect succeeds; a rejected edge
			// (duplicate input, cycle) is skipped here.
			self.connect(from_copy, copy, &input, element).ok();
		}
		Some(copy)
	}

	/// Remove every edge whose source or destination is `id`, leaving both
	/// endpoint nodes live.
	///
	/// Called from [`Graph::take_node`] (and therefore [`Graph::remove_node`]):
	/// a detached node must not leave edges pointing at a vacant slot. `id` is
	/// not validated — a stale id simply matches no edge.
	fn drop_edges_touching(&mut self, id: NodeId) {
		let doomed: Vec<Edge> = self
			.edges
			.iter()
			.filter(|e| e.from == id || e.to == id)
			.copied()
			.collect();
		for e in doomed {
			self.edges.remove(&e);
		}
	}
}

/// A vacant-slot placeholder entry (used by the two-at-a-time link
/// edits, which cannot borrow two slots mutably at once).
fn vacant_entry(generation: u32) -> NodeEntry {
	NodeEntry {
		core: NodeCore::empty(),
		behavior: Box::new(crate::nodes::EmptyBehavior),
		generation,
		vacant: true,
	}
}

/// Deterministic string hash for edge input-id keys (stable across runs;
/// `DefaultHasher::new()` uses fixed SipHash keys).
fn hash_str(input: &str) -> u64 {
	use std::hash::{Hash, Hasher};
	let mut h = std::collections::hash_map::DefaultHasher::new();
	input.hash(&mut h);
	h.finish()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::input::Input;
	use crate::nodes::graphendpoints::{
		GRAPH_INPUT_TYPE_ID, GRAPH_OUTPUT_INPUT, GRAPH_OUTPUT_TYPE_ID,
	};
	use crate::value::{NodeValue, ValueType};

	/// Minimal non-endpoint behavior for the model tests: one connectable
	/// texture input, no output logic.
	struct Plain;

	impl NodeBehavior for Plain {
		fn name(&self) -> &str {
			"Plain"
		}

		fn type_id(&self) -> &str {
			"org.olivevideoeditor.Olive.plain-test"
		}

		fn duplicate(&self, _core: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
			Some(Box::new(Plain))
		}
	}

	fn add_plain(graph: &mut Graph) -> NodeId {
		let mut core = NodeCore::new();
		core.add_input(Input::new("x_in", ValueType::Texture, NodeValue::None));
		graph.add_node(core, Box::new(Plain))
	}

	#[test]
	fn detached_undo_slots_survive_intervening_insertions() {
		let mut g = Graph::new();
		let owner = std::sync::Arc::new(());
		let id = add_plain(&mut g);
		let entry = g.take_for_undo(id, &owner).unwrap();
		assert_eq!(g.node_count(), 0);
		assert_ne!(add_plain(&mut g).index(), id.index());
		assert_eq!(g.add_entry(entry, id), id);
		assert_eq!(g.node_count(), 2);
		g.take_for_undo(id, &owner).unwrap();
		drop(owner);
		let recycled = add_plain(&mut g);
		assert_eq!(recycled.index(), id.index());
		assert_ne!(recycled, id);
		assert_eq!(g.node_count(), 2);
	}
	#[test]
	fn ensure_endpoints_creates_a_wired_pair() {
		let mut graph = Graph::new();
		assert!(graph.endpoints().is_none());
		assert_eq!(graph.node_count(), 0);

		let (input, output) = graph.ensure_endpoints();
		assert_eq!(graph.endpoints(), Some((input, output)));
		assert!(graph.is_endpoint(input));
		assert!(graph.is_endpoint(output));
		assert_eq!(
			graph
				.get(input)
				.map(|e| e.behavior.type_id())
				.expect("input endpoint is live"),
			GRAPH_INPUT_TYPE_ID
		);
		assert_eq!(
			graph
				.get(output)
				.map(|e| e.behavior.type_id())
				.expect("output endpoint is live"),
			GRAPH_OUTPUT_TYPE_ID
		);
		// Default wiring: input -> output.tex_in.
		assert_eq!(
			graph.connected_output(output, GRAPH_OUTPUT_INPUT, -1),
			Some(input)
		);
		assert_eq!(graph.node_count(), 2);

		// Idempotent: a second call reuses the same pair and edge.
		assert_eq!(graph.ensure_endpoints(), (input, output));
		assert_eq!(graph.node_count(), 2);
		assert_eq!(graph.output_connections(input).len(), 1);
	}

	#[test]
	fn ensure_endpoints_completes_a_half_pair() {
		let mut graph = Graph::new();
		let (core, behavior) = crate::nodes::graphendpoints::create_graph_input();
		let input = graph.add_node(core, behavior);
		// One endpoint alone is not a pair.
		assert!(graph.endpoints().is_none());
		assert!(graph.is_endpoint(input));

		let (input2, output) = graph.ensure_endpoints();
		assert_eq!(input, input2);
		assert_eq!(graph.endpoints(), Some((input, output)));
		assert_eq!(
			graph.connected_output(output, GRAPH_OUTPUT_INPUT, -1),
			Some(input)
		);
	}

	#[test]
	fn ensure_endpoints_keeps_an_explicitly_wired_output() {
		let mut graph = Graph::new();
		let (input, output) = graph.ensure_endpoints();
		graph.disconnect(input, output, GRAPH_OUTPUT_INPUT, -1);

		let source = add_plain(&mut graph);
		graph
			.connect(source, output, GRAPH_OUTPUT_INPUT, -1)
			.unwrap();

		// No default edge is forced over the explicit one.
		assert_eq!(graph.ensure_endpoints(), (input, output));
		assert_eq!(
			graph.connected_output(output, GRAPH_OUTPUT_INPUT, -1),
			Some(source)
		);
	}

	#[test]
	fn remove_node_refuses_endpoints() {
		let mut graph = Graph::new();
		let (input, output) = graph.ensure_endpoints();
		let plain = add_plain(&mut graph);

		assert!(graph.remove_node(input).is_none());
		assert!(graph.remove_node(output).is_none());
		assert!(graph.is_valid(input) && graph.is_valid(output));
		assert_eq!(graph.endpoints(), Some((input, output)));
		assert_eq!(
			graph.connected_output(output, GRAPH_OUTPUT_INPUT, -1),
			Some(input)
		);

		// Non-endpoint nodes still go away, and a removed id is not an
		// endpoint (nor is a stale one).
		assert!(graph.remove_node(plain).is_some());
		assert!(!graph.is_valid(plain));
		assert!(!graph.is_endpoint(plain));
		assert!(!graph.is_endpoint(NodeId::INVALID));
		assert!(graph.remove_node(NodeId::INVALID).is_none());
	}

	#[test]
	fn duplicate_refuses_endpoints_and_dependency_copies_propagate() {
		let mut graph = Graph::new();
		let (input, output) = graph.ensure_endpoints();

		assert!(graph
			.copy_node_and_dependency_graph_minus_items(input)
			.is_none());
		assert!(graph
			.copy_node_and_dependency_graph_minus_items(output)
			.is_none());

		// A node whose dependency graph contains an endpoint cannot be
		// copied either: the recursion reaches the endpoint's
		// `duplicate` -> None.
		let plain = add_plain(&mut graph);
		graph.connect(input, plain, "x_in", -1).unwrap();
		assert!(graph
			.copy_node_and_dependency_graph_minus_items(plain)
			.is_none());
	}

	#[test]
	fn dependency_copy_of_an_endpoint_free_subgraph_still_works() {
		let mut graph = Graph::new();
		let a = add_plain(&mut graph);
		let b = add_plain(&mut graph);
		graph.connect(a, b, "x_in", -1).unwrap();

		let (copy, map) = graph
			.copy_node_and_dependency_graph_minus_items(b)
			.expect("an endpoint-free chain copies");
		assert_ne!(copy, b);
		assert_eq!(map.get(&b), Some(&copy));
		let a_copy = map.get(&a).copied().expect("a is copied");
		assert_ne!(a_copy, a);
		assert_eq!(graph.connected_output(copy, "x_in", -1), Some(a_copy));
	}

	#[test]
	fn force_connect_builds_the_cycle_connect_rejects() {
		let mut graph = Graph::new();
		let a = add_plain(&mut graph);
		let b = add_plain(&mut graph);
		graph.connect(a, b, "x_in", -1).unwrap();
		assert_eq!(
			graph.connect(b, a, "x_in", -1),
			Err(crate::error::Error::State)
		);

		graph.force_connect(b, a, "x_in", -1);
		assert!(graph.reaches(a, b));
		assert!(graph.reaches(b, a));
		assert_eq!(
			graph.input_connections(a),
			vec![(b, "x_in".to_string(), -1)]
		);
	}
}
