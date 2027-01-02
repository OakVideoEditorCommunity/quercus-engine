//! Explicit host media bindings, preview cache and stepped video export.
use super::*;
use quercus_codec::{
	decoder::{CodecStream, Decoder},
	encoder::{create_from_params, Encoder},
	encodingparams::EncodingParams,
	ffmpeg::FFmpegDecoder,
	frame::Frame,
};
use quercus_core::{ocioutils, videoparams::VideoParams, PixelFormat, TimeRange};
use std::{
	collections::{HashMap, VecDeque},
	fs,
	path::{Path, PathBuf},
	sync::Arc,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
	Preview,
	SdrFloat,
	PqFloat,
	Video,
}
impl Target {
	fn parse(request: u32) -> Option<(Self, u32)> {
		let scale = request & 255;
		if !matches!(scale, 1 | 2 | 4 | 8) {
			return None;
		}
		let target = match request >> 8 {
			0 => Self::Preview,
			1 => Self::SdrFloat,
			2 => Self::PqFloat,
			_ => return None,
		};
		Some((target, scale))
	}
}
struct Reader {
	decoder: FFmpegDecoder,
	stream: CodecStream,
	still: bool,
}
impl Drop for Reader {
	fn drop(&mut self) {
		let _ = self.decoder.close();
	}
}
impl Reader {
	fn open(path: &str) -> Result<Self, String> {
		Self::stream(path, false)
	}
	fn stream(path: &str, audio: bool) -> Result<Self, String> {
		let mapped = quercus_core::pathmapping::resolve_path(Path::new(path));
		let file = mapped
			.canonicalize()
			.map_err(|e| format!("Cannot locate {path}: {e}"))?;
		if !file.is_file() {
			return Err("Expected a local media file".into());
		}
		#[cfg(windows)]
		let file = mapped;
		let name = file.to_str().ok_or("Invalid media path")?;
		let decoder = FFmpegDecoder::new();
		let info = decoder
			.probe(name, None)
			.ok_or_else(|| format!("Cannot probe {name}"))?;
		let index = (0..info.total_stream_count)
			.find(|i| {
				if audio {
					info.stream_is_audio(*i)
				} else {
					info.stream_is_video(*i)
				}
			})
			.ok_or("Requested stream not found")?;
		let stream = CodecStream::with_block(name.into(), index as i32, None);
		if audio {
			decoder
				.open(&stream)
				.map_err(|e| format!("Open {name}: {e:?}"))?;
		}
		let still = matches!(
			file.extension()
				.and_then(|s| s.to_str())
				.unwrap_or("")
				.to_ascii_lowercase()
				.as_str(),
			"png" | "jpeg" | "jpg" | "bmp" | "tif" | "tiff"
		);
		Ok(Self {
			decoder,
			stream,
			still,
		})
	}
	fn read(
		&self,
		size: [u32; 2],
		time: Rational,
		gpu: bool,
	) -> Result<quercus_core::texture::Texture, String> {
		let decode = if gpu {
			crate::eval::render_footage_frame
		} else {
			crate::eval::render_footage_frame_staged
		};
		decode(
			self.stream.filename(),
			self.stream.stream(),
			time,
			(size[0] as i32, size[1] as i32),
			PixelFormat::F32,
		)
		.map_err(|e| format!("Video decode: {e}"))
	}
}
#[derive(Default)]
pub(super) struct Media {
	audio: HashMap<String, Reader>,
	paths: HashMap<String, String>,
	readers: HashMap<String, Reader>,
}
impl Media {
	pub(super) fn from_paths(paths: HashMap<String, String>) -> Self {
		Self {
			paths,
			..Self::default()
		}
	}
	pub(super) fn samples(
		&mut self,
		name: &str,
		start: i64,
		len: usize,
	) -> Result<Vec<f32>, String> {
		use quercus_codec::decoder::RetrieveAudioStatus;
		if !self.audio.contains_key(name) {
			let path = self
				.paths
				.get(name)
				.ok_or_else(|| format!("Unbound audio: {name}"))?;
			let reader = Reader::stream(path, true)?;
			if self.audio.len() >= 16 {
				self.audio.clear()
			}
			self.audio.insert(name.into(), reader);
		}
		let mut data = vec![0.; len];
		let range = TimeRange::new(
			Rational::new(start, 48000),
			Rational::new(start + (len / 2) as i64, 48000),
		);
		let status = self.audio[name]
			.decoder
			.retrieve_audio(&mut data, &range, 48000, 3)
			.map_err(|e| format!("Audio decode: {e:?}"))?;
		match status {
			RetrieveAudioStatus::Success | RetrieveAudioStatus::InvalidRange => Ok(data),
			_ => Err(format!("Audio: {status:?}")),
		}
	}

	pub(super) fn fetch(
		&mut self,
		name: &str,
		size: [u32; 2],
		time: Rational,
		gpu: bool,
	) -> Result<quercus_core::texture::Texture, String> {
		if !self.readers.contains_key(name) {
			let path = self
				.paths
				.get(name)
				.ok_or_else(|| format!("Unbound media: {name}"))?;
			let reader = Reader::open(path)?;
			if self.readers.len() >= 16 {
				self.readers.clear()
			}
			self.readers.insert(name.into(), reader);
		}
		let reader = &self.readers[name];
		let time = if reader.still {
			Rational::new(0, 1)
		} else {
			time
		};
		reader.read(size, time, gpu)
	}
}
/// A playback instance owns decoder positions, decoded frames and at most one export.
pub struct Playback {
	disk: Option<disk::Disk>,
	budget: usize,
	// Share one scene-linear GPU canvas between SDR, PQ and eyedropper delivery.
	canvas: Option<(Rational, u32, quercus_core::backend::compute::Buffer)>,
	used: usize,
	gpu: Option<scene::gpu::Gpu>,
	project: Arc<Project>,
	media: Media,
	frames: VecDeque<((Rational, u32), Arc<[u8]>)>,
	job: Option<Export>,
}
impl Playback {
	/// Paths must be authorized by the host. Scene names alone never open files.
	pub fn new(project: Arc<Project>, bindings: &[u8], cache_mib: u32) -> Result<Self, String> {
		if cache_mib & 0x7fffffff > 1024 {
			return Err("Cache exceeds 1024 MiB".into());
		}
		let paths = serde_json::from_slice(bindings).map_err(|e| e.to_string())?;
		let gpu = if std::env::var("QUERCUS_COMPOSITION_BACKEND").as_deref() == Ok("cpu") {
			None
		} else {
			scene::gpu::Gpu::new()
		};
		let total = (cache_mib & 0x7fffffff) as usize * 1048576;
		let budget = total - gpu.as_ref().map_or(0, |g| g.reserve_nodes(total));
		Ok(Self {
			gpu,
			project,
			used: 0,
			disk: disk::Disk::open(cache_mib),
			budget,
			canvas: None,
			media: Media {
				paths,
				..Media::default()
			},
			frames: VecDeque::new(),
			job: None,
		})
	}
	/// Replace a preview snapshot without rebuilding GPU pipelines. Drop every
	/// media reader, even when the new bindings reuse a path or media ID.
	pub fn replace(
		&mut self,
		project: Arc<Project>,
		bindings: &[u8],
		cache_mib: u32,
	) -> Result<(), String> {
		if self.job.is_some() {
			return Err("Export already active".into());
		}
		if cache_mib & 0x7fffffff > 1024 {
			return Err("Cache exceeds 1024 MiB".into());
		}
		let paths = serde_json::from_slice(bindings).map_err(|e| e.to_string())?;
		self.media = Media {
			paths,
			..Media::default()
		};
		self.disk = disk::Disk::open(cache_mib);
		self.project = project;
		self.canvas = None;
		self.frames.clear();
		self.used = 0;
		let total = (cache_mib & 0x7fffffff) as usize * 1048576;
		self.budget = total - self.gpu.as_ref().map_or(0, |g| g.reserve_nodes(total));
		Ok(())
	}
	/// Active compositor, independent of the decoder backend.
	pub fn backend(&self) -> String {
		self.gpu
			.as_ref()
			.map(|g| g.name())
			.unwrap_or_else(|| "CPU".into())
	}
	/// RGBA byte count for a full, half, quarter or eighth preview.
	pub fn len_bytes(&self, divider: u32) -> Option<usize> {
		let (target, scale) = Target::parse(divider)?;
		let len = scene::bytes(self.project.root.size.map(|v| v.div_ceil(scale))).ok()?;
		Some(if target == Target::Preview {
			len
		} else {
			len * 4
		})
	}
	/// Render at full resolution.
	pub fn frame(&mut self, time: Rational) -> Result<Arc<[u8]>, String> {
		self.preview(time, 1)
	}
	/// Scale decoding and rasterization before compositing.
	pub fn preview(&mut self, time: Rational, divider: u32) -> Result<Arc<[u8]>, String> {
		let (target, scale) = Target::parse(divider).ok_or("Invalid preview divider")?;
		if time.is_nan() || time.numerator() < 0 || time >= self.project.root.duration {
			return Err("Time outside composition".into());
		}
		if let Some(i) = self.frames.iter().position(|f| f.0 == (time, divider)) {
			let hit = self.frames.remove(i).unwrap();
			self.frames.push_front(hit.clone());
			return Ok(hit.1);
		}
		// Never retry a failed linear GPU frame through the legacy byte compositor.
		let size = self.project.root.size.map(|v| v.div_ceil(scale));
		let len = self.len_bytes(divider).ok_or("invalid frame")?;
		let pixels: Arc<[u8]> =
			if let Some(hit) = self.disk.as_mut().and_then(|d| d.read(time, divider, len)) {
				hit
			} else {
				let frame = if let Some(gpu) = self.gpu.as_ref() {
					let buf = match &self.canvas {
						Some((at, div, buf)) if *at == time && *div == scale => buf.clone(),
						_ => {
							self.canvas = None;
							let buf =
								self.project
									.preview_canvas(time, &mut self.media, gpu, scale)?;
							if size[0] as usize * size[1] as usize * 16 <= self.budget / 2 {
								self.canvas = Some((time, scale, buf.clone()));
							}
							buf
						}
					};
					gpu.deliver(&buf, size, target)?
				} else if target == Target::Preview {
					self.project
						.render_media(time, &mut self.media, None, scale)?
				} else {
					return Err("Float output requires a GPU".into());
				};
				if let Some(d) = self.disk.as_mut() {
					d.write(time, divider, size, frame)
				} else {
					frame
				}
			}
			.into();
		let reserved = self.canvas.as_ref().map_or(0, |(_, div, _)| {
			self.project
				.root
				.size
				.map(|v| v.div_ceil(*div) as usize)
				.iter()
				.product::<usize>()
				* 16
		});
		let available = self.budget - reserved;
		let keep = available.checked_sub(pixels.len()).unwrap_or(available);
		while self.used > keep || self.frames.len() >= 256 {
			self.used -= self.frames.pop_back().unwrap().1.len()
		}
		if pixels.len() <= available {
			self.used += pixels.len();
			self.frames.push_front(((time, divider), pixels.clone()))
		}
		Ok(pixels)
	}
	/// Sample straight sRGB without reading a full second display frame.
	pub fn sample_pixel(
		&mut self,
		time: Rational,
		scale: u32,
		x: u32,
		y: u32,
	) -> Result<[u8; 4], String> {
		if !matches!(scale, 1 | 2 | 4 | 8)
			|| time.is_nan()
			|| time.numerator() < 0
			|| time >= self.project.root.duration
		{
			return Err("Invalid sample time or scale".into());
		}
		let size = self.project.root.size.map(|v| v.div_ceil(scale));
		if x >= size[0] || y >= size[1] {
			return Err("Sample outside image".into());
		}
		let gpu = self.gpu.as_ref().ok_or("GPU required for pixel sampling")?;
		let buf = match &self.canvas {
			Some((at, div, buf)) if *at == time && *div == scale => buf.clone(),
			_ => self
				.project
				.preview_canvas(time, &mut self.media, gpu, scale)?,
		};
		Ok(gpu.pixel(&buf, size, x, y)?)
	}
	/// Interleaved stereo at 48 kHz. Start and count are per-channel sample frames.
	pub fn audio(&mut self, start: i64, count: usize) -> Result<Vec<f32>, String> {
		if !(0..=i64::MAX / 2).contains(&start) || !(1..=480000).contains(&count) {
			return Err("Invalid audio range".into());
		}
		let mut out = vec![0.; count * 2];
		self.project.root.mix(&mut self.media, start, &mut out)?;
		for v in &mut out {
			*v = v.clamp(-1., 1.)
		}
		Ok(out)
	}
	/// Begin writing a new MP4. Existing files are never replaced.
	pub fn start(&mut self, path: &Path, fps: [i32; 2]) -> Result<u32, String> {
		if self.job.is_some() {
			return Err("Export already active".into());
		}
		let job = Export::new(
			path,
			fps,
			self.project.root.size,
			self.project.root.duration,
			self.project.root.audible(),
		)?;
		let count = job.count;
		self.job = Some(job);
		Ok(count)
	}
	/// Render one frame. Returns the remaining frame count. Failure discards the partial file.
	pub fn advance(&mut self) -> Result<u32, String> {
		let mut job = self.job.take().ok_or("No active export")?;
		let time = Rational::new(
			i64::from(job.index) * i64::from(job.fps[1]),
			job.fps[0].into(),
		);
		if let Some(g) = self.gpu.as_ref() {
			let data =
				self.project
					.render_target(time, &mut self.media, Some(g), 1, Target::Video)?;
			job.write(time, &data, true)?;
		} else {
			let data = self.frame(time)?;
			job.write(time, &data, false)?;
		}
		let left = job.count - job.index;
		if let Some(mut pos) = job.audio_pos {
			let duration = (self.project.root.duration.to_f64() * 48000.).round() as i64;
			let target = if left == 0 {
				duration
			} else {
				((job.index as i128 * 48000 * job.fps[1] as i128 / job.fps[0] as i128) as i64)
					.min(duration)
					/ 1024
					* 1024
			};
			while pos < target {
				let n = (target - pos).min(32768) as usize;
				let data = self.audio(pos, n)?;
				job.encoder
					.write_audio(&data, n as i32)
					.map_err(|e| format!("Audio encode: {e:?}"))?;
				pos += n as i64;
			}
			job.audio_pos = Some(pos);
		}
		if left > 0 {
			self.job = Some(job)
		} else {
			job.finish()?
		}
		Ok(left)
	}
	/// Discard a partial export.
	pub fn cancel(&mut self) {
		self.job = None
	}
}
struct Export {
	audio_pos: Option<i64>,
	encoder: Arc<dyn Encoder>,
	temp: PathBuf,
	dest: PathBuf,
	index: u32,
	count: u32,
	fps: [i32; 2],
	frame: Frame,
}
impl Drop for Export {
	fn drop(&mut self) {
		let _ = self.encoder.close();
		let _ = fs::remove_file(&self.temp);
	}
}
impl Export {
	fn new(
		path: &Path,
		fps: [i32; 2],
		size: [u32; 2],
		duration: Rational,
		audio: bool,
	) -> Result<Self, String> {
		let [n, d] = fps;
		if n <= 0 || d <= 0 || i64::from(n) > 240 * i64::from(d) || size.iter().any(|x| x % 2 != 0)
		{
			return Err("Expected even dimensions and 0 < fps <= 240".into());
		}
		let count = (i128::from(duration.numerator()) * i128::from(n)
			+ i128::from(duration.denominator()) * i128::from(d)
			- 1)
			/ (i128::from(duration.denominator()) * i128::from(d));
		if !(1..=i32::MAX as i128).contains(&count) {
			return Err("Invalid export length".into());
		}
		if path.exists() || path.extension().and_then(|e| e.to_str()) != Some("mp4") {
			return Err("Choose a new .mp4 path".into());
		}
		let dest = std::env::current_dir()
			.map_err(|e| e.to_string())?
			.join(path);
		let temp = dest.with_file_name(format!(".quercus-{}.mp4", uuid::Uuid::new_v4()));
		let name = temp.to_str().ok_or("Expected UTF-8 path")?.as_bytes();
		let mut p = EncodingParams::default();
		if name.len() >= p.filename.len() {
			return Err("Path too long".into());
		}
		p.filename[..name.len()].copy_from_slice(name);
		p.format = 2;
		p.video_enabled = 1;
		if audio {
			p.audio_enabled = 1;
			p.audio_codec = 12;
			p.audio_sample_rate = 48000;
			p.audio_channel_layout = 3;
			p.audio_sample_format = quercus_core::SampleFormat::F32;
		}
		p.video_codec = 1;
		p.video_width = size[0] as i32;
		p.video_height = size[1] as i32;
		p.video_time_base_num = d;
		p.video_time_base_den = n;
		p.video_pixel_format = PixelFormat::F32;
		p.video_pixel_aspect_num = 1;
		p.video_pixel_aspect_den = 1;
		let encoder = create_from_params(&p).ok_or("H.264 unavailable")?;
		let params = VideoParams::new_basic(
			p.video_width,
			p.video_height,
			ocioutils::PixelFormat::from_code(PixelFormat::F32 as i32),
			4,
			1,
			1,
			0,
			1,
		);
		let mut frame = Frame::with_params(params);
		frame.allocate().map_err(|e| format!("Allocate: {e:?}"))?;
		let job = Self {
			audio_pos: audio.then_some(0),
			encoder,
			temp,
			dest,
			index: 0,
			count: count as u32,
			fps,
			frame,
		};
		job.encoder
			.configure(&p)
			.and_then(|_| job.encoder.open())
			.map_err(|e| format!("Open encoder: {e:?}"))?;
		Ok(job)
	}
	fn write(&mut self, time: Rational, rgba: &[u8], float: bool) -> Result<(), String> {
		let stride = self.frame.linesize_bytes() as usize;
		let width = self.frame.width() as usize;
		let pixel = if float { 16 } else { 4 };
		if rgba.len() != width * self.frame.height() as usize * pixel {
			return Err("invalid export buffer".into());
		}
		self.frame.timestamp = time;
		for (row, src) in self
			.frame
			.data_mut()
			.ok_or("Missing pixels")?
			.chunks_exact_mut(stride)
			.zip(rgba.chunks_exact(width * pixel))
		{
			for (dst, p) in row.chunks_exact_mut(16).zip(src.chunks_exact(pixel)) {
				if float {
					dst[..12].copy_from_slice(&p[..12]);
					dst[12..].copy_from_slice(&1f32.to_ne_bytes());
					continue;
				}
				for k in 0..4 {
					let value = if k == 3 {
						1.
					} else {
						f32::from(p[k]) * f32::from(p[3]) / 65025.
					};
					dst[k * 4..k * 4 + 4].copy_from_slice(&value.to_ne_bytes());
				}
			}
		}
		self.encoder
			.write_video(&self.frame)
			.map_err(|e| format!("Encode: {e:?}"))?;
		self.index += 1;
		Ok(())
	}
	fn finish(&self) -> Result<(), String> {
		self.encoder
			.flush()
			.map_err(|e| format!("Finalize: {e:?}"))?;
		fs::hard_link(&self.temp, &self.dest).map_err(|e| format!("Publish MP4: {e}"))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn decode_scrub_cancel_and_reopen_export() {
		// Decode-pattern tests switch the process-wide working space to legacy sRGB.
		use quercus_core::{color, colormath::WorkingColorSpace};
		let _guard = crate::eval::working_space_test_lock()
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		struct Restore(WorkingColorSpace);
		impl Drop for Restore {
			fn drop(&mut self) {
				color::set_pipeline_color_settings(self.0, color::pipeline_output_spec());
			}
		}
		let _restore = Restore(color::pipeline_working_space());
		color::set_pipeline_color_settings(
			WorkingColorSpace::AcesCg,
			color::pipeline_output_spec(),
		);
		let json=br#"{"version":1,"root":{"size":[128,72],"duration":[1,2],"layers":[{"id":1,"source_in":[1,1],"audio":{"pan":-1},"source":{"audio":{"name":"tone"}}},{"id":2,"source":{"media":{"size":[128,72],"name":"clip"}}}]}}"#;
		let project = Arc::new(Project::load(json).unwrap());
		let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
		fs::create_dir(&dir).unwrap();
		let wav = dir.join("pulse.wav");
		let mut data = b"RIFF".to_vec();
		let len = 96000u32 * 2;
		data.extend((len + 36).to_le_bytes());
		data.extend(b"WAVEfmt ");
		data.extend(16u32.to_le_bytes());
		data.extend([1, 0, 1, 0]);
		data.extend(48000u32.to_le_bytes());
		data.extend(96000u32.to_le_bytes());
		data.extend([2, 0, 16, 0]);
		data.extend(b"data");
		data.extend(len.to_le_bytes());
		for i in 0..96000 {
			data.extend(
				if i >= 48000 && i % 100 == 0 {
					12000i16
				} else {
					0
				}
				.to_le_bytes(),
			);
		}
		fs::write(&wav, data).unwrap();
		let bindings = serde_json::json!({"tone":wav,"clip":concat!(env!("CARGO_MANIFEST_DIR"),"/../../testdata/demo.mp4")});
		let mut p = Playback::new(project.clone(), bindings.to_string().as_bytes(), 8).unwrap();
		let samples = p.audio(0, 24000).unwrap();
		assert!(samples.chunks_exact(2).any(|p| p[0].abs() > 0.0001));
		assert!(samples.chunks_exact(2).all(|p| p[1] == 0.));
		let first = p.frame(Rational::new(0, 1)).unwrap();
		assert_eq!(
			p.preview(Rational::new(0, 1), 4).unwrap().len(),
			32 * 18 * 4
		);
		let next = p.frame(Rational::new(3, 10)).unwrap();
		assert_ne!(&first[..], &next[..]);
		assert!(Arc::ptr_eq(&first, &p.frame(Rational::new(0, 1)).unwrap()));
		assert_eq!(p.used, first.len() * 2 + 32 * 18 * 4);
		assert!(p.replace(project.clone(), b"bad", 0).is_err());
		assert!(Arc::ptr_eq(&first, &p.frame(Rational::new(0, 1)).unwrap()));
		p.replace(project.clone(), bindings.to_string().as_bytes(), 0)
			.unwrap();
		assert_eq!(p.used, 0);
		assert!(p.media.readers.is_empty() && p.frames.is_empty());
		let fresh = p.frame(Rational::new(0, 1)).unwrap();
		assert!(!Arc::ptr_eq(&first, &fresh));
		assert!(p.frames.is_empty());
		let path = dir.join("demo.mp4");
		assert_eq!(p.start(&path, [10, 1]).unwrap(), 5);
		assert!(p.replace(project.clone(), b"{}", 0).is_err());
		assert_eq!(p.advance().unwrap(), 4);
		p.cancel();
		assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
		p.start(&path, [10, 1]).unwrap();
		for i in (0..5).rev() {
			assert_eq!(p.advance().unwrap(), i)
		}
		assert!(p.start(&path, [10, 1]).is_err());
		Reader::stream(path.to_str().unwrap(), true).unwrap();
		let read = Reader::open(path.to_str().unwrap()).unwrap();
		let pixels = read
			.read([128, 72], Rational::new(0, 1), false)
			.unwrap()
			.to_frame()
			.unwrap()
			.data;
		assert!(pixels.chunks_exact(4).any(|p| p[0] > 16));
		drop(read);
		fs::remove_file(path).unwrap();
		drop(p);
		fs::remove_file(wav).unwrap();
		fs::remove_dir(dir).unwrap();
		let mut offline = Playback::new(project, b"{}", 0).unwrap();
		assert!(offline
			.frame(Rational::new(0, 1))
			.unwrap_err()
			.contains("clip"));
	}
}

impl Playback {
	pub(super) fn timeline_frame(
		&mut self,
		time: Rational,
	) -> Result<quercus_core::texture::Texture, String> {
		self.project.timeline_texture(
			time,
			&mut self.media,
			self.gpu
				.as_ref()
				.ok_or("GPU unavailable for composition clip")?,
		)
	}
}

#[cfg(test)]
#[test]
fn preview_reuses_canvas_and_invalidates_on_replace() {
	let scene = |red: u8| {
		Arc::new(Project::load(serde_json::json!({
		"version":1,"root":{"size":[16,16],"duration":[2,1],"layers":[{
			"id":1,"source":{"vector":{"size":[16,16],"shapes":[{
				"contours":[{"keys":[{"time":[0,1],"vertices":[[1,1,0,0,0,0],[15,1,0,0,0,0],[15,15,0,0,0,0],[1,15,0,0,0,0]]}]}],
				"fill":{"solid":[red,0,0,255]}
			}]}}
		}]}
	}).to_string().as_bytes()).unwrap())
	};
	let mut p = Playback::new(scene(255), b"{}", 1).unwrap();
	if p.gpu.is_none() {
		return;
	}
	let at = Rational::new(0, 1);
	let a = p.frame(at).unwrap();
	assert!(p.canvas.is_some());
	for (x, y) in [(0, 0), (1, 1), (8, 4), (15, 15)] {
		let i = ((16 * y + x) * 4) as usize;
		assert_eq!(p.sample_pixel(at, 1, x, y).unwrap(), a[i..i + 4]);
	}
	assert!(p.sample_pixel(at, 1, 16, 0).is_err());
	assert_eq!(p.preview(at, 257).unwrap().len(), 16 * 16 * 16);
	assert_eq!(p.gpu.as_ref().unwrap().node_count(), 1);
	p.replace(scene(255), b"{}", 1).unwrap();
	assert!(p.canvas.is_none());
	assert_eq!(a, p.frame(at).unwrap());
	assert_eq!(p.gpu.as_ref().unwrap().node_count(), 1);
	p.replace(scene(0), b"{}", 1).unwrap();
	assert_ne!(a, p.frame(at).unwrap());
	assert_eq!(p.gpu.as_ref().unwrap().node_count(), 2);
	let background = |stops: f64, top: u8| {
		Arc::new(
			Project::load(
				serde_json::json!({
					"version":1,"root":{"size":[16,16],"duration":[2,1],"layers":[
						{"id":1,"source":{"solid":{"size":[16,16],"rgba":[128,0,0,255]}},
						 "effects":[{"type_id":"exposure","params":{"stops":stops}}]},
						{"id":2,"source":{"solid":{"size":[16,16],"rgba":[0,top,0,64]}}}
					]}
				})
				.to_string()
				.as_bytes(),
			)
			.unwrap(),
		)
	};
	p.replace(background(0., 0), b"{}", 1).unwrap();
	let before = p.frame(at).unwrap();
	assert_eq!(p.gpu.as_ref().unwrap().node_count(), 3);
	p.replace(background(0., 255), b"{}", 1).unwrap();
	assert_ne!(before, p.frame(at).unwrap());
	assert_eq!(p.gpu.as_ref().unwrap().node_count(), 3);
	p.replace(background(1., 0), b"{}", 1).unwrap();
	assert_ne!(before, p.frame(at).unwrap());
	assert_eq!(p.gpu.as_ref().unwrap().node_count(), 4);
	p.replace(scene(0), b"{}", 0).unwrap();
	assert_eq!(p.gpu.as_ref().unwrap().node_count(), 0);
	p.frame(at).unwrap();
	assert!(p.canvas.is_none());
}
