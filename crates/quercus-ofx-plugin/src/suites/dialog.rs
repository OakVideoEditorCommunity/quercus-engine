//! Optional ofxDialog.h suites. No UI thread is assumed in headless hosts.
use super::status;
use crate::property::{PropertySet, Value};
use std::{
	cell::Cell,
	collections::VecDeque,
	ffi::c_void,
	sync::Mutex,
	thread::{self, ThreadId},
};

type Handle = *mut c_void;

#[repr(C)]
pub(crate) struct V1 {
	pub request: extern "C" fn(Handle) -> i32,
	pub redraw: extern "C" fn() -> i32,
}
#[repr(C)]
pub(crate) struct V2 {
	pub request: extern "C" fn(Handle, Handle, Handle) -> i32,
	pub redraw: extern "C" fn(Handle, Handle) -> i32,
}

pub(crate) static V1_TABLE: V1 = V1 {
	request: request_v1,
	redraw,
};
pub(crate) static V2_TABLE: V2 = V2 {
	request: request_v2,
	redraw: redraw_v2,
};

thread_local! {
	// V1 omits the effect handle. Restore the outer action after nested dispatch.
	static CURRENT: Cell<Handle> = const { Cell::new(std::ptr::null_mut()) };
}

pub(crate) fn during_action<R>(handle: Handle, f: impl FnOnce() -> R) -> R {
	struct Restore(Handle);
	impl Drop for Restore {
		fn drop(&mut self) {
			CURRENT.set(self.0);
		}
	}
	let _restore = Restore(CURRENT.replace(handle));
	f()
}

struct Pending {
	instance: u64,
	// Opaque plug-in cookie. Never dereference it or retain the caller's inArgs.
	cookie: usize,
}
struct Queue {
	owner: Option<ThreadId>,
	pending: VecDeque<Pending>,
	dispatching: bool,
}
static UI: Mutex<Queue> = Mutex::new(Queue {
	owner: None,
	pending: VecDeque::new(),
	dispatching: false,
});

/// Register the thread that pumps native dialogs before scanning plug-ins.
pub fn bind() -> bool {
	let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
	*ui.owner.get_or_insert_with(|| thread::current().id()) == thread::current().id()
}
/// Discard queued cookies before unloading plug-in libraries.
pub fn shutdown() {
	let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
	ui.owner = None;
	ui.pending.clear();
}
pub(crate) fn available() -> bool {
	UI.lock().unwrap_or_else(|e| e.into_inner()).owner.is_some()
}

extern "C" fn request_v1(data: Handle) -> i32 {
	request_v2(CURRENT.get(), std::ptr::null_mut(), data)
}
extern "C" fn request_v2(instance: Handle, _: Handle, data: Handle) -> i32 {
	std::panic::catch_unwind(|| {
		let Some(id) = crate::node_factory::registered_effect_id(instance) else {
			return status::FAILED;
		};
		let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
		if ui.owner.is_none() {
			return status::FAILED;
		}
		ui.pending.push_back(Pending {
			instance: id,
			cookie: data as usize,
		});
		status::OK
	})
	.unwrap_or(status::FAILED)
}
extern "C" fn redraw() -> i32 {
	status::REPLY_DEFAULT
}
extern "C" fn redraw_v2(_: Handle, _: Handle) -> i32 {
	redraw()
}

/// Dispatch one queued action from the UI loop, outside the initiating callback.
/// A busy renderer must not block the UI or receive a concurrent dialog action.
pub fn pump() -> bool {
	let request = {
		let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
		if ui.owner != Some(thread::current().id()) || ui.dispatching {
			return false;
		}
		let Some(request) = ui.pending.pop_front() else {
			return false;
		};
		ui.dispatching = true;
		request
	};
	struct Finish;
	impl Drop for Finish {
		fn drop(&mut self) {
			UI.lock().unwrap_or_else(|e| e.into_inner()).dispatching = false;
		}
	}
	let _finish = Finish;
	let Some(instance) = crate::node_factory::instance_from_id(request.instance) else {
		return false;
	};
	let Ok(_lock) = crate::param::try_control_action(&instance.value) else {
		let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
		if ui.owner.is_some() {
			ui.pending.push_front(request);
		}
		return false;
	};
	let args = PropertySet::new();
	args.set_one(
		"OfxPropInstanceData",
		Value::Pointer(request.cookie as Handle),
	);
	if let Err(err) = instance
		.value
		.dispatch_lifecycle_action("OfxActionDialog", Some(&args))
	{
		eprintln!("[ofx] dialog action failed: {err}");
		return false;
	}
	true
}
