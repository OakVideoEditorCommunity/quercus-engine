use super::*;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Expr {
	Time,
	Value,
	Constant(f64),
	Property(u64, String),
	Loop(f64),
	Sin(Box<Expr>),
	Cos(Box<Expr>),
	Add(Box<[Expr; 2]>),
	Mul(Box<[Expr; 2]>),
}
impl Transform {
	pub fn property(&mut self, name: &str) -> Option<(&mut KeyframeTrack, f64)> {
		Some(match name {
			"x" => (&mut self.position[0], 0.),
			"y" => (&mut self.position[1], 0.),
			"anchor_x" => (&mut self.anchor[0], 0.),
			"anchor_y" => (&mut self.anchor[1], 0.),
			"scale_x" => (&mut self.scale[0], 1.),
			"scale_y" => (&mut self.scale[1], 1.),
			"rotation" => (&mut self.rotation, 0.),
			"opacity" => (&mut self.opacity, 1.),
			"blur" => (&mut self.blur, 0.),
			"exposure" => (&mut self.exposure, 0.),
			"saturation" => (&mut self.saturation, 1.),
			"source_time" => (&mut self.remap, 0.),
			_ => return None,
		})
	}
}
impl Expr {
	pub fn valid(&self, exists: &impl Fn(u64) -> bool) -> bool {
		match self {
			Self::Loop(d) => (0.000001..=1e8).contains(d),
			Self::Property(id, k) => {
				exists(*id) && Transform::default().property(k).is_some() && k != "source_time"
			}
			Self::Sin(e) | Self::Cos(e) => e.valid(exists),
			Self::Add(e) | Self::Mul(e) => e.iter().all(|v| v.valid(exists)),
			_ => true,
		}
	}
	fn eval<S>(
		&self,
		scene: &Composition<S>,
		time: Rational,
		local: Rational,
		base: &KeyframeTrack,
		default: f64,
	) -> Option<f64> {
		let eval = |e: &Expr| e.eval(scene, time, local, base, default);
		let raw = |track: &KeyframeTrack, t, d| match track.value_at(t) {
			Some(NodeValue::Float(v)) => Some(v),
			None if track.is_empty() => Some(d),
			_ => None,
		};
		Some(match self {
			Self::Time => local.to_f64(),
			Self::Constant(v) => *v,
			Self::Value => raw(base, local, default)?,
			Self::Loop(d) => raw(
				base,
				Rational::from_double(local.to_f64().rem_euclid(*d)),
				default,
			)?,
			Self::Property(id, k) => {
				let l = scene.layers.iter().find(|l| l.id == *id)?;
				let mut t = l.transform.clone();
				let (track, d) = t.property(k)?;
				raw(track, time - l.start, d)?
			}
			Self::Sin(e) => eval(e)?.sin(),
			Self::Cos(e) => eval(e)?.cos(),
			Self::Add(e) => eval(&e[0])? + eval(&e[1])?,
			Self::Mul(e) => eval(&e[0])? * eval(&e[1])?,
		})
	}
}
impl<S> Layer<S> {
	pub fn evaluated(
		&self,
		scene: &Composition<S>,
		time: Rational,
	) -> Result<Sample<'_, S>, Error> {
		if self.transform.expressions.is_empty() {
			return self.at(time, &self.transform);
		}
		let mut t = self.transform.clone();
		for (name, e) in &self.transform.expressions {
			let (track, d) = t.property(name).ok_or(Error::InvalidAnimation(self.id))?;
			let v = e
				.eval(scene, time, time - self.start, track, d)
				.ok_or(Error::InvalidAnimation(self.id))?;
			*track = KeyframeTrack::default();
			track.set_key(quercus_node::keyframe::Keyframe {
				time: time - self.start,
				value: NodeValue::Float(v),
				interpolation: quercus_node::keyframe::Interpolation::Hold,
				bezier_in: (0., 0.),
				bezier_out: (0., 0.),
			});
		}
		self.at(time, &t)
	}
}
