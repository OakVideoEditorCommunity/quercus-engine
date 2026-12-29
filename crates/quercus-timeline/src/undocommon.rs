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

//! Shared node-removal helpers and the command wrapper
//! (`src/timeline/src/timelineundocommon.h`). Since the single-lib
//! unification, commands are `quercus_undo::undocommand::UndoCommand` values
//! (the quercusundo C ABI and the quercusnode C ABI are both gone); node-graph
//! access goes directly through the quercusnode Rust domain
//! ([`crate::util::NodeRef`] + the project's graph arena).
//!
//! `CHandleCommandWrapper` in C++ subclasses `olive::UndoCommand` to wrap a
//! raw `QuercusUndoCommand`; the Rust equivalent is the crate's own commands
//! boxed as trait objects through [`box_command`] (they implement
//! [`Command`] = `quercus_undo::undocommand::Command`), so the wrapper is gone.

use quercus_node::graph::NodeEntry;
use quercus_node::id::NodeId;
use quercus_undo::undocommand::UndoCommand;

use crate::util::NodeRef;

/// `quercusnode_command_create_remove_node` — a command that detaches a node
/// from the project graph on `redo` (the detached entry is owned by this
/// command) and re-inserts it, identity-preserving, on `undo`. The C++
/// equivalent runs `node->setParent(&memory_manager_)` / the reverse.
struct RemoveNodeCommand {
	/// The node to remove.
	node: NodeRef,
	/// Arena entry detached on `redo`, owned here until `undo`.
	entry: Option<NodeEntry>,
	reservation: std::sync::Arc<()>,
	inputs: Vec<(NodeId, String, i32)>,
	outputs: Vec<(NodeId, String, i32)>,
}

impl RemoveNodeCommand {
	/// Construct an unapplied remove command for `node`.
	///
	/// `node` is a graph reference rather than an owned entry: `redo` detaches the
	/// arena entry into the command and `undo` re-inserts it at the original slot,
	/// preserving node identity. Nothing is detached until `redo`/`redo_now` runs.
	fn new(node: NodeRef) -> Self {
		Self {
			node,
			entry: None,
			reservation: std::sync::Arc::new(()),
			inputs: Vec::new(),
			outputs: Vec::new(),
		}
	}
}

impl Command for RemoveNodeCommand {
	/// `redo`: detach the node from the graph.
	fn redo(&mut self) {
		if self.entry.is_none() {
			let mut project = self.node.project.lock().unwrap_or_else(|e| e.into_inner());
			let graph = &mut project.graph;
			let id = self.node.id;
			// Edges live outside NodeEntry. Capture them before detaching,
			// including the source feeding the clip's buffer.
			self.inputs = graph.input_connections(id);
			self.outputs = graph.output_connections(id);
			self.entry = graph.take_for_undo(id, &self.reservation);
		}
	}

	/// `undo`: re-insert the node into the graph at its original slot.
	fn undo(&mut self) {
		if let Some(mut entry) = self.entry.take() {
			let mut project = self.node.project.lock().unwrap_or_else(|e| e.into_inner());
			let graph = &mut project.graph;
			let id = self.node.id;
			let partners = std::mem::take(&mut entry.core.links);
			graph.add_entry(entry, id);
			for partner in partners {
				graph.link(id, partner);
			}
			for (from, input, element) in &self.inputs {
				let _ = graph.connect(*from, id, input, *element);
			}
			for (to, input, element) in &self.outputs {
				let _ = graph.connect(id, *to, input, *element);
			}
		}
	}
}

/// `node_can_be_removed(Node)`: true when the node has no output
/// connections (timelineundocommon.h).
pub fn node_can_be_removed(node: &NodeRef) -> bool {
	let p = node
		.project
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner());
	p.graph.output_connections(node.id).is_empty()
}

/// `node_can_be_removed(Block)`: the block is checked through its
/// generic-node view.
pub fn block_can_be_removed(block: &NodeRef) -> bool {
	node_can_be_removed(block)
}

/// `create_remove_command(Node)` — `quercusnode_command_create_remove_node`.
pub fn create_remove_command(node: &NodeRef) -> UndoCommand {
	box_command(RemoveNodeCommand::new(node.clone()))
}

/// Build the undoable remove command for a block, without executing it.
///
/// A block is removed through its generic-node view, so this is
/// [`create_remove_command`] with the block-typed argument: `redo` detaches
/// the arena entry, `undo` re-inserts it. Check
/// [`block_can_be_removed`] first when the block still has outputs.
pub fn create_block_remove_command(block: &NodeRef) -> UndoCommand {
	create_remove_command(block)
}

/// `create_and_run_remove_command(Node)` — create then `redo_now`.
pub fn create_and_run_remove_command(node: &NodeRef) -> UndoCommand {
	let mut command = create_remove_command(node);
	command.redo_now();
	command
}

/// Build the block remove command and run its redo immediately.
///
/// The block is already detached when the command is returned, so the call
/// site can treat the edit as applied and only needs to record the command for
/// a later `undo`. Same as [`create_and_run_remove_command`], for blocks.
pub fn create_and_run_block_remove_command(block: &NodeRef) -> UndoCommand {
	create_and_run_remove_command(block)
}

/// Trait implemented by every timeline undo command (re-export of the
/// quercusundo command trait). The crate's commands are boxed into an
/// [`UndoCommand`] via [`box_command`]; the command's
/// `redo_now`/`undo_now` dispatch to these callbacks.
pub use quercus_undo::undocommand::Command;

/// Box a command into an quercusundo command value. The command owns the
/// boxed `T`; `redo_now`/`undo_now` dispatch to `T::redo`/`T::undo`, and
/// dropping the command drops `T`.
pub(crate) fn box_command<T: Command + 'static>(cmd: T) -> UndoCommand {
	UndoCommand::new(cmd)
}

/// `MultiUndoCommand` — a command that runs several child commands in order
/// on `redo` and in reverse on `undo` (timelineundocommon.h
/// `MultiUndoCommand`). Children are boxed `Command`s; the whole group wraps
/// into a single quercusundo command via [`box_command`].
pub struct MultiUndoCommand {
	/// Child commands, run in order on `redo`.
	commands: Vec<Box<dyn Command>>,
}

impl MultiUndoCommand {
	/// A new, empty multi command.
	pub fn new() -> Self {
		Self {
			commands: Vec::new(),
		}
	}

	/// Append a child command to the group; ownership transfers to the group.
	///
	/// Children run in insertion order on `redo` and in reverse order on `undo`
	/// (see the [`Command`] implementation of [`MultiUndoCommand`]), so a later
	/// child may rely on an earlier one having run. Check
	/// [`MultiUndoCommand::empty`] first when the group may have no children.
	pub fn add_child(&mut self, command: Box<dyn Command>) {
		self.commands.push(command);
	}

	/// Whether the group has any children yet.
	pub fn empty(&self) -> bool {
		self.commands.is_empty()
	}

	/// Wrap as an quercusundo command value.
	pub fn to_command(self) -> UndoCommand {
		box_command(self)
	}
}

impl Command for MultiUndoCommand {
	/// `redo`: run children in order.
	fn redo(&mut self) {
		for c in self.commands.iter_mut() {
			c.redo();
		}
	}

	/// `undo`: run children in reverse.
	fn undo(&mut self) {
		for c in self.commands.iter_mut().rev() {
			c.undo();
		}
	}
}
