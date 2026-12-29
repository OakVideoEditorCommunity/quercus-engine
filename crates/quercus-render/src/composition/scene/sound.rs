use super::*;
use crate::composition::playback::Media;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mix {
	#[serde(default)]
	gain_db: f32,
	#[serde(default)]
	pan: f32,
	#[serde(default)]
	mute: bool,
}
impl Default for Mix {
	fn default() -> Self {
		Self {
			gain_db: 0.,
			pan: 0.,
			mute: false,
		}
	}
}
impl Mix {
	pub fn validate(&self) -> Result<(), &'static str> {
		if !(-120.0..=24.).contains(&self.gain_db) || !(-1.0..=1.).contains(&self.pan) {
			return Err("audio controls out of range");
		}
		Ok(())
	}
}
fn tick(t: Rational) -> i64 {
	(t.to_f64() * 48000.).round() as i64
}
impl Composition<Content> {
	pub(in crate::composition) fn audible(&self) -> bool {
		self.layers.iter().any(|l| {
			l.enabled
				&& !l.source.audio.as_ref().is_some_and(|m| m.mute)
				&& match &l.source.kind {
					Kind::Comp(c) => c.audible(),
					_ => l.source.audio.is_some(),
				}
		})
	}
	pub(in crate::composition) fn mix(
		&self,
		media: &mut Media,
		start: i64,
		out: &mut [f32],
	) -> Result<(), String> {
		for layer in &self.layers {
			let c = &layer.source;
			let mix = c.audio.as_ref();
			if !layer.enabled || mix.is_some_and(|m| m.mute) {
				continue;
			}
			let origin = tick(layer.start);
			let begin = start.max(origin).max(0);
			let end = (start + (out.len() / 2) as i64)
				.min(tick(layer.end))
				.min(tick(self.duration));
			if begin >= end {
				continue;
			}
			let source = tick(layer.source_in) + begin - origin;
			let dst = &mut out[(begin - start) as usize * 2..(end - start) as usize * 2];
			if !matches!(&c.kind,Kind::Comp(child) if child.audible())
				&& !(mix.is_some() && matches!(&c.kind, Kind::Media(..) | Kind::Audio(_)))
			{
				continue;
			}
			let mut fetch = |at: i64, len: usize| -> Result<Vec<f32>, String> {
				let mut data = vec![0.; len * 2];
				match &c.kind {
					Kind::Comp(child) => child.mix(media, at, &mut data)?,
					Kind::Media(_, name) | Kind::Audio(name) => {
						let skip = at.saturating_neg().max(0) as usize;
						if skip < len {
							data[skip * 2..].copy_from_slice(&media.samples(
								name,
								at.max(0),
								(len - skip) * 2,
							)?)
						}
					}
					_ => {}
				}
				Ok(data)
			};
			let mut data = if layer.transform.remap.is_empty() {
				fetch(source, dst.len() / 2)?
			} else {
				// Read the same source_time curve as the picture. Use absolute
				// sample indices, so chunk boundaries cannot reset the clock.
				let mut data = vec![0.; dst.len()];
				let mut offset = 0;
				while offset < data.len() / 2 {
					let mut lo = f64::INFINITY;
					let mut hi = f64::NEG_INFINITY;
					let mut positions = Vec::new();
					for i in offset..(data.len() / 2).min(offset + 8192) {
						let t = Rational::new(begin - origin + i as i64, 48000);
						let Some(NodeValue::Float(seconds)) = layer.transform.remap.value_at(t)
						else {
							return Err("Invalid audio clock".into());
						};
						let pos = seconds * 48000.;
						if !pos.is_finite() || pos.abs() > i64::MAX as f64 / 4. {
							return Err("Audio time outside range".into());
						}
						if hi.max(pos) - lo.min(pos) > 65536. {
							break;
						}
						lo = lo.min(pos);
						hi = hi.max(pos);
						positions.push(pos);
					}
					let first = lo.floor() as i64;
					let samples = fetch(first, (hi.floor() as i64 - first + 2) as usize)?;
					for pos in positions {
						let x = pos - first as f64;
						let j = x.floor() as usize * 2;
						let f = x.fract() as f32;
						for k in 0..2 {
							data[2 * offset + k] =
								samples[j + k] * (1. - f) + samples[j + k + 2] * f
						}
						offset += 1;
					}
				}
				data
			};
			if let Some(m) = mix {
				use quercus_node::block::*;
				let frames = data.len() / 2;
				for (id, key, value, default) in [
					(
						AUDIO_EFFECT_VOLUME_TYPE_ID,
						AUDIO_VOLUME_INPUT,
						10f64.powf(m.gain_db as f64 / 20.),
						1.,
					),
					(AUDIO_EFFECT_PAN_TYPE_ID, AUDIO_PAN_INPUT, m.pan as f64, 0.),
				] {
					if value != default {
						let effect = crate::ticket::MontageAudioEffect {
							type_id: id.into(),
							enabled: true,
							params: vec![(key.into(), NodeValue::Float(value))],
							..Default::default()
						};
						crate::eval::apply_audio_effect(
							&mut data, frames, 2, &effect, 48000., None,
						);
					}
				}
			}
			for (d, v) in dst.iter_mut().zip(data) {
				*d += v
			}
		}
		Ok(())
	}
}
