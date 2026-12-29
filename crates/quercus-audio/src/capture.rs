// Quercus Video Editor - Non-Linear Video Editor
// Copyright (C) 2026 Quercus Team
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! Bounded, nonblocking microphone capture. The caller owns the stream and
//! drains mono samples on a worker thread. A lost block invalidates the take
//! instead of silently shortening its duration relative to the timeline.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream};
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
	mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
};

const BLOCK: usize = 1024;
struct Packet {
	len: usize,
	samples: [f32; BLOCK],
}

struct Writer {
	tx: SyncSender<Packet>,
	failed: Arc<AtomicBool>,
}

impl Writer {
	fn send<T: SizedSample>(&self, input: &[T], channels: usize)
	where
		f32: FromSample<T>,
	{
		for chunk in input.chunks(BLOCK * channels) {
			let mut packet = Packet {
				len: chunk.len() / channels,
				samples: [0.; BLOCK],
			};
			for (target, frame) in packet.samples.iter_mut().zip(chunk.chunks_exact(channels)) {
				*target = frame.iter().map(|s| s.to_sample::<f32>()).sum::<f32>() / channels as f32;
				if !target.is_finite() {
					self.failed.store(true, Ordering::Release);
					return;
				}
			}
			if self.tx.try_send(packet).is_err() {
				self.failed.store(true, Ordering::Release);
				return;
			}
		}
	}
}

/// An explicitly started input stream. Drop to release the capture device.
pub struct Capture {
	stream: Option<Stream>,
	rx: Receiver<Packet>,
	failed: Arc<AtomicBool>,
	pending: Option<(Packet, usize)>,
	/// Native frames per second, preserved in the recording.
	pub rate: u32,
}

impl Capture {
	/// Open the default input for an empty name. A missing or ambiguous
	/// named device must never fall back to another microphone.
	pub fn open(name: &str) -> Option<Self> {
		let host = cpal::default_host();
		let device = if name.is_empty() {
			host.default_input_device()?
		} else {
			let mut matches = host
				.input_devices()
				.ok()?
				.filter(|d| d.description().is_ok_and(|v| v.name() == name));
			let found = matches.next()?;
			if matches.next().is_some() {
				return None;
			}
			found
		};
		let supported = device.default_input_config().ok()?;
		let config = supported.config();
		let rate = config.sample_rate;
		let channels = usize::from(config.channels);
		if channels == 0 || !(8000..=384000).contains(&rate) {
			return None;
		}
		let (tx, rx) = sync_channel(256);
		let failed = Arc::new(AtomicBool::new(false));
		let writer = Writer {
			tx,
			failed: failed.clone(),
		};
		let flag = failed.clone();
		let error = move |_: cpal::Error| flag.store(true, Ordering::Release);
		macro_rules! start {
			($ty:ty) => {
				device
					.build_input_stream(
						config,
						move |data: &[$ty], _| writer.send(data, channels),
						error,
						None,
					)
					.ok()?
			};
		}
		let stream = match supported.sample_format() {
			SampleFormat::F32 => start!(f32),
			SampleFormat::I16 => start!(i16),
			SampleFormat::U16 => start!(u16),
			SampleFormat::I32 => start!(i32),
			SampleFormat::F64 => start!(f64),
			_ => return None,
		};
		stream.play().ok()?;
		Some(Self {
			stream: Some(stream),
			rx,
			failed,
			pending: None,
			rate,
		})
	}

	/// Stop the producer before draining its remaining samples.
	pub fn stop(&mut self) {
		self.stream.take();
	}

	/// A short read means the queue was empty. None signals a stream error.
	pub fn read(&mut self, out: &mut [f32]) -> Option<usize> {
		if self.failed.load(Ordering::Acquire) {
			return None;
		}
		let mut count = 0;
		while count < out.len() {
			if self.pending.is_none() {
				match self.rx.try_recv() {
					Ok(packet) => self.pending = Some((packet, 0)),
					Err(TryRecvError::Disconnected) if self.stream.is_some() => return None,
					Err(_) => break,
				}
			}
			let (packet, offset) = self.pending.as_mut()?;
			let len = (packet.len - *offset).min(out.len() - count);
			out[count..count + len].copy_from_slice(&packet.samples[*offset..*offset + len]);
			*offset += len;
			count += len;
			if *offset == packet.len {
				self.pending = None;
			}
		}
		Some(count)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn downmix_partial_packets_and_signal_overrun() {
		let (tx, rx) = sync_channel(2);
		let failed = Arc::new(AtomicBool::new(false));
		let writer = Writer {
			tx,
			failed: failed.clone(),
		};
		let mut input = Capture {
			stream: None,
			rx,
			failed,
			pending: None,
			rate: 48000,
		};
		writer.send(&[16384i16, 0, 0, -16384], 2);
		let mut out = [0.; 3];
		assert_eq!(input.read(&mut out[..1]), Some(1));
		assert_eq!(out[0], 0.25);
		assert_eq!(input.read(&mut out), Some(1));
		assert_eq!(out[0], -0.25);
		assert_eq!(input.read(&mut out), Some(0));
		writer.send(&[f32::NAN], 1);
		assert_eq!(input.read(&mut out), None);
		input.failed.store(false, Ordering::Release);
		writer.send(&[0f32; BLOCK * 2 + 1], 1);
		assert_eq!(input.read(&mut out), None);
	}
}
