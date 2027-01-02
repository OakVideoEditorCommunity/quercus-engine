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

//! Time-based 2D composition planning. Source handles are supplied by the
//! host, so sampling requires neither a decoder nor a graphics device.

mod disk;
pub(crate) mod expression;
mod playback;
mod scene;
pub(crate) mod timeline;
pub use playback::Playback;
mod aep;
pub use aep::import_aep;
use quercus_core::Rational;
use quercus_node::{keyframe::KeyframeTrack, value::NodeValue};
pub use scene::Project;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Error {
	InvalidCanvas,
	InvalidTime,
	DuplicateId(u64),
	InvalidRange(u64),
	InvalidAnimation(u64),
}

// Translate(position) * Rotate * Scale * Translate(-anchor).
fn affine([px, py, x, y, sx, sy, rotation]: [f64; 7]) -> [[f64; 3]; 2] {
	let (sin, cos) = rotation.to_radians().sin_cos();
	let (a, b, c, d) = (cos * sx, -sin * sy, sin * sx, cos * sy);
	[[a, b, px - a * x - b * y], [c, d, py - c * x - d * y]]
}

/// Component tracks use seconds relative to the layer's in point.
/// Empty tracks use the identity transform. Coordinates are in pixels,
/// rotation in clockwise degrees (y down), scale and opacity in unit ratios.
#[derive(Clone, Debug, Default)]
struct Transform {
	expressions: std::collections::BTreeMap<String, std::sync::Arc<expression::Program>>,
	pub anchor: [KeyframeTrack; 2],
	pub position: [KeyframeTrack; 2],
	pub scale: [KeyframeTrack; 2],
	pub rotation: KeyframeTrack,
	pub opacity: KeyframeTrack,
	pub remap: KeyframeTrack,
	pub exposure: KeyframeTrack,
	pub saturation: KeyframeTrack,
	pub blur: KeyframeTrack,
}

#[derive(Clone, Debug)]
struct Layer<S> {
	pub id: u64,
	pub source: S,
	pub enabled: bool,
	/// Half-open composition interval in seconds. May extend outside the canvas duration.
	pub start: Rational,
	pub end: Rational,
	/// Source time at start, independent of animation time.
	pub source_in: Rational,
	pub transform: Transform,
}

#[derive(Debug, PartialEq)]
struct Sample<'a, S> {
	pub id: u64,
	pub source: &'a S,
	pub visible: bool,
	pub source_time: Rational,
	/// Source to canvas affine matrix, implicit last row [0, 0, 1].
	pub matrix: [[f64; 3]; 2],
	local_transform: [f64; 7],
	pub opacity: f64,
	pub exposure: f64,
	pub saturation: f64,
	pub blur: f64,
}

#[derive(Debug)]
struct Composition<S> {
	size: [u32; 2],
	duration: Rational,
	layers: Vec<Layer<S>>,
}

impl<S> Composition<S> {
	/// Layers are stored in paint order (background first).
	fn new(size: [u32; 2], duration: Rational, layers: Vec<Layer<S>>) -> Result<Self, Error> {
		if size.contains(&0) || duration.is_nan() || duration.numerator() <= 0 {
			return Err(Error::InvalidCanvas);
		}
		let mut ids = HashSet::new();
		for layer in &layers {
			if !ids.insert(layer.id) {
				return Err(Error::DuplicateId(layer.id));
			}
			if layer.start.is_nan()
				|| layer.end.is_nan()
				|| layer.source_in.is_nan()
				|| layer.end <= layer.start
			{
				return Err(Error::InvalidRange(layer.id));
			}
			let t = &layer.transform;
			for track in t.anchor.iter().chain(&t.position).chain(&t.scale).chain([
				&t.rotation,
				&t.opacity,
				&t.remap,
				&t.exposure,
				&t.saturation,
				&t.blur,
			]) {
				for key in track.keys() {
					if key.time.is_nan()
						|| !matches!(key.value, NodeValue::Float(v) if v.is_finite())
					{
						return Err(Error::InvalidAnimation(layer.id));
					}
				}
			}
		}
		Ok(Self {
			size,
			duration,
			layers,
		})
	}

	fn size(&self) -> [u32; 2] {
		self.size
	}

	/// Sample at arbitrary subframe precision, without rounding to a frame rate.
	fn sample(&self, time: Rational) -> Result<Vec<Sample<'_, S>>, Error> {
		if time.is_nan() || time.numerator() < 0 || time >= self.duration {
			return Err(Error::InvalidTime);
		}
		self.layers
			.iter()
			.map(|layer| layer.evaluated(self, time))
			.collect()
	}
}
impl<S> Layer<S> {
	fn at(&self, time: Rational, t: &Transform) -> Result<Sample<'_, S>, Error> {
		let layer = self;
		let local = time - layer.start;
		let invalid = Error::InvalidAnimation(layer.id);
		let read = |track: &KeyframeTrack, default: f64| match track.value_at(local) {
			None if track.is_empty() => Ok(default),
			Some(NodeValue::Float(v)) if v.is_finite() => Ok(v),
			_ => Err(invalid),
		};
		let x = read(&t.anchor[0], 0.)?;
		let y = read(&t.anchor[1], 0.)?;
		let sx = read(&t.scale[0], 1.)?;
		let sy = read(&t.scale[1], 1.)?;
		let rotation = read(&t.rotation, 0.)?;
		let px = read(&t.position[0], 0.)?;
		let py = read(&t.position[1], 0.)?;
		let matrix = affine([px, py, x, y, sx, sy, rotation]);
		if !matrix.iter().flatten().all(|v| v.is_finite()) {
			return Err(invalid);
		}
		let source_time = if t.remap.is_empty() {
			layer.source_in + local
		} else {
			Rational::from_double(read(&t.remap, 0.)?)
		};
		if source_time.is_nan() {
			return Err(invalid);
		}
		Ok(Sample {
			id: layer.id,
			source: &layer.source,
			visible: layer.enabled && layer.start <= time && time < layer.end,
			source_time,
			exposure: read(&t.exposure, 0.)?.clamp(-16., 16.),
			saturation: read(&t.saturation, 1.)?.clamp(0., 8.),
			blur: read(&t.blur, 0.)?.clamp(0., 128.),
			matrix,
			local_transform: [px, py, x, y, sx, sy, rotation],
			opacity: read(&t.opacity, 1.)?.clamp(0., 1.),
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use quercus_node::keyframe::{Interpolation, Keyframe};
	fn s(n: i64) -> Rational {
		Rational::new(n, 1)
	}
	fn layer(id: u64) -> Layer<&'static str> {
		Layer {
			id,
			source: "logo",
			enabled: true,
			start: s(1),
			end: s(3),
			source_in: s(10),
			transform: Transform::default(),
		}
	}
	fn key(track: &mut KeyframeTrack, time: i64, v: f64) {
		track.set_key(Keyframe {
			time: s(time),
			value: NodeValue::Float(v),
			interpolation: Interpolation::Linear,
			bezier_in: (0., 0.),
			bezier_out: (0., 0.),
		});
	}
	#[test]
	fn paint_order_and_half_open_bounds() {
		let mut hidden = layer(3);
		hidden.enabled = false;
		let comp = Composition::new([1920, 1080], s(4), vec![layer(7), hidden, layer(2)]).unwrap();
		assert!(comp.sample(s(0)).unwrap().iter().all(|s| !s.visible));
		let samples = comp.sample(s(1)).unwrap();
		assert_eq!(
			samples
				.iter()
				.filter(|s| s.visible)
				.map(|v| v.id)
				.collect::<Vec<_>>(),
			[7, 2]
		);
		assert_eq!(samples[0].matrix, [[1., 0., 0.], [0., 1., 0.]]);
		assert_eq!(samples[0].opacity, 1.);
		assert!(comp.sample(s(3)).unwrap().iter().all(|s| !s.visible));
		for time in [s(-1), s(4), Rational::default()] {
			assert_eq!(comp.sample(time), Err(Error::InvalidTime));
		}
	}
	#[test]
	fn source_trim_does_not_shift_animation() {
		let mut l = layer(1);
		key(&mut l.transform.opacity, 0, 0.);
		key(&mut l.transform.opacity, 1, 1.);
		let comp = Composition::new([32, 32], s(4), vec![l]).unwrap();
		let samples = comp.sample(Rational::new(3, 2)).unwrap();
		assert_eq!(samples[0].source_time, Rational::new(21, 2));
		assert_eq!(samples[0].opacity, 0.5);
	}
	#[test]
	fn scale_then_rotate_about_anchor() {
		let mut l = layer(1);
		let t = &mut l.transform;
		key(&mut t.anchor[0], 0, 2.);
		key(&mut t.scale[0], 0, 3.);
		key(&mut t.position[1], 0, 10.);
		key(&mut t.rotation, 0, 90.);
		key(&mut t.opacity, 0, 1.5);
		let comp = Composition::new([32, 32], s(4), vec![l]).unwrap();
		let samples = comp.sample(s(1)).unwrap();
		let [x, y] = samples[0].matrix;
		assert!(x[0].abs() < 1e-12 && (x[1] + 1.).abs() < 1e-12 && x[2].abs() < 1e-12);
		assert!((y[0] - 3.).abs() < 1e-12 && y[1].abs() < 1e-12 && (y[2] - 4.).abs() < 1e-12);
		assert_eq!(samples[0].opacity, 1.);
	}
	#[test]
	fn rejects_invalid_layers_before_sampling() {
		let build = |layers| Composition::new([32, 32], s(4), layers).unwrap_err();
		assert_eq!(build(vec![layer(1), layer(1)]), Error::DuplicateId(1));
		let mut l = layer(2);
		l.end = l.start;
		assert_eq!(build(vec![l]), Error::InvalidRange(2));
		let mut l = layer(3);
		key(&mut l.transform.rotation, 0, f64::NAN);
		assert_eq!(build(vec![l]), Error::InvalidAnimation(3));
	}
}

#[cfg(test)]
mod pixels;

/// Host queries share the same parser and input descriptors as imported compositions.
pub fn query(kind: u32, text: &str) -> Option<Vec<u8>> {
	match kind {
		0 => serde_json::to_vec(&aep::expression(text, 1.)?).ok(),
		1 => serde_json::to_vec(scene::stack::inputs(text)).ok(),
		_ => None,
	}
}
