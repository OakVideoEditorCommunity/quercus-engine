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
	pub rgba: [u8; 4],
	pub points: f64,
	#[serde(default)]
	pub font: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub animator: Option<quercus_captions::Animation>,
	#[serde(default)]
	pub spacing: f64,
	#[serde(default = "leading")]
	pub leading: f64,
}
fn leading() -> f64 {
	1.2
}
impl Text {
	pub fn style(&self) -> quercus_captions::Style {
		quercus_captions::Style {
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
					let request = TextLayoutRequest {
						text: t.text.clone(),
						mode: TextLayoutMode::PlainText,
						font_family: t.font.clone(),
						font_size_pt: t.points,
						dots_per_meter: 3780,
						wrap_width: w as f64,
						center_horizontally: false,
					};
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
		if let Some(t) = self
			.text
			.as_ref()
			.filter(|t| t.animator.is_some() || t.spacing != 0. || t.leading != leading())
		{
			let [w, h] = t.size;
			let style = t.style();
			let cue = quercus_captions::Cue::new(0, style.animation.duration, &t.text);
			let request = TextLayoutRequest {
				text: t.text.clone(),
				mode: TextLayoutMode::PlainText,
				font_family: t.font.clone(),
				font_size_pt: t.points,
				dots_per_meter: 3780,
				wrap_width: w as f64,
				center_horizontally: false,
			};
			let data = crate::textengine::typography::raster(
				&request,
				w as f64,
				None,
				&cue,
				&style,
				(time.to_f64() * 1000.).round() as i64,
				(w as usize, h as usize),
				(0., 0.),
			);
			return Ok(raster::Image::Nested(data.into_flattened()));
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
