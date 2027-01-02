//! Compound paths use the same animated cubic contours as layer masks.
use super::*;
use tiny_skia as sk;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Vector {
	pub size: [u32; 2],
	shapes: Vec<Shape>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Shape {
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	operators: Vec<operators::Operator>,
	contours: Vec<Contour>,
	#[serde(default)]
	fill: Option<Brush>,
	#[serde(default)]
	stroke: Option<Outline>,
	#[serde(default)]
	even_odd: bool,
	#[serde(default)]
	transform: Option<[f32; 6]>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Contour {
	keys: Vec<path::Key>,
	#[serde(default = "visible")]
	closed: bool,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Brush {
	Solid([u8; 4]),
	Linear {
		from: [f32; 2],
		to: [f32; 2],
		stops: Vec<Stop>,
	},
	Radial {
		center: [f32; 2],
		radius: f32,
		stops: Vec<Stop>,
	},
}
type Stop = (f32, [u8; 4]);
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Outline {
	brush: Brush,
	width: f32,
	#[serde(default)]
	dash: Vec<f32>,
	#[serde(default)]
	offset: f32,
	#[serde(default)]
	cap: Cap,
	#[serde(default)]
	join: Join,
	#[serde(default)]
	miter_limit: Option<f32>,
}
#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum Cap {
	#[default]
	Butt,
	Round,
	Square,
}
#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum Join {
	#[default]
	Miter,
	Round,
	Bevel,
}
fn color([r, g, b, a]: [u8; 4]) -> sk::Color {
	sk::Color::from_rgba8(r, g, b, a)
}
impl Brush {
	fn paint(&self) -> Result<sk::Paint<'static>, &'static str> {
		let mut p = sk::Paint::default();
		let gradient = |v: &[Stop]| {
			if !(2..=256).contains(&v.len())
				|| v.windows(2).any(|s| s[0].0 > s[1].0)
				|| v.iter().any(|(x, _)| !(0.0..=1.).contains(x))
			{
				return Err("invalid gradient stops");
			}
			Ok(v.iter()
				.map(|&(x, c)| sk::GradientStop::new(x, color(c)))
				.collect::<Vec<_>>())
		};
		let pt = |[x, y]: [f32; 2]| sk::Point::from_xy(x, y);
		let mode = sk::SpreadMode::Pad;
		let tr = sk::Transform::identity();
		p.shader = match self {
			Self::Solid(c) => sk::Shader::SolidColor(color(*c)),
			Self::Linear { from, to, stops } => {
				sk::LinearGradient::new(pt(*from), pt(*to), gradient(stops)?, mode, tr)
					.ok_or("invalid linear gradient")?
			}
			Self::Radial {
				center,
				radius,
				stops,
			} => sk::RadialGradient::new(
				pt(*center),
				pt(*center),
				*radius,
				gradient(stops)?,
				mode,
				tr,
			)
			.ok_or("invalid radial gradient")?,
		};
		Ok(p)
	}
}
impl Outline {
	fn style(&self) -> Result<sk::Stroke, &'static str> {
		if !(0.01..=4096.).contains(&self.width)
			|| self
				.miter_limit
				.is_some_and(|v| !(1.0..=1000.).contains(&v))
			|| self.dash.len() > 128
			|| self.dash.iter().any(|x| !(0.1..=1e5).contains(x))
			|| self.offset.abs() > 1e6
		{
			return Err("invalid stroke");
		}
		Ok(sk::Stroke {
			width: self.width,
			miter_limit: self.miter_limit.unwrap_or(4.),
			line_cap: match self.cap {
				Cap::Butt => sk::LineCap::Butt,
				Cap::Round => sk::LineCap::Round,
				Cap::Square => sk::LineCap::Square,
			},
			line_join: match self.join {
				Join::Round => sk::LineJoin::Round,
				Join::Miter => sk::LineJoin::Miter,
				Join::Bevel => sk::LineJoin::Bevel,
			},
			dash: if self.dash.is_empty() {
				None
			} else {
				Some(sk::StrokeDash::new(self.dash.clone(), self.offset).ok_or("invalid dash")?)
			},
		})
	}
}
impl Vector {
	pub fn validate(&mut self) -> Result<(), &'static str> {
		bytes(self.size)?;
		let mut remaining = 4096usize;
		if self.shapes.is_empty() {
			return Err("empty vector");
		}
		for s in &mut self.shapes {
			for op in &mut s.operators {
				op.prepare()?;
			}
			if s.operators.len() > 32
				|| s.operators.iter().any(|o| !o.valid())
				|| s.contours.is_empty()
				|| s.fill.is_none() && s.stroke.is_none()
				|| s.transform.is_some_and(|m| m.iter().any(|v| v.abs() > 1e6))
			{
				return Err("invalid shape");
			}
			remaining = remaining
				.checked_sub(s.contours.len())
				.ok_or("too many contours")?;
			for c in &s.contours {
				path::validate(&c.keys)?
			}
			if let Some(b) = &s.fill {
				b.paint()?;
			}
			if let Some(o) = &s.stroke {
				o.style()?;
				o.brush.paint()?;
			}
		}
		Ok(())
	}
	pub fn draw(&self, time: Rational, size: [u32; 2]) -> Result<Vec<u8>, &'static str> {
		let [w, h] = size;
		let mut pix = sk::Pixmap::new(w, h).ok_or("vector size")?;
		let scale = sk::Transform::from_scale(
			w as f32 / self.size[0] as f32,
			h as f32 / self.size[1] as f32,
		);
		for s in &self.shapes {
			let mut pb = sk::PathBuilder::new();
			for c in &s.contours {
				path::append(&mut pb, &c.keys, c.closed, time)
			}
			let Some(path) = pb.finish() else { continue };
			let Some(path) = operators::apply(path, &s.operators, time)? else {
				continue;
			};
			let tr = s.transform.map_or(scale, |[a, b, c, d, x, y]| {
				scale.pre_concat(sk::Transform::from_row(a, b, c, d, x, y))
			});
			if let Some(fill) = &s.fill {
				pix.fill_path(
					&path,
					&fill.paint()?,
					if s.even_odd {
						sk::FillRule::EvenOdd
					} else {
						sk::FillRule::Winding
					},
					tr,
					None,
				);
			}
			if let Some(o) = &s.stroke {
				pix.stroke_path(&path, &o.brush.paint()?, &o.style()?, tr, None)
			}
		}
		let mut data = Vec::with_capacity(bytes(size)?);
		for px in pix.pixels() {
			let c = px.demultiply();
			data.extend([c.red(), c.green(), c.blue(), c.alpha()]);
		}
		Ok(data)
	}
}

impl Vector {
	pub(super) fn animated(&self) -> bool {
		self.shapes.iter().any(|s| !s.operators.is_empty() || s.contours.iter().any(|c| c.keys.len() > 1))
	}
}
