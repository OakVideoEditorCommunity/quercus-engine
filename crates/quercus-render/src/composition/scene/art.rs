//! Static artwork is rasterized once per snapshot, on first use.
use super::*;
use quercus_node::nodes::textbackend::{
	TextLayoutMode, TextLayoutRequest, TextRenderTarget, TextRenderTransform,
};
use std::sync::{Arc, OnceLock};
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Text {
	pub size: [u32; 2],
	pub text: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub(super) numbers: Vec<Point>,
	#[serde(skip)]
	pub(super) counter: KeyframeTrack,
	pub rgba: [u8; 4],
	pub points: f64,
	#[serde(default)]
	pub font: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub animator: Option<quercus_captions::Animation>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub selectors: Vec<crate::textengine::typography::Selector>,
	#[serde(default)]
	pub spacing: f64,
	#[serde(default = "leading")]
	pub leading: f64,
	#[serde(default)]
	pub align: u8,
	#[serde(default)]
	pub valign: u8,
	#[serde(default = "regular")]
	pub weight: u16,
	#[serde(default)]
	pub italic: bool,
	#[serde(default)]
	pub underline: bool,
	#[serde(default)]
	pub appearance: quercus_captions::Appearance,
	#[serde(default)]
	pub args: Option<Vec<String>>,
	#[serde(default)]
	pub auto_size: Option<bool>,
	#[serde(default)]
	pub outline_enabled: Option<bool>,
	#[serde(default)]
	pub glow_enabled: Option<bool>,
}
fn regular() -> u16 {
	400
}
fn leading() -> f64 {
	1.2
}
impl Text {
	fn styled(&self) -> bool {
		!self.counter.is_empty()
			|| !self.selectors.is_empty()
			|| self.animator.is_some()
			|| self.spacing != 0.
			|| self.leading != leading()
			|| self.align != 0
			|| self.valign != 0
			|| self.weight != 400
			|| self.italic
			|| self.underline
			|| self.style().effects != Default::default()
	}
	fn inset(&self, style: &quercus_captions::Style) -> f64 {
		crate::textengine::typography::extent(style, self.points / 0.75)
	}

	fn request(&self, wrap_width: f64) -> TextLayoutRequest {
		TextLayoutRequest {
			text: match &self.args {
				Some(args) => quercus_node::nodes::TextGeneratorV3::format_string(&self.text, args),
				None => self.text.clone(),
			},
			mode: TextLayoutMode::PlainText,
			font_family: self.font.clone(),
			font_size_pt: self.points,
			dots_per_meter: 3780,
			wrap_width,
			center_horizontally: false,
		}
	}

	pub fn style(&self) -> quercus_captions::Style {
		let mut effects = self.appearance.clone();
		if self.outline_enabled == Some(false) {
			effects.stroke = 0.;
		}
		if self.glow_enabled == Some(false) {
			effects.glow = 0.;
		}
		quercus_captions::Style {
			effects,
			weight: self.weight,
			italic: self.italic,
			underline: self.underline,
			font: self.font.clone(),
			rgba: self.rgba,
			animation: self.animator.clone().unwrap_or_default(),
			spacing: self.spacing,
			leading: self.leading,
			..Default::default()
		}
	}
}
pub(super) struct Artwork {
	pub size: [u32; 2],
	rgba: [u8; 4],
	text: Option<Text>,
	pixels: OnceLock<Arc<[u8]>>,
}
impl Artwork {
	pub fn new(size: [u32; 2], rgba: [u8; 4], text: Option<Text>) -> Self {
		Self {
			size,
			rgba,
			text,
			pixels: OnceLock::new(),
		}
	}
	pub fn pixels(&self) -> Arc<[u8]> {
		self.pixels
			.get_or_init(|| {
				let [w, h] = self.size;
				let mut alpha = vec![0u8; (w * h) as usize];
				if let Some(t) = &self.text {
					let request = t.request(w as f64);
					let transform = TextRenderTransform {
						scale: 1.,
						..Default::default()
					};
					crate::textengine::render(
						&request,
						&transform,
						TextRenderTarget {
							data: &mut alpha,
							width: w as i32,
							height: h as i32,
							linesize_bytes: w as i32,
							channel_count: 1,
						},
					);
				} else {
					for y in 0..h {
						for x in 0..w {
							let u = (2. * x as f64 + 1.) / w as f64 - 1.;
							let v = (2. * y as f64 + 1.) / h as f64 - 1.;
							let edge = (1. - u.hypot(v)) * h as f64 / 2.;
							alpha[(y * w + x) as usize] =
								((edge + 1.).clamp(0., 1.) * 255.).round() as u8;
						}
					}
				}
				let [r, g, b, a] = self.rgba;
				alpha
					.into_iter()
					.flat_map(|v| [r, g, b, ((v as u16 * a as u16 + 127) / 255) as u8])
					.collect::<Vec<_>>()
					.into()
			})
			.clone()
	}
}

impl Artwork {
	// The original shape node produces associated color. Its unpremultiply
	// node restores the straight-alpha contract of the v1 canvas.
	pub fn image(
		&self,
		time: Rational,
		gpu: Option<&gpu::Gpu>,
	) -> Result<raster::Image<'static>, &'static str> {
		if let Some(t) = self.text.as_ref().filter(|t| t.styled()) {
			let animated = t.counter.keys().last().is_some_and(|key| time < key.time)
				|| !t.selectors.is_empty()
				|| t.animator
					.as_ref()
					.is_some_and(|a| a.motion != quercus_captions::Motion::Still);
			if let Some(pixels) = self.pixels.get().filter(|_| !animated) {
				return Ok(raster::Image::Shared(pixels.clone()));
			}
			let [w, h] = t.size;
			let style = t.style();
			let inset = t.inset(&style);
			let mut request = t.request((w as f64 - 2. * inset).max(1.));
			if let Some(NodeValue::Float(n)) = t.counter.value_at(time) {
				request.text = format!("{:.0}", n.round());
			}
			let cue = quercus_captions::Cue::new(0, style.animation.duration, &request.text);
			use cosmic_text::Align;
			let align = match t.align {
				1 => Some(Align::Center),
				2 => Some(Align::Right),
				_ => None,
			};
			let mut y = inset;
			if t.valign != 0 {
				let (_, height, _) =
					crate::textengine::typography::dimensions(&request, align, &cue, &style);
				y += (h as f64 - 2. * inset - height).max(0.) * t.valign as f64 / 2.;
			}
			let data = crate::textengine::typography::raster_stack(
				&request,
				w as f64,
				align,
				&cue,
				&style,
				(time.to_f64() * 1000.).round() as i64,
				(w as usize, h as usize),
				(inset, y),
				&t.selectors,
			);
			let data = data.into_flattened();
			if animated {
				return Ok(raster::Image::Nested(data));
			}
			return Ok(raster::Image::Shared(
				self.pixels.get_or_init(|| data.into()).clone(),
			));
		}
		let Some(gpu) = gpu.filter(|_| self.text.is_none()) else {
			return Ok(raster::Image::Shared(self.pixels()));
		};
		use quercus_node::{jobs::ShaderJobPayload, value::NodeValueRow};
		let [w, h] = self.size;
		use quercus_core::colormath::*;
		let mut color = self.rgba.map(|v| v as f32 / 255.);
		decode_to_acescg(&mut color, SourcePrimaries::Bt709, SourceTransfer::SdrGamma);
		let [r, g, b, a] = color.map(f64::from);
		let mut hooks = crate::eval::RenderEvalHooks::new();
		hooks.frame_size = Some((w as i32, h as i32));
		let shape = hooks
			.process_shader_job(&ShaderJobPayload {
				type_id: "org.olivevideoeditor.Olive.shape".into(),
				shader_id: "shape".into(),
				params: NodeValueRow::from([
					(
						"color_in".into(),
						NodeValue::Color([r * a, g * a, b * a, a]),
					),
					("type_in".into(), NodeValue::Combo(1)),
					("size_in".into(), NodeValue::Vec2([w as f64, h as f64])),
					("pos_in".into(), NodeValue::Vec2([0., 0.])),
				]),
				..Default::default()
			})
			.ok_or("GPU shape failed")?;
		let straight = stack::alpha(shape, false)?;
		Ok(raster::Image::Device(gpu.pack(&straight)?))
	}
}

impl Project {
	/// Local ink rectangle and unwrapped layout dimensions, before layer effects.
	pub fn text_bounds(&self, index: usize, time: Time) -> Result<[u32; 6], &'static str> {
		let layer = self.root.layers.get(index).ok_or("invalid layer")?;
		let Kind::Art(art) = &layer.source.kind else {
			return Err("not artwork");
		};
		let text = art.text.as_ref().ok_or("not text")?;
		let (width, height) = if text.styled() {
			let mut style = text.style();
			style.wrap = false;
			let request = text.request(16384.);
			let cue = quercus_captions::Cue::new(0, style.animation.duration, &request.text);
			let (w, h, _) = crate::textengine::typography::dimensions(&request, None, &cue, &style);
			let extra = 2. * text.inset(&style);
			(w + extra, h + extra)
		} else {
			let natural = crate::textengine::measure(&text.request(0.));
			(natural.width, natural.height)
		};
		let image = art.image(seconds(time)? - layer.start, None)?;
		let pixels: &[u8] = match &image {
			raster::Image::Shared(data) => data,
			raster::Image::Nested(data) => data,
			_ => return Err("unexpected text image"),
		};
		let [w, h] = art.size;
		let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
		for (y, row) in pixels.chunks_exact(w as usize * 4).enumerate() {
			let mut samples = row.chunks_exact(4);
			if let Some(x) = samples.position(|p| p[3] != 0) {
				left = left.min(x as u32);
				right = right.max(
					samples
						.rposition(|p| p[3] != 0)
						.map_or(x + 1, |last| x + 2 + last) as u32,
				);
				top = top.min(y as u32);
				bottom = y as u32 + 1;
			}
		}
		if bottom == 0 {
			left = 0;
			top = 0;
			right = (text.points.ceil() as u32).clamp(1, w);
			bottom = (height.ceil() as u32).max(right).min(h);
		}
		Ok([
			left,
			top,
			right - left,
			bottom - top,
			width.ceil() as u32,
			height.ceil() as u32,
		])
	}
}
