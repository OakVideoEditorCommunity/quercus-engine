//! Versioned scene documents and compilation to immutable layer stacks.
use super::*;
mod art;
mod filter;
pub(super) mod gpu;
mod operators;
mod path;
mod sound;
pub(super) mod stack;
mod vector;
use quercus_node::keyframe::{Interpolation, Keyframe};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
pub(super) mod raster;

type Time = [i32; 2];
type Matrix = [[f64; 3]; 2];
fn seconds([n, d]: Time) -> Result<Rational, &'static str> {
	if d <= 0 {
		return Err("invalid denominator");
	}
	Ok(Rational::new(n.into(), d.into()))
}
fn zero() -> Time {
	[0, 1]
}
fn visible() -> bool {
	true
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
	version: u32,
	root: Scene,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scene {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	graph_output_position: Option<[f64; 2]>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	work_area: Option<[Time; 2]>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	markers: Vec<Time>,
	size: [u32; 2],
	duration: Time,
	layers: Vec<Item>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	graph_position: Option<[f64; 2]>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	comp_ref: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	graph_output: Option<u64>,
	#[serde(default)]
	node_only: bool,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	markers: Vec<Time>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	shutter: Option<Shutter>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	audio: Option<sound::Mix>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	expressions: BTreeMap<String, expression::Expr>,
	#[serde(default, skip_serializing_if = "String::is_empty")]
	name: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	masks: Vec<path::Mask>,
	id: u64,
	source: Source,
	#[serde(default = "visible")]
	enabled: bool,
	#[serde(default = "zero")]
	start: Time,
	#[serde(default)]
	end: Option<Time>,
	#[serde(default = "zero")]
	source_in: Time,
	#[serde(default)]
	parent: Option<u64>,
	#[serde(default)]
	blend: Blend,
	#[serde(default)]
	matte: Option<Matte>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	effects: Vec<stack::Effect>,
	#[serde(default)]
	curves: BTreeMap<String, Vec<Point>>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	base_values: BTreeMap<String, f64>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Source {
	Branch { layer: u64 },
	Vector(vector::Vector),
	Audio { name: String },
	Text(art::Text),
	Ellipse { size: [u32; 2], rgba: [u8; 4] },
	Null,
	Adjustment,
	Solid { size: [u32; 2], rgba: [u8; 4] },
	Media { size: [u32; 2], name: String },
	Comp(Scene),
}
#[derive(Serialize, Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "snake_case")]
// Discriminants are the shader wire IDs in composite.wgsl. Append only.
#[repr(u32)]
enum Blend {
	#[default]
	Normal,
	Multiply,
	Screen,
	Add,
	Darken,
	ColorBurn,
	LinearBurn,
	DarkerColor,
	Lighten,
	ColorDodge,
	LinearDodge,
	LighterColor,
	Overlay,
	SoftLight,
	HardLight,
	LinearLight,
	VividLight,
	PinLight,
	HardMix,
	Difference,
	Exclusion,
	Subtract,
	Divide,
	Hue,
	Saturation,
	Color,
	Luminosity,
	Dissolve,
	DancingDissolve,
	ClassicColorBurn,
	ClassicColorDodge,
	ClassicDifference,
	StencilAlpha,
	StencilLuma,
	SilhouetteAlpha,
	SilhouetteLuma,
	AlphaAdd,
	LuminescentPremul,
}
#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Matte {
	Alpha,
	InvertedAlpha,
	Luma,
	InvertedLuma,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Point {
	time: Time,
	value: f64,
	#[serde(default)]
	mode: Mode,
	#[serde(default)]
	incoming: (f64, f64),
	#[serde(default)]
	outgoing: (f64, f64),
}
#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum Mode {
	Hold,
	#[default]
	Linear,
	Bezier,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Shutter {
	seconds: f64,
	samples: u32,
}

pub(super) struct Content {
	child_key: Option<std::sync::Arc<[u8; 32]>>,
	graph_output: Option<u64>,
	node_only: bool,
	shutter: Option<Shutter>,
	audio: Option<sound::Mix>,
	masks: Vec<path::Mask>,
	effects: Vec<stack::Effect>,
	kind: Kind,
	parent: Option<u64>,
	blend: Blend,
	matte: Option<Matte>,
}
enum Kind {
	Branch(u64),
	Vector(vector::Vector),
	Audio(String),
	Art(art::Artwork),
	Null,
	Adjustment,
	Solid([u32; 2], [u8; 4]),
	Media([u32; 2], String),
	Comp(Composition<Content>),
}

pub(super) fn bytes([w, h]: [u32; 2]) -> Result<usize, &'static str> {
	let pixels = u64::from(w) * u64::from(h);
	if pixels == 0 || pixels > 4096 * 4096 {
		return Err("invalid frame size");
	}
	Ok(pixels as usize * 4)
}

// Collected stills can exceed the composition raster limit. Keep artwork and output budgets unchanged.
fn media_bytes([w, h]: [u32; 2]) -> Result<usize, &'static str> {
	if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 8192 * 4320 {
		return Err("invalid media size");
	}
	Ok(w as usize * h as usize * 4)
}

fn compile_keys(track: &mut KeyframeTrack, keys: Vec<Point>) -> Result<(), &'static str> {
	for k in keys {
		let time = seconds(k.time)?;
		if track.keys().last().is_some_and(|prev| prev.time >= time) {
			return Err("unordered keys");
		}
		track.set_key(Keyframe {
			time,
			value: NodeValue::Float(k.value),
			interpolation: match k.mode {
				Mode::Linear => Interpolation::Linear,
				Mode::Bezier => Interpolation::Bezier,
				Mode::Hold => Interpolation::Hold,
			},
			bezier_in: k.incoming,
			bezier_out: k.outgoing,
		});
	}
	Ok(())
}
impl Scene {
	fn compile(
		self,
		depth: u8,
		art_left: &mut usize,
		children: &mut BTreeMap<[u8; 32], std::sync::Arc<[u8; 32]>>,
	) -> Result<Composition<Content>, &'static str> {
		if depth > 12 || self.layers.len() > 4096 {
			return Err("scene limit exceeded");
		}
		bytes(self.size)?;
		for time in self.markers {
			seconds(time)?;
		}
		if let Some([start, end]) = self.work_area {
			if seconds(start)?.numerator() < 0 || seconds(end)? <= seconds(start)? {
				return Err("invalid work area");
			}
		}
		let mut layers = Vec::new();
		let parents: BTreeMap<_, _> = self.layers.iter().map(|l| (l.id, l.parent)).collect();
		let mut resolved = HashSet::new();
		let mut earlier = HashSet::new();
		let mut ports = HashSet::new();
		for mut item in self.layers {
			for time in item.markers {
				seconds(time)?;
			}
			for effect in &mut item.effects {
				effect.validate(&earlier)?;
			}
			if let Source::Branch { layer } = &item.source {
				if *layer != 0 && !ports.contains(layer) {
					return Err("missing branch output or cycle");
				}
			}
			if let Some(port) = item.graph_output {
				if port == 0 || parents.contains_key(&port) || !ports.insert(port) {
					return Err("duplicate graph output");
				}
				earlier.insert(port);
			}
			earlier.insert(item.id);
			if item.matte.is_some() && layers.is_empty() {
				return Err("missing preceding matte");
			}
			let mut path = HashSet::new();
			let mut cursor = Some(item.id);
			while let Some(id) = cursor {
				if resolved.contains(&id) {
					break;
				}
				if !path.insert(id) {
					return Err("parent cycle");
				}
				cursor = *parents.get(&id).ok_or("missing parent")?;
			}
			resolved.extend(path);
			if item.effects.len() > 64 {
				return Err("too many effects");
			}
			if item.masks.len() > 64 {
				return Err("mask limit");
			}
			for m in &item.masks {
				m.validate()?
			}
			let mut t = Transform::default();
			for (name, e) in &item.expressions {
				if t.property(name).is_none() || !e.valid(&|id| parents.contains_key(&id)) {
					return Err("invalid expression");
				}
			}
			t.expressions = item.expressions.into_iter().map(|(name,expr)|(name,expression::Program::prepare(expr))).collect();
			// Static values use the same sampler without exposing synthetic keys in the document.
			for (name, value) in item.base_values {
				let (track, _) = t.property(&name).ok_or("unknown property")?;
				if item.curves.get(&name).is_some_and(|keys| !keys.is_empty()) {
					continue;
				}
				compile_keys(track, vec![Point {
					time: zero(), value, mode: Mode::Hold,
					incoming: (0., 0.), outgoing: (0., 0.),
				}])?;
			}
			for (name, keys) in item.curves {
				let (track, _) = t.property(&name).ok_or("unknown property")?;
				compile_keys(track, keys)?;
			}
			let mut child_key = None;
			let kind = match item.source {
				Source::Branch { layer } => Kind::Branch(layer),
				Source::Vector(mut v) => {
					v.validate()?;
					Kind::Vector(v)
				}
				Source::Audio { name } => Kind::Audio(name),
				Source::Adjustment => Kind::Adjustment,
				Source::Null => Kind::Null,
				Source::Text(mut t) => {
					compile_keys(&mut t.counter, std::mem::take(&mut t.numbers))?;
					bytes(t.size)?;
					if !t.style().design_valid()
						|| t.align > 2
						|| t.valign > 2
						|| t.text.len() > 65536
						|| t.args.as_ref().is_some_and(|args| {
							let max = args.iter().map(String::len).max().unwrap_or(0);
							args.len() > 1024
								|| t.text
									.len()
									.saturating_add(t.text.matches('%').count().saturating_mul(max))
									> 65536
						})
						|| !(0.1..=2048.).contains(&t.points)
						|| t.selectors.len() > 16
						|| t.selectors.iter().any(|s| {
							!(0.0..=800.).contains(&s.scale)
								|| !(0.0..=100.).contains(&s.opacity)
								|| s.duration < 1.
								|| !(0.0..=64.).contains(&s.blur)
								|| s.depth.abs() > 1e6
								|| s.rotate_x.abs() > 1e6
								|| s.rotate_y.abs() > 1e6
								|| s.path.is_some_and(|p| p.iter().any(|x| x.abs() > 1e6))
								|| s.x.abs() > 1e6
								|| s.y.abs() > 1e6
						}) {
						return Err("invalid text");
					}
					Kind::Art(art::Artwork::new(t.size, t.rgba, Some(t)))
				}
				Source::Ellipse { size, rgba } => {
					bytes(size)?;
					Kind::Art(art::Artwork::new(size, rgba, None))
				}
				Source::Comp(s) => {
					use sha2::{Digest, Sha256};
					let key: [u8; 32] =
						Sha256::digest(serde_json::to_vec(&s).map_err(|_| "invalid child")?).into();
					child_key = Some(
						children
							.entry(key)
							.or_insert_with(|| std::sync::Arc::new(key))
							.clone(),
					);
					Kind::Comp(s.compile(depth + 1, art_left, children)?)
				}
				Source::Solid { size, rgba } => {
					bytes(size)?;
					Kind::Solid(size, rgba)
				}
				Source::Media { size, name } => {
					media_bytes(size)?;
					Kind::Media(size, name)
				}
			};
			let audio = item
				.audio
				.or_else(|| matches!(kind, Kind::Audio(_)).then(sound::Mix::default));
			if let Some(m) = &audio {
				m.validate()?;
				if !matches!(kind, Kind::Media(..) | Kind::Audio(_) | Kind::Comp(_)) {
					return Err("invalid audio source");
				}
			}
			if let Kind::Art(a) = &kind {
				*art_left = art_left
					.checked_sub(bytes(a.size)?)
					.ok_or("artwork budget exceeded")?
			}
			if let Some(b) = &item.shutter {
				if !(2..=32).contains(&b.samples)
					|| !(0.0..=1.0).contains(&b.seconds)
					|| matches!(kind, Kind::Adjustment)
				{
					return Err("invalid motion shutter");
				}
			}
			layers.push(Layer {
				id: item.id,
				source: Content {
					child_key,
					graph_output: item.graph_output,
					node_only: item.node_only,
					shutter: item.shutter,
					audio,
					kind,
					effects: item.effects,
					masks: item.masks,
					parent: item.parent,
					blend: item.blend,
					matte: item.matte,
				},
				enabled: item.enabled,
				start: seconds(item.start)?,
				end: seconds(item.end.unwrap_or(self.duration))?,
				source_in: seconds(item.source_in)?,
				transform: t,
			});
		}
		Composition::new(self.size, seconds(self.duration)?, layers)
			.map_err(|_| "invalid composition")
	}
}

/// A validated version-one composition, independent of playback state.
pub struct Project {
	pub(super) root: Composition<Content>,
	json: Vec<u8>,
}
impl Project {
	/// Validate and compile a UTF-8 JSON document.
	pub fn load(data: &[u8]) -> Result<Self, &'static str> {
		let doc: Document = serde_json::from_slice(data).map_err(|_| "invalid document")?;
		if doc.version != 1 {
			return Err("unsupported version");
		}
		let json = serde_json::to_vec(&doc).map_err(|_| "serialization failed")?;
		Ok(Self {
			root: doc
				.root
				.compile(0, &mut (256 * 1024 * 1024), &mut BTreeMap::new())?,
			json,
		})
	}
	/// Save a normalized standalone document including all nested scenes.
	pub fn save(&self) -> &[u8] {
		&self.json
	}
}

#[test]
fn large_collected_stills_do_not_expand_the_output_limit() {
	assert!(bytes([6720, 4480]).is_err());
	assert!(media_bytes([6720, 4480]).is_ok());
	assert!(media_bytes([10573, 1500]).is_ok());
	assert!(media_bytes([0, 1]).is_err());
	assert!(media_bytes([u32::MAX, u32::MAX]).is_err());
}
