// Mix each retimed sequence in its native time domain before resampling.
// This keeps clip fades, automation and sidechain indices local to the sequence.
use super::{finish_mix, mix_audio_montage, round_sample, Error, Result};
use crate::ticket::{AudioTicketParams, NestedClock};
use quercus_core::{Rational, TimeRange};

pub(super) fn mix(
	p: &AudioTicketParams,
	rate: i32,
	channels: i32,
	frames: usize,
	acc: &mut [f32],
) -> Result<()> {
	let mut groups = p
		.montage
		.iter()
		.enumerate()
		.filter_map(|(i, c)| c.nested_clock.as_ref().map(|clock| (i, clock)));
	let ch = channels.max(1) as usize;
	let mut first = 0;
	let mut bus = 0;
	let mut submix = 0;
	let mut mapping = None;
	loop {
		let next = groups.next();
		let (end, bus_end, submix_end) = next.map_or(
			(p.montage.len(), p.track_buses.len(), p.submix_buses.len()),
			|(i, c)| (i, c.first_bus, c.first_submix),
		);
		let tracks = p
			.track_buses
			.get(bus..bus_end)
			.ok_or_else(|| Error::Failed("Invalid child bus range".into()))?;
		let submixes = p
			.submix_buses
			.get(submix..submix_end)
			.ok_or_else(|| Error::Failed("Invalid child submix range".into()))?;
		if end > first {
			let mut child = AudioTicketParams {
				viewer: p.viewer,
				range: p.range,
				sample_rate: rate,
				channel_layout: p.channel_layout,
				montage: p.montage[first..end].to_vec(),
				track_buses: tracks.to_vec(),
				submix_buses: submixes.to_vec(),
				unclipped: true,
				..Default::default()
			};
			child.montage[0].nested_clock = None;
			if let Some(clock) = mapping {
				resample(&mut child, clock, rate, ch, frames, acc)?;
			} else {
				mix_audio_montage(&child, rate, channels, frames, acc)?;
			}
		}
		let Some((_, clock)) = next else { break };
		mapping = Some(clock);
		first = end;
		bus = bus_end;
		submix = submix_end;
	}
	finish_mix(p, acc, ch, rate);
	Ok(())
}

fn resample(
	p: &mut AudioTicketParams,
	clock: &NestedClock,
	rate: i32,
	ch: usize,
	frames: usize,
	acc: &mut [f32],
) -> Result<()> {
	let hz = f64::from(rate);
	let native_hz = if clock.composition.is_some() {
		48000.
	} else {
		hz
	};
	let ratio = clock.scale * native_hz / hz;
	let base = round_sample(p.range.in_(), rate as u32);
	let boundary = |s: f64| ((s * hz).round() as i64).saturating_sub(base).max(0) as usize;
	let mut pos = boundary(clock.start);
	let end = boundary(clock.end).min(frames);
	// Reverse the half-open sample interval, starting with its last sample.
	let source = |i: usize| {
		(base as f64 + i as f64 - clock.origin * hz) * ratio
			- if clock.scale < 0. { 1. } else { 0. }
	};
	// Bound scratch space independently of the playback multiplier and export length.
	while pos < end {
		let count = (end - pos).min(1 + (65535.0 / ratio.abs().max(1.)) as usize);
		let a = source(pos);
		let b = source(pos + count - 1);
		if !a.is_finite() || !b.is_finite() || a.abs().max(b.abs()) > i64::MAX as f64 / 2. {
			return Err(Error::Failed("Invalid nested audio time".into()));
		}
		let low = a.min(b).floor() as i64;
		let high = a.max(b).floor() as i64 + 2;
		let len = (high - low) as usize;
		if len > 65539 {
			return Err(Error::Failed("Nested audio window overflow".into()));
		}
		p.range = TimeRange::new(
			Rational::new(low, rate as i64),
			Rational::new(high, rate as i64),
		);
		let mut buf = vec![0.; len * ch];
		if let Some(source) = &clock.composition {
			crate::composition::timeline::mix(source, low, ch, &mut buf).map_err(Error::Failed)?;
		} else {
			mix_audio_montage(p, rate, ch as i32, len, &mut buf)?;
		}
		for i in pos..pos + count {
			let at = source(i) - low as f64;
			let f = at.fract() as f32;
			for c in 0..ch {
				let j = (at as usize).min(len - 2) * ch + c;
				acc[i * ch + c] += buf[j] * (1. - f) + buf[j + ch] * f;
			}
		}
		pos += count;
	}
	Ok(())
}
