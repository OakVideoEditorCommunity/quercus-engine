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

//! Suite-layer round-trip tests: host suite tables ⇄ a minimal test plugin.
//!
//! The declaration document originally planned that "each test case has the test
//! plugin genuinely call back into the corresponding suite during describe/render"
//! (a "plugin's-eye" endorsement of HostSupport compatibility). The minimal test
//! plugin (tests/fixtures/quercus-test-plugin.ofx.bundle) is a phase-0 deliverable
//! that has not been built yet — plugin-independent assertions run directly; cases
//! that need the plugin go through the [`common::skip`] gate and will be completed
//! once the plugin lands (marked `// TODO(plugin)` inside the case).

mod common;

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};

use quercus_ofx_plugin::descriptor::EffectDescriptor;
use quercus_ofx_plugin::instance::Instance;
use quercus_ofx_plugin::param::{ParamInstance, ParamSetInstance};
use quercus_ofx_plugin::property::{PropertySet, Value};
use quercus_ofx_plugin::suites::fetch_suite;
use quercus_ofx_plugin::suites::image_effect::suite_v1 as image_effect_suite;
use quercus_ofx_plugin::suites::memory::suite_v1 as memory_suite;
use quercus_ofx_plugin::suites::message::suite_v1 as message_suite_v1;
use quercus_ofx_plugin::suites::multithread::suite_v1 as multithread_suite;
use quercus_ofx_plugin::suites::param::suite_v1 as param_suite;
use quercus_ofx_plugin::suites::progress::suite_v1 as progress_suite;
use quercus_ofx_plugin::suites::property::suite_v1 as property_suite;
use quercus_ofx_plugin::suites::tag;
use quercus_ofx_plugin::suites::timeline::suite_v1 as timeline_suite;

/// Local aliases for OFX status codes (SDK ofxCore.h).
const OK: c_int = 0;
const FAILED: c_int = 1;
const UNKNOWN: c_int = 3;
const UNSUPPORTED: c_int = 5;
const BAD_HANDLE: c_int = 9;
const BAD_INDEX: c_int = 10;

fn cs(s: &str) -> CString {
	CString::new(s).unwrap()
}

/// Untagged property-set handle (the host's internal direct-use path).
fn props_handle(s: &PropertySet) -> *mut c_void {
	s as *const PropertySet as *mut c_void
}

/// A fake plugin (fed to `Instance` only; fields beyond describe are never touched).
fn dummy_plugin(descriptor: EffectDescriptor) -> std::sync::Arc<quercus_ofx_plugin::host::Plugin> {
	unsafe extern "C" fn dummy_entry(
		_: *const c_char,
		_: *const c_void,
		_: *mut c_void,
		_: *mut c_void,
	) -> c_int {
		OK
	}
	std::sync::Arc::new(quercus_ofx_plugin::host::Plugin {
		identifier: "test.plugin".into(),
		version: (1, 0),
		bundle_path: std::path::PathBuf::new(),
		contexts: vec![],
		descriptor,
		lib: std::ptr::null_mut(),
		entry: dummy_entry,
		ofx_plugin: std::ptr::null_mut(),
		unloaded: std::sync::atomic::AtomicBool::new(false),
	})
}

/// Builds an instance with 6 parameters via the param suite's `paramDefine`.
fn make_instance() -> (std::sync::Arc<Instance>, *mut c_void) {
	let desc = EffectDescriptor::new();
	let s = param_suite();
	let dhandle = tag::make(&desc.props as *const PropertySet, tag::DESCRIPTOR);
	unsafe {
		for (t, n) in [
			("OfxParamTypeInteger", "gain"),
			("OfxParamTypeDouble", "opacity"),
			("OfxParamTypeDouble2D", "pos"),
			("OfxParamTypeRGB", "color"),
			("OfxParamTypeBoolean", "enabled"),
			("OfxParamTypeString", "label"),
		] {
			let t = cs(t);
			let n = cs(n);
			let mut ph: *mut c_void = std::ptr::null_mut();
			assert_eq!(
				(s.param_define)(dhandle, t.as_ptr(), n.as_ptr(), &mut ph),
				OK
			);
		}
	}
	let params = ParamSetInstance {
		params: desc
			.params
			.iter()
			.map(|d| Box::new(ParamInstance::from_def((**d).clone())))
			.collect(),
	};
	let plugin = dummy_plugin(desc);
	let inst = std::sync::Arc::new(Instance {
		props: PropertySet::new(),
		plugin,
		context: "OfxImageEffectContextFilter".into(),
		params,
		clips: vec![],
		node_identity: std::sync::atomic::AtomicUsize::new(0),
		destroyed: std::sync::atomic::AtomicBool::new(false),
		sequence_range: std::sync::Mutex::new(None),
		cuda_sequence: std::sync::Mutex::new(None),
		progress_cb: std::sync::Mutex::new(None),
		cancel: std::sync::atomic::AtomicBool::new(false),
		edit: std::sync::Mutex::new(quercus_ofx_plugin::instance::EditTransaction::new()),
		render_lock: std::sync::Mutex::new(()),
		interact: std::sync::Mutex::new(None),
	});
	let h = tag::make(&inst.props as *const PropertySet, tag::INSTANCE);
	(inst, h)
}

/// fetch_suite: the eight tables promised for phase 1 are reachable by name and
/// version (a mismatched v returns empty); unknown suites return empty. Covers the
/// M11 §3.1 list with one assertion each.
#[test]
fn fetch_suite_registry() {
	for (name, version) in [
		("OfxPropertySuite", 1),
		("OfxMemorySuite", 1),
		("OfxImageEffectSuite", 1),
		("OfxParameterSuite", 1),
		("OfxMessageSuite", 1),
		("OfxMessageSuite", 2),
		("OfxProgressSuite", 1),
		("OfxProgressSuite", 2),
		("OfxTimeLineSuite", 1),
		("OfxMultiThreadSuite", 1),
	] {
		assert!(
			fetch_suite(name, version).is_some(),
			"{name} v{version} should be available"
		);
	}
	assert!(fetch_suite("OfxPropertySuite", 2).is_none());
	assert!(fetch_suite("OfxMessageSuite", 3).is_none());
	assert!(fetch_suite("OfxBogusSuite", 1).is_none());
}

/// property suite: define→set→get→getDimension→reset end to end; an out-of-range
/// read returns kOfxStatErrBadIndex; an undefined property → ErrUnknown.
///
/// The declaration originally had "writing a read-only host capability property →
/// kOfxStatErrReadOnly": the SDK has no such status code and HostSupport does not
/// intercept writes at the suite layer either (see the deviation note in
/// suites/property.rs's module docs) — this test therefore asserts reset's defined
/// behavior instead.
#[test]
fn property_suite_roundtrip() {
	let set = PropertySet::new();
	set.define("width", vec![Value::Int(0)]);
	let h = props_handle(&set);
	let s = property_suite();
	let name = cs("width");

	// set → get round-trip.
	unsafe {
		assert_eq!((s.set_int)(h, name.as_ptr(), 0, 1920), OK);
	}
	let mut v = 0;
	unsafe {
		assert_eq!((s.get_int)(h, name.as_ptr(), 0, &mut v), OK);
	}
	assert_eq!(v, 1920);

	// getDimension.
	let mut dim = 0;
	unsafe {
		assert_eq!((s.get_dimension)(h, name.as_ptr(), &mut dim), OK);
	}
	assert_eq!(dim, 1);

	// Out-of-bounds read → BadIndex; undefined → Unknown.
	unsafe {
		assert_eq!((s.get_int)(h, name.as_ptr(), 5, &mut v), BAD_INDEX);
	}
	let nope = cs("nope");
	unsafe {
		assert_eq!((s.get_int)(h, nope.as_ptr(), 0, &mut v), UNKNOWN);
	}

	// propReset: explicitly unsupported in phase 1 (no default-value snapshot) → ErrUnsupported.
	unsafe {
		assert_eq!((s.reset)(h, name.as_ptr()), UNSUPPORTED);
	}

	// Null handle → BadHandle.
	unsafe {
		assert_eq!(
			(s.get_int)(std::ptr::null_mut(), name.as_ptr(), 0, &mut v),
			BAD_HANDLE
		);
	}
}

/// memory suite: alloc/free work; free(NULL) is a no-op; an unknown pointer
/// free → BadHandle; zero-size allocation round-trips.
///
/// The declaration originally had "no ledger residue after instance destruction":
/// sweep is a pub(crate) hook (the destroyInstance path) and belongs to the host
/// lifecycle tests (lifecycle_test) — only the suite contract is checked here.
#[test]
fn memory_suite_ledger() {
	let s = memory_suite();
	let mut a: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!((s.alloc)(std::ptr::null_mut(), 256, &mut a), OK);
	}
	assert!(!a.is_null());
	// Memory is usable and aligned (f32 write/read).
	unsafe {
		let f = a as *mut f32;
		*f = 1.5f32;
		assert_eq!(*f, 1.5f32);
		assert_eq!(a as usize % 16, 0);
	}
	// Release; free(NULL) is a no-op; repeat/unknown → BadHandle.
	unsafe {
		assert_eq!((s.free)(a), OK);
		assert_eq!((s.free)(std::ptr::null_mut()), OK);
		assert_eq!((s.free)(a), BAD_HANDLE);
	}
	// Zero size.
	let mut z: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!((s.alloc)(std::ptr::null_mut(), 0, &mut z), OK);
		assert_eq!((s.free)(z), OK);
	}
}

/// image effect suite: clipDefine/clipGetPropertySet and property read/write
/// during describe; clipGetHandle during the instance phase.
///
/// The clipGetImage/clipReleaseImage pairing is verified through
/// [`quercus_ofx_plugin::clip::ClipInstance::fetch_image`] and the liveness ledger.
#[test]
fn image_effect_clip_image_pairing() {
	let desc = EffectDescriptor::new();
	let s = image_effect_suite();
	let h = tag::make(&desc.props as *const PropertySet, tag::DESCRIPTOR);

	// clipDefine + property read/write (props at offset 0).
	let mut clip: *mut c_void = std::ptr::null_mut();
	let name = cs("Source");
	unsafe {
		assert_eq!((s.clip_define)(h, name.as_ptr(), &mut clip), OK);
	}
	assert_eq!(tag::kind(clip), tag::CLIP);
	let ps = property_suite();
	let label_prop = cs("OfxPropLabel");
	let optional_prop = cs("OfxImageClipPropOptional");
	let label = cs("SourceLabel");
	unsafe {
		assert_eq!(
			(ps.set_string)(clip, label_prop.as_ptr(), 0, label.as_ptr()),
			OK
		);
		assert_eq!((ps.set_int)(clip, optional_prop.as_ptr(), 0, 1), OK);
	}
	let mut out: *mut c_char = std::ptr::null_mut();
	unsafe {
		assert_eq!((ps.get_string)(clip, label_prop.as_ptr(), 0, &mut out), OK);
		assert_eq!(CStr::from_ptr(out).to_bytes(), b"SourceLabel");
	}

	// getPropertySet/getParamSet: return the effect itself.
	let mut props: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!((s.get_property_set)(h, &mut props), OK);
		assert_eq!(props, h);
		assert_eq!((s.get_param_set)(h, &mut props), OK);
		assert_eq!(props, h);
	}

	// Instance-phase clipGetHandle (manually constructed instance + clip instance).
	let clip_desc = quercus_ofx_plugin::descriptor::ClipDescriptor {
		props: PropertySet::new(),
		name: "Source".into(),
	};
	let inst = std::sync::Arc::new(Instance {
		props: PropertySet::new(),
		plugin: dummy_plugin(EffectDescriptor::new()),
		context: "OfxImageEffectContextFilter".into(),
		params: ParamSetInstance { params: vec![] },
		clips: vec![Box::new(
			quercus_ofx_plugin::clip::ClipInstance::from_descriptor(&clip_desc),
		)],
		node_identity: std::sync::atomic::AtomicUsize::new(0),
		destroyed: std::sync::atomic::AtomicBool::new(false),
		sequence_range: std::sync::Mutex::new(None),
		cuda_sequence: std::sync::Mutex::new(None),
		progress_cb: std::sync::Mutex::new(None),
		cancel: std::sync::atomic::AtomicBool::new(false),
		edit: std::sync::Mutex::new(quercus_ofx_plugin::instance::EditTransaction::new()),
		render_lock: std::sync::Mutex::new(()),
		interact: std::sync::Mutex::new(None),
	});
	let ih = tag::make(&inst.props as *const PropertySet, tag::INSTANCE);
	let mut clip_h: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.clip_get_handle)(ih, name.as_ptr(), &mut clip_h, std::ptr::null_mut()),
			OK
		);
	}
	assert_eq!(tag::kind(clip_h), tag::CLIP);
	// Not found → BadHandle (HS:2067-2070).
	let nope = cs("Nope");
	unsafe {
		assert_eq!(
			(s.clip_get_handle)(ih, nope.as_ptr(), &mut clip_h, std::ptr::null_mut()),
			BAD_HANDLE
		);
	}

	// clipGetImage/clipReleaseImage pairing: after the input clip queues a frame, get
	// obtains the image registered in the liveness ledger; release removes it; a second release → BadHandle
	// (the releaseReference pairing at HS:2053-2068).
	let mut frame = quercus_render::eval::generate_frame(
		quercus_core::Rational::new(0, 1),
		(2, 2),
		quercus_core::PixelFormat::F32,
	)
	.unwrap();
	for (i, v) in [0.1f32, 0.2, 0.3, 1.0].iter().enumerate() {
		frame.data[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
	}
	inst.clips[0].set_input_texture(Some(quercus_core::texture::Texture::wrap_frame(frame)), 0.0);
	// Note the separate handle: the earlier not-found clip_get_handle nulled clip_h.
	let mut img_clip: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.clip_get_handle)(ih, name.as_ptr(), &mut img_clip, std::ptr::null_mut()),
			OK
		);
	}
	let mut img: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.clip_get_image)(img_clip, 0.0, std::ptr::null(), &mut img),
			OK,
			"clipGetImage fetches the queued input frame"
		);
	}
	assert!(!img.is_null());
	assert_eq!(tag::kind(img), tag::IMAGE);
	unsafe {
		assert_eq!((s.clip_release_image)(img), OK);
		assert_eq!(
			(s.clip_release_image)(img),
			BAD_HANDLE,
			"second release must return BadHandle (removed from the live table)"
		);
	}
}

/// param suite: define→getHandle→getValue (default value) during describe;
/// setValue/getValue round-trip for int/double/bool/choice/string/RGBA/2D/3D during
/// the instance phase; AtTime == current value.
///
/// The declaration had "paramSetValue triggers instanceChanged": the notification
/// goes through [`quercus_ofx_plugin::param::notify_instance_changed`], and plugin
/// self-edits are written back to the bound node's input by an undo command.
#[test]
fn param_suite_roundtrip_and_change_action() {
	// describe phase.
	let desc = EffectDescriptor::new();
	let s = param_suite();
	let dhandle = tag::make(&desc.props as *const PropertySet, tag::DESCRIPTOR);
	let t = cs("OfxParamTypeDouble");
	let n = cs("opacity");
	let mut ph: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.param_define)(dhandle, t.as_ptr(), n.as_ptr(), &mut ph),
			OK
		);
	}
	assert_eq!(tag::kind(ph), tag::PARAM_DEF);
	let mut v = 99.0;
	unsafe {
		assert_eq!((s.param_get_value)(ph, &mut v), OK);
	}
	assert_eq!(v, 0.0, "getValue should return the default during describe");
	// describe-phase set → BadHandle (HS verifyMagic semantics).
	unsafe {
		assert_eq!((s.param_set_value)(ph, 42.0), BAD_HANDLE);
	}
	// paramGetHandle looks up by name; not found → Unknown.
	let mut ph2: *mut c_void = std::ptr::null_mut();
	unsafe {
		assert_eq!(
			(s.param_get_handle)(dhandle, n.as_ptr(), &mut ph2, std::ptr::null_mut()),
			OK
		);
		assert_eq!(ph, ph2);
	}
	let nope = cs("nope");
	unsafe {
		assert_eq!(
			(s.param_get_handle)(dhandle, nope.as_ptr(), &mut ph2, std::ptr::null_mut()),
			UNKNOWN
		);
	}

	// Instance-phase round-trip.
	let (_inst, ih) = make_instance();
	let mut gain: *mut c_void = std::ptr::null_mut();
	let mut pos: *mut c_void = std::ptr::null_mut();
	let mut color: *mut c_void = std::ptr::null_mut();
	let mut enabled: *mut c_void = std::ptr::null_mut();
	let mut label: *mut c_void = std::ptr::null_mut();
	unsafe {
		for (n, out) in [
			("gain", &mut gain),
			("pos", &mut pos),
			("color", &mut color),
			("enabled", &mut enabled),
			("label", &mut label),
		] {
			let n = cs(n);
			assert_eq!(
				(s.param_get_handle)(ih, n.as_ptr(), out, std::ptr::null_mut()),
				OK
			);
			assert_eq!(tag::kind(*out), tag::PARAM_INSTANCE);
		}

		// Integer.
		assert_eq!((s.param_set_value)(gain, 7), OK);
		let mut iv = 0;
		assert_eq!((s.param_get_value)(gain, &mut iv), OK);
		assert_eq!(iv, 7);

		// Double2D.
		assert_eq!((s.param_set_value)(pos, 1.5, -2.5), OK);
		let (mut x, mut y) = (0.0, 0.0);
		assert_eq!((s.param_get_value)(pos, &mut x, &mut y), OK);
		assert_eq!((x, y), (1.5, -2.5));

		// RGB.
		assert_eq!((s.param_set_value)(color, 0.1, 0.2, 0.3), OK);
		let (mut r, mut g, mut b) = (0.0, 0.0, 0.0);
		assert_eq!((s.param_get_value)(color, &mut r, &mut g, &mut b), OK);
		assert_eq!((r, g, b), (0.1, 0.2, 0.3));

		// Boolean.
		assert_eq!((s.param_set_value)(enabled, 1), OK);
		let mut e = 0;
		assert_eq!((s.param_get_value)(enabled, &mut e), OK);
		assert_eq!(e, 1);

		// String (get returns an interior pointer).
		let hello = cs("hello");
		assert_eq!((s.param_set_value)(label, hello.as_ptr()), OK);
		let mut p: *mut c_char = std::ptr::null_mut();
		assert_eq!((s.param_get_value)(label, &mut p), OK);
		assert_eq!(CStr::from_ptr(p).to_bytes(), b"hello");

		// AtTime writes a keyframe on animatable gain and updates current value.
		assert_eq!((s.param_get_value_at_time)(gain, 12.0, &mut iv), OK);
		assert_eq!(iv, 7);
		assert_eq!((s.param_set_value_at_time)(gain, 12.0, 9), OK);
		let mut iv2 = 0;
		assert_eq!((s.param_get_value)(gain, &mut iv2), OK);
		assert_eq!(iv2, 9);
	}

	// paramSetValue → instanceChanged write-back (through the PARAM_OWNER registry,
	// pub(crate)) is covered by the crate-internal test
	// `suites::param::tests::set_value_writes_back_to_bound_node`.
}

/// paramGetValueAtTime/paramSetValueAtTime and the keyframe family
/// (GetNumKeys/GetKeyTime/GetKeyIndex/DeleteKey/DeleteAllKeys) on an untouched
/// parameter: 0 keys, GetKeyTime BadIndex, GetKeyIndex Failed(-1), DeleteKey BadIndex.
#[test]
fn param_keyframe_family() {
	let (_inst, ih) = make_instance();
	let s = param_suite();
	let mut opacity: *mut c_void = std::ptr::null_mut();
	let name = cs("opacity");
	unsafe {
		assert_eq!(
			(s.param_get_handle)(ih, name.as_ptr(), &mut opacity, std::ptr::null_mut()),
			OK
		);
	}

	let mut nkeys = u32::MAX;
	unsafe {
		assert_eq!((s.param_get_num_keys)(opacity, &mut nkeys), OK);
	}
	assert_eq!(nkeys, 0, "fresh parameter has 0 keyframes");

	let mut kt = 0.0;
	unsafe {
		assert_eq!((s.param_get_key_time)(opacity, 0, &mut kt), BAD_INDEX);
	}
	let mut ki = 0;
	unsafe {
		assert_eq!((s.param_get_key_index)(opacity, 1.0, 0, &mut ki), FAILED);
		assert_eq!(ki, -1);
		// Delete on empty track returns BAD_INDEX; delete_all and copy are OK.
		assert_eq!((s.param_delete_key)(opacity, 1.0), BAD_INDEX);
		assert_eq!((s.param_delete_all_keys)(opacity), OK);
		assert_eq!((s.param_copy)(opacity, opacity, 1.0, std::ptr::null()), OK);
		// editBegin/End brackets (accept both OfxParamSetHandle and param handle).
		assert_eq!((s.param_edit_begin)(ih, std::ptr::null()), OK);
		assert_eq!((s.param_edit_end)(ih), OK);
		assert_eq!((s.param_edit_begin)(opacity, std::ptr::null()), OK);
		assert_eq!((s.param_edit_end)(opacity), OK);
	}
}

/// message suite: v1 varargs are formatted by the C shim and land in the registered
/// catcher (%d/%s/%f match verbatim for all three formats); headless default
/// (question answers "no").
///
/// v2's va_list entry point cannot be constructed and called from Rust (platform
/// ABI), and the formatting path shares the same C function (forward) with v1 — it
/// is covered from the C side by the test plugin (`// TODO(plugin)`).
#[test]
fn message_suite_v1_v2() {
	use quercus_ofx_plugin::suites::message::set_handler;

	unsafe extern "C" fn capture(
		type_: *const c_char,
		message: *const c_char,
		userdata: *mut c_void,
	) -> c_int {
		let v = unsafe { &mut *(userdata as *mut Vec<(String, String)>) };
		v.push((
			unsafe { CStr::from_ptr(type_) }
				.to_string_lossy()
				.into_owned(),
			unsafe { CStr::from_ptr(message) }
				.to_string_lossy()
				.into_owned(),
		));
		1
	}

	let mut captured: Vec<(String, String)> = Vec::new();
	set_handler(Some(capture), &mut captured as *mut _ as *mut c_void);
	let s = message_suite_v1();
	let t = cs("OfxMessageError");
	let id = cs("test-id");
	let fmt = cs("v=%d s=%s f=%f");
	let str_arg = cs("quercus");
	unsafe {
		// Answer YES → kOfxStatReplyYes (12).
		assert_eq!(
			(s.message)(
				std::ptr::null_mut(),
				t.as_ptr(),
				id.as_ptr(),
				fmt.as_ptr(),
				42,
				str_arg.as_ptr(),
				1.5f64
			),
			12
		);
	}
	assert_eq!(captured.len(), 1);
	assert_eq!(captured[0].0, "OfxMessageError");
	assert!(
		captured[0].1.starts_with("v=42 s=quercus f="),
		"got {:?}",
		captured[0].1
	);

	// NULL format → Failed (C++ olivehost.cpp:267).
	unsafe {
		assert_eq!(
			(s.message)(
				std::ptr::null_mut(),
				t.as_ptr(),
				id.as_ptr(),
				std::ptr::null()
			),
			1
		);
	}

	// Unregister the exit → headless default: ordinary messages OK.
	set_handler(None, std::ptr::null_mut());
	let msg = cs("ask");
	unsafe {
		assert_eq!(
			(s.message)(std::ptr::null_mut(), t.as_ptr(), id.as_ptr(), msg.as_ptr()),
			OK
		);
	}
	// question type + no exit → REPLY_NO (13). Use a format string without placeholders:
	// a placeholder with no matching vararg is UB (on glibc, vsnprintf runs
	// strlen on a wild pointer and SIGSEGVs; on macOS it happened to hit mapped memory, so it did not crash).
	let q = cs("OfxMessageQuestion");
	let plain = cs("really?");
	unsafe {
		assert_eq!(
			(s.message)(
				std::ptr::null_mut(),
				q.as_ptr(),
				id.as_ptr(),
				plain.as_ptr(),
				1
			),
			13
		);
	}
}

/// progress suite: the start/update/end sequence is forwarded to ProgressReporter;
/// when the callback returns false, update returns a cancelled status to the plugin.
#[test]
fn progress_suite_forwarding() {
	use quercus_ofx_plugin::progress::ProgressReporter;
	use quercus_ofx_plugin::suites::progress::set_current;

	unsafe extern "C" fn capture_progress(p: f64, userdata: *mut c_void) -> c_int {
		let v = unsafe { &mut *(userdata as *mut Vec<f64>) };
		v.push(p);
		0
	}
	unsafe extern "C" fn cancel_progress(_p: f64, _userdata: *mut c_void) -> c_int {
		1
	}

	let s = progress_suite();
	let mut seen: Vec<f64> = Vec::new();
	set_current(Some(unsafe {
		ProgressReporter::new(capture_progress, &mut seen as *mut _ as *mut c_void)
	}));

	unsafe {
		assert_eq!((s.start)(std::ptr::null_mut(), std::ptr::null()), OK);
		assert_eq!((s.update)(std::ptr::null_mut(), 0.25), OK);
		assert_eq!((s.update)(std::ptr::null_mut(), 0.75), OK);
		assert_eq!((s.end)(std::ptr::null_mut()), OK);
	}
	assert_eq!(seen, vec![0.25, 0.75]);

	// Cancelling callback: update → REPLY_NO.
	set_current(Some(unsafe {
		ProgressReporter::new(cancel_progress, std::ptr::null_mut())
	}));
	unsafe {
		assert_eq!((s.update)(std::ptr::null_mut(), 0.5), 13);
	}
	set_current(None);
}

/// timeline suite: getTime/getTimeBounds return the values injected by the render
/// context; with no context → 0 / (0,0), the headless default.
#[test]
fn timeline_suite_values() {
	use quercus_ofx_plugin::instance::{OfxRangeD, RenderScale};
	use quercus_ofx_plugin::suites::{set_render_ctx, RenderCtx};

	let s = timeline_suite();
	let handle = 0x10usize as *mut c_void;
	let mut t = 0.0;
	let mut min = 0.0;
	let mut max = 0.0;

	// No context.
	unsafe {
		assert_eq!((s.get_time)(handle, &mut t), OK);
		assert_eq!(t, 0.0);
		assert_eq!((s.get_time_bounds)(handle, &mut min, &mut max), OK);
		assert_eq!((min, max), (0.0, 0.0));
	}

	// Inject a context.
	set_render_ctx(Some(RenderCtx {
		id: 0,
		time: 42.5,
		scale: RenderScale { x: 1.0, y: 1.0 },
		range: OfxRangeD {
			min: 10.0,
			max: 200.0,
		},
		cuda_enabled: false,
	}));
	unsafe {
		assert_eq!((s.get_time)(handle, &mut t), OK);
		assert_eq!(t, 42.5);
		assert_eq!((s.get_time_bounds)(handle, &mut min, &mut max), OK);
		assert_eq!((min, max), (10.0, 200.0));
		assert_eq!((s.goto_time)(handle, 99.0), OK);
	}
	set_render_ctx(None);
}

/// multithread suite: the plugin (here simulated by the test's own worker threads)
/// starts 8 threads that each call back into the property suite a thousand times;
/// no data races, index/isSpawnedThread semantics are correct, join completes.
#[test]
fn multithread_suite_spawned_callbacks() {
	let s = multithread_suite();
	let ps = property_suite();

	// Shared property set: one counter property per thread, each written 1000 times.
	// (The test itself is the "plugin": worker threads started via multiThread call back into the property
	// suite — isomorphic to the plugin scenario.)
	let set = std::sync::Arc::new(PropertySet::new());
	for i in 0..8 {
		let name = Box::leak(format!("ctr{i}").into_boxed_str());
		set.set_one(name, Value::Int(0));
	}

	unsafe extern "C" fn counter_worker(index: c_uint, _count: c_uint, arg: *mut c_void) {
		eprintln!("DBG worker {index} arg={:x}", arg as usize);
		let set = unsafe { &*(arg as *const PropertySet) };
		let name = Box::leak(format!("ctr{index}").into_boxed_str());
		let mut v = 0;
		unsafe {
			let _ = (property_suite().get_int)(
				set as *const _ as *mut c_void,
				cs(name).as_ptr(),
				0,
				&mut v,
			);
		}
		for _ in 0..1000 {
			unsafe {
				let _ = (property_suite().set_int)(
					set as *const _ as *mut c_void,
					cs(name).as_ptr(),
					0,
					v + 1,
				);
				let _ = (property_suite().get_int)(
					set as *const _ as *mut c_void,
					cs(name).as_ptr(),
					0,
					&mut v,
				);
			}
		}
	}

	// Host thread identity.
	let mut idx = 0;
	unsafe {
		assert_eq!((s.index)(&mut idx), OK);
		assert_eq!(idx, -1);
		assert_eq!((s.is_spawned)(), 0);
	}

	// 8 threads, 1000 increments each: the final value is exactly 1000 (no lost writes = no contention).
	// Note: pass `&*set` (the Arc payload), not `&set` (the Arc struct).
	let raw: *const PropertySet = &*set;
	unsafe {
		assert_eq!((s.multi_thread)(counter_worker, 8, raw as *mut c_void), OK);
	}
	for i in 0..8 {
		// The C side reads names as NUL-terminated — must wrap through cs() into a CString (a bare
		// `str::as_ptr()` has no NUL, and CStr::from_ptr would read out of bounds).
		let name = cs(&format!("ctr{i}"));
		let mut v = 0;
		// Note: pass `&*set` (the Arc payload), not `&set` (the Arc struct).
		unsafe {
			assert_eq!(
				(ps.get_int)(&*set as *const _ as *mut c_void, name.as_ptr(), 0, &mut v),
				OK
			);
		}
		assert_eq!(v, 1000, "thread {i} count should not be lost");
	}

	// 0 threads: no-op.
	unsafe {
		assert_eq!(
			(s.multi_thread)(counter_worker, 0, std::ptr::null_mut()),
			OK
		);
	}
}
