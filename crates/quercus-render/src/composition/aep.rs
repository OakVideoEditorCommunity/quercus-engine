//! Read-only subset of the big-endian Egg! container. The importer only
//! touches the supplied bytes. Asset paths are hints, never instructions.
mod styles;
use super::Project;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

struct Chunk<'a> {
	tag: &'a [u8],
	data: &'a [u8],
	children: Vec<Self>,
}
fn word(b: &[u8], i: usize) -> Option<u32> {
	Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
}
fn short(b: &[u8], i: usize) -> Option<u16> {
	Some(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?))
}
fn number(b: &[u8], i: usize) -> Option<f64> {
	let x = f64::from_be_bytes(b.get(i..i + 8)?.try_into().ok()?);
	x.is_finite().then_some(x)
}
fn string(b: &[u8]) -> String {
	let end = b
		.iter()
		.take(4096)
		.position(|x| *x == 0)
		.unwrap_or(b.len().min(4096));
	String::from_utf8_lossy(&b[..end]).into_owned()
}
fn chunks<'a>(mut b: &'a [u8], depth: u8, left: &mut usize) -> Option<Vec<Chunk<'a>>> {
	if depth > 48 {
		return None;
	}
	let mut out = Vec::new();
	while !b.is_empty() {
		*left = left.checked_sub(1)?;
		let mut tag = b.get(..4)?;
		let len = word(b, 4)? as usize;
		let mut data = b.get(8..)?.get(..len)?;
		b = b.get(8..)?.get(len.checked_add(len % 2)?..)?;
		let mut children = vec![];
		if tag == b"LIST" {
			tag = data.get(..4)?;
			data = &data[4..];
			// Some LISTs (notably btdk) contain opaque COS documents.
			if matches!(
				tag,
				b"Fold"
					| b"Sfdr"
					| b"Item"
					| b"Layr"
					| b"Pin "
					| b"Als2"
					| b"tdgp"
					| b"tdbs"
					| b"list"
					| b"btds"
					| b"om-s"
					| b"omks"
					| b"shap"
					| b"sspc"
			) {
				children = chunks(data, depth + 1, left)?
			}
		}
		out.push(Chunk {
			tag,
			data,
			children,
		});
	}
	Some(out)
}
impl<'a> Chunk<'a> {
	fn child(&self, tag: &[u8]) -> Option<&Self> {
		self.children.iter().find(|c| c.tag == tag)
	}
	fn get(&self, tag: &[u8]) -> Option<&'a [u8]> {
		Some(self.child(tag)?.data)
	}
	fn named(&self, name: &str) -> Option<&Self> {
		self.children
			.windows(2)
			.find(|pair| pair[0].tag == b"tdmn" && string(pair[0].data) == name)
			.map(|p| &p[1])
	}
	fn items<'b>(&'b self, items: &mut BTreeMap<u32, &'b Self>) -> Option<()> {
		if self.tag == b"Item" {
			let id = word(self.get(b"idta")?, 16)?;
			if items.insert(id, self).is_some() {
				return None;
			}
		}
		for child in &self.children {
			if matches!(child.tag, b"Fold" | b"Sfdr" | b"Item") {
				child.items(items)?
			}
		}
		Some(())
	}
}
fn sec(b: &[u8], i: usize) -> Option<f64> {
	let d = word(b, i + 4)?;
	if d == 0 {
		return None;
	}
	Some(word(b, i)? as i32 as f64 / d as f64)
}
fn stamp(t: f64) -> Option<[i32; 2]> {
	for scale in [1_000_000, 100_000, 10_000, 1000, 100, 10, 1] {
		let x = (t * scale as f64).round();
		if x.abs() <= i32::MAX as f64 {
			return Some([x as i32, scale]);
		}
	}
	None
}
fn curves(
	layer: &Chunk,
	start: f64,
	stretch: f64,
	source_size: [f64; 2],
	notes: &mut Vec<String>,
	budget: &mut usize,
) -> Option<Value> {
	let mut tracks = json!({});
	let Some(group) = layer.child(b"tdgp") else {
		return Some(tracks);
	};
	let Some(transform) = group.named("ADBE Transform Group") else {
		return Some(tracks);
	};
	for (name, axes, offset) in [
		("ADBE Anchor Point", &["anchor_x", "anchor_y"][..], 56),
		("ADBE Position", &["x", "y"][..], 56),
		("ADBE Scale", &["scale_x", "scale_y"][..], 8),
		("ADBE Rotate Z", &["rotation"][..], 8),
		("ADBE Opacity", &["opacity"][..], 8),
		("ADBE Position_0", &["x"][..], 8),
		("ADBE Position_1", &["y"][..], 8),
	] {
		let Some(prop) = transform.named(name) else {
			continue;
		};
		if name.starts_with("ADBE Position_")
			&& prop
				.get(b"tdsb")
				.is_some_and(|b| b.get(3).is_some_and(|v| v & 2 != 0))
		{
			continue;
		}
		let multiplier = |i: usize| {
			if name == "ADBE Anchor Point" {
				source_size[i]
			} else {
				1.
			}
		};
		if let Some(data) = prop.get(b"cdat") {
			for (i, axis) in axes.iter().enumerate() {
				tracks[*axis] = json!([{"time":[0,1],"value":number(data,i*8)?*multiplier(i)}]);
			}
		} else if let Some(list) = prop.child(b"list") {
			let header = list.get(b"lhd3")?;
			let count = short(header, 10)? as usize;
			let stride = short(header, 18)? as usize;
			let scale = word(prop.get(b"tdb4")?, 12)?;
			if scale == 0 || stride < offset + axes.len() * 8 {
				return None;
			}
			*budget = budget.checked_sub(count * axes.len())?;
			let records = list.get(b"ldat")?.get(..count * stride)?;
			for (i, axis) in axes.iter().enumerate() {
				let mut keys = Vec::new();
				for (index, record) in records.chunks_exact(stride).enumerate() {
					let t = (word(record, 0)? as i32 as f64 / scale as f64 - start) * stretch;
					let mode = match record[5] {
						3 => "hold",
						2 => "bezier",
						_ => "linear",
					};
					let mut key = json!({"time":stamp(t)?,"value":number(record,offset+8*i)?*multiplier(i),"mode":mode});
					// Non-spatial keyframes store parallel speed and influence arrays.
					if offset == 8 && (stride - 8) % 40 == 0 {
						let components = (stride - 8) / 40;
						if components <= i {
							return None;
						}
						for (side, neighbor, field) in [
							(1, index.checked_sub(1), "incoming"),
							(3, Some(index + 1), "outgoing"),
						] {
							if let Some(next) = neighbor.filter(|n| *n < count) {
								let delta = (word(records, next * stride)? as i32 as f64
									- word(record, 0)? as i32 as f64)
									/ scale as f64;
								let speed = number(record, 8 + (components * side + i) * 8)?;
								let influence =
									number(record, 8 + (components * (side + 1) + i) * 8)?
										.clamp(0., 1.);
								key[field] =
									json!([delta * stretch * influence, delta * speed * influence]);
							}
						}
					}
					keys.push(key);
				}
				tracks[*axis] = Value::Array(keys);
			}
			notes.push(format!(
				"{name}: key times and values imported, spatial tangents and easing approximated"
			));
		}
	}
	Some(tracks)
}
// Only the first plain UTF-16 story is imported. Do not evaluate COS objects.
fn story(layer: &Chunk) -> Option<String> {
	let group = layer.child(b"tdgp")?.named("ADBE Text Properties")?;
	let text = group.named("ADBE Text Document")?.get(b"btdk")?;
	let marker = b"/1 [ << /0 << /0 (\xfe\xff";
	let i = text.windows(marker.len()).rposition(|w| w == marker)? + marker.len();
	let mut bytes = vec![];
	let mut iter = text[i..].iter().copied();
	loop {
		if bytes.len() > 32768 {
			return None;
		}
		match iter.next()? {
			b')' => break,
			b'\\' => bytes.push(match iter.next()? {
				b'r' => 13,
				b'n' => 10,
				b't' => 9,
				v => v,
			}),
			v => bytes.push(v),
		}
	}
	if bytes.len() % 2 != 0 {
		return None;
	}
	let units: Vec<_> = bytes
		.chunks_exact(2)
		.map(|b| u16::from_be_bytes([b[0], b[1]]))
		.collect();
	Some(
		String::from_utf16(&units)
			.ok()?
			.trim_end_matches('\r')
			.replace('\r', "\n"),
	)
}
fn path_hint(pin: &Chunk) -> Option<String> {
	let bytes = pin.child(b"Als2")?.get(b"alas")?;
	let data = serde_json::from_str::<Value>(&string(bytes)).ok()?;
	Some(data["fullpath"].as_str()?.to_owned())
}
fn asset(item: &Chunk, id: u32) -> Option<Value> {
	let pin = item.child(b"Pin ")?;
	if path_hint(pin).is_some_and(|path| path.to_ascii_lowercase().ends_with(".wav")) {
		return Some(json!({"audio":{"name":format!("asset-{id}")}}));
	}
	let p = pin.get(b"sspc")?;
	let size = [short(p, 32)?, short(p, 36)?];
	if size.contains(&0) {
		return None;
	}
	let opt = pin.get(b"opti").unwrap_or_default();
	if opt.starts_with(b"Soli") {
		let mut rgba = [0u8; 4];
		for (i, offset) in [14, 18, 22, 10].into_iter().enumerate() {
			let c = f32::from_bits(word(opt, offset)?);
			if !c.is_finite() {
				return None;
			}
			rgba[i] = (c.clamp(0., 1.) * 255.).round() as u8;
		}
		Some(json!({"solid":{"size":size,"rgba":rgba}}))
	} else {
		Some(json!({"media":{"size":size,"name":format!("asset-{id}")}}))
	}
}

struct Import<'a> {
	items: BTreeMap<u32, &'a Chunk<'a>>,
	budget: usize,
	warnings: Vec<String>,
}
impl Import<'_> {
	fn scene(&mut self, id: u32, stack: &mut Vec<u32>) -> Option<Value> {
		if stack.len() > 12 || stack.contains(&id) {
			return None;
		}
		stack.push(id);
		let item = *self.items.get(&id)?;
		let c = item.get(b"cdta")?;
		let size = [short(c, 140)?, short(c, 142)?];
		let mut layers: Vec<Value> = Vec::new();
		let mut mattes = Vec::new();
		let seen: HashSet<_> = item
			.children
			.iter()
			.filter(|l| l.tag == b"Layr")
			.filter_map(|l| word(l.get(b"ldta")?, 0))
			.collect();
		for layer in item.children.iter().rev().filter(|l| l.tag == b"Layr") {
			self.budget = self.budget.checked_sub(16)?;
			let d = layer.get(b"ldta")?;
			if d.len() < 136 {
				return None;
			}
			let lid = word(d, 0)?;
			let sid = word(d, 40)?;
			let mut label = string(layer.get(b"Utf8").unwrap_or_default());
			if label.is_empty() {
				if let Some(item) = self.items.get(&sid) {
					label = string(item.get(b"Utf8").unwrap_or_default());
					if label.is_empty() {
						if let Some(opti) = item
							.child(b"Pin ")
							.and_then(|p| p.get(b"opti"))
							.filter(|p| p.starts_with(b"Soli"))
						{
							label = string(opti.get(26..).unwrap_or_default());
						}
					}
				}
			}
			let mut notes = vec![];
			let source = if d[38] & 128 != 0 {
				json!("null")
			} else if d[131] == 3 {
				if let Some(text) = story(layer) {
					notes.push("First text style only, approximate font and baseline".into());
					let (points, rgba) = styles::style(layer).unwrap_or((24., [255; 4]));
					json!({"text":{"size":[size[0].min(2048),size[1].min(256)],"text":text,"rgba":rgba,"points":points}})
				} else {
					notes.push("Unsupported text story".into());
					json!("null")
				}
			} else if let Some(shape) = styles::shape(layer, size) {
				notes.push(
					"Static shape groups. Animated paths, operators and fractional stars approximated".into(),
				);
				shape
			} else if let Some(src) = self.items.get(&sid) {
				if src.get(b"cdta").is_some() {
					json!({"comp":self.scene(sid,stack)?})
				} else {
					asset(src, sid).unwrap_or_else(|| {
						notes.push("Missing or nonvisual source".into());
						json!("null")
					})
				}
			} else {
				notes.push(format!(
					"Unresolved source or unsupported layer type {}",
					d.get(131)?
				));
				json!("null")
			};
			let source_in = sec(d, 20)?;
			let origin = sec(d, 12)?;
			let stretch = match (word(d, 8)? as i32, word(d, 108)?) {
				(n, d) if n > 0 && d > 0 => n as f64 / d as f64,
				_ => {
					notes.push("Reverse or invalid time stretch approximated at 1x".into());
					1.
				}
			};
			let start = origin + source_in * stretch;
			let end = origin + sec(d, 28)? * stretch;
			let duration = end - start;
			if duration <= 0. {
				self.warnings
					.push(format!("{id}/{lid}: empty layer skipped"));
				continue;
			}
			let dimensions = source
				.as_object()
				.and_then(|o| o.values().next())
				.and_then(|v| v["size"].as_array());
			let src = dimensions
				.map(|a| [a[0].as_f64().unwrap_or(1.), a[1].as_f64().unwrap_or(1.)])
				.unwrap_or([1.; 2]);
			let mut tracks = curves(layer, source_in, stretch, src, &mut notes, &mut self.budget)?;
			for (i, axis) in ["x", "y"].into_iter().enumerate() {
				if tracks[axis].is_null() {
					tracks[axis] = json!([{"time":[0,1],"value":f64::from(size[i])/2.}]);
				}
				let anchor = ["anchor_x", "anchor_y"][i];
				if dimensions.is_some() && d[131] != 3 && tracks[anchor].is_null() {
					tracks[anchor] = json!([{"time":[0,1],"value":src[i]/2.}]);
				}
			}
			if stretch != 1. {
				tracks["source_time"] = json!([{"time":[0,1],"value":source_in},{"time":stamp(duration)?,"value":sec(d,28)?}]);
			}
			let blend = match d[99] {
				0 | 2 => "normal",
				4 => "add",
				5 => "multiply",
				6 => "screen",
				_ => {
					notes.push("Unsupported blend changed to normal".into());
					"normal"
				}
			};
			let mut result = json!({"id":lid,"name":label,"source":source,"start":stamp(start)?,"end":stamp(end)?,
 "enabled":d[39]&1!=0,"source_in":stamp(source_in)?,"blend":blend,"curves":tracks});
			styles::apply(layer, &mut result, src, &mut notes);
			if d[38] & 2 != 0 {
				result["source"] = json!("adjustment");
			}
			if d[38] & 4 != 0 {
				notes.push("3D layer simplified to 2D".into())
			}
			let parent = word(d, 132)?;
			if parent != 0 && seen.contains(&parent) {
				result["parent"] = json!(parent)
			} else if parent != 0 {
				notes.push("Missing parent omitted".into())
			}
			if d[107] != 0 {
				mattes.push((layers.len(), lid, word(d, 160).unwrap_or_default(), d[107]));
			}
			for note in notes {
				self.warnings.push(format!("{id}/{lid}: {note}"))
			}
			layers.push(result);
		}
		// AEP stores topmost first. After reversal an adjacent AE matte
		// follows its target, while the compositor consumes a preceding matte.
		for (index, lid, matte, mode) in mattes {
			if mode <= 4
				&& layers[index]["id"] == lid
				&& layers
					.get(index + 1)
					.is_some_and(|next| matte == 0 || next["id"] == matte)
			{
				layers[index]["matte"] =
					json!(["", "alpha", "inverted_alpha", "luma", "inverted_luma"][mode as usize]);
				layers[index + 1]["enabled"] = json!(true);
				layers.swap(index, index + 1);
			} else {
				self.warnings.push(format!(
					"{id}/{lid}: Missing, non-adjacent or unknown matte omitted"
				));
			}
		}
		stack.pop();
		Some(json!({"size":size,"duration":[word(c,44)?,word(c,48)?],"layers":layers}))
	}
}

/// Convert a binary RIFX AEP to a report containing editable v1 documents.
/// No file is opened or modified. Unsupported features are reported.
pub fn import_aep(data: &[u8]) -> Option<Vec<u8>> {
	if data.len() > 128 * 1024 * 1024 || data.get(..4)? != b"RIFX" || data.get(8..12)? != b"Egg!" {
		return None;
	}
	let payload = data.get(8..)?.get(..word(data, 4)? as usize)?.get(4..)?;
	let tree = Chunk {
		tag: b"root",
		data: payload,
		children: chunks(payload, 0, &mut 500_000)?,
	};
	let mut import = Import {
		items: BTreeMap::new(),
		budget: 250_000,
		warnings: vec![concat!(
			"2D import only. Expressions, embedded audio, plugins and cameras omitted. ",
			"Shapes, masks, effects and text styling are approximate."
		)
		.into()],
	};
	tree.items(&mut import.items)?;
	// Only actual layer sources count as dependencies. SLay entries are editor views.
	let referenced: HashSet<_> = import
		.items
		.values()
		.filter(|item| item.get(b"cdta").is_some())
		.flat_map(|item| item.children.iter().filter(|l| l.tag == b"Layr"))
		.filter_map(|l| word(l.get(b"ldta")?, 40))
		.collect();
	let mut compositions = vec![];
	let mut assets = vec![];
	for id in import.items.keys().copied().collect::<Vec<_>>() {
		let item = import.items[&id];
		let name = string(item.get(b"Utf8").unwrap_or_default());
		if let Some(c) = item.get(b"cdta") {
			let fps = word(c, 156).unwrap_or_default() as f64 / 65536.;
			let doc = import
				.scene(id, &mut vec![])
				.map(|root| json!({"version":1,"root":root}));
			if let Some(document) = doc.filter(|v| Project::load(v.to_string().as_bytes()).is_ok())
			{
				compositions.push(json!({"id":id,"name":name,"fps":fps,"referenced":referenced.contains(&id),"document":document}));
			} else {
				import.warnings.push(format!(
					"{id}: scene rejected (unsupported layout, limits or invalid values)"
				))
			}
		} else if let Some(pin) = item.child(b"Pin ") {
			if pin.get(b"opti").is_some_and(|o| o.starts_with(b"Soli")) {
				continue;
			}
			let hint = path_hint(pin);
			assets.push(
				json!({"id":id,"name":name,"binding":format!("asset-{id}"),"path_hint":hint}),
			);
		}
	}
	let mut unique = HashSet::new();
	import.warnings.retain(|note| unique.insert(note.clone()));
	if compositions.is_empty() {
		return None;
	}
	serde_json::to_vec(
		&json!({"compositions":compositions,"assets":assets,"warnings":import.warnings}),
	)
	.ok()
}

#[cfg(test)]
mod tests {
	use super::*;
	pub(super) fn chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
		let mut bytes = [&tag[..], &(data.len() as u32).to_be_bytes(), data].concat();
		if data.len() % 2 == 1 {
			bytes.push(0)
		}
		bytes
	}
	pub(super) fn group(tag: &[u8; 4], children: Vec<Vec<u8>>) -> Vec<u8> {
		chunk(b"LIST", &[&tag[..], &children.concat()].concat())
	}
	fn put(data: &mut [u8], i: usize, v: u32) {
		data[i..i + 4].copy_from_slice(&v.to_be_bytes())
	}
	// Minimal independent layout fixture. No third-party project data.
	fn fixture() -> Vec<u8> {
		let mut id = [0u8; 20];
		id[1] = 7;
		put(&mut id, 16, 4);
		let mut dims = [0u8; 38];
		dims[33] = 2;
		dims[37] = 2;
		let mut color = [0u8; 26];
		color[..4].copy_from_slice(b"Soli");
		put(&mut color, 10, 1f32.to_bits());
		put(&mut color, 14, 1f32.to_bits());
		let item = group(
			b"Item",
			vec![
				chunk(b"idta", &id),
				group(b"Pin ", vec![chunk(b"sspc", &dims), chunk(b"opti", &color)]),
			],
		);
		id[1] = 4;
		put(&mut id, 16, 5);
		let mut scene = [0u8; 160];
		put(&mut scene, 44, 5);
		put(&mut scene, 48, 1);
		scene[141] = 4;
		scene[143] = 2;
		scene[157] = 24;
		let mut layer = [0u8; 164];
		for i in [0, 8, 12, 16, 24, 32, 108] {
			put(&mut layer, i, 1)
		}
		put(&mut layer, 28, 3);
		put(&mut layer, 40, 4);
		layer[39] = 1;
		let mut header = [0u8; 20];
		header[11] = 2;
		header[19] = 128;
		let mut meta = [0u8; 16];
		put(&mut meta, 12, 24576);
		let mut keys = [0u8; 256];
		for (i, x) in [(0, 1f64), (128, 3f64)] {
			put(&mut keys, i, if i == 0 { 0 } else { 49152 });
			keys[i + 4] = 1;
			keys[i + 5] = 1;
			keys[i + 56..i + 64].copy_from_slice(&x.to_be_bytes());
			keys[i + 64..i + 72].copy_from_slice(&1f64.to_be_bytes());
		}
		let anim = group(
			b"tdbs",
			vec![
				chunk(b"tdb4", &meta),
				group(
					b"list",
					vec![chunk(b"lhd3", &header), chunk(b"ldat", &keys)],
				),
			],
		);
		let t = group(
			b"tdgp",
			vec![
				chunk(b"tdmn", b"ADBE Transform Group"),
				group(b"tdgp", vec![chunk(b"tdmn", b"ADBE Position"), anim]),
			],
		);
		let l = group(b"Layr", vec![chunk(b"ldta", &layer), t]);
		let c = group(
			b"Item",
			vec![
				chunk(b"idta", &id),
				chunk(b"Utf8", "合成A".as_bytes()),
				chunk(b"cdta", &scene),
				l,
			],
		);
		chunk(
			b"RIFX",
			&[&b"Egg!"[..], &group(b"Fold", vec![item, c])].concat(),
		)
	}
	#[test]
	fn read_only_rifx_to_animated_pixels() {
		let bytes = fixture();
		let report: Value = serde_json::from_slice(&import_aep(&bytes).unwrap()).unwrap();
		let comp = &report["compositions"][0];
		assert_eq!(comp["name"], "合成A");
		let scene = Project::load(comp["document"].to_string().as_bytes()).unwrap();
		for second in 0..5 {
			let frame = scene.render([second, 1], &[]).unwrap();
			for (i, p) in frame.chunks_exact(4).enumerate() {
				let x = i % 4;
				let active =
					(1..4).contains(&second) && x + 1 >= second as usize && x <= second as usize;
				assert_eq!(p, if active { [255, 0, 0, 255] } else { [0; 4] });
			}
		}
	}
	#[test]
	fn truncated_or_unrelated_data_is_not_a_project() {
		let file = fixture();
		for len in 0..file.len() {
			assert!(import_aep(&file[..len]).is_none())
		}
		let mut bad = file.clone();
		put(&mut bad, 16, u32::MAX);
		assert!(import_aep(&bad).is_none());
		let mut bad = file;
		bad[8] = 0;
		assert!(import_aep(&bad).is_none());
	}
}

#[cfg(test)]
#[test]
fn builtin_translation_is_allowlisted() {
	use tests::{chunk, group};
	let params = group(
		b"tdgp",
		vec![
			chunk(b"tdmn", b"ADBE Gaussian Blur 2-0001"),
			group(b"tdbs", vec![chunk(b"cdat", &4f64.to_be_bytes())]),
		],
	);
	let effects = group(
		b"tdgp",
		vec![
			chunk(b"tdmn", b"ADBE Gaussian Blur 2"),
			group(b"sspc", vec![params]),
			chunk(b"tdmn", b"com.unknown.plugin"),
			group(b"sspc", vec![]),
		],
	);
	let bytes = group(
		b"Layr",
		vec![group(
			b"tdgp",
			vec![chunk(b"tdmn", b"ADBE Effect Parade"), effects],
		)],
	);
	let tree = chunks(&bytes, 0, &mut 50).unwrap();
	let mut result = json!({});
	let mut notes = vec![];
	styles::apply(&tree[0], &mut result, [100.; 2], &mut notes);
	assert_eq!(
		result["effects"],
		json!([{"type_id":"blur","params":{"radius":4.0}}])
	);
	assert!(notes.last().unwrap().contains("omitted"));
}
