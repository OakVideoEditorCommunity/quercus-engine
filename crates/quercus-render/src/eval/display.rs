//! Shared working-to-output conversion for viewer frames, scenes and export.
use quercus_core::{
	backend::{
		PackParams, PACK_TRANSFER_GAMMA22, PACK_TRANSFER_HLG, PACK_TRANSFER_PQ, PACK_TRANSFER_SRGB,
	},
	colormath::{self, OutputColorSpec, WorkingColorSpace, PRIMARIES_AP1},
	texture::Frame,
	PixelFormat,
};

/// Parameters for the existing GPU output pass.
pub fn pack_params(spec: OutputColorSpec) -> PackParams {
	let matrix = quercus_core::colormath::rgb_to_rgb_matrix(PRIMARIES_AP1, spec.gamut.primaries());
	let transfer = match spec.transfer {
		quercus_core::colormath::OutputTransfer::Srgb => PACK_TRANSFER_SRGB,
		quercus_core::colormath::OutputTransfer::Gamma22 => PACK_TRANSFER_GAMMA22,
		quercus_core::colormath::OutputTransfer::Pq => PACK_TRANSFER_PQ,
		quercus_core::colormath::OutputTransfer::Hlg => PACK_TRANSFER_HLG,
	};
	PackParams { matrix, transfer }
}

/// Convert an owned frame in place, writing tight straight RGBA8 bytes.
/// Transform the tight F32 buffer in parallel before quantizing its rows.
pub fn write_rgba8(
	frame: &mut Frame,
	working: WorkingColorSpace,
	spec: OutputColorSpec,
	out: &mut [u8],
) -> Result<(), &'static str> {
	let (w, h) = (frame.width as usize, frame.height as usize);
	if frame.width <= 0
		|| frame.height <= 0
		|| frame.format != PixelFormat::F32
		|| frame.channels != 4
		|| w.checked_mul(h).and_then(|n| n.checked_mul(4)) != Some(out.len())
	{
		return Err("invalid display frame");
	}
	let stride = frame.linesize_bytes();
	let pixels = w * h;
	let data = frame
		.data
		.get_mut(..pixels.checked_mul(16).ok_or("display size overflow")?)
		.ok_or("truncated display frame")?;
	if working == WorkingColorSpace::AcesCg {
		colormath::acescg_to_output_bytes(data, pixels, spec)
	}
	let data = &frame.data;
	quercus_core::cpuparallel::for_each_row(out, w * 4, h, w, |y, row| {
		let src = &data[y * stride..][..w * 16];
		for (d, v) in row.iter_mut().zip(src.as_chunks::<4>().0) {
			*d = (f32::from_le_bytes(*v).clamp(0., 1.) * 255.).round() as u8;
		}
	});
	Ok(())
}

#[cfg(test)]
#[test]
fn display_bytes_match_viewer_reference() {
	use quercus_core::Rational;
	let rgba = [0.05f32, 0.5, 1.2, 0.25, -0.1, 0.8, 0.4, 1.];
	for working in [WorkingColorSpace::AcesCg, WorkingColorSpace::SrgbLegacy] {
		let mut f = super::generate_frame(Rational::new(0, 1), (1, 2), PixelFormat::F32).unwrap();
		f.data = rgba.into_iter().flat_map(f32::to_le_bytes).collect();
		let spec = OutputColorSpec::default();
		let mut expected = rgba;
		colormath::working_to_display_target(&mut expected, working, spec);
		let mut out = [0; 8];
		write_rgba8(&mut f, working, spec, &mut out).unwrap();
		assert_eq!(
			out,
			expected.map(|v| (v.clamp(0., 1.) * 255.).round() as u8)
		);
		f.data.pop();
		assert!(write_rgba8(&mut f, working, spec, &mut out).is_err());
	}
}
