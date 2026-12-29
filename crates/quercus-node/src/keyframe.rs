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

//! Keyframes and interpolation (C++ `NodeKeyframe` + track logic).
//!
//! Interpolation parity: [`KeyframeTrack::value_at`] ports C++
//! `Node::get_split_value_at_time_on_track` (`src/node/src/node.cpp`)
//! with the cubic/quadratic bezier solvers from
//! `core/src/oliveimpl/util/bezier.h`. Unlike C++ (one track per
//! component), a Rust track holds whole values; vector/color values
//! interpolate component-wise.

use quercus_core::Rational;

use crate::value::{NodeValue, ValueType};

/// Interpolation mode (values match the C++ `NodeKeyframe::Type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interpolation {
	/// Constant hold.
	Hold,
	/// Linear.
	Linear,
	/// Cubic bezier (control points on the keyframe).
	Bezier,
}

/// Time extrapolation outside a keyframe track's first/last key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtrapolationMode {
	/// Hold the nearest endpoint value.
	Hold,
	/// Repeat the base track without changing its values.
	Loop,
	/// Alternate forward and reverse playback of the base track.
	PingPong,
	/// Repeat the base track and accumulate its endpoint delta per cycle.
	Relative,
}

impl From<ExtrapolationMode> for u8 {
	fn from(value: ExtrapolationMode) -> Self {
		match value {
			ExtrapolationMode::Hold => 0,
			ExtrapolationMode::Loop => 1,
			ExtrapolationMode::PingPong => 2,
			ExtrapolationMode::Relative => 3,
		}
	}
}

impl From<u8> for ExtrapolationMode {
	/// Unknown values safely become Hold.
	fn from(value: u8) -> Self {
		match value {
			1 => Self::Loop,
			2 => Self::PingPong,
			3 => Self::Relative,
			_ => Self::Hold,
		}
	}
}

/// Independent pre-first-key and post-last-key behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackBehavior {
	/// Behavior before the first keyframe.
	pub pre: ExtrapolationMode,
	/// Behavior after the last keyframe.
	pub post: ExtrapolationMode,
}

impl Default for TrackBehavior {
	fn default() -> Self {
		Self {
			pre: ExtrapolationMode::Hold,
			post: ExtrapolationMode::Hold,
		}
	}
}

/// Failure produced by derivative or integral evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyframeMathError {
	/// The requested component does not exist on a keyframe value.
	InvalidComponent,
	/// Bracketing keyframes have incompatible value types.
	IncompatibleValues,
	/// A keyframe value, handle, or computed result is NaN or infinite.
	NonFiniteValue,
	/// The Bezier time derivative is zero, so the value derivative is undefined.
	SingularDerivative,
	/// Bezier time controls do not form a monotonically increasing mapping.
	NonMonotonicTime,
}

/// A single keyframe.
#[derive(Clone, Debug, PartialEq)]
pub struct Keyframe {
	/// Time.
	pub time: Rational,
	/// Value.
	pub value: NodeValue,
	/// Interpolation to the next keyframe.
	pub interpolation: Interpolation,
	/// Bezier control points (used when `interpolation == Bezier`).
	pub bezier_in: (f64, f64),
	/// Bezier out control point.
	pub bezier_out: (f64, f64),
}

/// Sorted keyframe track for one (input, element).
#[derive(Default, Debug, Clone, PartialEq)]
pub struct KeyframeTrack {
	keys: Vec<Keyframe>,
	/// Independent pre/post extrapolation; defaults to endpoint hold.
	pub behavior: TrackBehavior,
}

impl KeyframeTrack {
	/// Create an empty keyframe track.
	pub fn new() -> Self {
		Self::default()
	}

	/// Whether the track holds no keyframes.
	pub fn is_empty(&self) -> bool {
		self.keys.is_empty()
	}

	/// Translate a sequence-local track into its parent clock. Bezier handles
	/// are relative to their key, so only the absolute times move.
	pub fn translate_time(&mut self, offset: Rational) {
		for key in &mut self.keys {
			key.time = key.time + offset;
		}
	}

	/// Insert or replace the keyframe at `time` (keeps sort order).
	pub fn set_key(&mut self, key: Keyframe) {
		match self.keys.binary_search_by(|k| k.time.cmp(&key.time)) {
			Ok(i) => self.keys[i] = key,
			Err(i) => self.keys.insert(i, key),
		}
	}

	/// Replace the value of the key at `time` (preserving its
	/// interpolation and bezier handles); false when absent.
	pub fn set_key_value(&mut self, time: Rational, value: NodeValue) -> bool {
		if let Some(k) = self.keys.iter_mut().find(|k| k.time == time) {
			k.value = value;
			true
		} else {
			false
		}
	}

	/// Remove the keyframe at `time`; false when absent.
	///
	/// The time is compared exactly against the sorted track (binary search),
	/// so a near-miss leaves the track untouched; true when a key was
	/// removed. Pair with [`set_key`](Self::set_key) and
	/// [`set_key_value`](Self::set_key_value), which share the same exact-time
	/// lookup.
	pub fn remove_key(&mut self, time: Rational) -> bool {
		match self.keys.binary_search_by(|k| k.time.cmp(&time)) {
			Ok(i) => {
				self.keys.remove(i);
				true
			}
			Err(_) => false,
		}
	}

	/// Interpolated value at `time`; `None` on an empty track.
	/// Interpolation math must match the C++ lerp/bezier exactly
	/// (`// CPP-PARITY: node.cpp:465` `get_split_value_at_time_on_track`,
	/// `// CPP-PARITY: core/src/oliveimpl/util/bezier.h`).
	fn value_at_base(&self, time: f64) -> Option<NodeValue> {
		let keys = &self.keys;
		if keys.is_empty() || !time.is_finite() {
			return None;
		}

		// This time precedes any keyframe -> first value.
		let origin = keys[0].time;
		if time <= 0.0 {
			return Some(keys[0].value.clone());
		}

		// This time is after any keyframes -> last value.
		if relative_time(keys[keys.len() - 1].time, origin) <= time {
			return Some(keys[keys.len() - 1].value.clone());
		}

		// The time must be somewhere in between: binary search for the
		// bracketing pair (C++ low/high loop).
		let mut low = 0usize;
		let mut high = keys.len() - 1;
		let mut before: Option<(usize, usize)> = None;
		while low <= high {
			let mid = low + (high - low) / 2;
			let mid_key = &keys[mid];
			let next_key = &keys[mid + 1];

			if relative_time(mid_key.time, origin) <= time
				&& relative_time(next_key.time, origin) > time
			{
				before = Some((mid, mid + 1));
				break;
			} else if relative_time(mid_key.time, origin) < time {
				low = mid + 1;
			} else {
				high = mid - 1;
			}
		}

		let (b, a) = before?;
		let before_key = &keys[b];
		let after_key = &keys[a];

		if relative_time(before_key.time, origin) == time {
			return Some(before_key.value.clone());
		}

		if !before_key.value.can_interpolate() || before_key.interpolation == Interpolation::Hold {
			// Non-interpolable or hold: the value stays at `before` until
			// the next keyframe (C++: `after->time() > time` guaranteed here).
			return Some(before_key.value.clone());
		}

		if relative_time(after_key.time, origin) == time {
			return Some(after_key.value.clone());
		}

		if relative_time(before_key.time, origin) < time
			&& relative_time(after_key.time, origin) > time
		{
			return Some(interpolate(before_key, after_key, time, origin));
		}

		None
	}

	/// Derivative of one value component with respect to time.
	///
	/// Empty tracks return `Ok(None)`. Constant, pre-key, and post-key regions
	/// have zero derivative. An exact keyframe uses the outgoing segment, except
	/// for the last keyframe, which uses the incoming segment.
	fn derivative_at_base(
		&self,
		time: f64,
		component: usize,
	) -> Result<Option<f64>, KeyframeMathError> {
		let Some(first) = self.keys.first() else {
			return Ok(None);
		};
		component_value(first, component)?;
		if !time.is_finite() {
			return Err(KeyframeMathError::NonFiniteValue);
		}
		if self.keys.len() == 1
			|| time < 0.0
			|| time > relative_time(self.keys[self.keys.len() - 1].time, first.time)
		{
			return Ok(Some(0.0));
		}

		let last_time = relative_time(self.keys[self.keys.len() - 1].time, first.time);
		let segment = if time == last_time {
			self.keys.len() - 2
		} else {
			segment_index(&self.keys, time).ok_or(KeyframeMathError::IncompatibleValues)?
		};
		let before = &self.keys[segment];
		let after = &self.keys[segment + 1];
		let (before_value, after_value) = component_pair(before, after, component)?;
		if !before.value.can_interpolate() || before.interpolation == Interpolation::Hold {
			return Ok(Some(0.0));
		}
		let Some(timing) = bezier_timing(before, after, time, first.time)? else {
			let duration = (after.time - before.time).to_f64();
			return finite_result((after_value - before_value) / duration).map(Some);
		};
		timing.derivative(before_value, after_value).map(Some)
	}

	/// Integral of one value component over `time1..time2`.
	///
	/// Empty tracks return `Ok(None)`. Reversing the interval negates the
	/// result. Integration splits at every keyframe and uses the same Bezier
	/// time solver as [`value_at`](Self::value_at); Bezier segments integrate
	/// `y(u) * dx/du` analytically rather than by sampling.
	fn integral_base(
		&self,
		time1: f64,
		time2: f64,
		component: usize,
	) -> Result<Option<f64>, KeyframeMathError> {
		let Some(first) = self.keys.first() else {
			return Ok(None);
		};
		component_value(first, component)?;
		if !time1.is_finite() || !time2.is_finite() {
			return Err(KeyframeMathError::NonFiniteValue);
		}
		if time1 == time2 {
			return Ok(Some(0.0));
		}
		if time2 < time1 {
			return self
				.integral_base(time2, time1, component)
				.map(|result| result.map(|value| -value));
		}

		let last = &self.keys[self.keys.len() - 1];
		let first_time = 0.0;
		let last_time = relative_time(last.time, first.time);
		let mut cursor = time1;
		let mut total = 0.0;
		while cursor < time2 {
			if cursor < first_time {
				let end = time2.min(first_time);
				let value = component_value(first, component)?;
				total += value * (end - cursor);
				cursor = end;
				continue;
			}
			if cursor >= last_time {
				let value = component_value(last, component)?;
				total += value * (time2 - cursor);
				break;
			}

			let segment =
				segment_index(&self.keys, cursor).ok_or(KeyframeMathError::IncompatibleValues)?;
			let before = &self.keys[segment];
			let after = &self.keys[segment + 1];
			let end = time2.min(relative_time(after.time, first.time));
			total += integrate_segment(before, after, cursor, end, component, first.time)?;
			cursor = end;
		}
		finite_result(total).map(Some)
	}

	/// Interpolated value at `time`, including configured pre/post extrapolation.
	pub fn value_at(&self, time: Rational) -> Option<NodeValue> {
		if self.keys.is_empty() || time.is_nan() {
			return None;
		}
		let mapping = self.map_time(time)?;
		let value = self.value_at_base(mapping.time)?;
		if !mapping.relative || mapping.cycles == 0 {
			return Some(value);
		}
		let declared = value.value_type();
		if let NodeValue::Int(current) = &value {
			let (NodeValue::Int(first), NodeValue::Int(last)) =
				(&self.keys[0].value, &self.keys[self.keys.len() - 1].value)
			else {
				return None;
			};
			let delta = *last as i128 - *first as i128;
			let offset = delta.checked_mul(mapping.cycles)?;
			let value = (*current as i128).checked_add(offset)?;
			return i64::try_from(value).ok().map(NodeValue::Int);
		}
		let components = value.split_into_tracks(declared);
		let mut offset_components = Vec::with_capacity(components.len());
		for (index, component) in components.iter().enumerate() {
			let offset = self.relative_offset(mapping.cycles, index).ok()?;
			offset_components.push(offset_component(component, offset)?);
		}
		Some(NodeValue::combine_tracks(&offset_components, declared))
	}

	/// Derivative of one component, including ping-pong direction changes.
	pub fn derivative_at(
		&self,
		time: Rational,
		component: usize,
	) -> Result<Option<f64>, KeyframeMathError> {
		let Some(first) = self.keys.first() else {
			return Ok(None);
		};
		if time.is_nan() {
			return Err(KeyframeMathError::NonFiniteValue);
		}
		component_value(first, component)?;
		let mapping = self
			.map_time(time)
			.ok_or(KeyframeMathError::NonFiniteValue)?;
		if mapping.direction == 0 {
			return Ok(Some(0.0));
		}
		let derivative = self.derivative_at_base(mapping.time, component)?;
		Ok(derivative.map(|value| value * mapping.direction as f64))
	}

	/// Integral of one component, split at base-track and extrapolation cycle boundaries.
	pub fn integral(
		&self,
		time1: Rational,
		time2: Rational,
		component: usize,
	) -> Result<Option<f64>, KeyframeMathError> {
		let Some(first) = self.keys.first() else {
			return Ok(None);
		};
		if time1.is_nan() || time2.is_nan() {
			return Err(KeyframeMathError::NonFiniteValue);
		}
		component_value(first, component)?;
		if time1 == time2 {
			return Ok(Some(0.0));
		}
		if time2 < time1 {
			return self
				.integral(time2, time1, component)
				.map(|result| result.map(|value| -value));
		}
		if self.keys.len() < 2
			|| (self.behavior.pre == ExtrapolationMode::Hold
				&& self.behavior.post == ExtrapolationMode::Hold)
		{
			return self.integral_base(
				relative_time(time1, first.time),
				relative_time(time2, first.time),
				component,
			);
		}

		let last = &self.keys[self.keys.len() - 1];
		let mut total = 0.0;
		if time1 < first.time {
			total += self.integrate_extrapolated(
				time1,
				time2.min(first.time),
				self.behavior.pre,
				component,
			)?;
		}
		let base_start = time1.max(first.time);
		let base_end = time2.min(last.time);
		if base_start < base_end {
			if let Some(value) = self.integral_base(
				relative_time(base_start, first.time),
				relative_time(base_end, first.time),
				component,
			)? {
				total += value;
			}
		}
		if time2 > last.time {
			total += self.integrate_extrapolated(
				last.time.max(time1),
				time2,
				self.behavior.post,
				component,
			)?;
		}
		finite_result(total).map(Some)
	}

	fn relative_offset(&self, cycles: i128, component: usize) -> Result<f64, KeyframeMathError> {
		let first = &self.keys[0];
		let last = &self.keys[self.keys.len() - 1];
		let delta = component_value(last, component)? - component_value(first, component)?;
		finite_result(delta * cycles as f64)
	}

	fn map_time(&self, time: Rational) -> Option<TimeMapping> {
		let first = &self.keys[0];
		let last = &self.keys[self.keys.len() - 1];
		if self.keys.len() < 2 || (time >= first.time && time <= last.time) {
			return Some(TimeMapping {
				time: relative_time(time, first.time),
				direction: 1,
				cycles: 0,
				relative: false,
			});
		}
		let (mode, boundary) = if time < first.time {
			(self.behavior.pre, first)
		} else {
			(self.behavior.post, last)
		};
		match mode {
			ExtrapolationMode::Hold => Some(TimeMapping {
				time: relative_time(boundary.time, first.time),
				direction: 0,
				cycles: 0,
				relative: false,
			}),
			ExtrapolationMode::Loop => {
				let position = cycle_position(time, first.time, last.time, 1)?;
				Some(TimeMapping {
					time: loop_time(first.time, last.time, position.phase()),
					direction: 1,
					cycles: position.cycles,
					relative: false,
				})
			}
			ExtrapolationMode::PingPong => {
				let position = cycle_position(time, first.time, last.time, 2)?;
				let forward = position.remainder <= position.denominator - position.remainder;
				let phase = 2.0 * position.phase();
				if forward {
					Some(TimeMapping {
						time: loop_time(first.time, last.time, phase),
						direction: 1,
						cycles: 0,
						relative: false,
					})
				} else {
					Some(TimeMapping {
						time: loop_time(first.time, last.time, 2.0 - phase),
						direction: -1,
						cycles: 0,
						relative: false,
					})
				}
			}
			ExtrapolationMode::Relative => {
				let position = cycle_position(time, first.time, last.time, 1)?;
				Some(TimeMapping {
					time: loop_time(first.time, last.time, position.phase()),
					direction: 1,
					cycles: position.cycles,
					relative: true,
				})
			}
		}
	}

	fn integrate_extrapolated(
		&self,
		start: Rational,
		end: Rational,
		mode: ExtrapolationMode,
		component: usize,
	) -> Result<f64, KeyframeMathError> {
		if start >= end {
			return Ok(0.0);
		}
		let first = &self.keys[0];
		let last = &self.keys[self.keys.len() - 1];
		if mode == ExtrapolationMode::Hold {
			let key = if start < first.time { first } else { last };
			return finite_result(
				component_value(key, component)? * (end.to_f64() - start.to_f64()),
			);
		}
		let total = if mode == ExtrapolationMode::PingPong {
			self.integrate_ping_pong(start, end, component)?
		} else {
			self.integrate_repeating(start, end, component, mode == ExtrapolationMode::Relative)?
		};
		finite_result(total)
	}

	fn base_area(&self, component: usize) -> Result<f64, KeyframeMathError> {
		self.integral_base(
			0.0,
			relative_time(self.keys[self.keys.len() - 1].time, self.keys[0].time),
			component,
		)?
		.ok_or(KeyframeMathError::IncompatibleValues)
	}

	fn integrate_repeating(
		&self,
		start: Rational,
		end: Rational,
		component: usize,
		relative: bool,
	) -> Result<f64, KeyframeMathError> {
		let first = self.keys[0].time;
		let last = self.keys[self.keys.len() - 1].time;
		let first_f64 = 0.0;
		let last_f64 = (last - first).to_f64();
		let start_position =
			cycle_position(start, first, last, 1).ok_or(KeyframeMathError::NonFiniteValue)?;
		let end_position =
			cycle_position(end, first, last, 1).ok_or(KeyframeMathError::NonFiniteValue)?;
		let start_time = loop_time(first, last, start_position.phase());
		let end_time = loop_time(first, last, end_position.phase());
		let base_area = self.base_area(component)?;
		let delta = if relative {
			component_value(&self.keys[self.keys.len() - 1], component)?
				- component_value(&self.keys[0], component)?
		} else {
			0.0
		};
		let period = last_f64 - first_f64;
		if start_position.cycles == end_position.cycles {
			let area = self
				.integral_base(start_time, end_time, component)?
				.ok_or(KeyframeMathError::IncompatibleValues)?;
			let duration = (end_position.phase() - start_position.phase()) * period;
			let offset = start_position.cycles as f64 * delta * duration;
			return finite_result(area + offset);
		}

		let start_tail = self
			.integral_base(start_time, last_f64, component)?
			.ok_or(KeyframeMathError::IncompatibleValues)?
			+ start_position.cycles as f64 * delta * (last_f64 - start_time);
		let end_head = self
			.integral_base(first_f64, end_time, component)?
			.ok_or(KeyframeMathError::IncompatibleValues)?
			+ end_position.cycles as f64 * delta * (end_time - first_f64);
		let full_cycles = end_position.cycles - start_position.cycles - 1;
		let cycle_sum =
			full_cycles as f64 * (start_position.cycles + end_position.cycles) as f64 / 2.0;
		finite_result(
			start_tail + end_head + full_cycles as f64 * base_area + cycle_sum * delta * period,
		)
	}

	fn integrate_ping_pong(
		&self,
		start: Rational,
		end: Rational,
		component: usize,
	) -> Result<f64, KeyframeMathError> {
		let first = self.keys[0].time;
		let last = self.keys[self.keys.len() - 1].time;
		let start_position =
			cycle_position(start, first, last, 2).ok_or(KeyframeMathError::NonFiniteValue)?;
		let end_position =
			cycle_position(end, first, last, 2).ok_or(KeyframeMathError::NonFiniteValue)?;
		let base_area = self.base_area(component)?;
		if start_position.cycles == end_position.cycles {
			return self.integrate_ping_phase(
				2.0 * start_position.phase(),
				2.0 * end_position.phase(),
				component,
			);
		}
		let start_tail = self.integrate_ping_phase(2.0 * start_position.phase(), 2.0, component)?;
		let end_head = self.integrate_ping_phase(0.0, 2.0 * end_position.phase(), component)?;
		let full_cycles = end_position.cycles - start_position.cycles - 1;
		finite_result(start_tail + end_head + 2.0 * full_cycles as f64 * base_area)
	}

	fn integrate_ping_phase(
		&self,
		start: f64,
		end: f64,
		component: usize,
	) -> Result<f64, KeyframeMathError> {
		if start >= end {
			return Ok(0.0);
		}
		let first = self.keys[0].time;
		let last = self.keys[self.keys.len() - 1].time;
		if start < 1.0 && end > 1.0 {
			return finite_result(
				self.integrate_ping_phase(start, 1.0, component)?
					+ self.integrate_ping_phase(1.0, end, component)?,
			);
		}
		let (start_time, end_time) = if end <= 1.0 {
			(loop_time(first, last, start), loop_time(first, last, end))
		} else {
			(
				loop_time(first, last, 2.0 - end),
				loop_time(first, last, 2.0 - start),
			)
		};
		self.integral_base(start_time, end_time, component)?
			.ok_or(KeyframeMathError::IncompatibleValues)
	}

	/// Sorted keyframes view.
	pub fn keys(&self) -> &[Keyframe] {
		&self.keys
	}
}

#[derive(Clone, Copy)]
struct TimeMapping {
	time: f64,
	direction: i32,
	cycles: i128,
	relative: bool,
}

#[derive(Clone, Copy)]
struct CyclePosition {
	cycles: i128,
	remainder: i128,
	denominator: i128,
}

fn relative_time(time: Rational, origin: Rational) -> f64 {
	(time - origin).to_f64()
}

impl CyclePosition {
	fn phase(self) -> f64 {
		self.remainder as f64 / self.denominator as f64
	}
}

fn cycle_position(
	time: Rational,
	first: Rational,
	last: Rational,
	periods: i128,
) -> Option<CyclePosition> {
	if time.is_nan() || first.is_nan() || last.is_nan() || periods <= 0 {
		return None;
	}
	let first_num = first.numerator() as i128;
	let first_den = first.denominator() as i128;
	let time_num = time.numerator() as i128;
	let time_den = time.denominator() as i128;
	let period_num = (last.numerator() as i128 * first_den
		- first_num * last.denominator() as i128)
		.checked_mul(periods)?;
	let delta_num = time_num * first_den - first_num * time_den;
	let numerator = delta_num.checked_mul(last.denominator() as i128)?;
	let denominator = time_den.checked_mul(period_num)?;
	if denominator <= 0 {
		return None;
	}
	Some(CyclePosition {
		cycles: numerator.div_euclid(denominator),
		remainder: numerator.rem_euclid(denominator),
		denominator,
	})
}

fn loop_time(first: Rational, last: Rational, phase: f64) -> f64 {
	let period = (last - first).to_f64();
	if phase <= 0.0 {
		0.0
	} else if phase >= 1.0 {
		period
	} else {
		period * phase
	}
}

fn offset_component(value: &NodeValue, offset: f64) -> Option<NodeValue> {
	let result = match value {
		NodeValue::Float(current) => NodeValue::Float(current + offset),
		NodeValue::Int(current) => {
			if !offset.is_finite() || offset < i64::MIN as f64 || offset >= -(i64::MIN as f64) {
				return None;
			}
			return current.checked_add(offset as i64).map(NodeValue::Int);
		}
		NodeValue::Rational(current) => {
			NodeValue::Rational(Rational::from_double(current.to_f64() + offset))
		}
		other => other.with_scalar(other.value_type(), other.to_double() + offset),
	};
	result.to_double().is_finite().then_some(result)
}

fn finite_result(value: f64) -> Result<f64, KeyframeMathError> {
	if value.is_finite() {
		Ok(value)
	} else {
		Err(KeyframeMathError::NonFiniteValue)
	}
}

fn component_value(key: &Keyframe, component: usize) -> Result<f64, KeyframeMathError> {
	let declared = key.value.value_type();
	let values = key.value.split_into_tracks(declared);
	let value = values
		.get(component)
		.ok_or(KeyframeMathError::InvalidComponent)?
		.to_double();
	finite_result(value)
}

fn component_pair(
	before: &Keyframe,
	after: &Keyframe,
	component: usize,
) -> Result<(f64, f64), KeyframeMathError> {
	if before.value.value_type() != after.value.value_type() {
		return Err(KeyframeMathError::IncompatibleValues);
	}
	Ok((
		component_value(before, component)?,
		component_value(after, component)?,
	))
}

fn segment_index(keys: &[Keyframe], time: f64) -> Option<usize> {
	let origin = keys.first()?.time;
	if keys.len() < 2
		|| !time.is_finite()
		|| time < 0.0
		|| time >= relative_time(keys[keys.len() - 1].time, origin)
	{
		return None;
	}
	match keys.binary_search_by(|key| {
		relative_time(key.time, origin)
			.partial_cmp(&time)
			.unwrap_or(std::cmp::Ordering::Less)
	}) {
		Ok(index) => Some(index),
		Err(insertion) => insertion.checked_sub(1),
	}
}

#[derive(Clone, Copy)]
enum BezierTiming {
	Cubic {
		parameter: f64,
		time_controls: [f64; 4],
		before_y_offset: f64,
		after_y_offset: f64,
	},
	Quadratic {
		parameter: f64,
		time_controls: [f64; 3],
		y_offset: f64,
		before_control: bool,
	},
}

impl BezierTiming {
	fn parameter(self) -> f64 {
		match self {
			Self::Cubic { parameter, .. } | Self::Quadratic { parameter, .. } => parameter,
		}
	}

	fn validate(self) -> Result<(), KeyframeMathError> {
		match self {
			Self::Cubic {
				parameter,
				time_controls,
				before_y_offset,
				after_y_offset,
			} => {
				for value in
					time_controls
						.into_iter()
						.chain([parameter, before_y_offset, after_y_offset])
				{
					finite_result(value)?;
				}
			}
			Self::Quadratic {
				parameter,
				time_controls,
				y_offset,
				..
			} => {
				for value in time_controls.into_iter().chain([parameter, y_offset]) {
					finite_result(value)?;
				}
			}
		}
		Ok(())
	}

	fn value(self, before_value: f64, after_value: f64) -> f64 {
		match self {
			Self::Cubic {
				parameter,
				before_y_offset,
				after_y_offset,
				..
			} => cubic_tto_y(
				before_value,
				before_value + before_y_offset,
				after_value + after_y_offset,
				after_value,
				parameter,
			),
			Self::Quadratic {
				parameter,
				y_offset,
				before_control,
				..
			} => {
				let control = if before_control {
					before_value + y_offset
				} else {
					after_value + y_offset
				};
				quadratic_tto_y(before_value, control, after_value, parameter)
			}
		}
	}

	fn derivative(self, before_value: f64, after_value: f64) -> Result<f64, KeyframeMathError> {
		self.validate()?;
		finite_result(before_value)?;
		finite_result(after_value)?;
		let parameter = self.parameter();
		let (time_controls, value_controls): (Vec<f64>, Vec<f64>) = match self {
			Self::Cubic {
				time_controls,
				before_y_offset,
				after_y_offset,
				..
			} => (
				time_controls.to_vec(),
				vec![
					before_value,
					before_value + before_y_offset,
					after_value + after_y_offset,
					after_value,
				],
			),
			Self::Quadratic {
				time_controls,
				y_offset,
				before_control,
				..
			} => {
				let control = if before_control {
					before_value + y_offset
				} else {
					after_value + y_offset
				};
				(
					time_controls.to_vec(),
					vec![before_value, control, after_value],
				)
			}
		};
		for order in 1..time_controls.len() {
			let time_derivative = bezier_derivative_at(&time_controls, parameter, order);
			let value_derivative = bezier_derivative_at(&value_controls, parameter, order);
			let time_tolerance =
				(time_controls[time_controls.len() - 1] - time_controls[0]).abs() * 1e-9;
			let value_tolerance = value_controls
				.iter()
				.fold(0.0_f64, |scale, value| scale.max(value.abs()))
				* 1e-9;
			if time_derivative.abs() > time_tolerance {
				return finite_result(value_derivative / time_derivative);
			}
			if value_derivative.abs() > value_tolerance {
				return Err(KeyframeMathError::SingularDerivative);
			}
		}
		Ok(0.0)
	}

	fn integral_to(
		self,
		end: Self,
		before_value: f64,
		after_value: f64,
	) -> Result<f64, KeyframeMathError> {
		self.validate()?;
		end.validate()?;
		let start_parameter = self.parameter();
		let end_parameter = end.parameter();
		match self {
			Self::Cubic {
				time_controls,
				before_y_offset,
				after_y_offset,
				..
			} => integrate_bezier_y_dx(
				&time_controls,
				&[
					before_value,
					before_value + before_y_offset,
					after_value + after_y_offset,
					after_value,
				],
				start_parameter,
				end_parameter,
			),
			Self::Quadratic {
				time_controls,
				y_offset,
				before_control,
				..
			} => {
				let control = if before_control {
					before_value + y_offset
				} else {
					after_value + y_offset
				};
				integrate_bezier_y_dx(
					&time_controls,
					&[before_value, control, after_value],
					start_parameter,
					end_parameter,
				)
			}
		}
	}
}

fn bezier_timing(
	before: &Keyframe,
	after: &Keyframe,
	time: f64,
	origin: Rational,
) -> Result<Option<BezierTiming>, KeyframeMathError> {
	let both_bezier = before.interpolation == Interpolation::Bezier
		&& after.interpolation == Interpolation::Bezier;
	let one_bezier = before.interpolation == Interpolation::Bezier
		|| after.interpolation == Interpolation::Bezier;
	if !one_bezier {
		return Ok(None);
	}
	if before.interpolation == Interpolation::Bezier {
		finite_result(before.bezier_out.0)?;
	}
	if after.interpolation == Interpolation::Bezier {
		finite_result(after.bezier_in.0)?;
	}

	let start_time = relative_time(before.time, origin);
	let duration = (after.time - before.time).to_f64();
	finite_result(start_time)?;
	finite_result(duration)?;
	if duration <= 0.0 {
		return Err(KeyframeMathError::NonMonotonicTime);
	}
	let progress = (time - start_time) / duration;

	if both_bezier {
		let (out_x, out_y) = valid_bezier_out(before, after.time);
		let (in_x, in_y) = valid_bezier_in(after, before.time);
		let normalized_controls = [0.0, out_x / duration, 1.0 + in_x / duration, 1.0];
		for value in normalized_controls
			.into_iter()
			.chain([out_y, in_y, progress])
		{
			finite_result(value)?;
		}
		if !(0.0..=1.0).contains(&normalized_controls[1])
			|| !(0.0..=1.0).contains(&normalized_controls[2])
		{
			return Err(KeyframeMathError::NonMonotonicTime);
		}
		let time_controls = [0.0, out_x, duration + in_x, duration];
		let parameter = if time == start_time {
			0.0
		} else if time == start_time + duration {
			1.0
		} else {
			cubic_xto_t(
				progress,
				normalized_controls[0],
				normalized_controls[1],
				normalized_controls[2],
				normalized_controls[3],
			)
		};
		Ok(Some(BezierTiming::Cubic {
			parameter,
			time_controls,
			before_y_offset: out_y,
			after_y_offset: in_y,
		}))
	} else {
		let before_control = before.interpolation == Interpolation::Bezier;
		let (x_offset, y_offset) = if before_control {
			valid_bezier_out(before, after.time)
		} else {
			valid_bezier_in(after, before.time)
		};
		let control_time = if before_control {
			x_offset
		} else {
			duration + x_offset
		};
		let time_controls = [0.0, control_time, duration];
		let normalized_control = control_time / duration;
		for value in [normalized_control, y_offset, progress] {
			finite_result(value)?;
		}
		if !(0.0..=1.0).contains(&normalized_control) {
			return Err(KeyframeMathError::NonMonotonicTime);
		}
		let parameter = if time == start_time {
			0.0
		} else if time == start_time + duration {
			1.0
		} else {
			quadratic_xto_t(progress, 0.0, normalized_control, 1.0)
		};
		Ok(Some(BezierTiming::Quadratic {
			parameter,
			time_controls,
			y_offset,
			before_control,
		}))
	}
}

fn integrate_segment(
	before: &Keyframe,
	after: &Keyframe,
	start: f64,
	end: f64,
	component: usize,
	origin: Rational,
) -> Result<f64, KeyframeMathError> {
	let (before_value, after_value) = component_pair(before, after, component)?;
	let duration = end - start;
	if !before.value.can_interpolate() || before.interpolation == Interpolation::Hold {
		return finite_result(before_value * duration);
	}

	let Some(start_timing) = bezier_timing(before, after, start, origin)? else {
		let segment_duration = (after.time - before.time).to_f64();
		let slope = (after_value - before_value) / segment_duration;
		let start_value = before_value + slope * (start - relative_time(before.time, origin));
		return finite_result(start_value * duration + 0.5 * slope * duration * duration);
	};
	let end_timing =
		bezier_timing(before, after, end, origin)?.expect("same segment remains Bezier");
	start_timing.integral_to(end_timing, before_value, after_value)
}

fn bezier_derivative_at(controls: &[f64], parameter: f64, order: usize) -> f64 {
	let mut controls = controls.to_vec();
	for _ in 0..order {
		let degree = controls.len() - 1;
		controls = controls
			.windows(2)
			.map(|pair| degree as f64 * (pair[1] - pair[0]))
			.collect();
	}
	while controls.len() > 1 {
		controls = controls
			.windows(2)
			.map(|pair| pair[0] + parameter * (pair[1] - pair[0]))
			.collect();
	}
	controls[0]
}

fn binomial(total: usize, chosen: usize) -> f64 {
	if chosen > total {
		return 0.0;
	}
	let chosen = chosen.min(total - chosen);
	let mut result = 1.0;
	for index in 1..=chosen {
		result = result * (total + 1 - index) as f64 / index as f64;
	}
	result
}

fn bezier_power_coefficients(controls: &[f64]) -> [f64; 7] {
	let mut power = [0.0; 7];
	let degree = controls.len() - 1;
	for (index, control) in controls.iter().enumerate() {
		for offset in 0..=(degree - index) {
			let mut coefficient =
				control * binomial(degree, index) * binomial(degree - index, offset);
			if offset % 2 == 1 {
				coefficient = -coefficient;
			}
			power[index + offset] += coefficient;
		}
	}
	power
}

fn integrate_bezier_y_dx(
	time_controls: &[f64],
	value_controls: &[f64],
	start: f64,
	end: f64,
) -> Result<f64, KeyframeMathError> {
	let degree = time_controls.len() - 1;
	let time_derivative: Vec<f64> = time_controls
		.windows(2)
		.map(|pair| degree as f64 * (pair[1] - pair[0]))
		.collect();
	let time_power = bezier_power_coefficients(&time_derivative);
	let value_power = bezier_power_coefficients(value_controls);
	let mut product = [0.0; 7];
	for (time_index, time_coefficient) in time_power.iter().enumerate() {
		for (value_index, value_coefficient) in value_power.iter().enumerate() {
			if time_index + value_index < product.len() {
				product[time_index + value_index] += time_coefficient * value_coefficient;
			}
		}
	}
	let antiderivative = |parameter: f64| {
		product
			.iter()
			.enumerate()
			.map(|(index, coefficient)| {
				coefficient * parameter.powi(index as i32 + 1) / (index + 1) as f64
			})
			.sum::<f64>()
	};
	finite_result(antiderivative(end) - antiderivative(start))
}

/// Interpolate between two keyframes at `time` (strictly between their
/// times). Ports the C++ three-way branch: cubic bezier (both bezier),
/// quadratic bezier (one bezier), linear (both linear).
///
/// The C++ path interpolates per component track along a shared
/// parametric `t` derived from the time axis; the Rust track holds whole
/// values, so the components are split, evaluated at `t` with the shared
/// handle y-offsets, and recombined.
fn interpolate(before: &Keyframe, after: &Keyframe, time: f64, origin: Rational) -> NodeValue {
	let declared = before.value.value_type();
	let before_val = before.value.to_double();
	let after_val = after.value.to_double();

	let Ok(Some(timing)) = bezier_timing(before, after, time, origin) else {
		let period_progress =
			(time - relative_time(before.time, origin)) / (after.time - before.time).to_f64();
		return before.value.lerp(&after.value, period_progress);
	};

	if declared == ValueType::Rational {
		// Rational inputs re-quantize through from_double (C++ k_rational
		// path).
		let y = timing.value(before_val, after_val);
		return NodeValue::Rational(Rational::from_double(y));
	}

	// Split into per-component tracks, evaluate each, recombine.
	let b_tracks = before.value.split_into_tracks(declared);
	let a_tracks = after.value.split_into_tracks(declared);
	let out: Vec<NodeValue> = b_tracks
		.iter()
		.zip(a_tracks.iter())
		.map(|(bv, av)| {
			if declared == ValueType::Color
				|| declared == ValueType::Vec2
				|| declared == ValueType::Vec3
				|| declared == ValueType::Vec4
			{
				NodeValue::Float(timing.value(bv.to_double(), av.to_double()))
			} else {
				// Scalar types: the whole value is the single component.
				before
					.value
					.lerp(&after.value, 0.0)
					.with_scalar(declared, timing.value(bv.to_double(), av.to_double()))
			}
		})
		.collect();
	NodeValue::combine_tracks(&out, declared)
}

/// The keyframe's out-handle clamped so the curve never overlaps the
/// next keyframe's time (C++
/// `NodeKeyframe::valid_bezier_control_out`).
///
/// `key` supplies the handle offsets; `next_time` is the next keyframe's
/// time (the upper bound). Returns `(x_offset, y)` where `x_offset` is
/// relative to `key.time` and never reaches past `next_time`; the y offset
/// is passed through unchanged.
fn valid_bezier_out(key: &Keyframe, next_time: Rational) -> (f64, f64) {
	(
		key.bezier_out.0.min((next_time - key.time).to_f64()),
		key.bezier_out.1,
	)
}

/// The keyframe's in-handle clamped so the curve never overlaps the
/// previous keyframe's time (C++
/// `NodeKeyframe::valid_bezier_control_in`).
///
/// `key` supplies the handle offsets; `prev_time` is the previous
/// keyframe's time (the lower bound). Returns `(x_offset, y)` where
/// `x_offset` is relative to `key.time` and never reaches before
/// `prev_time`; the y offset is passed through unchanged.
fn valid_bezier_in(key: &Keyframe, prev_time: Rational) -> (f64, f64) {
	(
		key.bezier_in.0.max((prev_time - key.time).to_f64()),
		key.bezier_in.1,
	)
}

/// Bezier solver helpers (ported verbatim from
/// `core/src/oliveimpl/util/bezier.h` / `core/src/util/bezier.cpp`).

/// Cubic `x(t)` -> `t` by binary search (`calculate_t_from_x`, cubic).
fn cubic_xto_t(x: f64, a: f64, b: f64, c: f64, d: f64) -> f64 {
	// Clamp to prevent infinite loop.
	let x = x.clamp(a.min(d), a.max(d));
	calculate_t_from_x(true, x, a, b, c, d)
}

/// Quadratic `x(t)` -> `t` by binary search (`calculate_t_from_x`,
/// quadratic).
fn quadratic_xto_t(x: f64, a: f64, b: f64, c: f64) -> f64 {
	let x = x.clamp(a.min(c), a.max(c));
	calculate_t_from_x(false, x, a, b, c, 0.0)
}

/// Maximum bisection iterations in [`calculate_t_from_x`]. IEEE 754 `f64`
/// brackets collapse to 1 ULP within 53–64 halvings, so 100 guarantees
/// deterministic termination even for extreme finite control handles.
const MAX_BEZIER_BISECT_ITERS: u32 = 100;

/// Solve for the curve parameter that reaches `x`, by bisection over 0..=1
/// (the C++ `Bezier::calculate_t_from_x`).
///
/// `cubic` selects the polynomial: with `true` the four-value
/// [`cubic_tto_y`] is used; with `false` the three-value
/// [`quadratic_tto_y`] is used and `d` is ignored. `x` is the target value
/// and `a..d` the control values on that axis. Returns `t` when the bracket
/// reaches `f64` ULP resolution (`mid == bottom || mid == top`), narrows to
/// `top - bottom <= 1e-12`, or once [`MAX_BEZIER_BISECT_ITERS`] iterations
/// have elapsed.
fn calculate_t_from_x(cubic: bool, x: f64, a: f64, b: f64, c: f64, d: f64) -> f64 {
	let mut bottom = 0.0;
	let mut top = 1.0;

	for _ in 0..MAX_BEZIER_BISECT_ITERS {
		if bottom == top {
			return bottom;
		}

		let mid = (bottom + top) * 0.5;
		if mid == bottom || mid == top || top - bottom <= 1e-12 {
			return mid;
		}
		let test = if cubic {
			cubic_tto_y(a, b, c, d, mid)
		} else {
			quadratic_tto_y(a, b, c, mid)
		};

		if x > test {
			bottom = mid;
		} else {
			top = mid;
		}
	}

	(bottom + top) * 0.5
}

/// Evaluate the quadratic Bezier `y` at parameter `t`:
/// `(1-t)^2*a + 2*(1-t)*t*b + t^2*c`.
///
/// `a` and `c` are the endpoints' y values, `b` the control point's; `t` is
/// the curve parameter (0..=1; not clamped here). Used by
/// [`calculate_t_from_x`] and by the single-sided bezier branches of the
/// keyframe interpolation.
fn quadratic_tto_y(a: f64, b: f64, c: f64, t: f64) -> f64 {
	(1.0 - t).powi(2) * a + 2.0 * (1.0 - t) * t * b + t.powi(2) * c
}

/// Evaluate the cubic Bezier `y` at parameter `t`:
/// `(1-t)^3*a + 3*(1-t)^2*t*b + 3*(1-t)*t^2*c + t^3*d`.
///
/// `a` and `d` are the endpoints' y values, `b` and `c` the control points';
/// `t` is the curve parameter (0..=1; not clamped here). Used by
/// [`calculate_t_from_x`] and by the cubic branch of the keyframe
/// interpolation.
fn cubic_tto_y(a: f64, b: f64, c: f64, d: f64, t: f64) -> f64 {
	(1.0 - t).powi(3) * a
		+ 3.0 * (1.0 - t).powi(2) * t * b
		+ 3.0 * (1.0 - t) * t.powi(2) * c
		+ t.powi(3) * d
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn linear_to_bezier_uses_after_bezier_in_y() {
		// (0, 0) Linear -> (1, 1) Bezier with bezier_in = (-0.5, -0.25):
		// Control point is (x_cp, y_cp) = (1 - 0.5, 1 - 0.25) = (0.5, 0.75).
		// Quadratic x(t) = (1 - t)^2 * 0 + 2(1 - t)t * 0.5 + t^2 * 1 = t, so t == time.
		// Analytical y(t) = 2(1 - t)t * 0.75 + t^2:
		//   t = 0.25 -> 0.34375
		//   t = 0.50 -> 0.625
		//   t = 0.75 -> 0.84375
		let mut track = KeyframeTrack::new();
		track.set_key(Keyframe {
			time: Rational::new(0, 1),
			value: NodeValue::Float(0.0),
			interpolation: Interpolation::Linear,
			bezier_in: (0.0, 0.0),
			bezier_out: (0.0, 0.0),
		});
		track.set_key(Keyframe {
			time: Rational::new(1, 1),
			value: NodeValue::Float(1.0),
			interpolation: Interpolation::Bezier,
			bezier_in: (-0.5, -0.25),
			bezier_out: (0.0, 0.0),
		});

		for (time, expected) in [
			(Rational::new(1, 4), 0.34375),
			(Rational::new(1, 2), 0.625),
			(Rational::new(3, 4), 0.84375),
		] {
			let got = track
				.value_at(time)
				.expect("interpolated value")
				.to_double();
			assert!(
				(got - expected).abs() < 1e-6,
				"Linear->Bezier at {}: got {got}, expected {expected}",
				time.to_display_string()
			);
		}
	}

	#[test]
	fn extreme_finite_bezier_handles_terminate_with_finite_values() {
		// Bezier -> Linear with extreme negative out_x previously looped forever
		// once bottom/top reached adjacent f64 ULPs with |test - x| >= 1e-6.
		let mut out_extreme = KeyframeTrack::new();
		out_extreme.set_key(Keyframe {
			time: Rational::new(0, 1),
			value: NodeValue::Float(0.0),
			interpolation: Interpolation::Bezier,
			bezier_in: (0.0, 0.0),
			bezier_out: (-1e20, 0.0),
		});
		out_extreme.set_key(Keyframe {
			time: Rational::new(1, 1),
			value: NodeValue::Float(1.0),
			interpolation: Interpolation::Linear,
			bezier_in: (0.0, 0.0),
			bezier_out: (0.0, 0.0),
		});
		let val = out_extreme
			.value_at(Rational::new(1, 48_000))
			.expect("bezier->linear value")
			.to_double();
		assert!(val.is_finite(), "expected finite value, got {val}");

		// Linear -> Bezier with extreme positive in_x.
		let mut in_extreme = KeyframeTrack::new();
		in_extreme.set_key(Keyframe {
			time: Rational::new(0, 1),
			value: NodeValue::Float(0.0),
			interpolation: Interpolation::Linear,
			bezier_in: (0.0, 0.0),
			bezier_out: (0.0, 0.0),
		});
		in_extreme.set_key(Keyframe {
			time: Rational::new(1, 1),
			value: NodeValue::Float(1.0),
			interpolation: Interpolation::Bezier,
			bezier_in: (1e20, 0.0),
			bezier_out: (0.0, 0.0),
		});
		let val = in_extreme
			.value_at(Rational::new(47_999, 48_000))
			.expect("linear->bezier value")
			.to_double();
		assert!(val.is_finite(), "expected finite value, got {val}");

		// Cubic Bezier with extreme handles on both sides.
		let mut both_extreme = KeyframeTrack::new();
		both_extreme.set_key(Keyframe {
			time: Rational::new(0, 1),
			value: NodeValue::Float(0.2),
			interpolation: Interpolation::Bezier,
			bezier_in: (0.0, 0.0),
			bezier_out: (-1e20, 10.0),
		});
		both_extreme.set_key(Keyframe {
			time: Rational::new(1, 1),
			value: NodeValue::Float(0.8),
			interpolation: Interpolation::Bezier,
			bezier_in: (1e20, -10.0),
			bezier_out: (0.0, 0.0),
		});
		for time in [Rational::new(1, 48_000), Rational::new(1, 2)] {
			let val = both_extreme
				.value_at(time)
				.expect("cubic extreme value")
				.to_double();
			assert!(val.is_finite(), "expected finite cubic value, got {val}");
		}
	}
}
