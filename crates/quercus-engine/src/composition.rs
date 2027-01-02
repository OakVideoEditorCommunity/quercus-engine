//! Immutable 2D composition documents.
use quercus_render::composition::{Playback, Project, import_aep};
use std::sync::{Arc, Mutex};

/// Validated standalone composition.
pub struct CompositionHandle(Arc<Project>);
crate::export_handle!(
	CompositionHandle,
	quercus_composition_add_ref,
	quercus_composition_release
);

/// Parse version-one UTF-8 JSON. Returns one owned reference or null on error.
/// # Safety
/// The input must be readable for len bytes for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_load(
	data: *const u8,
	len: usize,
) -> *const CompositionHandle {
	if data.is_null() || len > isize::MAX as usize {
		return std::ptr::null();
	}
	let bytes = unsafe { std::slice::from_raw_parts(data, len) };
	Project::load(bytes).map_or(std::ptr::null(), |p| {
		crate::handle::into_ffi(CompositionHandle(Arc::new(p)))
	})
}

/// Copy normalized JSON (0), frame request JSON (1), straight RGBA8 (2), layer transforms (3), local properties (4), or velocities (5).
/// Operation 6 accepts a little-endian u32 layer index in frames and returns
/// six little-endian u32 values (ink x, y, width, height, natural width, height).
/// Time is num / den seconds. Returns zero on error. Null or short destinations
/// return the required capacity without writing. For rendering, supply the
/// requested frames concatenated in plan order. Size queries skip decoding.
/// # Safety
/// The handle must be null or live. Nonempty input and output buffers must
/// be valid for their advertised lengths, disjoint and live for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_copy(
	handle: *const CompositionHandle,
	operation: u32,
	num: i32,
	den: i32,
	frames: *const u8,
	frame_len: usize,
	dst: *mut u8,
	capacity: usize,
) -> usize {
	let Some(h) = (unsafe { handle.as_ref() }) else {
		return 0;
	};
	let project = &h.0;
	let owned;
	let bytes = match operation {
		0 => project.save(),
		1 | 3 | 4 | 5 => {
			let Ok(plan) = (if operation == 1 {
				project.plan([num, den])
			} else if operation == 5 {
				project.velocities([num, den])
			} else if operation == 4 {
				project.properties([num, den])
			} else {
				project.transforms([num, den])
			}) else {
				return 0;
			};
			owned = plan;
			&owned
		}
		6 => {
			if frame_len != 4 || frames.is_null() {
				return 0;
			}
			let index = u32::from_le_bytes(unsafe { frames.cast::<[u8; 4]>().read() });
			if dst.is_null() || capacity < 24 {
				return 24;
			}
			let Ok(bounds) = project.text_bounds(index as usize, [num, den]) else {
				return 0;
			};
			owned = bounds.into_iter().flat_map(u32::to_le_bytes).collect();
			&owned
		}
		2 => {
			if dst.is_null() || capacity < project.output_len() {
				return project.output_len();
			}
			let input = if frame_len == 0 {
				&[][..]
			} else if frames.is_null() || frame_len > isize::MAX as usize {
				return 0;
			} else {
				unsafe { std::slice::from_raw_parts(frames, frame_len) }
			};
			let Ok(output) = project.render([num, den], input) else {
				return 0;
			};
			owned = output;
			&owned
		}
		_ => return 0,
	};
	if !dst.is_null() && capacity >= bytes.len() {
		unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len()) }
	}
	bytes.len()
}

/// Return the required length of a UTF-8 import report. Zero rejects the project.
/// # Safety
/// Data must be readable for len bytes. A non-null destination must be
/// writable for capacity bytes and disjoint from data.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_import_aep(
	data: *const u8,
	len: usize,
	dst: *mut u8,
	capacity: usize,
) -> usize {
	if data.is_null() || len > 128 * 1024 * 1024 {
		return 0;
	}
	let Some(report) = import_aep(unsafe { std::slice::from_raw_parts(data, len) }) else {
		return 0;
	};
	if !dst.is_null() && capacity >= report.len() {
		unsafe { std::ptr::copy_nonoverlapping(report.as_ptr(), dst, report.len()) }
	}
	report.len()
}

struct State {
	player: Playback,
	error: String,
}
/// Serialized playback state. Independent handles may render concurrently.
pub struct CompositionPlayer(Mutex<State>);
crate::export_handle!(
	CompositionPlayer,
	quercus_composition_player_add_ref,
	quercus_composition_player_release
);

/// Create a player using a UTF-8 JSON object mapping media names to host-selected paths.
/// # Safety
/// The handle must be live and bindings readable for len bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_player_new(
	handle: *const CompositionHandle,
	bindings: *const u8,
	len: usize,
	cache_mib: u32,
) -> *const CompositionPlayer {
	if bindings.is_null() || len > isize::MAX as usize {
		return std::ptr::null();
	}
	let Some(h) = (unsafe { handle.as_ref() }) else {
		return std::ptr::null();
	};
	let data = unsafe { std::slice::from_raw_parts(bindings, len) };
	let Ok(player) = Playback::new(h.0.clone(), data, cache_mib) else {
		return std::ptr::null();
	};
	crate::handle::into_ffi(CompositionPlayer(Mutex::new(State {
		player,
		error: String::new(),
	})))
}

/// Replace the preview snapshot and bindings atomically. Returns 1 on success.
/// A running export or invalid arguments leave the current snapshot intact.
/// # Safety
/// Both handles must be live and bindings readable for len bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_player_replace(
	handle: *const CompositionPlayer,
	scene: *const CompositionHandle,
	bindings: *const u8,
	len: usize,
	cache_mib: u32,
) -> i32 {
	if bindings.is_null() || len > isize::MAX as usize {
		return 0;
	}
	let (Some(h), Some(project)) = (unsafe { handle.as_ref() }, unsafe { scene.as_ref() }) else {
		return 0;
	};
	let Ok(mut state) = h.0.lock() else { return 0 };
	let data = unsafe { std::slice::from_raw_parts(bindings, len) };
	match state.player.replace(project.0.clone(), data, cache_mib) {
		Ok(()) => {
			state.error.clear();
			1
		}
		Err(error) => {
			state.error = error;
			0
		}
	}
}

/// Copy RGBA8 pixels at num/den seconds, or the last UTF-8 error when den is zero.
/// # Safety
/// The handle must be live. A non-null dst must be writable for capacity bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_player_copy(
	handle: *const CompositionPlayer,
	num: i32,
	den: i32,
	divider: u32,
	dst: *mut u8,
	capacity: usize,
) -> usize {
	let Some(h) = (unsafe { handle.as_ref() }) else {
		return 0;
	};
	let Ok(mut s) = h.0.lock() else { return 0 };
	let owned;
	let data = if den == 0 {
		s.error.as_bytes()
	} else {
		let Some(n) = s.player.len_bytes(divider) else {
			s.error = "Invalid preview divider".into();
			return 0;
		};
		if dst.is_null() || capacity < n {
			return n;
		}
		if den < 0 {
			s.error = "Invalid denominator".into();
			return 0;
		}
		match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			s.player
				.preview(quercus_core::Rational::new(num.into(), den.into()), divider)
		}))
		.unwrap_or_else(|_| Err("GPU preview failed".into()))
		{
			Ok(frame) => {
				owned = frame;
				&owned[..]
			}
			Err(e) => {
				s.error = e;
				return 0;
			}
		}
	};
	if !dst.is_null() && capacity >= data.len() {
		unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) }
	}
	data.len()
}

/// Start (0), advance one frame (1) or cancel (2). Returns total frames on
/// start, remaining frames after advance, zero on cancel, or -1 on error.
/// # Safety
/// The handle must be live. On start, path must be readable for len bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_player_export(
	handle: *const CompositionPlayer,
	action: u32,
	path: *const u8,
	len: usize,
	num: i32,
	den: i32,
) -> i32 {
	let Some(h) = (unsafe { handle.as_ref() }) else {
		return -1;
	};
	let Ok(mut s) = h.0.lock() else { return -1 };
	let result = match action {
		0 if !path.is_null() && len <= isize::MAX as usize => {
			let data = unsafe { std::slice::from_raw_parts(path, len) };
			std::str::from_utf8(data)
				.map_err(|e| e.to_string())
				.and_then(|p| s.player.start(std::path::Path::new(p), [num, den]))
		}
		1 => s.player.advance(),
		2 => {
			s.player.cancel();
			Ok(0)
		}
		_ => Err("Invalid export request".into()),
	};
	match result {
		Ok(n) => n as i32,
		Err(e) => {
			s.error = e;
			-1
		}
	}
}

/// Mix interleaved 48 kHz stereo. Returns the float count or zero on error.
/// # Safety
/// Handle must be live and dst writable for capacity aligned floats.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_player_audio(
	handle: *const CompositionPlayer,
	start: i64,
	dst: *mut f32,
	capacity: usize,
) -> usize {
	let Some(h) = (unsafe { handle.as_ref() }) else {
		return 0;
	};
	let Ok(mut s) = h.0.lock() else { return 0 };
	if dst.is_null() || capacity % 2 != 0 {
		s.error = "Invalid audio buffer".into();
		return 0;
	}
	match s.player.audio(start, capacity / 2) {
		Ok(samples) => {
			unsafe { std::ptr::copy_nonoverlapping(samples.as_ptr(), dst, capacity) };
			capacity
		}
		Err(e) => {
			s.error = e;
			0
		}
	}
}

/// Return the byte length of the current UTF-8 compositor name, copying if it fits.
/// # Safety
/// Handle must be live. A non-null dst must be writable for capacity bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_player_backend(
	handle: *const CompositionPlayer,
	dst: *mut u8,
	capacity: usize,
) -> usize {
	let Some(h) = (unsafe { handle.as_ref() }) else {
		return 0;
	};
	let Ok(s) = h.0.lock() else { return 0 };
	let name = s.player.backend();
	if !dst.is_null() && capacity >= name.len() {
		unsafe { std::ptr::copy_nonoverlapping(name.as_ptr(), dst, name.len()) }
	}
	name.len()
}

/// Query expression AST (0) or auxiliary port names (1). Returns required bytes or zero.
/// # Safety
/// Input and non-null output must be valid for the supplied byte counts.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_query(
	kind: u32,
	data: *const u8,
	len: usize,
	dst: *mut u8,
	capacity: usize,
) -> usize {
	if data.is_null() || len > 4096 {
		return 0;
	}
	let Ok(text) = std::str::from_utf8(unsafe { std::slice::from_raw_parts(data, len) }) else {
		return 0;
	};
	let Some(result) = quercus_render::composition::query(kind, text) else {
		return 0;
	};
	if !dst.is_null() && capacity >= result.len() {
		unsafe {
			std::ptr::copy_nonoverlapping(result.as_ptr(), dst, result.len());
		}
	}
	result.len()
}

/// Sample one pixel in a GPU preview, returning four straight sRGB bytes.
/// # Safety
/// Handle must be live and dst must point to four writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_composition_player_pixel(
	handle: *const CompositionPlayer,
	num: i32,
	den: i32,
	divider: u32,
	x: u32,
	y: u32,
	dst: *mut u8,
) -> usize {
	let Some(h) = (unsafe { handle.as_ref() }) else {
		return 0;
	};
	if den <= 0 || dst.is_null() {
		return 0;
	}
	let Ok(mut s) = h.0.lock() else { return 0 };
	match s.player.sample_pixel(
		quercus_core::Rational::new(num.into(), den.into()),
		divider,
		x,
		y,
	) {
		Ok(pixel) => {
			unsafe { std::ptr::copy_nonoverlapping(pixel.as_ptr(), dst, 4) };
			4
		}
		Err(e) => {
			s.error = e;
			0
		}
	}
}
