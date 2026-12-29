//! Sidecars are staged next to the destination and published only on success.
use super::{Captions, Id};
use std::path::{Path, PathBuf};
use std::{fs, io};

#[derive(Clone, Debug, Default)]
pub struct Delivery {
	pub streams: Vec<SubtitleStream>,
	pub burn: Vec<Id>,
	pub sidecars: Vec<Id>,
	pub overwrite: Vec<PathBuf>,
}
impl Captions {
	pub fn delivery(&self) -> Delivery {
		Delivery {
			burn: self
				.tracks
				.iter()
				.filter(|t| t.visible)
				.map(|t| t.id)
				.collect(),
			..Default::default()
		}
	}
	/// Build an immutable delivery plane without editing timeline visibility.
	pub fn burn_plane(&self, d: &Delivery) -> Result<Self, String> {
		self.validate()?;
		if d.burn
			.iter()
			.chain(&d.sidecars)
			.any(|id| !self.tracks.iter().any(|t| t.id == *id))
		{
			return Err("Subtitle selection changed".into());
		}
		Ok(Self {
			tracks: self
				.tracks
				.iter()
				.filter(|t| d.burn.contains(&t.id))
				.cloned()
				.map(|mut t| {
					t.visible = true;
					t
				})
				.collect(),
		})
	}
	/// Enumerate output names without serializing cues outside the selected range.
	pub fn sidecar_paths(&self, d: &Delivery, path: &Path) -> Result<Vec<PathBuf>, String> {
		self.validate()?;
		let stem = path
			.file_stem()
			.and_then(|s| s.to_str())
			.ok_or("Invalid output path")?;
		Ok(self
			.tracks
			.iter()
			.enumerate()
			.filter(|(_, t)| d.sidecars.contains(&t.id))
			.map(|(i, t)| path.with_file_name(format!("{stem}.S{:02}.{}.srt", i + 1, t.language)))
			.collect())
	}
	/// The range is in seconds, start inclusive and end exclusive. Timestamps
	/// are relative to that start and rounded to nearest ms, half up.
	pub fn sidecars(
		&self,
		d: &Delivery,
		path: &Path,
		tb: (i64, i64),
		range: Option<((i32, i32), (i32, i32))>,
	) -> Result<Vec<(PathBuf, String)>, String> {
		self.burn_plane(d)?;
		let ((a, ad), (b, bd)) = range.unwrap_or(((0, 1), (i32::MAX, 1)));
		if a < 0
			|| ad <= 0
			|| bd <= 0
			|| a as i64 * bd as i64 >= b as i64 * ad as i64
			|| !(1..=i32::MAX as i64).contains(&tb.0)
			|| !(1..=i32::MAX as i64).contains(&tb.1)
		{
			return Err("Invalid delivery clock".into());
		}
		let (a, ad, b, bd) = (a as i128, ad as i128, b as i128, bd as i128);
		let den = tb.1 as i128;
		let ms = |n: i128, d: i128| (((n * ad - a * d) * 1000 + d * ad / 2) / (d * ad)) as i64;
		let names = self.sidecar_paths(d, path)?;
		let mut result = vec![];
		for (name, t) in names
			.into_iter()
			.zip(self.tracks.iter().filter(|t| d.sidecars.contains(&t.id)))
		{
			let mut data = String::new();
			let mut n = 0;
			for c in &t.cues {
				let start = c.start as i128 * tb.0 as i128;
				let end = c.end as i128 * tb.0 as i128;
				if end * ad <= a * den || start * bd >= b * den {
					continue;
				}
				let start = if start * ad <= a * den {
					0
				} else {
					ms(start, den)
				};
				let end = if end * bd >= b * den {
					ms(b, bd)
				} else {
					ms(end, den)
				};
				if end <= start
					|| end >= 3600000000000
					|| c.text.trim().is_empty()
					|| c.text.ends_with('\n')
					|| c.text.contains('\r')
					|| c.text
						.lines()
						.any(|l| l.trim().is_empty() || super::srt::range_like(l))
				{
					return Err(format!(
						"{}: cannot represent cue at frame {} in SRT",
						t.name, c.start
					));
				}
				n += 1;
				data.push_str(&format!(
					"{n}\n{} --> {}\n{}\n\n",
					stamp(start),
					stamp(end),
					c.text
				));
			}
			if n == 0 {
				return Err(format!("{}: no cues in export range", t.name));
			}
			result.push((name, data));
		}
		Ok(result)
	}
}
pub(super) fn stamp(t: i64) -> String {
	format!(
		"{:02}:{:02}:{:02},{:03}",
		t / 3600000,
		t / 60000 % 60,
		t / 1000 % 60,
		t % 1000
	)
}

pub struct StagedSidecars {
	dir: PathBuf,
	paths: Vec<PathBuf>,
	overwrite: Vec<PathBuf>,
}
impl Drop for StagedSidecars {
	fn drop(&mut self) {
		for i in 0..self.paths.len() {
			let _ = fs::remove_file(self.dir.join(i.to_string()));
		}
		let _ = fs::remove_dir(&self.dir);
	}
}
impl StagedSidecars {
	pub fn new(files: &[(PathBuf, String)], overwrite: Vec<PathBuf>) -> io::Result<Self> {
		let parent = files
			.first()
			.and_then(|p| p.0.parent())
			.ok_or(io::ErrorKind::InvalidInput)?;
		let dir = parent.join(format!(".oak-{}", Id::new_v4()));
		fs::create_dir(&dir)?;
		let mut stage = Self {
			dir,
			paths: vec![],
			overwrite,
		};
		for (i, (path, data)) in files.iter().enumerate() {
			if path.parent() != Some(parent) || stage.paths.contains(path) {
				return Err(io::ErrorKind::InvalidInput.into());
			}
			if path.try_exists()? && (!stage.overwrite.contains(path) || !path.is_file()) {
				return Err(io::Error::new(
					io::ErrorKind::AlreadyExists,
					path.display().to_string(),
				));
			}
			stage.paths.push(path.clone());
			fs::write(stage.dir.join(i.to_string()), data)?;
		}
		Ok(stage)
	}
	pub fn publish(mut self) -> io::Result<()> {
		self.install(|| false)
	}
	fn install(&mut self, cancel: impl Fn() -> bool) -> io::Result<()> {
		let check = || {
			if cancel() {
				Err(io::Error::other("Cancelled"))
			} else {
				Ok(())
			}
		};
		let mut backups = vec![];
		let mut installed = vec![];
		let result = (|| {
			for (i, path) in self.paths.iter().enumerate() {
				check()?;
				if self.overwrite.contains(path) && path.try_exists()? {
					if !path.is_file() {
						return Err(io::ErrorKind::AlreadyExists.into());
					}
					let backup = self.dir.join(format!("{i}.bak"));
					fs::rename(path, &backup)?;
					backups.push((backup, path));
				}
				let staged = self.dir.join(i.to_string());
				match fs::hard_link(&staged, path) {
					Ok(()) => installed.push(path),
					Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
					Err(_) => {
						// On volumes without hard links, keep no-clobber semantics
						// and register the new file for rollback before copying.
						let mut input = fs::File::open(staged)?;
						let mut output = fs::File::create_new(path)?;
						installed.push(path);
						use io::{Read, Write};
						let mut buf = vec![0; 262144];
						loop {
							check()?;
							let n = input.read(&mut buf)?;
							if n == 0 {
								break;
							}
							output.write_all(&buf[..n])?;
						}
						output.sync_all()?;
					}
				}
			}
			check()
		})();
		if result.is_err() {
			for path in installed {
				let _ = fs::remove_file(path);
			}
			for (backup, path) in backups {
				if !path.exists() {
					let _ = fs::rename(backup, path);
				}
			}
		} else {
			for (backup, _) in backups {
				let _ = fs::remove_file(backup);
			}
		}
		result
	}
}
#[test]
fn isolated_delivery() {
	use super::{parse_srt, Cue, Track};
	let mut doc = Captions::default();
	for _ in 0..3 {
		let mut t = Track::new("../title", "zh");
		t.cues.push(Cue::new(0, 24, "你好\nHello"));
		t.cues.push(Cue::new(24, 48, "B"));
		doc.tracks.push(t);
	}
	doc.tracks[1].visible = false;
	let mut d = doc.delivery();
	assert_eq!(d.burn.len(), 2);
	d.sidecars = doc.tracks.iter().map(|t| t.id).collect();
	let dir = std::env::temp_dir().join(Id::new_v4().to_string());
	fs::create_dir(&dir).unwrap();
	let files = doc
		.sidecars(&d, &dir.join("clip.mp4"), (1, 24), Some(((1, 2), (1, 1))))
		.unwrap();
	let out = dir.join("title.mp4");
	assert!(doc
		.sidecars(&d, &out, (1, 24), Some(((2, 1), (3, 1))))
		.is_err());
	let mut test = doc.clone();
	test.tracks[0].cues[0].start = 12;
	assert!(test.sidecars(&d, &out, (1001, 24000), None).unwrap()[0]
		.1
		.contains("00:00:00,501"));
	test.tracks[0].cues = vec![Cue::new(49, 80, "Hi")];
	assert!(test
		.sidecars(&d, &out, (1, 48), Some(((4, 48), (2, 1))))
		.unwrap()[0]
		.1
		.contains("00:00:00,938"));
	assert_eq!(files.len(), 3);
	assert_ne!(files[0].0, files[1].0);
	drop(StagedSidecars::new(&files, vec![]).unwrap());
	assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
	let staged = StagedSidecars::new(&files, vec![]).unwrap();
	fs::write(&files[1].0, "old").unwrap();
	assert!(staged.publish().is_err());
	assert!(!files[0].0.exists());
	assert!(StagedSidecars::new(&files, vec![]).is_err());
	assert_eq!(fs::read_to_string(&files[1].0).unwrap(), "old");
	let stage = StagedSidecars::new(&files, vec![files[1].0.clone()]).unwrap();
	fs::write(&files[2].0, "concurrent").unwrap();
	assert!(stage.publish().is_err());
	assert_eq!(fs::read_to_string(&files[2].0).unwrap(), "concurrent");
	assert_eq!(fs::read_to_string(&files[1].0).unwrap(), "old");
	fs::remove_file(&files[2].0).unwrap();
	StagedSidecars::new(&files, vec![files[1].0.clone()])
		.unwrap()
		.publish()
		.unwrap();
	for (p, _) in files {
		let cues = parse_srt(&fs::read(p).unwrap(), (1, 24), 0).unwrap();
		assert_eq!(cues.len(), 1);
		assert_eq!(
			(cues[0].start, cues[0].end, cues[0].text.as_str()),
			(0, 12, "你好\nHello")
		)
	}
	fs::remove_dir_all(dir).unwrap();
}
/// Stream settings are independent of both burn and companion files.
#[derive(Clone, Copy, Debug)]
pub struct SubtitleStream {
	pub id: Id,
	pub default: bool,
	pub forced: bool,
}
/// Own the uncaptioned Matroska stage and subtitle sources for one export.
/// Final files and any companion files are published in a single rollback group.
pub struct Matroska {
	stage: StagedSidecars,
	video: PathBuf,
	inputs: Vec<(PathBuf, String, String, SubtitleStream)>,
}
impl Drop for Matroska {
	fn drop(&mut self) {
		let _ = fs::remove_file(&self.video);
		for (p, ..) in &self.inputs {
			let _ = fs::remove_file(p);
		}
	}
}
fn ffmpeg_command() -> std::process::Command {
	#[allow(unused_mut)]
	let mut command = std::process::Command::new("ffmpeg");
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		command.creation_flags(CREATE_NO_WINDOW);
	}
	command
}

impl Matroska {
	pub fn prepare(
		doc: &Captions,
		d: &Delivery,
		path: &Path,
		tb: (i64, i64),
		range: Option<((i32, i32), (i32, i32))>,
	) -> Result<Self, String> {
		if !path
			.extension()
			.is_some_and(|s| s.eq_ignore_ascii_case("mkv"))
			|| d.streams.is_empty()
			|| d.streams.iter().filter(|s| s.default).count() > 1
		{
			return Err("Use Matroska .mkv and at most one default stream".into());
		}
		let selected = Delivery {
			sidecars: d.streams.iter().map(|s| s.id).collect(),
			..Default::default()
		};
		let subtitles = doc.sidecars(&selected, path, tb, range)?;
		if subtitles.len() != d.streams.len() {
			return Err("Duplicate subtitle stream".into());
		}
		let output = ffmpeg_command()
			.args(["-hide_banner", "-demuxers"])
			.output()
			.map_err(|e| format!("Install FFmpeg with SubRip support ({e})"))?;
		if !output.status.success()
			|| !String::from_utf8_lossy(&output.stdout)
				.lines()
				.any(|l| l.split_whitespace().nth(1) == Some("srt"))
		{
			return Err("FFmpeg lacks SRT support".into());
		}
		let mut files = vec![(path.to_owned(), String::new())];
		if !d.sidecars.is_empty() {
			files.extend(doc.sidecars(d, path, tb, range)?)
		}
		let stage = StagedSidecars::new(&files, d.overwrite.clone()).map_err(|e| e.to_string())?;
		let base = stage.dir.canonicalize().map_err(|e| e.to_string())?;
		let mut out = Self {
			stage,
			video: base.join("video.mkv"),
			inputs: vec![],
		};
		for ((_, text), t) in subtitles.into_iter().zip(
			doc.tracks
				.iter()
				.filter(|t| selected.sidecars.contains(&t.id)),
		) {
			let s = d
				.streams
				.iter()
				.find(|s| s.id == t.id)
				.ok_or("Unknown subtitle stream")?;
			let file = base.join(format!("{}.srt", t.id));
			out.inputs
				.push((file.clone(), t.language.clone(), t.name.clone(), *s));
			fs::write(file, text).map_err(|e| e.to_string())?;
		}
		Ok(out)
	}
	pub fn video(&self) -> &Path {
		&self.video
	}
	pub fn finish(mut self, cancel: &std::sync::atomic::AtomicBool) -> Result<(), String> {
		use std::process::Stdio;
		let cancelled = || cancel.load(std::sync::atomic::Ordering::Acquire);
		if cancelled() {
			return Err("Cancelled".into());
		}
		let mut cmd = ffmpeg_command();
		cmd.args(["-nostdin", "-v", "error", "-y", "-i"])
			.arg(&self.video);
		for (p, ..) in &self.inputs {
			cmd.args(["-f", "srt", "-i"]).arg(p);
		}
		cmd.args(["-map", "0:v:0", "-map", "0:a?", "-c", "copy"]);
		for (i, (_, language, title, s)) in self.inputs.iter().enumerate() {
			let flags = match (s.default, s.forced) {
				(true, true) => "default+forced",
				(true, false) => "default",
				(false, true) => "forced",
				_ => "0",
			};
			cmd.args([
				"-map",
				&format!("{}:s:0", i + 1),
				&format!("-metadata:s:s:{i}"),
				&format!("language={language}"),
				&format!("-metadata:s:s:{i}"),
				&format!("title={title}"),
				&format!("-disposition:s:{i}"),
				flags,
			]);
		}
		let mut child = cmd
			.args(["-f", "matroska"])
			.arg(self.video.with_file_name("0"))
			.stdin(Stdio::null())
			.spawn()
			.map_err(|e| e.to_string())?;
		loop {
			if cancelled() {
				let _ = child.kill();
				let _ = child.wait();
				return Err("Cancelled".into());
			}
			match child.try_wait() {
				Ok(Some(status)) => {
					if !status.success() {
						return Err(format!("Matroska subtitle mux failed {status}"));
					}
					break;
				}
				Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
				Err(e) => {
					let _ = child.kill();
					let _ = child.wait();
					return Err(e.to_string());
				}
			}
		}
		if cancelled() {
			return Err("Cancelled".into());
		}
		self.stage.install(cancelled).map_err(|e| e.to_string())
	}
}
#[test]
fn selectable_streams() {
	use super::{Cue, Track};
	use std::process::Command;
	use std::sync::atomic::AtomicBool;
	if ["ffmpeg", "ffprobe"]
		.iter()
		.any(|cmd| Command::new(cmd).arg("-version").output().is_err())
	{
		return;
	}
	let dir = std::env::temp_dir().join(Id::new_v4().to_string());
	fs::create_dir(&dir).unwrap();
	let path = dir.join("movie.mkv");
	let mut doc = Captions::default();
	let mut d = Delivery::default();
	for (lang, txt) in [("zho", "中文字幕{\\an8}"), ("ara", "مرحبا 12")] {
		let mut t = Track::new(txt, lang);
		t.cues.push(Cue::new(15, 22, txt));
		d.streams.push(SubtitleStream {
			id: t.id,
			default: lang == "zho",
			forced: lang == "ara",
		});
		doc.tracks.push(t)
	}
	let range = Some(((1, 1), (2, 1)));
	let plan = || Matroska::prepare(&doc, &d, &path, (1, 10), range).unwrap();
	assert!(Matroska::prepare(&doc, &d, &path.with_extension("mp4"), (1, 10), range).is_err());
	assert!(plan().finish(&AtomicBool::new(true)).is_err());
	assert!(!path.exists());
	assert!(plan().finish(&AtomicBool::new(false)).is_err());
	assert!(!path.exists());
	let m = plan();
	assert!(Command::new("ffmpeg")
		.args([
			"-loglevel",
			"error",
			"-f",
			"lavfi",
			"-i",
			"color=size=64x64:rate=10:duration=1",
			"-f",
			"lavfi",
			"-i",
			"sine=duration=1",
			"-c:v",
			"ffv1",
			"-c:a",
			"pcm_s16le"
		])
		.arg(m.video())
		.status()
		.unwrap()
		.success());
	let hash = |path: &Path| {
		Command::new("ffmpeg")
			.arg("-i")
			.arg(path)
			.args(["-map", "0:v", "-map", "0:a", "-f", "hash", "-"])
			.output()
			.unwrap()
			.stdout
	};
	let av = hash(m.video());
	assert!(!av.is_empty());
	m.finish(&AtomicBool::new(false)).unwrap();
	assert_eq!(av, hash(&path));
	let info = Command::new("ffprobe")
		.args([
			"-v",
			"error",
			"-show_streams",
			"-show_format",
			"-of",
			"json",
		])
		.arg(&path)
		.output()
		.unwrap();
	let json: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
	assert_eq!(json["format"]["duration"], "1.000000");
	for (i, t) in doc.tracks.iter().enumerate() {
		let s = &json["streams"][2 + i];
		assert_eq!(s["codec_name"], "subrip");
		assert_eq!(s["tags"]["title"], t.name);
		assert_eq!(s["tags"]["language"], t.language);
		assert_eq!(s["disposition"]["default"], 1 - i);
		assert_eq!(s["disposition"]["forced"], i);
		let result = Command::new("ffmpeg")
			.arg("-i")
			.arg(&path)
			.args([
				"-map",
				&format!("0:s:{i}"),
				"-c:s",
				"copy",
				"-f",
				"srt",
				"-",
			])
			.output()
			.unwrap();
		let cues = super::parse_srt(&result.stdout, (1, 10), 0).unwrap();
		assert_eq!(
			(cues[0].start, cues[0].end, &cues[0].text),
			(5, 10, &t.name)
		);
	}
	fs::remove_file(&path).unwrap();
	fs::remove_dir(dir).unwrap();
}
