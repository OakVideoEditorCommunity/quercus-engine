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

//! Project: owns the graph, the folder tree, settings, and the undo
//! stack binding. Mirrors C++ `olive::Project`.

use std::sync::{Arc, Mutex};

use crate::graph::Graph;
use crate::id::NodeId;

/// A reference to a node inside a project's graph — the value boxed by
/// every public node/folder/sequence handle (`id.rs`: "a handle boxes
/// `(Arc<Mutex<Project>>, NodeId)`"). Node lifetime follows the project;
/// a stale `NodeId` (slot reused, node removed) fails validation instead
/// of aliasing.
#[derive(Clone)]
pub struct NodeRef {
	/// The owning project (or a scratch project for orphaned nodes).
	pub project: Arc<Mutex<Project>>,
	/// The node's id in that project's graph.
	pub id: NodeId,
	/// Shared owned-flag for the ffi alive counter: true while the node
	/// object is separately accounted (factory-created / detached nodes);
	/// flipped to false when the node is adopted by a project graph
	/// (shared across every handle copy — mirrors the C++
	/// `QuercusNodeBox::owns` flip in `mark_container_owned`).
	pub owned: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl NodeRef {
	/// New reference. `owned` selects whether releasing the last handle
	/// reference accounts the node in the crate's debug alive count.
	pub fn new(project: Arc<Mutex<Project>>, id: NodeId, owned: bool) -> NodeRef {
		NodeRef {
			project,
			id,
			owned: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(owned)),
		}
	}
}

/// The project. Shared ownership via `Arc<Mutex<Project>>` is what the
/// public C ABI handles box.
pub struct Project {
	/// The node graph (all nodes incl. sequences).
	pub graph: Graph,
	/// Root folder of the bin tree ([`NodeId::INVALID`] until
	/// [`Project::initialize`]).
	pub root: NodeId,
	/// Arbitrary project settings (C++ `setting_` map).
	pub settings: std::collections::HashMap<String, String>,
	/// Project file path (empty = unsaved).
	pub filename: String,
	/// Dirty flag.
	pub modified: bool,
	/// Session UUID (cache filename base).
	pub uuid: String,
	/// Cache location setting (0 = default, 1 = alongside project,
	/// 2 = custom path; C++ `CacheSetting`).
	pub cache_location_setting: i32,
	/// Custom cache path (C++ `custom_cache_path_`).
	pub custom_cache_path: String,
}

/// Setting key for the root folder identity (C++
/// `Project::k_root_key`).
pub const SETTING_ROOT: &str = "root";
/// Setting key for the cache location (C++ `k_cache_location_setting_key`).
pub const SETTING_CACHE_LOCATION: &str = "cachesetting";
/// Setting key for the custom cache path (C++ `k_cache_path_key`).
pub const SETTING_CACHE_PATH: &str = "customcachepath";
/// Setting key: the pipeline working colorspace ("acescg" | "srgb_legacy").
/// Absent = the default (ACEScg).
pub const SETTING_WORKING_COLOR_SPACE: &str = "workingcolorspace";
/// Setting key: the output/delivery gamut ("srgb" | "displayp3" | "bt2020").
/// Absent = sRGB.
pub const SETTING_OUTPUT_GAMUT: &str = "outputgamut";
/// Setting key: the output/delivery transfer ("srgb" | "gamma22" | "pq" |
/// "hlg"). Absent = sRGB.
pub const SETTING_OUTPUT_TRANSFER: &str = "outputtransfer";

impl Project {
	/// New empty project (no root folder until [`Project::initialize`]).
	pub fn new() -> Arc<Mutex<Project>> {
		let project = Arc::new(Mutex::new(Project {
			graph: Graph::new(),
			root: NodeId::INVALID,
			settings: std::collections::HashMap::new(),
			filename: String::new(),
			modified: false,
			uuid: generate_uuid(),
			cache_location_setting: 0,
			custom_cache_path: String::new(),
		}));
		project
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.graph
			.set_owner(Arc::downgrade(&project));
		project
	}

	/// Create the root folder and default state (C++ `initialize()`).
	pub fn initialize(&mut self) -> crate::error::Result<()> {
		use crate::error::Error;
		if self.root.valid() {
			return Err(Error::State);
		}
		let (core, behavior) = crate::folder::create("Root");
		let id = self.graph.add_node(core, behavior);
		self.root = id;
		self.settings
			.insert(SETTING_ROOT.to_string(), id.identity().to_string());
		// Every project graph carries the virtual endpoint pair (see
		// docs/zh/plans/render-pipeline-threads.md §3.8); created last so
		// the root folder keeps the first arena slot.
		self.graph.ensure_endpoints();
		Ok(())
	}

	/// Remove all nodes and reset to a blank project (C++ `clear()`). Removed
	/// entries are appended to `removed` and must be dropped after releasing
	/// any outer Project lock.
	pub fn clear(
		&mut self,
		removed: &mut Vec<crate::graph::NodeEntry>,
	) -> crate::error::Result<()> {
		// Detach every node from its folder membership, then drop the
		// arena (the `// CPP-PARITY: project.cpp:90` clear() loop).
		let ids = self.graph.node_ids();
		for id in ids {
			if let Some(entry) = self.graph.get_mut(id) {
				entry.core.bin_folder = None;
				entry.core.links.clear();
			}
		}
		removed.extend(self.graph.reset());
		self.root = NodeId::INVALID;
		Ok(())
	}

	/// The pipeline working colorspace (project property; ACEScg when the
	/// setting is absent).
	pub fn working_color_space(&self) -> quercus_core::colormath::WorkingColorSpace {
		quercus_core::colormath::WorkingColorSpace::from_setting(
			self.settings
				.get(SETTING_WORKING_COLOR_SPACE)
				.map(String::as_str)
				.unwrap_or(""),
		)
	}

	/// The output/delivery colorspace (project property; sRGB when the
	/// settings are absent).
	pub fn output_color_spec(&self) -> quercus_core::colormath::OutputColorSpec {
		quercus_core::colormath::OutputColorSpec::from_settings(
			self.settings
				.get(SETTING_OUTPUT_GAMUT)
				.map(String::as_str)
				.unwrap_or(""),
			self.settings
				.get(SETTING_OUTPUT_TRANSFER)
				.map(String::as_str)
				.unwrap_or(""),
		)
	}

	/// Set the pipeline working colorspace property.
	///
	/// Stores `space` under the project setting that
	/// [`Project::working_color_space`] reads, persisting the string form via
	/// `as_setting`; empty or absent settings still fall back to ACEScg on read.
	pub fn set_working_color_space(&mut self, space: quercus_core::colormath::WorkingColorSpace) {
		self.settings.insert(
			SETTING_WORKING_COLOR_SPACE.to_string(),
			space.as_setting().to_string(),
		);
	}

	/// Set the output/delivery colorspace properties.
	///
	/// Writes the gamut and transfer components of `spec` into the two project
	/// settings read by [`Project::output_color_spec`], replacing any previous
	/// values; absent settings fall back to sRGB on read.
	pub fn set_output_color_spec(&mut self, spec: quercus_core::colormath::OutputColorSpec) {
		self.settings.insert(
			SETTING_OUTPUT_GAMUT.to_string(),
			spec.gamut.as_setting().to_string(),
		);
		self.settings.insert(
			SETTING_OUTPUT_TRANSFER.to_string(),
			spec.transfer.as_setting().to_string(),
		);
	}

	/// Freeze a render graph for callers holding existing viewer IDs.
	/// Unlike a compact copy this preserves holes, generations and embedded
	/// references to tracks, clips and other sequences.
	pub fn render_snapshot(&self) -> crate::error::Result<Arc<Mutex<Project>>> {
		let copy = Project::new();
		{
			let mut guard = copy.lock().map_err(|_| crate::error::Error::State)?;
			guard.graph.snapshot_from(&self.graph)?;
			guard.root = self.root;
			self.copy_settings(&mut guard);
		}
		Ok(copy)
	}

	/// Deep-copy the whole project for background render isolation
	/// (replaces quercusrender's C++ ProjectCopier: the copy happens here,
	/// inside the module that owns the data — see M-series note on
	/// render→node decoupling).
	pub fn deep_copy(&self) -> crate::error::Result<Arc<Mutex<Project>>> {
		use crate::error::Error;
		let copy = Project::new();
		let mut guard = copy.lock().map_err(|_| Error::State)?;

		// Map original id -> copied id, preserving identities where the
		// copy's arena slots are free (the copy starts empty, so every
		// node keeps its identity).
		let mut id_map: std::collections::HashMap<NodeId, NodeId> =
			std::collections::HashMap::new();
		for id in self.graph.node_ids() {
			let entry = self.graph.get(id).ok_or(Error::NotFound)?;
			let (core, behavior) = clone_entry(entry);
			let new_id = guard.graph.add_node(core, behavior);
			id_map.insert(id, new_id);
		}

		// Copy edges (source ids remapped).
		let edges: Vec<_> = self
			.graph
			.output_connections_all()
			.into_iter()
			.map(|(from, to, input, element)| {
				(
					*id_map.get(&from).unwrap_or(&from),
					*id_map.get(&to).unwrap_or(&to),
					input,
					element,
				)
			})
			.collect();
		for (from, to, input, element) in edges {
			guard.graph.connect(from, to, &input, element).ok();
		}

		// Remap audio-effect sidechain track ids through `id_map` so deep copies
		// with arena holes never retain stale or dangling track references.
		let remap_effects = |effects: &mut [crate::block::ClipAudioEffect]| {
			for effect in effects {
				effect.sidechain_track = effect
					.sidechain_track
					.map(|r| id_map.get(&r).copied().unwrap_or(NodeId::INVALID));
			}
		};
		for new_id in guard.graph.node_ids() {
			let Some(entry) = guard.graph.get_mut(new_id) else {
				continue;
			};
			let behavior = &mut *entry.behavior;
			if let Some(s) = behavior
				.as_any_mut()
				.and_then(|a| a.downcast_mut::<crate::sequence::SequenceBehavior>())
			{
				for submix in &mut s.audio_submixes {
					remap_effects(&mut submix.audio_effects);
				}
			} else if let Some(t) = behavior
				.as_any_mut()
				.and_then(|a| a.downcast_mut::<crate::track::TrackBehavior>())
			{
				remap_effects(&mut t.audio_effects);
			} else if let Some(c) = behavior
				.as_any_mut()
				.and_then(|a| a.downcast_mut::<crate::block::ClipBlockBehavior>())
			{
				remap_effects(&mut c.core.audio_effects);
			} else if let Some(g) = behavior
				.as_any_mut()
				.and_then(|a| a.downcast_mut::<crate::block::GapBlockBehavior>())
			{
				remap_effects(&mut g.core.audio_effects);
			} else if let Some(t) = behavior
				.as_any_mut()
				.and_then(|a| a.downcast_mut::<crate::block::TransitionBlockBehavior>())
			{
				remap_effects(&mut t.core.audio_effects);
			} else if let Some(a) = behavior
				.as_any_mut()
				.and_then(|a| a.downcast_mut::<crate::block::AdjustmentBlockBehavior>())
			{
				remap_effects(&mut a.core.audio_effects);
			}
		}

		// Project state.
		guard.root = id_map.get(&self.root).copied().unwrap_or(NodeId::INVALID);
		self.copy_settings(&mut guard);
		// Undo and deletion can leave holes in the original arena. Library
		// duplication compacts them, just like loading a serialized project.
		if let Some(snapshot) = guard.settings.get_mut("oakeffects_v1") {
			let slots = id_map.iter().map(|(a, b)| (a.identity(), *b)).collect();
			crate::serializer::remap_composition_slots(snapshot, &slots);
			let snapshot = snapshot.clone();
			guard.graph.set_compositions(Some(&snapshot));
		}
		drop(guard);
		Ok(copy)
	}

	fn copy_settings(&self, guard: &mut Project) {
		guard.settings = self.settings.clone();
		guard.filename = self.filename.clone();
		guard.modified = self.modified;
		guard.uuid = self.uuid.clone();
		guard.cache_location_setting = self.cache_location_setting;
		guard.custom_cache_path = self.custom_cache_path.clone();
	}

	/// Incremental sync of a deep copy after edits (C++
	/// ProjectCopier::queue_update semantics): applies the recorded change set
	/// to `copy`. Removed behaviors are appended to `removed`, including on an
	/// error return, so callers can drop them after releasing the Project lock.
	pub fn sync_copy(
		&self,
		copy: &mut Project,
		changes: &[ChangeRecord],
		removed: &mut Vec<Box<dyn crate::node::NodeBehavior>>,
	) -> crate::error::Result<()> {
		use crate::error::Error;
		// Rebuild the id mapping from the copy (identities are stable
		// across the deep-copy, so original id -> copy id is identity).
		let _ = Error::NotFound;
		for change in changes {
			match change {
				ChangeRecord::NodeAdded(id) => {
					let entry = self.graph.get(*id).ok_or(Error::NotFound)?;
					let (core, behavior) = clone_entry(entry);
					copy.graph.add_entry(
						crate::graph::NodeEntry {
							core,
							behavior,
							generation: id.generation(),
							vacant: false,
						},
						*id,
					);
				}
				ChangeRecord::NodeRemoved(_id) => {
					// Ids are stable, so the copy-side id equals the
					// original; drop it from the copy.
					if let Some(behavior) = copy.graph.remove_node(*_id) {
						removed.push(behavior);
					}
				}
				ChangeRecord::EdgeChanged {
					from,
					to,
					input,
					element,
					connected,
				} => {
					if *connected {
						copy.graph.connect(*from, *to, input, *element)?;
					} else {
						copy.graph.disconnect(*from, *to, input, *element);
					}
				}
				ChangeRecord::ValueChanged {
					node,
					input,
					element,
				} => {
					if let (Some(src), Some(dst)) =
						(self.graph.get(*node), copy.graph.get_mut(*node))
					{
						let v = src.core.standard_value(input, *element);
						dst.core.set_standard_value(input, *element, v);
					}
				}
			}
		}
		Ok(())
	}

	/// Display name (C++ `Project::name()`): filename base or
	/// "(untitled)".
	pub fn name(&self) -> String {
		if self.filename.is_empty() {
			return "(untitled)".to_string();
		}
		let base = std::path::Path::new(&self.filename)
			.file_name()
			.map(|f| f.to_string_lossy().into_owned())
			.unwrap_or_default();
		match base.find('.') {
			Some(dot) => base[..dot].to_string(),
			None => base,
		}
	}

	/// The name to show in the window title.
	///
	/// Returns the full stored filename, or `"(untitled)"` when the project has no
	/// filename yet. Counterpart of [`Project::name`], which strips the directory
	/// and extension.
	pub fn pretty_filename(&self) -> &str {
		if self.filename.is_empty() {
			"(untitled)"
		} else {
			&self.filename
		}
	}

	/// 1 when the project is new (untitled and unmodified; C++
	/// `is_new()`).
	pub fn is_new(&self) -> bool {
		!self.modified && self.filename.is_empty()
	}

	/// Effective cache directory (C++ `Project::cache_path()`); the
	/// default-location branch consults the quercusrender disk-cache path
	/// through the bridge when the setting is not custom/alongside.
	pub fn cache_path(&self) -> String {
		match self.cache_location_setting {
			2 => {
				if !self.custom_cache_path.is_empty() {
					return self.custom_cache_path.clone();
				}
			}
			1 if !self.filename.is_empty() => {
				let dir = std::path::Path::new(&self.filename)
					.parent()
					.map(|p| p.to_string_lossy().into_owned())
					.unwrap_or_default();
				if !dir.is_empty() {
					return format!("{}/cache", dir);
				}
			}
			_ => {}
		}
		// Default location: the shared disk-cache directory (single-lib:
		// lives in quercus_core, used by quercusnode and quercusrender alike).
		quercus_core::filefunctions::default_disk_cache_path()
	}

	/// Copy all settings from `src` into `self` (C++
	/// `Project::copy_settings`).
	pub fn copy_settings_from(&mut self, src: &Project) {
		self.settings = src.settings.clone();
		self.graph.set_compositions(self.settings.get("oakeffects_v1").map(String::as_str));
		self.cache_location_setting = src.cache_location_setting;
		self.custom_cache_path = src.custom_cache_path.clone();
	}
}

/// Clone a node entry into independently-owned parts (deep copy of the
/// core data; the behavior is re-created via [`NodeBehavior::duplicate`]).
fn clone_entry(
	entry: &crate::graph::NodeEntry,
) -> (crate::node::NodeCore, Box<dyn crate::node::NodeBehavior>) {
	let core = entry.core.clone();
	let behavior = entry
		.behavior
		.duplicate(&core)
		// Nodes that refuse `duplicate` (the graph endpoint pair, plugin
		// instances) still need a real behavior: an `EmptyBehavior`
		// placeholder has an empty type id and cannot be serialized, so a
		// deep copy would fail to reload. Re-create the behavior by type id
		// and keep the copied core (labels/inputs/values).
		.or_else(|| {
			crate::factory::Factory::global()
				.create_any(entry.behavior.type_id())
				.map(|(_default_core, behavior)| behavior)
		})
		.unwrap_or_else(|| Box::new(crate::nodes::EmptyBehavior));
	(core, behavior)
}

/// UUID v4 in C++ `QUuid::createUuid().toString()` text format
/// (`// CPP-PARITY: project.cpp:483` `regenerate_uuid`).
fn generate_uuid() -> String {
	use std::time::{SystemTime, UNIX_EPOCH};
	// Randomness source: splitmix64 seeded from the clock (test-friendly;
	// real sessions use a stronger seed — this is not a security boundary).
	let nanos = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_nanos() as u64)
		.unwrap_or(0);
	let mut seed = nanos ^ 0x9E3779B97F4A7C15;
	let mut next = move || {
		seed = seed.wrapping_add(0x9E3779B97F4A7C15);
		let mut z = seed;
		z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
		z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
		z ^ (z >> 31)
	};
	let mut b = [0u8; 16];
	for chunk in b.chunks_mut(8) {
		let r = next().to_le_bytes();
		chunk.copy_from_slice(&r);
	}
	b[6] = (b[6] & 0x0F) | 0x40; // version 4
	b[8] = (b[8] & 0x3F) | 0x80; // variant 1
	format!(
		"{{{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}}}",
		b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
		b[14], b[15]
	)
}

/// A recorded structural change for incremental copy sync (replaces
/// the C++ signal-driven copier updates).
#[derive(Clone, Debug)]
pub enum ChangeRecord {
	/// A node was added.
	NodeAdded(NodeId),
	/// A node was removed (id of the copy-side node).
	NodeRemoved(NodeId),
	/// An edge change.
	EdgeChanged {
		/// Source.
		from: NodeId,
		/// Destination.
		to: NodeId,
		/// Input id.
		input: String,
		/// Element.
		element: i32,
		/// Connected or disconnected.
		connected: bool,
	},
	/// A parameter value changed.
	ValueChanged {
		/// Node.
		node: NodeId,
		/// Input id.
		input: String,
		/// Element.
		element: i32,
	},
}

#[test]
fn composition_slots_survive_library_duplication_after_deletion() {
	let source = Project::new();
	let mut project = source.lock().unwrap();
	let factory = crate::factory::Factory::global();
	let mut add = || {
		let (core, behavior) = factory.create_any("org.oakvideoeditor.composition").unwrap();
		project.graph.add_node(core, behavior)
	};
	let first = add();
	let last = add();
	project.graph.remove_node(first);
	let snapshot = format!("slots:{}:payload", last.identity());
	project.settings.insert("oakeffects_v1".into(), snapshot.clone());
	project.graph.set_compositions(Some(&snapshot));
	let copy = project.deep_copy().unwrap();
	let copy = copy.lock().unwrap();
	let id = copy.graph.node_ids()[0];
	assert_ne!(id, last);
	let expected = format!("slots:{}:payload", id.identity());
	assert_eq!(copy.settings["oakeffects_v1"], expected);
	assert_eq!(copy.graph.compositions(), Some(expected.as_str()));
}
