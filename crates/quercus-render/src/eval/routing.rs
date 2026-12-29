const MAX_INPUTS: usize = 64;
const MAX_OUTPUTS: usize = 8;
const MAX_GAIN: f32 = 4.0;
const CENTER_GAIN: f64 = std::f64::consts::FRAC_1_SQRT_2;
const SURROUND_GAIN: f64 = std::f64::consts::FRAC_1_SQRT_2;
const LFE_GAIN: f64 = 0.5;

#[inline]
fn sanitize_input(value: f32) -> f64 {
	if value.is_nan() {
		0.0
	} else if value.is_infinite() {
		if value.is_sign_positive() {
			f64::from(f32::MAX)
		} else {
			-f64::from(f32::MAX)
		}
	} else {
		f64::from(value)
	}
}

#[inline]
fn finite_output(value: f64) -> f32 {
	if value.is_nan() {
		0.0
	} else {
		value.clamp(-f64::from(f32::MAX), f64::from(f32::MAX)) as f32
	}
}

fn surround_to_stereo(routed: &[f64; MAX_OUTPUTS], outputs: usize) -> (f64, f64) {
	match outputs {
		3 => {
			let center = routed[2] * CENTER_GAIN;
			(routed[0] + center, routed[1] + center)
		}
		4 => (
			routed[0] + routed[2] * SURROUND_GAIN,
			routed[1] + routed[3] * SURROUND_GAIN,
		),
		5 => {
			let center = routed[2] * CENTER_GAIN;
			(
				routed[0] + center + routed[3] * SURROUND_GAIN,
				routed[1] + center + routed[4] * SURROUND_GAIN,
			)
		}
		6 | 8 => {
			let center = routed[2] * CENTER_GAIN;
			let lfe = routed[3] * LFE_GAIN;
			let mut left = routed[0] + center + lfe;
			let mut right = routed[1] + center + lfe;
			let mut channel = 4;
			while channel + 1 < outputs {
				left += routed[channel] * SURROUND_GAIN;
				right += routed[channel + 1] * SURROUND_GAIN;
				channel += 2;
			}
			if channel < outputs {
				let surround = routed[channel] * SURROUND_GAIN;
				left += surround;
				right += surround;
			}
			(left, right)
		}
		7 => {
			let center = routed[2] * CENTER_GAIN;
			let lfe = routed[3] * LFE_GAIN;
			let back = routed[4] * SURROUND_GAIN;
			(
				routed[0] + center + lfe + back + routed[5] * SURROUND_GAIN,
				routed[1] + center + lfe + back + routed[6] * SURROUND_GAIN,
			)
		}
		_ => (routed[0], routed[1]),
	}
}

fn write_frame(routed: &[f64; MAX_OUTPUTS], outputs: usize, dst: &mut [f32]) {
	let bus = dst.len();
	if bus == outputs {
		for channel in 0..outputs {
			dst[channel] = finite_output(routed[channel]);
		}
	} else if outputs == 1 && bus == 2 {
		let sample = finite_output(routed[0]);
		dst[0] = sample;
		dst[1] = sample;
	} else if bus == 1 {
		let mono = if outputs == 2 {
			(routed[0] + routed[1]) * 0.5
		} else {
			let (left, right) = surround_to_stereo(routed, outputs);
			(left + right) * 0.5
		};
		dst[0] = finite_output(mono);
	} else if bus == 2 && outputs > 2 {
		let (left, right) = surround_to_stereo(routed, outputs);
		dst[0] = finite_output(left);
		dst[1] = finite_output(right);
	} else if bus > outputs {
		for channel in 0..outputs {
			dst[channel] = finite_output(routed[channel]);
		}
		for sample in &mut dst[outputs..] {
			*sample = 0.0;
		}
	} else {
		dst.fill(0.0);
	}
}

pub(crate) fn route_samples(
	src: &[f32],
	dst: &mut [f32],
	inputs: usize,
	outputs: usize,
	gains: &[f32],
	bus: usize,
) -> bool {
	if !(1..=MAX_INPUTS).contains(&inputs) || !(1..=MAX_OUTPUTS).contains(&outputs) || bus == 0 {
		return false;
	}
	let Some(gain_count) = outputs.checked_mul(inputs) else {
		return false;
	};
	if gains.len() != gain_count {
		return false;
	}
	for &gain in gains {
		if !gain.is_finite() || !(-MAX_GAIN..=MAX_GAIN).contains(&gain) {
			return false;
		}
	}
	if src.len() % inputs != 0 {
		return false;
	}
	let frames = src.len() / inputs;
	let Some(required) = frames.checked_mul(bus) else {
		return false;
	};
	if dst.len() < required {
		return false;
	}
	let supported_layout = bus == outputs || bus > outputs || bus == 1 || (bus == 2 && outputs > 2);
	if !supported_layout {
		return false;
	}

	let mut frame_inputs = [0.0f64; MAX_INPUTS];
	let mut routed = [0.0f64; MAX_OUTPUTS];
	for frame in 0..frames {
		let src_base = frame * inputs;
		for channel in 0..inputs {
			frame_inputs[channel] = sanitize_input(src[src_base + channel]);
		}
		for output in 0..outputs {
			let row_base = output * inputs;
			let mut sum = 0.0f64;
			let mut has_term = false;
			for input in 0..inputs {
				let gain = f64::from(gains[row_base + input]);
				if gain == 0.0 {
					continue;
				}
				let term = frame_inputs[input] * gain;
				if has_term {
					sum += term;
				} else {
					sum = term;
					has_term = true;
				}
			}
			routed[output] = sum;
		}
		let dst_base = frame * bus;
		write_frame(&routed, outputs, &mut dst[dst_base..dst_base + bus]);
	}
	true
}

#[cfg(test)]
mod tests {
	use super::*;

	fn assert_close(actual: &[f32], expected: &[f32]) {
		assert_eq!(actual.len(), expected.len());
		for (index, (&a, &e)) in actual.iter().zip(expected.iter()).enumerate() {
			assert!(
				(a - e).abs() <= 1.0e-5,
				"sample {index}: expected {e}, got {a}"
			);
		}
	}

	#[test]
	fn routes_signed_matrix_in_row_major_order() {
		let src = [2.0f32, 4.0, -1.0, 3.0];
		let gains = [1.0f32, -0.5, 0.25, 2.0];
		let mut dst = [0.0f32; 4];
		assert!(route_samples(&src, &mut dst, 2, 2, &gains, 2));
		assert_close(&dst, &[0.0, 8.5, -2.5, 5.75]);
		assert_eq!(dst[1], 8.5);
	}

	#[test]
	fn identity_preserves_samples_exactly_when_bus_matches_outputs() {
		let src = [
			0.0f32,
			-0.0,
			1.25,
			-3.75,
			1.0e30,
			-1.0e-30,
			f32::MAX,
			-f32::MAX,
		];
		let gains = [1.0f32, 0.0, 0.0, 1.0];
		let mut dst = [0.0f32; 8];
		assert!(route_samples(&src, &mut dst, 2, 2, &gains, 2));
		for (actual, expected) in dst.iter().zip(src.iter()) {
			assert_eq!(actual.to_bits(), expected.to_bits());
		}
	}

	#[test]
	fn mono_output_duplicates_into_stereo_bus() {
		let src = [2.0f32, 4.0, -1.0, 3.0];
		let gains = [0.5f32, 0.5];
		let mut dst = [0.0f32; 4];
		assert!(route_samples(&src, &mut dst, 2, 1, &gains, 2));
		assert_eq!(dst, [3.0, 3.0, 1.0, 1.0]);
	}

	#[test]
	fn stereo_output_averages_into_mono_bus() {
		let src = [2.0f32, 4.0, -1.0, 3.0];
		let gains = [1.0f32, 0.0, 0.0, 1.0];
		let mut dst = [0.0f32; 2];
		assert!(route_samples(&src, &mut dst, 2, 2, &gains, 1));
		assert_eq!(dst, [3.0, 1.0]);
	}

	#[test]
	fn surround_5_1_downmixes_to_standard_stereo() {
		let src = [1.0f32, 2.0, 4.0, 2.0, 3.0, 5.0];
		let mut gains = [0.0f32; 36];
		for channel in 0..6 {
			gains[channel * 6 + channel] = 1.0;
		}
		let c = std::f64::consts::FRAC_1_SQRT_2 as f32;
		let expected = [
			1.0 + 4.0 * c + 2.0 * 0.5 + 3.0 * c,
			2.0 + 4.0 * c + 2.0 * 0.5 + 5.0 * c,
		];
		let mut dst = [0.0f32; 2];
		assert!(route_samples(&src, &mut dst, 6, 6, &gains, 2));
		assert_close(&dst, &expected);
	}

	#[test]
	fn surround_7_1_combines_all_surround_pairs() {
		let src = [1.0f32, 0.0, 0.0, 0.0, 2.0, 0.0, 3.0, 0.0];
		let mut gains = [0.0f32; 64];
		for channel in 0..8 {
			gains[channel * 8 + channel] = 1.0;
		}
		let c = std::f64::consts::FRAC_1_SQRT_2 as f32;
		let mut dst = [0.0f32; 2];
		assert!(route_samples(&src, &mut dst, 8, 8, &gains, 2));
		assert_close(&dst, &[1.0 + 5.0 * c, 0.0]);
	}

	#[test]
	fn surround_5_1_downmixes_to_mono() {
		let src = [1.0f32, 2.0, 4.0, 2.0, 3.0, 5.0];
		let mut gains = [0.0f32; 36];
		for channel in 0..6 {
			gains[channel * 6 + channel] = 1.0;
		}
		let c = std::f64::consts::FRAC_1_SQRT_2 as f32;
		let left = 1.0 + 4.0 * c + 2.0 * 0.5 + 3.0 * c;
		let right = 2.0 + 4.0 * c + 2.0 * 0.5 + 5.0 * c;
		let mut dst = [0.0f32; 1];
		assert!(route_samples(&src, &mut dst, 6, 6, &gains, 1));
		assert_close(&dst, &[(left + right) * 0.5]);
	}

	#[test]
	fn wider_bus_pads_remaining_channels_with_silence() {
		let src = [1.0f32, 2.0, 3.0, 4.0];
		let gains = [1.0f32, 0.0, 0.0, 1.0];
		let mut dst = [9.0f32; 8];
		assert!(route_samples(&src, &mut dst, 2, 2, &gains, 4));
		assert_eq!(dst, [1.0, 2.0, 0.0, 0.0, 3.0, 4.0, 0.0, 0.0]);

		let mono_src = [5.0f32];
		let mono_gain = [1.0f32];
		let mut wide_mono = [7.0f32; 4];
		assert!(route_samples(
			&mono_src,
			&mut wide_mono,
			1,
			1,
			&mono_gain,
			4
		));
		assert_eq!(wide_mono, [5.0, 0.0, 0.0, 0.0]);
	}

	#[test]
	fn nonfinite_inputs_are_sanitized_and_overflow_stays_finite() {
		let src = [f32::NAN, 2.0, f32::INFINITY, f32::NEG_INFINITY];
		let gains = [1.0f32, 0.0, 0.0, 1.0];
		let mut dst = [0.0f32; 4];
		assert!(route_samples(&src, &mut dst, 2, 2, &gains, 2));
		assert_eq!(dst[0..2], [0.0, 2.0]);
		assert_eq!(dst[2], f32::MAX);
		assert_eq!(dst[3], -f32::MAX);
		assert!(dst.iter().all(|sample| sample.is_finite()));

		let hot_src = [f32::MAX, f32::MAX];
		let hot_gains = [4.0f32, 4.0];
		let mut hot_dst = [0.0f32; 1];
		assert!(route_samples(&hot_src, &mut hot_dst, 2, 1, &hot_gains, 1));
		assert_eq!(hot_dst[0], f32::MAX);
		assert!(hot_dst[0].is_finite());
	}

	#[test]
	fn valid_floats_above_unity_are_not_clipped() {
		let src = [2.0f32, -3.0];
		let gains = [2.0f32, -2.0];
		let mut dst = [0.0f32; 1];
		assert!(route_samples(&src, &mut dst, 2, 1, &gains, 1));
		assert_eq!(dst[0], 10.0);
	}

	#[test]
	fn rejects_invalid_shapes_ranges_and_buffers_without_writing() {
		let mut dst = [3.0f32; 8];
		assert!(!route_samples(&[0.0; 4], &mut dst, 0, 1, &[], 1));
		assert!(!route_samples(&[0.0; 4], &mut dst, 65, 1, &[0.0; 65], 1));
		assert!(!route_samples(&[0.0; 4], &mut dst, 1, 0, &[], 1));
		assert!(!route_samples(&[0.0; 4], &mut dst, 1, 9, &[0.0; 9], 1));
		assert!(!route_samples(&[0.0; 4], &mut dst, 2, 2, &[0.0; 3], 2));
		assert!(!route_samples(&[0.0; 4], &mut dst, 2, 2, &[0.0; 4], 0));
		assert!(!route_samples(&[0.0; 3], &mut dst, 2, 2, &[0.0; 4], 2));
		assert!(!route_samples(&[0.0; 4], &mut dst[..3], 2, 2, &[0.0; 4], 2));
		assert!(!route_samples(
			&[0.0; 4],
			&mut dst,
			2,
			2,
			&[4.5, 0.0, 0.0, 0.0],
			2
		));
		assert!(!route_samples(
			&[0.0; 4],
			&mut dst,
			2,
			2,
			&[-4.5, 0.0, 0.0, 0.0],
			2
		));
		assert!(!route_samples(
			&[0.0; 4],
			&mut dst,
			2,
			2,
			&[f32::NAN, 0.0, 0.0, 0.0],
			2
		));
		assert!(!route_samples(
			&[0.0; 4],
			&mut dst,
			2,
			2,
			&[f32::INFINITY, 0.0, 0.0, 0.0],
			2
		));
		assert!(!route_samples(&[0.0; 6], &mut dst, 6, 6, &[0.0; 36], 3));
		assert_eq!(dst, [3.0; 8]);
	}

	#[test]
	fn accepts_boundary_sizes_and_gain_limits() {
		let gains = [0.0f32; MAX_INPUTS * MAX_OUTPUTS];
		let mut gains = gains;
		gains[0] = -MAX_GAIN;
		gains[MAX_INPUTS * MAX_OUTPUTS - 1] = MAX_GAIN;
		let src = [0.0f32; MAX_INPUTS];
		let mut dst = [1.0f32; MAX_OUTPUTS];
		assert!(route_samples(
			&src,
			&mut dst,
			MAX_INPUTS,
			MAX_OUTPUTS,
			&gains,
			MAX_OUTPUTS
		));
		assert!(dst.iter().all(|sample| *sample == 0.0));

		let mut dst = [1.0f32; 1];
		assert!(route_samples(&[], &mut dst, 1, 1, &[1.0], 1));
		assert_eq!(dst, [1.0]);

		let mut dst = [0.0f32; 2];
		assert!(route_samples(&[5.0], &mut dst, 1, 1, &[1.0], 1));
		assert_eq!(dst, [5.0, 0.0]);
	}
}
