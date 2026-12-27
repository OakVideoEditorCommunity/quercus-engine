//! Only flatten animated cubics when a geometric operator needs a polyline.
use super::*;
use i_overlay::{
	core::{fill_rule::FillRule, overlay_rule::OverlayRule},
	float::single::SingleFloatOverlay,
	mesh::{outline::offset::OutlineOffset, style::OutlineStyle},
};
use tiny_skia::{Path, PathBuilder, PathSegment, Transform};

type P = [f32; 2];
type Line = (Vec<P>, bool);
#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Op {
	Trim,
	Repeat,
	Union,
	Subtract,
	Intersect,
	Xor,
	Offset,
	Round,
	Wiggle,
	Pucker,
	Twist,
	ZigZag,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Operator {
	kind: Op,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	keys: Vec<Point>,
	#[serde(skip)]
	curve: KeyframeTrack,
	amount: f32,
	#[serde(default)]
	speed: f32,
	#[serde(default)]
	x: f32,
	#[serde(default)]
	y: f32,
	#[serde(default)]
	count: u32,
}
fn lerp(a: P, b: P, t: f32) -> P {
	[a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}
fn dist(a: P, b: P) -> f32 {
	(a[0] - b[0]).hypot(a[1] - b[1])
}
fn flatten(path: &Path) -> Vec<Line> {
	let mut lines = vec![];
	let mut v = vec![];
	for seg in path.segments() {
		match seg {
			PathSegment::MoveTo(p) => {
				if !v.is_empty() {
					lines.push((std::mem::take(&mut v), false));
				}
				v.push([p.x, p.y]);
			}
			PathSegment::LineTo(p) => v.push([p.x, p.y]),
			PathSegment::CubicTo(b, c, d) => {
				let a = *v.last().unwrap();
				let b = [b.x, b.y];
				let c = [c.x, c.y];
				let d = [d.x, d.y];
				let steps = if a == b && c == d {
					1
				} else {
					((dist(a, b) + dist(b, c) + dist(c, d)).sqrt().ceil() as usize).clamp(4, 64)
				};
				for i in 1..=steps {
					let t = i as f32 / steps as f32;
					let m = lerp(b, c, t);
					v.push(lerp(
						lerp(lerp(a, b, t), m, t),
						lerp(m, lerp(c, d, t), t),
						t,
					));
				}
			}
			PathSegment::Close => {
				if v.first() == v.last() {
					v.pop();
				}
				lines.push((std::mem::take(&mut v), true));
			}
			PathSegment::QuadTo(..) => unreachable!("source contours are cubic"),
		}
	}
	if !v.is_empty() {
		lines.push((v, false));
	}
	lines.retain(|(v, _)| v.len() >= 2);
	lines
}
fn trim(v: &[P], closed: bool, start: f32, end: f32) -> Vec<P> {
	let pairs = v
		.iter()
		.copied()
		.zip(v.iter().cycle().skip(1).copied())
		.take(v.len() - usize::from(!closed));
	let total = pairs.clone().map(|(a, b)| dist(a, b)).sum::<f32>();
	let lo = total * start.clamp(0., 100.) / 100.;
	let hi = total * end.clamp(0., 100.) / 100.;
	let mut out = vec![];
	let mut pos = 0.;
	for (a, b) in pairs {
		let len = dist(a, b);
		if len > 0. && pos < hi && pos + len > lo && hi > lo {
			if out.is_empty() {
				out.push(lerp(a, b, ((lo - pos) / len).max(0.)));
			}
			out.push(lerp(a, b, ((hi - pos) / len).min(1.)));
		}
		pos += len;
	}
	out
}
impl Operator {
	pub fn prepare(&mut self) -> Result<(), &'static str> {
		compile_keys(&mut self.curve, std::mem::take(&mut self.keys))
	}
	pub fn valid(&self) -> bool {
		self.count <= 128
			&& [self.amount, self.speed, self.x, self.y]
				.iter()
				.all(|x| x.is_finite() && x.abs() <= 100000.)
	}
	fn apply(&self, lines: &mut Vec<Line>, at: Rational) -> Result<(), &'static str> {
		let time = at.to_f64() as f32;
		let base = match self.curve.value_at(at) {
			Some(NodeValue::Float(v)) => v as f32,
			None => self.amount,
			_ => return Err("invalid operator curve"),
		};
		let amount = if matches!(self.kind, Op::Wiggle) {
			base
		} else {
			base + self.speed * time
		};
		let count = self.count.clamp(1, 128) as usize;
		let len = lines.iter().map(|l| l.0.len()).sum::<usize>();
		let growth = match self.kind {
			Op::Repeat => count,
			Op::ZigZag => count + 1,
			Op::Round => 9,
			_ => 1,
		};
		if len * growth > 200000 || amount.abs() > 1e7 {
			return Err("shape operator limit");
		}
		match self.kind {
			Op::Repeat => {
				let src = std::mem::take(lines);
				for i in 0..count {
					let n = i as f32;
					let (s, c) = (amount * n).to_radians().sin_cos();
					let tr = Transform::from_row(c, s, -s, c, self.x * n, self.y * n);
					for (v, closed) in &src {
						let mut copy = v.clone();
						for p in &mut copy {
							let mut pt = tiny_skia::Point::from_xy(p[0], p[1]);
							tr.map_point(&mut pt);
							*p = [pt.x, pt.y];
						}
						lines.push((copy, *closed));
					}
				}
			}
			Op::Union | Op::Subtract | Op::Intersect | Op::Xor | Op::Offset => {
				if lines.iter().any(|(v, c)| !*c || v.len() < 3) {
					return Err("boolean and offset require closed contours");
				}
				let mut paths: Vec<_> = std::mem::take(lines).into_iter().map(|l| l.0).collect();
				if paths.is_empty() {
					return Ok(());
				}
				let rule = match self.kind {
					Op::Subtract => OverlayRule::Difference,
					Op::Intersect => OverlayRule::Intersect,
					Op::Xor => OverlayRule::Xor,
					_ => OverlayRule::Union,
				};
				let shapes = if matches!(self.kind, Op::Offset) {
					let oriented =
						paths.overlay(&Vec::<P>::new(), OverlayRule::Subject, FillRule::EvenOdd);
					oriented.outline(&OutlineStyle::new(amount))
				} else {
					if paths.len() > 256 {
						return Err("boolean contour limit");
					}
					let first = paths.remove(0);
					paths.into_iter().fold(vec![vec![first]], |a, b| {
						a.overlay(&b, rule, FillRule::EvenOdd)
					})
				};
				lines.extend(shapes.into_iter().flatten().map(|v| (v, true)));
			}
			_ => {
				for (v, closed) in lines.iter_mut() {
					let n = v.len();
					let mut next = vec![];
					if matches!(self.kind, Op::Trim) {
						*v = trim(v, *closed, self.x, amount);
						*closed = false;
						continue;
					}
					let center = [self.x, self.y];
					for i in 0..n {
						let a = v[(i + n - 1) % n];
						let p = v[i];
						let b = v[(i + 1) % n];
						let x = p[0] - center[0];
						let y = p[1] - center[1];
						match self.kind {
							Op::Round if *closed || i > 0 && i + 1 < n => {
								let cut = |q| {
									lerp(p, q, (amount.max(0.) / dist(p, q).max(1e-6)).min(0.5))
								};
								for j in 0..=8 {
									let t = j as f32 / 8.;
									next.push(lerp(lerp(cut(a), p, t), lerp(p, cut(b), t), t));
								}
							}
							Op::ZigZag => {
								next.push(p);
								if *closed || i + 1 < n {
									let k = amount / dist(p, b).max(1e-6);
									for j in 1..=count {
										let q = lerp(p, b, j as f32 / (count + 1) as f32);
										let d = if j % 2 == 0 { k } else { -k };
										next.push([
											q[0] - (b[1] - p[1]) * d,
											q[1] + (b[0] - p[0]) * d,
										]);
									}
								}
							}
							Op::Pucker => next.push(lerp(
								p,
								center,
								amount / 100. * if i % 2 == 0 { 1. } else { -1. },
							)),
							Op::Twist => {
								let (s, c) = (amount.to_radians() * x.hypot(y) / 100.).sin_cos();
								next.push([center[0] + c * x - s * y, center[1] + s * x + c * y]);
							}
							Op::Wiggle => {
								let phase = i as f32 * 37.71 + time * self.speed;
								next.push([
									p[0] + amount * phase.sin(),
									p[1] + amount * (phase * 1.73).cos(),
								]);
							}
							_ => next.push(p),
						}
					}
					*v = next;
				}
			}
		}
		lines.retain(|l| l.0.len() > 1);
		if lines
			.iter()
			.any(|(v, _)| v.iter().flatten().any(|x| !x.is_finite() || x.abs() > 1e8))
		{
			return Err("operator coordinate overflow");
		}
		Ok(())
	}
}
pub(super) fn apply(
	path: Path,
	ops: &[Operator],
	time: Rational,
) -> Result<Option<Path>, &'static str> {
	if ops.is_empty() {
		return Ok(Some(path));
	}
	let mut lines = flatten(&path);
	for op in ops {
		op.apply(&mut lines, time)?;
	}
	let mut pb = PathBuilder::new();
	for (v, closed) in lines {
		pb.move_to(v[0][0], v[0][1]);
		for p in &v[1..] {
			pb.line_to(p[0], p[1]);
		}
		if closed {
			pb.close();
		}
	}
	Ok(pb.finish())
}
