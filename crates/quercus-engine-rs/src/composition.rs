//! Standalone 2D compositions and CPU frame rendering.

use std::ffi::c_void;

#[cfg_attr(
	all(windows, feature = "engine-cdylib"),
	windows,
	link(
		name = "quercus_engine.dll.lib",
		kind = "dylib",
		modifiers = "+verbatim"
	)
)]
#[cfg_attr(
	all(not(windows), feature = "engine-cdylib"),
	link(name = "quercus_engine", kind = "dylib")
)]
unsafe extern "C" {
	fn quercus_composition_query(
		kind: u32,
		data: *const u8,
		len: usize,
		dst: *mut u8,
		capacity: usize,
	) -> usize;
	fn quercus_composition_import_aep(
		data: *const u8,
		len: usize,
		dst: *mut u8,
		capacity: usize,
	) -> usize;
	fn quercus_composition_player_new(
		handle: *const c_void,
		bindings: *const u8,
		len: usize,
		cache_mib: u32,
	) -> *const c_void;
	fn quercus_composition_player_replace(
		handle: *const c_void,
		scene: *const c_void,
		bindings: *const u8,
		len: usize,
		cache_mib: u32,
	) -> i32;
	fn quercus_composition_player_release(handle: *const c_void);
	fn quercus_composition_player_add_ref(handle: *const c_void);
	fn quercus_composition_player_backend(
		handle: *const c_void,
		dst: *mut u8,
		capacity: usize,
	) -> usize;
	fn quercus_composition_player_audio(
		handle: *const c_void,
		start: i64,
		dst: *mut f32,
		capacity: usize,
	) -> usize;
	fn quercus_composition_player_pixel(
		handle: *const c_void,
		num: i32,
		den: i32,
		divider: u32,
		x: u32,
		y: u32,
		dst: *mut u8,
	) -> usize;
	fn quercus_composition_player_copy(
		handle: *const c_void,
		num: i32,
		den: i32,
		divider: u32,
		dst: *mut u8,
		capacity: usize,
	) -> usize;
	fn quercus_composition_player_export(
		handle: *const c_void,
		action: u32,
		path: *const u8,
		len: usize,
		num: i32,
		den: i32,
	) -> i32;

	fn quercus_composition_load(data: *const u8, len: usize) -> *const c_void;
	fn quercus_composition_add_ref(handle: *const c_void);
	fn quercus_composition_release(handle: *const c_void);
	fn quercus_composition_copy(
		handle: *const c_void,
		operation: u32,
		num: i32,
		den: i32,
		frames: *const u8,
		frame_len: usize,
		dst: *mut u8,
		capacity: usize,
	) -> usize;
}

/// Immutable, validated composition. Clones share the compiled scene.
pub struct Composition(*const c_void);
impl Clone for Composition {
	fn clone(&self) -> Self {
		unsafe { quercus_composition_add_ref(self.0) };
		Self(self.0)
	}
}
impl Drop for Composition {
	fn drop(&mut self) {
		unsafe { quercus_composition_release(self.0) }
	}
}
impl Composition {
	/// Load a v1 UTF-8 composition document. Invalid documents return None.
	pub fn load(json: &[u8]) -> Option<Self> {
		let ptr = unsafe { quercus_composition_load(json.as_ptr(), json.len()) };
		if ptr.is_null() { None } else { Some(Self(ptr)) }
	}
	/// Copy normalized JSON (0), frame plan JSON (1) or straight RGBA8 (2).
	/// Pass a null destination to query capacity. Zero indicates an error.
	fn copy(&self, operation: u32, [num, den]: [i32; 2], frames: &[u8]) -> Option<Vec<u8>> {
		let call = |dst, capacity| unsafe {
			quercus_composition_copy(
				self.0,
				operation,
				num,
				den,
				frames.as_ptr(),
				frames.len(),
				dst,
				capacity,
			)
		};
		let len = call(std::ptr::null_mut(), 0);
		if len == 0 {
			return None;
		}
		let mut data = vec![0; len];
		(call(data.as_mut_ptr(), len) == len).then_some(data)
	}
	/// Save the normalized JSON document.
	pub fn save(&self) -> Option<Vec<u8>> {
		self.copy(0, [0, 1], &[])
	}
	/// Get the ordered JSON frame requests at [numerator, denominator] seconds.
	pub fn plan(&self, time: [i32; 2]) -> Option<Vec<u8>> {
		self.copy(1, time, &[])
	}
	/// Render concatenated RGBA8 inputs in plan order to a straight RGBA8 canvas.
	pub fn render(&self, time: [i32; 2], frames: &[u8]) -> Option<Vec<u8>> {
		self.copy(2, time, frames)
	}
}

#[test]
fn composition_abi_round_trip() {
	assert!(Composition::load(b"{}").is_none());
	let doc=Composition::load(br#"{"version":1,"root":{"size":[1,1],"duration":[1,1],"layers":[{"id":1,"source":{"media":{"name":"A","size":[1,1]}}}]}}"#).unwrap();
	let copy = doc.clone();
	drop(doc);
	let restored = Composition::load(&copy.save().unwrap()).unwrap();
	assert!(restored.plan([1, 1]).is_none());
	assert!(restored.plan([0, 1]).is_some());
	assert!(restored.render([0, 1], &[]).is_none());
	assert_eq!(
		restored.render([0, 1], &[10, 20, 30, 255]).unwrap(),
		[10, 20, 30, 255]
	);
}

/// Convert an AEP into UTF-8 JSON with compositions, assets and import warnings.
/// No path is accessed. Each `compositions[i].document` can be loaded separately.
pub fn import_aep(bytes: &[u8]) -> Option<Vec<u8>> {
	let len = unsafe {
		quercus_composition_import_aep(bytes.as_ptr(), bytes.len(), std::ptr::null_mut(), 0)
	};
	if len == 0 {
		return None;
	}
	let mut result = vec![0; len];
	(unsafe {
		quercus_composition_import_aep(bytes.as_ptr(), bytes.len(), result.as_mut_ptr(), len)
	} == len)
		.then_some(result)
}
/// One media session with bounded frame cache and incremental video export.
pub struct Player(*const c_void);
// SAFETY: all native player access is serialized by a mutex.
unsafe impl Send for Player {}
impl Drop for Player {
	fn drop(&mut self) {
		unsafe { quercus_composition_player_release(self.0) }
	}
}
impl Composition {
	/// Bind approved local files by name using UTF-8 JSON and a cache budget up to 1024 MiB.
	pub fn player(&self, bindings: &[u8], cache_mib: u32) -> Option<Player> {
		let ptr = unsafe {
			quercus_composition_player_new(self.0, bindings.as_ptr(), bindings.len(), cache_mib)
		};
		if ptr.is_null() {
			None
		} else {
			Some(Player(ptr))
		}
	}
}
impl Player {
	/// Swap preview content and reset the frame cache while retaining GPU pipelines.
	pub fn replace(&mut self, scene: &Composition, bindings: &[u8], cache_mib: u32) -> bool {
		unsafe {
			quercus_composition_player_replace(
				self.0,
				scene.0,
				bindings.as_ptr(),
				bindings.len(),
				cache_mib,
			) == 1
		}
	}
	/// Active compositor name, including CPU fallback.
	pub fn backend(&self) -> String {
		let n = unsafe { quercus_composition_player_backend(self.0, std::ptr::null_mut(), 0) };
		let mut bytes = vec![0; n];
		let written = unsafe { quercus_composition_player_backend(self.0, bytes.as_mut_ptr(), n) };
		bytes.truncate(written);
		String::from_utf8_lossy(&bytes).into_owned()
	}
	/// Mix interleaved stereo at 48 kHz starting at the given sample frame.
	pub fn audio(&mut self, start: i64, dst: &mut [f32]) -> Result<(), String> {
		let n =
			unsafe { quercus_composition_player_audio(self.0, start, dst.as_mut_ptr(), dst.len()) };
		if n == 0 || n != dst.len() {
			Err(self.error())
		} else {
			Ok(())
		}
	}

	fn error(&self) -> String {
		let len =
			unsafe { quercus_composition_player_copy(self.0, 0, 0, 1, std::ptr::null_mut(), 0) };
		let mut message = vec![0; len];
		unsafe { quercus_composition_player_copy(self.0, 0, 0, 1, message.as_mut_ptr(), len) };
		String::from_utf8_lossy(&message).into_owned()
	}
	/// Decode and composite one RGBA8 frame at the requested rational time.
	pub fn frame(&mut self, [n, d]: [i32; 2]) -> Result<Vec<u8>, String> {
		self.preview([n, d], 1)
	}
	/// Read one straight sRGB pixel at preview resolution on GPU players.
	pub fn pixel(&mut self, [n, d]: [i32; 2], divider: u32, x: u32, y: u32) -> Option<[u8; 4]> {
		let mut rgba = [0; 4];
		(unsafe {
			quercus_composition_player_pixel(self.0, n, d, divider, x, y, rgba.as_mut_ptr())
		} == 4)
			.then_some(rgba)
	}
	/// Render at a resolution divider of 1, 2, 4 or 8.
	pub fn preview(&mut self, [n, d]: [i32; 2], divider: u32) -> Result<Vec<u8>, String> {
		if d <= 0 {
			return Err("Expected a positive denominator".into());
		}
		let len = unsafe {
			quercus_composition_player_copy(self.0, n, d, divider, std::ptr::null_mut(), 0)
		};
		let mut pixels = vec![0; len];
		if len == 0
			|| unsafe {
				quercus_composition_player_copy(self.0, n, d, divider, pixels.as_mut_ptr(), len)
			} != len
		{
			return Err(self.error());
		}
		Ok(pixels)
	}
	fn command(&mut self, action: u32, path: &str, [n, d]: [i32; 2]) -> Result<u32, String> {
		let result = unsafe {
			quercus_composition_player_export(self.0, action, path.as_ptr(), path.len(), n, d)
		};
		u32::try_from(result).map_err(|_| self.error())
	}
	/// Start a silent H.264 MP4 at a rational frame rate and return the total frame count.
	pub fn start_export(&mut self, path: &str, fps: [i32; 2]) -> Result<u32, String> {
		self.command(0, path, fps)
	}
	/// Write one frame and return how many remain. Zero signals publication.
	pub fn advance(&mut self) -> Result<u32, String> {
		self.command(1, "", [0, 1])
	}
	/// Cancel and discard any partial file.
	pub fn cancel(&mut self) -> Result<(), String> {
		self.command(2, "", [0, 1]).map(|_| ())
	}
}
#[test]
fn composition_player_lifetime() {
	let doc =
		Composition::load(br#"{"version":1,"root":{"size":[2,1],"duration":[1,1],"layers":[]}}"#)
			.unwrap();
	let mut player = doc.player(b"{}", 1).unwrap();
	assert!(!player.backend().is_empty());
	let mut stereo = [1.; 32];
	player.audio(0, &mut stereo).unwrap();
	assert_eq!(stereo, [0.; 32]);
	assert!(player.audio(0, &mut stereo[..3]).is_err());
	drop(doc);
	assert_eq!(player.frame([0, 1]).unwrap(), [0; 8]);
	assert!(player.frame([1, 1]).unwrap_err().contains("outside"));
	assert!(player.advance().is_err());
	player.cancel().unwrap();
	assert!(import_aep(b"RIFX").is_none());
}

/// Query a data-only expression AST (0) or the effect's auxiliary port names (1) as JSON.
pub fn composition_query(kind: u32, text: &str) -> Option<Vec<u8>> {
	let len = unsafe {
		quercus_composition_query(kind, text.as_ptr(), text.len(), std::ptr::null_mut(), 0)
	};
	if len == 0 {
		return None;
	}
	let mut result = vec![0; len];
	(unsafe {
		quercus_composition_query(kind, text.as_ptr(), text.len(), result.as_mut_ptr(), len)
	} == len)
		.then_some(result)
}
