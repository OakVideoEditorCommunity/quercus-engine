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

mod common;
use common::*;
use quercus_storage::backend::StorageBackend;
use quercus_storage::backends::database::migration;
use quercus_storage::backends::database::{
	DatabaseBackend,
	leases::{Action::*, Outcome},
};
use quercus_storage::uri::StorageUri;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

async fn expire(conn: DatabaseConnection, row: i64) {
	let sql = format!("UPDATE project_leases SET expires_at=0 WHERE project_id={row}");
	assert_eq!(
		conn.execute_raw(Statement::from_string(conn.get_database_backend(), sql))
			.await
			.unwrap()
			.rows_affected(),
		1
	);
}

fn exercise(uri: &str, expire: impl FnOnce(i64)) {
	let db = DatabaseBackend::new();
	let project = build_full_project();
	let uuid = uuid_of(&project);
	save_project(&db, &project, uri).unwrap();
	let base = StorageUri::parse(uri).unwrap();
	let rev = db.library_revision(&base, &uuid).unwrap();
	let tokens = [
		"0123456789abcdef0123456789abcdef",
		"abcdef0123456789abcdef0123456789",
	];
	let start = std::sync::Barrier::new(2);
	let results = std::thread::scope(|scope| {
		let (base, uuid, start) = (&base, &uuid, &start);
		let contenders = tokens.map(|token| {
			scope.spawn(move || {
				let client = DatabaseBackend::new();
				start.wait();
				client
					.writer_lease(base, uuid, rev, token, "Editor 🎬", Acquire)
					.unwrap()
			})
		});
		contenders.map(|t| t.join().unwrap())
	});
	let first = results.iter().position(|r| r == &Outcome::Granted).unwrap();
	assert!(matches!(&results[1-first],Outcome::Busy(owner,1..=90) if owner=="Editor 🎬"));
	let (a, b) = (tokens[first], tokens[1 - first]);
	let call = |token, action| db.writer_lease(&base, &uuid, rev, token, "Owner", action);
	assert!(call(b, Renew).is_err());
	assert!(call(b, Release).is_err());
	assert!(call(a, Renew).is_ok());
	assert!(db.rename_project(&base, &uuid, "Blocked").is_err());
	assert!(db.delete_project(&base, &uuid).is_err());
	assert!(save_project(&db, &project, uri).is_err());
	assert!(db.library_save_at(&project, &base, &uuid, rev).is_err());
	assert!(db.save_leased(&project, &base, &uuid, rev, b).is_err());
	let copy = db.duplicate_project(&base, &uuid, None).unwrap();
	db.delete_project(&base, &copy.uuid).unwrap();
	let head = db.save_leased(&project, &base, &uuid, rev, a).unwrap();
	let current = (rev.0, head);
	expire(rev.0);
	assert!(call(a, Renew).is_err());
	assert!(db.save_leased(&project, &base, &uuid, current, a).is_err());
	assert_eq!(
		db.writer_lease(&base, &uuid, current, b, "B", Acquire)
			.unwrap(),
		Outcome::Granted
	);
	assert!(call(a, Release).is_err());
	assert!(db.save_leased(&project, &base, &uuid, current, a).is_err());
	assert!(db.save_leased(&project, &base, &uuid, current, b).is_ok());
	call(b, Release).unwrap();
	assert!(db.save_leased(&project, &base, &uuid, current, b).is_err());
	db.rename_project(&base, &uuid, "Allowed").unwrap();
	// Confirmation refers to the original name, physical row and version.
	// An otherwise matching delete must also lose to a newly acquired lease.
	let confirmed = db.library_revision(&base, &uuid).unwrap();
	let delete = |name: &str, revision| db.library_delete_at(&base, &uuid, name, revision);
	assert!(delete("Stale name", confirmed).is_err());
	assert!(delete("Allowed", (confirmed.0 + 1, confirmed.1)).is_err());
	assert!(delete("Allowed", (confirmed.0, confirmed.1 + 1)).is_err());
	assert_eq!(
		db.writer_lease(&base, &uuid, confirmed, a, "A", Acquire)
			.unwrap(),
		Outcome::Granted
	);
	assert!(delete("Allowed", confirmed).is_err());
	// Lease ownership, row identity, journal sequence and display name are
	// checked in the same transaction for both SQLite and PostgreSQL.
	let rename = |revision, writer| {
		db.rename_leased(&base, &uuid, "Allowed", "Edited 🎬", revision, writer)
	};
	assert!(rename(confirmed, b).is_err());
	assert!(rename((confirmed.0 + 1, confirmed.1), a).is_err());
	assert!(rename((confirmed.0, confirmed.1 + 1), a).is_err());
	rename(confirmed, a).unwrap();
	assert!(rename(confirmed, a).is_err());
	db.rename_leased(&base, &uuid, "Edited 🎬", "Allowed", confirmed, a)
		.unwrap();
	db.writer_lease(&base, &uuid, confirmed, a, "A", Release)
		.unwrap();
	assert!(rename(confirmed, a).is_err());
	assert_eq!(db.library_revision(&base, &uuid).unwrap(), confirmed);
	delete("Allowed", confirmed).unwrap();
	assert!(db.library_revision(&base, &uuid).is_err());
}

#[test]
fn sqlite_writer_lifetime() {
	let dir = temp_dir("writer");
	let file = dir.join("library.db");
	exercise(&db_uri(&file), |row| {
		inspect_sqlite(&file, |conn| expire(conn, row))
	});
}

#[test]
fn postgres_writer_lifetime() {
	let Ok(url) = std::env::var("QUERCUS_TEST_PG_URL") else {
		return;
	};
	// Client connections never create or migrate tables: the schema is
	// applied explicitly before the backend touches it.
	inspect_pg(&url, |conn| async move {
		migration::init_postgres(&conn).await.unwrap();
	});
	let body = url.split_once("://").unwrap().1;
	exercise(&format!("quercusdb+pg://{body}"), |row| {
		inspect_pg(&url, |conn| expire(conn, row))
	});
}

const WRITER_LEASE_CHILD_DIR: &str = "QUERCUS_WRITER_LEASE_CHILD_DIR";
const WRITER_LEASE_CHILD_ROLE: &str = "QUERCUS_WRITER_LEASE_CHILD_ROLE";
const WRITER_LEASE_CHILD_URI: &str = "QUERCUS_WRITER_LEASE_CHILD_URI";
const WRITER_LEASE_CHILD_UUID: &str = "QUERCUS_WRITER_LEASE_CHILD_UUID";
const WRITER_LEASE_CHILD_ROW: &str = "QUERCUS_WRITER_LEASE_CHILD_ROW";
const WRITER_LEASE_CHILD_SEQ: &str = "QUERCUS_WRITER_LEASE_CHILD_SEQ";
const WRITER_LEASE_CHILD_TOKEN: &str = "QUERCUS_WRITER_LEASE_CHILD_TOKEN";

struct WriterLeaseChildCleanup(Vec<std::process::Child>);

impl Drop for WriterLeaseChildCleanup {
	fn drop(&mut self) {
		for child in &mut self.0 {
			let _ = child.kill();
			let _ = child.wait();
		}
	}
}

fn writer_lease_wait_for_file(path: &std::path::Path, deadline: std::time::Instant) {
	while !path.exists() {
		assert!(
			std::time::Instant::now() < deadline,
			"timed out waiting for {}",
			path.display()
		);
		std::thread::sleep(std::time::Duration::from_millis(10));
	}
}

fn writer_lease_wait_for_child(
	child: &mut std::process::Child,
	deadline: std::time::Instant,
) -> std::process::ExitStatus {
	loop {
		if let Some(status) = child.try_wait().unwrap() {
			return status;
		}
		assert!(
			std::time::Instant::now() < deadline,
			"timed out waiting for writer lease child"
		);
		std::thread::sleep(std::time::Duration::from_millis(10));
	}
}

#[test]
fn sqlite_writer_multiprocess_child() {
	let Some(dir) = std::env::var_os(WRITER_LEASE_CHILD_DIR).map(std::path::PathBuf::from) else {
		return;
	};
	let role = std::env::var(WRITER_LEASE_CHILD_ROLE).unwrap();
	assert!(role == "0" || role == "1");
	let uri = std::env::var(WRITER_LEASE_CHILD_URI).unwrap();
	assert_eq!(uri, db_uri(&dir.join("library.db")));
	let uuid = std::env::var(WRITER_LEASE_CHILD_UUID).unwrap();
	let token = std::env::var(WRITER_LEASE_CHILD_TOKEN).unwrap();
	let revision = (
		std::env::var(WRITER_LEASE_CHILD_ROW)
			.unwrap()
			.parse::<i64>()
			.unwrap(),
		std::env::var(WRITER_LEASE_CHILD_SEQ)
			.unwrap()
			.parse::<i64>()
			.unwrap(),
	);
	let base = StorageUri::parse(&uri).unwrap();
	let db = DatabaseBackend::new();
	std::fs::write(dir.join(format!("ready-{role}")), b"ready").unwrap();
	writer_lease_wait_for_file(
		&dir.join("go"),
		std::time::Instant::now() + std::time::Duration::from_secs(30),
	);
	let outcome = db
		.writer_lease(&base, &uuid, revision, &token, "Editor 🎬", Acquire)
		.unwrap();
	let result = match outcome {
		Outcome::Granted => "granted",
		Outcome::Busy(owner, remaining) => {
			assert_eq!(owner, "Editor 🎬");
			assert!((1..=90).contains(&remaining));
			"busy"
		}
	};
	std::fs::write(dir.join(format!("result-{role}")), result).unwrap();
}

#[test]
fn sqlite_writer_multiprocess_contention() {
	let dir = temp_dir("writer_multiprocess");
	let file = dir.join("library.db");
	let uri = db_uri(&file);
	let db = DatabaseBackend::new();
	let project = build_full_project();
	let uuid = uuid_of(&project);
	save_project(&db, &project, &uri).unwrap();
	let base = StorageUri::parse(&uri).unwrap();
	let revision = db.library_revision(&base, &uuid).unwrap();
	let executable = std::env::current_exe().unwrap();
	let tokens = [
		"0123456789abcdef0123456789abcdef",
		"abcdef0123456789abcdef0123456789",
	];
	let mut children = WriterLeaseChildCleanup(Vec::new());
	for (index, token) in tokens.iter().enumerate() {
		let child = std::process::Command::new(&executable)
			.arg("sqlite_writer_multiprocess_child")
			.args(["--exact", "--nocapture", "--test-threads=1"])
			.env(WRITER_LEASE_CHILD_DIR, &dir)
			.env(WRITER_LEASE_CHILD_ROLE, index.to_string())
			.env(WRITER_LEASE_CHILD_URI, &uri)
			.env(WRITER_LEASE_CHILD_UUID, &uuid)
			.env(WRITER_LEASE_CHILD_ROW, revision.0.to_string())
			.env(WRITER_LEASE_CHILD_SEQ, revision.1.to_string())
			.env(WRITER_LEASE_CHILD_TOKEN, *token)
			.spawn()
			.unwrap();
		children.0.push(child);
	}
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
	for index in 0..tokens.len() {
		writer_lease_wait_for_file(&dir.join(format!("ready-{index}")), deadline);
	}
	std::fs::write(dir.join("go"), b"go").unwrap();
	for child in &mut children.0 {
		let status = writer_lease_wait_for_child(child, deadline);
		assert!(status.success(), "writer lease child failed: {status}");
	}
	let results = (0..tokens.len())
		.map(|index| std::fs::read_to_string(dir.join(format!("result-{index}"))).unwrap())
		.collect::<Vec<_>>();
	assert_eq!(
		results
			.iter()
			.filter(|result| result.as_str() == "granted")
			.count(),
		1,
		"unexpected results: {results:?}"
	);
	assert_eq!(
		results
			.iter()
			.filter(|result| result.as_str() == "busy")
			.count(),
		1,
		"unexpected results: {results:?}"
	);
}
