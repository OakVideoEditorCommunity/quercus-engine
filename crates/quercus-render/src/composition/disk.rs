//! Optional second-level cache. One private namespace per immutable player snapshot.
use super::*;
use quercus_core::{texture::Frame, PixelFormat};
use std::{collections::VecDeque, fs, path::PathBuf};

pub(super) struct Disk {
	dir: PathBuf,
	files: VecDeque<(PathBuf, usize)>,
	used: usize,
}
impl Disk {
	pub fn open(options: u32) -> Option<Self> {
		if options & 0x80000000 == 0 {
			return None;
		}
		let root = std::env::var_os("OAK_EFFECTS_CACHE_DIR").map_or_else(
			|| PathBuf::from(crate::manager::disk_cache_path()),
			PathBuf::from,
		);
		if !root.is_absolute() {
			return None;
		}
		fs::create_dir_all(&root).ok()?;
		let dir = root.join(format!("effects-{}", crate::cache::create_uuid_text()));
		let mut builder = fs::DirBuilder::new();
		#[cfg(unix)]
		{
			use std::os::unix::fs::DirBuilderExt;
			builder.mode(0o700);
		}
		builder.create(&dir).ok()?;
		Some(Self {
			dir,
			files: VecDeque::new(),
			used: 0,
		})
	}
	fn file(&self, time: Rational, mode: u32) -> PathBuf {
		self.dir.join(format!(
			"{}-{}-{mode}.cache",
			time.numerator(),
			time.denominator()
		))
	}
	pub fn read(&mut self, time: Rational, mode: u32, len: usize) -> Option<Vec<u8>> {
		let path = self.file(time, mode);
		let i = self.files.iter().position(|(p, _)| *p == path)?;
		let entry = self.files.remove(i)?;
		self.files.push_back(entry);
		let f = crate::frameio::load_cache_frame(path.to_str()?).ok()?;
		(f.timestamp == time && f.data.len() == len).then_some(f.data)
	}
	pub fn write(&mut self, time: Rational, mode: u32, size: [u32; 2], pixels: Vec<u8>) -> Vec<u8> {
		let path = self.file(time, mode);
		let len = pixels.len();
		let frame = Frame {
			width: size[0] as i32,
			height: size[1] as i32,
			channels: 4,
			format: if mode < 256 {
				PixelFormat::U8
			} else {
				PixelFormat::F32
			},
			data: pixels,
			timestamp: time,
			..Default::default()
		};
		if let Some(i) = self.files.iter().position(|(p, _)| *p == path) {
			self.used -= self.files.remove(i).unwrap().1;
		}
		while self.used + len > 2_147_483_648 || self.files.len() >= 2048 {
			let Some((file, n)) = self.files.pop_front() else {
				break;
			};
			self.used -= n;
			let _ = fs::remove_file(file);
		}
		if path
			.to_str()
			.is_some_and(|p| crate::frameio::save_cache_frame(p, &frame).is_ok())
		{
			self.files.push_back((path, len));
			self.used += len;
		}
		frame.data
	}
}
impl Drop for Disk {
	fn drop(&mut self) {
		for (path, _) in &self.files {
			let _ = fs::remove_file(path);
		}
		let _ = fs::remove_dir(&self.dir);
	}
}
#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn separates_modes_and_drops_files() {
		let path = std::env::temp_dir().join(crate::cache::create_uuid_text());
		fs::create_dir(&path).unwrap();
		let t = Rational::new(1, 2);
		{
			let mut disk = Disk {
				dir: path.clone(),
				files: VecDeque::new(),
				used: 0,
			};
			disk.write(t, 1, [1, 1], vec![20; 4]);
			disk.write(t, 257, [1, 1], vec![12; 16]);
			assert_eq!(disk.read(t, 1, 4).unwrap(), vec![20; 4]);
			assert_eq!(disk.read(t, 257, 16).unwrap(), vec![12; 16]);
			assert!(disk.read(t, 513, 16).is_none());
		}
		assert!(!path.exists());
	}
}
