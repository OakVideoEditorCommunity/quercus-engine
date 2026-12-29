//! Source-space effects. Blur accumulates premultiplied channels in a
//! sliding window, so transparent RGB cannot bleed into visible pixels.
use super::raster::Image;

pub(super) fn apply(
	image: &Image<'_>,
	[w, h]: [u32; 2],
	radius: usize,
	exposure: f64,
	saturation: f64,
) -> Vec<u8> {
	let width = w as usize;
	let height = h as usize;
	let mut data = Vec::with_capacity(width * height * 4);
	let gain = exposure.exp2();
	for i in 0..width * height {
		let mut p = image.get(i * 4);
		if exposure != 0. || saturation != 1. {
			let y = 0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64;
			for c in &mut p[..3] {
				*c = ((y + (*c as f64 - y) * saturation) * gain)
					.round()
					.clamp(0., 255.) as u8
			}
		}
		data.extend_from_slice(&p);
	}
	if radius == 0 {
		return data;
	}
	let mut temp = vec![0; data.len()];
	for y in 0..height {
		line(&data, &mut temp, y * width, 1, width, radius)
	}
	for x in 0..width {
		line(&temp, &mut data, x, width, height, radius)
	}
	data
}
fn line(src: &[u8], dst: &mut [u8], base: usize, step: usize, n: usize, r: usize) {
	let mut sums = [0i32; 4];
	let update = |s: &mut [i32; 4], i: usize, sign: i32| {
		let p = &src[4 * (base + i * step)..];
		let alpha = sign * i32::from(p[3]);
		for k in 0..3 {
			s[k] += alpha * i32::from(p[k])
		}
		s[3] += alpha;
	};
	for i in 0..r.min(n) {
		update(&mut sums, i, 1)
	}
	for i in 0..n {
		if i > r {
			update(&mut sums, i - r - 1, -1)
		}
		if i + r < n {
			update(&mut sums, i + r, 1)
		}
		let count = ((i + r + 1).min(n) - i.saturating_sub(r)) as i32;
		let pixel = &mut dst[4 * (base + i * step)..];
		for k in 0..3 {
			pixel[k] = ((sums[k] + sums[3] / 2) / sums[3].max(1)) as u8
		}
		pixel[3] = ((sums[3] + count / 2) / count) as u8;
	}
}
