//! Only plugin-owned images may use a non-working colour space. The caller
//! bypasses this transform for identity actions, which copy an input verbatim.
use super::{Instance, OfxRectD, Texture};
use crate::{
	error::{Error, Result},
	host,
	property::Value,
};
use quercus_core::colormath::{decode_to_acescg, SourcePrimaries, SourceTransfer};

/// OFX permits the host to supply its working space even when an effect
/// prefers a different input. Refresh input tags before querying output:
/// an instance may be reused after a project or parameter change.
pub(super) fn negotiate(inst: &Instance) -> Result<String> {
	let working = quercus_core::color::pipeline_working_ofx_name();
	for clip in inst.clips.iter().filter(|clip| clip.name != "Output") {
		clip.props.set_one(
			host::PROP_CLIP_COLOURSPACE,
			Value::String(std::ffi::CString::new(working).unwrap()),
		);
	}
	// The descriptor, unlike the host's instance defaults, records whether
	// the plugin opted into ofxColour. Do not send unknown actions to legacy effects.
	let managed = matches!(inst.plugin.descriptor.props.get(host::PROP_COLOUR_STYLE, 0),
		Some(Value::String(style)) if !style.as_bytes().is_empty()
			&& style.as_bytes() != b"OfxImageEffectColourManagementNone");
	let mut selected = working.to_owned();
	if managed {
		let answer = inst.get_output_colourspace(&[selected.clone()])?;
		// A generator with ReplyDefault has no input from which to inherit.
		if !answer.is_empty() {
			selected = answer;
		}
	}
	inst.set_output_colourspace(&selected);
	Ok(selected)
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Alpha {
	Associated,
	Straight,
	Opaque,
}

pub(super) fn alpha(inst: &Instance) -> Result<Alpha> {
	match inst.props.get(host::PROP_PREMULT, 0) {
		Some(Value::String(s)) => match s.as_bytes() {
			b"OfxImageAlphaPremultiplied" => Ok(Alpha::Associated),
			b"OfxImageAlphaUnPremultiplied" => Ok(Alpha::Straight),
			b"OfxImageOpaque" => Ok(Alpha::Opaque),
			_ => Err(Error::Invalid),
		},
		None => Ok(Alpha::Associated),
		_ => Err(Error::Invalid),
	}
}

/// Convert just the rendered region. Untouched pixels belong to the
/// caller and are already in the working space.
pub(super) fn restore(
	dst: &mut Texture,
	selected: &str,
	area: OfxRectD,
	alpha: Alpha,
) -> Result<()> {
	let working = quercus_core::color::pipeline_working_ofx_name();
	if dst.format() != quercus_core::PixelFormat::F32 {
		return Err(Error::Invalid);
	}
	let native = selected.eq_ignore_ascii_case(working)
		|| selected == "ofx_scene_linear" && working == "ACEScg";
	if native && alpha == Alpha::Associated {
		return Ok(());
	}
	let builtin = working == "ACEScg" && matches!(selected, "sRGB" | "srgb_tx" | "lin_rec709_srgb");
	let cpu = if native || builtin {
		None
	} else {
		// Never silently pass through an unknown OCIO space. A failed
		// processor would mislabel the next node's input as ACEScg.
		Some(
			quercus_core::color::default_config()
				.and_then(|cfg| cfg.processor(selected, working).ok())
				.and_then(|p| p.default_cpu_processor().ok())
				.ok_or_else(|| {
					Error::Failed(format!(
						"cannot convert OpenFX output {selected} to {working}"
					))
				})?,
		)
	};
	let mut scratch = None;
	let frame = match dst {
		Texture::Cpu(f) => std::sync::Arc::make_mut(f),
		Texture::Gpu { .. } => {
			scratch.insert(dst.to_frame().map_err(|e| Error::Failed(e.to_string()))?)
		}
		Texture::Planar(_) => return Err(Error::Invalid),
	};
	if frame.channels != 4
		|| frame.format != quercus_core::PixelFormat::F32
		|| [area.x1, area.x2, area.y1, area.y2]
			.iter()
			.any(|n| !n.is_finite() || n.fract() != 0.)
		|| area.x1 < 0.
		|| area.y1 < 0.
		|| area.x2 > frame.width as f64
		|| area.y2 > frame.height as f64
		|| area.x2 <= area.x1
		|| area.y2 <= area.y1
	{
		return Err(Error::Invalid);
	}
	let stride = frame.linesize_bytes();
	let left = area.x1 as usize * 16;
	let right = area.x2 as usize * 16;
	let mut alphas = Vec::with_capacity((right - left) / 16);
	for y in area.y1 as usize..area.y2 as usize {
		let start = y.checked_mul(stride).ok_or(Error::Invalid)?;
		let row = frame
			.data
			.get_mut(
				start.checked_add(left).ok_or(Error::Invalid)?
					..start.checked_add(right).ok_or(Error::Invalid)?,
			)
			.ok_or(Error::Invalid)?;
		// SAFETY: every f32 bit pattern is valid and row is exclusively borrowed.
		let ([], values, []) = (unsafe { row.align_to_mut::<f32>() }) else {
			return Err(Error::Invalid);
		};
		// Transfer curves operate on unassociated colour. Preserve the
		// original alpha even for OCIO processors which change channel four.
		alphas.clear();
		for px in values.chunks_exact_mut(4) {
			let a = if alpha == Alpha::Opaque { 1. } else { px[3] };
			alphas.push(a);
			if alpha == Alpha::Associated && a != 0. {
				for c in &mut px[..3] {
					*c /= a;
				}
			}
			px[3] = 1.;
		}
		if let Some(processor) = &cpu {
			processor
				.try_apply_rgba_pixels(values, alphas.len() as i64, 4)
				.map_err(|e| Error::Failed(e.to_string()))?;
		} else if !native {
			let transfer = if selected == "lin_rec709_srgb" {
				SourceTransfer::Linear
			} else {
				SourceTransfer::SdrGamma
			};
			decode_to_acescg(values, SourcePrimaries::Bt709, transfer);
		}
		for (px, &a) in values.chunks_exact_mut(4).zip(&alphas) {
			for c in &mut px[..3] {
				*c = if a == 0. { 0. } else { *c * a };
			}
			px[3] = a;
		}
	}
	if let (Texture::Gpu { ctx, token, .. }, Some(scratch)) = (dst, scratch) {
		ctx.upload(*token, &scratch)
			.map_err(|e| Error::Failed(e.to_string()))?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use quercus_core::{frame::VideoParamsPod, texture::Frame};

	#[test]
	fn restores_only_rendered_pixels_and_keeps_alpha() {
		let mut frame = Frame::new();
		frame.set_video_params(VideoParamsPod {
			width: 3,
			height: 2,
			..Default::default()
		});
		assert!(frame.allocate());
		for pixel in frame.data.chunks_exact_mut(16) {
			for (channel, value) in pixel.chunks_exact_mut(4).zip([0.5f32, 0.5, 0.5, 0.375]) {
				channel.copy_from_slice(&value.to_le_bytes());
			}
		}
		let mut dst = Texture::wrap_frame(frame);
		let tile = OfxRectD {
			x1: 1.,
			y1: 1.,
			x2: 2.,
			y2: 2.,
		};
		restore(&mut dst, "srgb_tx", tile, Alpha::Straight).unwrap();
		let result = dst.to_frame().unwrap();
		for (index, bytes) in result.data.chunks_exact(4).enumerate() {
			let sample = f32::from_le_bytes(bytes.try_into().unwrap());
			let expected = if index % 4 == 3 {
				0.375
			} else if index / 4 == 4 {
				0.21404 * 0.375
			} else {
				0.5
			};
			assert!(
				(sample - expected).abs() < 0.0002,
				"sample {index}: {sample}"
			);
		}
	}

	#[test]
	fn premultiplied_white_survives_partial_and_zero_alpha() {
		let mut frame = Frame::new();
		frame.set_video_params(VideoParamsPod {
			width: 2,
			height: 1,
			..Default::default()
		});
		assert!(frame.allocate());
		for c in frame.data[..16].chunks_exact_mut(4) {
			c.copy_from_slice(&0.5f32.to_ne_bytes());
		}
		let mut dst = Texture::wrap_frame(frame);
		let rect = OfxRectD {
			x1: 0.,
			y1: 0.,
			x2: 2.,
			y2: 1.,
		};
		restore(&mut dst, "srgb_tx", rect, Alpha::Associated).unwrap();
		let out = dst.to_frame().unwrap();
		for c in out.data[..16].chunks_exact(4) {
			assert!((f32::from_ne_bytes(c.try_into().unwrap()) - 0.5).abs() < 0.0002);
		}
		assert!(out.data[16..].iter().all(|&v| v == 0));
		assert!(restore(
			&mut dst,
			"srgb_tx",
			OfxRectD {
				x1: f64::NAN,
				..rect
			},
			Alpha::Associated
		)
		.is_err());
	}
}
