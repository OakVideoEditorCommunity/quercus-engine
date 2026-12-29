//! Resolve only project footage handles, never paths from the shared JSON.
use super::{Playback, Project};
use base64::{engine::general_purpose::STANDARD, Engine};
use quercus_core::{texture::Texture, Rational};
use quercus_node::{footage::FootageBehavior, graph::Graph, id::NodeId};
use serde_json::Value;
use std::{sync::Arc, sync::Mutex};

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Source {
	document: String,
	paths: std::collections::BTreeMap<String, String>,
}
fn resolve(graph: &Graph, key: &str) -> Result<Source, String> {
	let data = graph.compositions().ok_or("Missing Oak Effects project")?;
	let (slots, payload) = data
		.strip_prefix("slots:")
		.and_then(|s| s.split_once(':'))
		.unwrap_or(("", data));
	let refs: Vec<_> = slots
		.split(',')
		.map(|s| s.parse::<u64>().ok().and_then(NodeId::from_identity))
		.collect();
	let json = STANDARD.decode(payload).map_err(|e| e.to_string())?;
	let doc: Value = serde_json::from_slice(&json).map_err(|e| e.to_string())?;
	let scene = doc["Scenes"]
		.as_array()
		.and_then(|a| a.iter().find(|s| s["Id"].as_str() == Some(key)))
		.ok_or("Missing linked composition")?;
	let document = scene["Document"].to_string();
	let mut paths = std::collections::BTreeMap::new();
	for (name, value) in doc["Media"]
		.as_object()
		.ok_or("Invalid composition bindings")?
	{
		let Some(id) = value
			.as_u64()
			.and_then(|n| usize::try_from(n).ok())
			.and_then(|i| refs.get(i))
			.copied()
			.flatten()
		else {
			continue;
		};
		if let Some(f) = graph
			.get(id)
			.and_then(|e| e.behavior.as_any())
			.and_then(|b| b.downcast_ref::<FootageBehavior>())
		{
			paths.insert(name.clone(), f.filename.clone());
		}
	}
	Ok(Source { document, paths })
}
fn bind(graph: &Graph, key: &str) -> Result<Playback, String> {
	let Source { document, paths } = resolve(graph, key)?;
	Playback::new(
		Arc::new(Project::load(document.as_bytes())?),
		&serde_json::to_vec(&paths).map_err(|e| e.to_string())?,
		0,
	)
}

// Lease players across render threads. Keep no media handles or GPU
// references alive past release_cached_decoders. Never render under the lock.
type Entry = (u64, String, Playback);
static PLAYERS: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
fn pool() -> std::sync::MutexGuard<'static, Vec<Entry>> {
	PLAYERS.lock().unwrap_or_else(|e| e.into_inner())
}
pub(crate) fn clear() {
	let audio = std::mem::take(&mut *AUDIO.lock().unwrap_or_else(|e| e.into_inner()));
	drop(audio);
	SOURCES.lock().unwrap_or_else(|e| e.into_inner()).clear();
	let retired = std::mem::take(&mut *pool());
	drop(retired);
}
pub(crate) fn sample(graph: &Graph, key: &str, time: Rational) -> Result<Texture, String> {
	let epoch = graph.render_epoch();
	let hit = {
		let mut cache = pool();
		cache
			.iter()
			.position(|p| p.0 == epoch && p.1 == key)
			.map(|i| cache.remove(i))
	};
	let mut entry = match hit {
		Some(entry) => entry,
		None => (epoch, key.to_owned(), bind(graph, key)?),
	};
	let frame = entry.2.timeline_frame(time)?;
	let mut cache = pool();
	let retired = (cache.len() >= 4).then(|| cache.remove(0));
	cache.push(entry);
	drop(cache);
	drop(retired);
	Ok(frame)
}

// Freeze the document and the host-resolved paths for worker tickets. Do
// not create a GPU device on the sound thread or serialize decoder state.
type Binding = (u64, String, Option<Arc<Source>>);
static SOURCES: Mutex<Vec<Binding>> = Mutex::new(Vec::new());
pub(crate) fn sound(graph: &Graph, node: NodeId) -> Option<Arc<Source>> {
	let entry = graph.get(node)?;
	let quercus_node::value::NodeValue::Text(ref key) = entry.core.standard_value("scene_id", -1)
	else {
		return None;
	};
	let epoch = graph.render_epoch();
	if let Some(hit) = SOURCES
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.iter()
		.find(|p| p.0 == epoch && p.1 == *key)
	{
		return hit.2.clone();
	}
	let source = resolve(graph, key).ok()?;
	let result = Project::load(source.document.as_bytes())
		.ok()?
		.root
		.audible()
		.then(|| Arc::new(source));
	let mut cache = SOURCES.lock().unwrap_or_else(|e| e.into_inner());
	if cache.len() >= 16 {
		cache.remove(0);
	}
	cache.push((epoch, key.clone(), result.clone()));
	result
}
type SoundPlayer = (Arc<Source>, Project, super::playback::Media);
static AUDIO: Mutex<Vec<SoundPlayer>> = Mutex::new(Vec::new());
pub(crate) fn mix(
	source: &Arc<Source>,
	start: i64,
	channels: usize,
	out: &mut [f32],
) -> Result<(), String> {
	let hit = {
		let mut cache = AUDIO.lock().unwrap_or_else(|e| e.into_inner());
		cache
			.iter()
			.position(|p| Arc::ptr_eq(&p.0, source) || p.0 == *source)
			.map(|i| cache.remove(i))
	};
	let mut player = match hit {
		Some(p) => p,
		None => (
			source.clone(),
			Project::load(source.document.as_bytes())?,
			super::playback::Media::from_paths(source.paths.clone().into_iter().collect()),
		),
	};
	let mut stereo = vec![0.; out.len() / channels * 2];
	player.1.root.mix(&mut player.2, start, &mut stereo)?;
	for (dst, pair) in out.chunks_exact_mut(channels).zip(stereo.chunks_exact(2)) {
		if channels == 1 {
			dst[0] = (pair[0] + pair[1]) * 0.5
		} else {
			dst[..2].copy_from_slice(pair)
		}
	}
	let mut cache = AUDIO.lock().unwrap_or_else(|e| e.into_inner());
	let retired = (cache.len() >= 8).then(|| cache.remove(0));
	cache.push(player);
	drop(cache);
	drop(retired);
	Ok(())
}
