//! Online backups use the same bundled SQLite as the library backend. Never
//! copy a database as raw bytes: committed pages may still be in the WAL.
use crate::codec::str_arg;
use libsqlite3_sys as sql;
use std::ffi::{CStr, CString, c_void};
use std::ptr;

/// Own one private, synchronous connection. No statements escape a call.
struct Connection(*mut sql::sqlite3);

impl Drop for Connection {
	fn drop(&mut self) {
		// sqlite3_open_v2 may return a handle even on failure. Closing the
		// connection also ends the source's read transaction.
		unsafe {
			sql::sqlite3_close(self.0);
		}
	}
}

impl Connection {
	/// Use literal filenames, never enable URI options supplied by a caller.
	fn open(path: &CStr, flags: i32) -> Result<Self, i32> {
		let mut handle = ptr::null_mut();
		let rc = unsafe { sql::sqlite3_open_v2(path.as_ptr(), &mut handle, flags, ptr::null()) };
		let db = Self(handle);
		if rc == sql::SQLITE_OK {
			Ok(db)
		} else {
			Err(rc)
		}
	}

	/// Execute a fixed statement and finalize it before returning.
	fn exec(&self, statement: &CStr) -> Result<(), i32> {
		let rc = unsafe {
			sql::sqlite3_exec(
				self.0,
				statement.as_ptr(),
				None,
				ptr::null_mut(),
				ptr::null_mut(),
			)
		};
		if rc == sql::SQLITE_OK {
			Ok(())
		} else {
			Err(rc)
		}
	}

	/// Touch the schema before opening the destination to distinguish WAL
	/// failures from destination errors. Never create a missing source.
	fn reader(path: &CStr) -> Result<Self, i32> {
		let read = |flags| {
			let db = Self::open(path, flags)?;
			db.exec(c"BEGIN; PRAGMA main.schema_version;")?;
			Ok(db)
		};
		match read(sql::SQLITE_OPEN_READONLY) {
			Err(sql::SQLITE_CANTOPEN | sql::SQLITE_READONLY) => read(sql::SQLITE_OPEN_READWRITE),
			result => result,
		}
	}
}

/// Copy committed local SQLite pages to a new or empty private file. Both
/// paths are UTF-8 filenames. The caller owns the destination exclusively
/// and must discard it on failure. No source journal mode is changed.
/// Progress is synchronous, on this thread, before copying (-1) and after
/// each batch (pages remaining). Return zero from the callback to cancel.
///
/// # Returns
/// Zero on success, a negative SQLite code for source errors, or a positive
/// SQLite code for destination errors (SQLITE_INTERRUPT for cancellation).
///
/// # Safety
/// Path pointers must be readable for their respective byte counts. The
/// optional callback and its opaque data must remain valid until return.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn quercus_storage_library_backup(
	source: *const u8,
	source_len: usize,
	target: *const u8,
	target_len: usize,
	progress: Option<unsafe extern "C" fn(*mut c_void, i32) -> u8>,
	user_data: *mut c_void,
) -> i32 {
	let Some(from) = (unsafe { str_arg(source, source_len) })
		.filter(|s| !s.is_empty())
		.and_then(|s| CString::new(s).ok())
	else {
		return -sql::SQLITE_CANTOPEN;
	};
	let Some(path) = (unsafe { str_arg(target, target_len) }).filter(|s| !s.is_empty()) else {
		return sql::SQLITE_CANTOPEN;
	};
	let Ok(to) = CString::new(path) else {
		return sql::SQLITE_CANTOPEN;
	};
	let cancelled = |remaining| progress.is_some_and(|f| unsafe { f(user_data, remaining) == 0 });
	if cancelled(-1) {
		return sql::SQLITE_INTERRUPT;
	}
	let reader = match Connection::reader(&from) {
		Ok(db) => db,
		Err(code) => return -code,
	};
	// A backup must never replace a populated library, including the source.
	if std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_file() || m.len() != 0) {
		return sql::SQLITE_CANTOPEN;
	}
	let writer = match Connection::open(&to, sql::SQLITE_OPEN_READWRITE | sql::SQLITE_OPEN_CREATE) {
		Ok(db) => db,
		Err(code) => return code,
	};
	// Both handles outlive the backup. Always finish once, including on
	// cancellation, so SQLite releases locks and rolls back partial writes.
	unsafe {
		let main = c"main".as_ptr();
		let backup = sql::sqlite3_backup_init(writer.0, main, reader.0, main);
		if backup.is_null() {
			return sql::sqlite3_errcode(writer.0);
		}
		let status = loop {
			let rc = sql::sqlite3_backup_step(backup, 256);
			if rc != sql::SQLITE_OK && rc != sql::SQLITE_DONE {
				break rc;
			}
			if cancelled(sql::sqlite3_backup_remaining(backup)) {
				break sql::SQLITE_INTERRUPT;
			}
			if rc == sql::SQLITE_DONE {
				break sql::SQLITE_OK;
			}
		};
		let finish = sql::sqlite3_backup_finish(backup);
		if status != sql::SQLITE_OK {
			return status;
		}
		if finish != sql::SQLITE_OK {
			return finish;
		}
	}
	// The copy must reopen independently, without its own WAL or SHM.
	writer
		.exec(c"PRAGMA main.journal_mode=DELETE")
		.err()
		.unwrap_or(sql::SQLITE_OK)
}
