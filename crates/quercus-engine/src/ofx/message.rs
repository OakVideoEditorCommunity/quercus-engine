use quercus_ofx_plugin::error::*;
use quercus_ofx_plugin::node_factory;
use quercus_ofx_plugin::suites::message::{
	persistent_slot, set_clear_persistent_message_handler, set_handler,
	set_persistent_message_handler,
};
use std::ffi::{c_char, c_int, c_void};

use crate::codec::copy_str_out;
pub use quercus_ofx_plugin::suites::message::{
	ClearPersistentMessageHandler, MessageHandler, PersistentMessageHandler,
};

/// Registers or unregisters the plugin's one-shot message handler.
///
/// The handler receives the plugin's `(type, message, userdata)` and returns whether to answer "yes"
/// (the answer for `question`-type messages). Registration is overwriting: only the most recent one takes effect.
///
/// # Arguments
///
/// * `handler` - the C ABI callback `(type, message, userdata) -> 0/1` (NO/YES);
///   `None` unregisters, after which messages go only to stderr.
/// * `userdata` - an opaque pointer passed back to `handler` unchanged; may be null.
///
/// # Safety
///
/// `handler` should be a valid function pointer or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_set_message_handler(
	handler: Option<MessageHandler>,
	userdata: *mut c_void,
) -> c_int {
	set_handler(handler, userdata);
	QUERCUSPLUGIN_OK
}

/// Registers or unregisters the plugin's persistent message handler.
///
/// The handler receives `(handle, type, message, userdata)` and returns an OFX status code.
/// Registration is overwriting: only the most recent one takes effect.
///
/// # Arguments
///
/// * `handler` - the C ABI callback `(handle, type, message, userdata) -> OfxStatus`;
///   `None` unregisters, after which messages go only to stderr.
/// * `userdata` - an opaque pointer passed back to `handler` unchanged; may be null.
///
/// # Safety
///
/// `handler` should be a valid function pointer or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_set_persistent_message_handler(
	handler: Option<PersistentMessageHandler>,
	userdata: *mut c_void,
) -> c_int {
	set_persistent_message_handler(handler, userdata);
	QUERCUSPLUGIN_OK
}

/// Registers or unregisters a handler invoked when an instance's persistent messages are cleared.
///
/// The handler receives `(handle, userdata)` and returns an OFX status code.
/// Registration is overwriting: only the most recent one takes effect.
///
/// # Arguments
///
/// * `handler` - the C ABI callback `(handle, userdata) -> OfxStatus`;
///   `None` unregisters the clear notification without affecting message clearing.
/// * `userdata` - an opaque pointer passed back to `handler` unchanged; may be null.
///
/// # Safety
///
/// `handler` should be a valid function pointer or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_set_clear_persistent_message_handler(
	handler: Option<ClearPersistentMessageHandler>,
	userdata: *mut c_void,
) -> c_int {
	set_clear_persistent_message_handler(handler, userdata);
	QUERCUSPLUGIN_OK
}

/// Caller-provided buffers for one persistent message.
///
/// On input, each length is the corresponding buffer capacity. On output, it
/// is the full string length excluding the NUL terminator. A null pointer with
/// a zero length queries the required size without writing string data.
#[repr(C)]
pub struct QuercusMessage {
	pub msg_type: *mut c_char,
	pub type_len: c_int,
	pub id: *mut c_char,
	pub id_len: c_int,
	pub content: *mut c_char,
	pub content_len: c_int,
}

/// Returns whether one output buffer describes a valid optional write target.
fn valid_buffer(ptr: *const c_char, len: c_int) -> bool {
	len >= 0 && (len == 0 || !ptr.is_null())
}

/// Gets a persistent message from an instance.
///
/// # Arguments
///
/// - `id`: Instance registry ID returned by `quercus_ofx_instance_create`.
/// - `index`: The index of the message, from zero
/// - `buf`: Caller-initialized buffers and capacities, followed by the
///   required string lengths on success.
///
/// # Safety
///
/// `buf` must be null or point to a writable `QuercusMessage`. Each non-null
/// string pointer must be writable for its corresponding input length. Null
/// string pointers are valid only with a zero length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_get_plugin_message(
	id: u64,
	index: c_int,
	buf: *mut QuercusMessage,
) -> c_int {
	if index < 0 || buf.is_null() {
		return QUERCUSPLUGIN_E_INVALID;
	}
	let Some(instance) = node_factory::instance_from_id(id) else {
		return QUERCUSPLUGIN_E_INVALID;
	};
	let buf = unsafe { &mut *buf };

	if !valid_buffer(buf.msg_type, buf.type_len)
		|| !valid_buffer(buf.id, buf.id_len)
		|| !valid_buffer(buf.content, buf.content_len)
	{
		return QUERCUSPLUGIN_E_INVALID;
	}

	let handle = &instance.value.props as *const _ as usize;
	let list = persistent_slot().get_list(handle);
	let Some(message) = list.get(index as usize) else {
		return QUERCUSPLUGIN_E_INVALID;
	};

	buf.id_len = copy_str_out(&message.id, buf.id.cast(), buf.id_len as usize);
	buf.content_len = copy_str_out(
		&message.content,
		buf.content.cast(),
		buf.content_len as usize,
	);
	buf.type_len = copy_str_out(
		&message.msg_type,
		buf.msg_type.cast(),
		buf.type_len as usize,
	);
	QUERCUSPLUGIN_OK
}

/// Gets an instance's persistent-message count.
///
/// # Arguments
///
/// * `id` - Instance registry ID returned by `quercus_ofx_instance_create`.
/// * `count` - Output pointer receiving the count.
///
/// # Safety
///
/// `count` must be null or point to a writable `c_int`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_ofx_get_plugin_message_count(id: u64, count: *mut c_int) -> c_int {
	if count.is_null() {
		return QUERCUSPLUGIN_E_INVALID;
	}
	let Some(instance) = node_factory::instance_from_id(id) else {
		return QUERCUSPLUGIN_E_INVALID;
	};
	let handle = &instance.value.props as *const _ as usize;
	let Ok(value) = c_int::try_from(persistent_slot().count(handle)) else {
		return QUERCUSPLUGIN_E_INVALID;
	};
	unsafe { count.write(value) };
	QUERCUSPLUGIN_OK
}

#[cfg(test)]
mod tests {
	use super::*;
	use quercus_ofx_plugin::suites::message::{
		clear_all_persistent_messages, quercus_ofx_clear_persistent_message_impl,
		quercus_ofx_message_impl, quercus_ofx_persistent_message_impl,
	};
	use std::ffi::CString;
	use std::ptr;
	use std::sync::Mutex;

	static MSG_TEST_LOCK: Mutex<()> = Mutex::new(());

	#[test]
	fn message_handler_c_abi_registration_and_clear_userdata() {
		static LAST_MSG: Mutex<Option<(String, String, usize)>> = Mutex::new(None);
		static LAST_PERSIST: Mutex<Option<(usize, String, String, usize)>> = Mutex::new(None);
		static LAST_CLEAR: Mutex<Option<(usize, usize)>> = Mutex::new(None);

		unsafe extern "C" fn on_msg(
			msg_type: *const c_char,
			msg: *const c_char,
			userdata: *mut c_void,
		) -> c_int {
			let t = unsafe { std::ffi::CStr::from_ptr(msg_type) }
				.to_string_lossy()
				.into_owned();
			let m = unsafe { std::ffi::CStr::from_ptr(msg) }
				.to_string_lossy()
				.into_owned();
			*LAST_MSG.lock().unwrap_or_else(|e| e.into_inner()) = Some((t, m, userdata as usize));
			1
		}

		unsafe extern "C" fn on_persist(
			handle: *const c_void,
			msg_type: *const c_char,
			msg: *const c_char,
			userdata: *mut c_void,
		) -> c_int {
			let t = unsafe { std::ffi::CStr::from_ptr(msg_type) }
				.to_string_lossy()
				.into_owned();
			let m = unsafe { std::ffi::CStr::from_ptr(msg) }
				.to_string_lossy()
				.into_owned();
			*LAST_PERSIST.lock().unwrap_or_else(|e| e.into_inner()) =
				Some((handle as usize, t, m, userdata as usize));
			0
		}

		unsafe extern "C" fn on_clear(handle: *const c_void, userdata: *mut c_void) -> c_int {
			*LAST_CLEAR.lock().unwrap_or_else(|e| e.into_inner()) =
				Some((handle as usize, userdata as usize));
			0
		}

		let _g = MSG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
		let _ = persistent_slot().clear_all();

		let mut ud1: usize = 0x1111;
		let mut ud2: usize = 0x2222;
		let mut ud3: usize = 0x3333;
		let ud1_ptr = (&mut ud1 as *mut usize).cast::<c_void>();
		let ud2_ptr = (&mut ud2 as *mut usize).cast::<c_void>();
		let ud3_ptr = (&mut ud3 as *mut usize).cast::<c_void>();

		assert_eq!(
			unsafe { quercus_ofx_set_message_handler(Some(on_msg), ud1_ptr) },
			QUERCUSPLUGIN_OK
		);
		assert_eq!(
			unsafe { quercus_ofx_set_persistent_message_handler(Some(on_persist), ud2_ptr) },
			QUERCUSPLUGIN_OK
		);
		assert_eq!(
			unsafe { quercus_ofx_set_clear_persistent_message_handler(Some(on_clear), ud3_ptr) },
			QUERCUSPLUGIN_OK
		);

		let props = quercus_ofx_plugin::property::PropertySet::new();
		let handle = quercus_ofx_plugin::suites::tag::make(
			&props,
			quercus_ofx_plugin::suites::tag::INSTANCE,
		);
		let ty = CString::new("OfxMessageQuestion").unwrap();
		let id = CString::new("id1").unwrap();
		let text = CString::new("hello").unwrap();

		let r1 =
			unsafe { quercus_ofx_message_impl(handle, ty.as_ptr(), id.as_ptr(), text.as_ptr()) };
		assert_eq!(r1, 12); // kOfxStatReplyYes
		assert_eq!(
			LAST_MSG.lock().unwrap().as_ref(),
			Some(&(
				"OfxMessageQuestion".to_owned(),
				"hello".to_owned(),
				ud1_ptr as usize
			))
		);

		let r2 = unsafe {
			quercus_ofx_persistent_message_impl(handle, ty.as_ptr(), id.as_ptr(), text.as_ptr())
		};
		assert_eq!(r2, 0);
		assert_eq!(
			LAST_PERSIST.lock().unwrap().as_ref(),
			Some(&(
				handle as usize,
				"OfxMessageQuestion".to_owned(),
				"hello".to_owned(),
				ud2_ptr as usize
			))
		);

		let r3 = unsafe { quercus_ofx_clear_persistent_message_impl(handle) };
		assert_eq!(r3, 0);
		assert_eq!(
			LAST_CLEAR.lock().unwrap().as_ref(),
			Some(&(handle as usize, ud3_ptr as usize))
		);

		assert_eq!(
			unsafe { quercus_ofx_set_message_handler(None, ptr::null_mut()) },
			QUERCUSPLUGIN_OK
		);
		assert_eq!(
			unsafe { quercus_ofx_set_persistent_message_handler(None, ptr::null_mut()) },
			QUERCUSPLUGIN_OK
		);
		assert_eq!(
			unsafe { quercus_ofx_set_clear_persistent_message_handler(None, ptr::null_mut()) },
			QUERCUSPLUGIN_OK
		);
		clear_all_persistent_messages();
	}

	#[test]
	fn plugin_message_queries_reject_invalid_inputs() {
		let mut count = -1;
		assert_eq!(
			unsafe { quercus_ofx_get_plugin_message_count(0, ptr::null_mut()) },
			QUERCUSPLUGIN_E_INVALID
		);
		assert_eq!(
			unsafe { quercus_ofx_get_plugin_message_count(u64::MAX, &mut count) },
			QUERCUSPLUGIN_E_INVALID
		);

		let mut msg = QuercusMessage {
			msg_type: ptr::null_mut(),
			type_len: 0,
			id: ptr::null_mut(),
			id_len: 0,
			content: ptr::null_mut(),
			content_len: 0,
		};
		assert_eq!(
			unsafe { quercus_ofx_get_plugin_message(u64::MAX, 0, ptr::null_mut()) },
			QUERCUSPLUGIN_E_INVALID
		);
		assert_eq!(
			unsafe { quercus_ofx_get_plugin_message(u64::MAX, -1, &mut msg) },
			QUERCUSPLUGIN_E_INVALID
		);
		assert_eq!(
			unsafe { quercus_ofx_get_plugin_message(u64::MAX, 0, &mut msg) },
			QUERCUSPLUGIN_E_INVALID
		);
	}
}

/// Opt in before scanning, on the thread that runs the editor event loop.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_dialog_bind() -> bool {
	quercus_ofx_plugin::suites::dialog::bind()
}

/// Delivers one pending plug-in dialog on the registered UI thread.
#[unsafe(no_mangle)]
pub extern "C" fn quercus_ofx_dialog_pump() -> bool {
	std::panic::catch_unwind(quercus_ofx_plugin::suites::dialog::pump).unwrap_or(false)
}
