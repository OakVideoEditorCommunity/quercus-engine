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
use quercus_storage::backend::{LoadResult, StorageBackend};
use quercus_storage::backends::database::entities::{journal, snapshot};
use quercus_storage::backends::database::DatabaseBackend;
use quercus_storage::error::{Error, Result};
use quercus_storage::handle::CHandle;
use quercus_storage::nodeutil::{project_arc, ProjectArc};
use quercus_storage::uri::StorageUri;
use sea_orm::entity::prelude::*;
use sea_orm::IntoActiveModel;

fn open_at(
	backend: &DatabaseBackend,
	uri: &StorageUri,
	uuid: &str,
	revision: (i64, i64),
	seq: i64,
) -> Result<ProjectArc> {
	let handle = backend.library_open_at(uri, uuid, revision, seq)?;
	let project = unsafe { project_arc(&handle) };
	release(handle);
	project
}

fn set_name(project: &ProjectArc, name: &str) {
	project
		.lock()
		.unwrap()
		.settings
		.insert("projectname".into(), name.into());
}

fn name(project: &ProjectArc) -> String {
	project
		.lock()
		.unwrap()
		.settings
		.get("projectname")
		.unwrap()
		.clone()
}

#[test]
fn checked_open_returns_history_without_changing_head() {
	let dir = temp_dir("historical_open");
	let file = dir.join("library.db");
	let uri_text = db_uri(&file);
	let uri = StorageUri::parse(&uri_text).unwrap();
	let backend = DatabaseBackend::new();
	let project = build_named_project("before");
	let uuid = uuid_of(&project);
	save_project(&backend, &project, &uri_text).unwrap();
	set_name(&project, "after");
	save_project(&backend, &project, &uri_text).unwrap();
	let revision = backend.library_revision(&uri, &uuid).unwrap();
	assert!(revision.0 > 0);
	assert_eq!(revision.1, 2);

	let before = open_at(&backend, &uri, &uuid, revision, 1).unwrap();
	assert_eq!(name(&before), "before");
	assert_eq!(before.lock().unwrap().uuid, uuid);
	backend.snapshot(&uri, &uuid).unwrap();
	let copy = backend.duplicate_project(&uri, &uuid, None).unwrap();
	let copy_head = backend.library_revision(&uri, &copy.uuid).unwrap();
	let restored = open_at(&backend, &uri, &copy.uuid, copy_head, 2).unwrap();
	assert_eq!(name(&restored), "after");
	assert_eq!(restored.lock().unwrap().uuid, copy.uuid);
	let after = open_at(&backend, &uri, &uuid, revision, 2).unwrap();
	assert_eq!(name(&after), "after");
	assert_eq!(backend.library_revision(&uri, &uuid).unwrap(), revision);

	assert!(matches!(
		open_at(&backend, &uri, "{missing}", revision, 1),
		Err(Error::NotFound)
	));
	assert!(matches!(
		open_at(&backend, &uri, &uuid, (revision.0 + 1, revision.1), 1),
		Err(Error::State)
	));
	assert!(matches!(
		open_at(&backend, &uri, &uuid, (revision.0, 1), 1),
		Err(Error::State)
	));
	for (row, head, seq) in [
		(0, 2, 1),
		(revision.0, -1, 0),
		(revision.0, 2, -1),
		(revision.0, 2, 3),
	] {
		assert!(matches!(
			open_at(&backend, &uri, &uuid, (row, head), seq),
			Err(Error::Invalid)
		));
	}
}

#[test]
fn checked_open_rejects_incomplete_snapshot() {
	let dir = temp_dir("historical_bad_snapshot");
	let file = dir.join("library.db");
	let uri_text = db_uri(&file);
	let uri = StorageUri::parse(&uri_text).unwrap();
	let backend = DatabaseBackend::new();
	let project = build_named_project("one");
	let uuid = uuid_of(&project);
	save_project(&backend, &project, &uri_text).unwrap();
	backend.snapshot(&uri, &uuid).unwrap();
	let revision = backend.library_revision(&uri, &uuid).unwrap();
	inspect_sqlite(&file, |conn| async move {
		let mut row = snapshot::Entity::find_by_id(revision)
			.one(&conn)
			.await
			.unwrap()
			.unwrap()
			.into_active_model();
		row.payload = sea_orm::Set("<project>".into());
		row.update(&conn).await.unwrap();
	});
	assert!(matches!(
		open_at(&backend, &uri, &uuid, revision, revision.1),
		Err(Error::State)
	));
}

#[test]
fn checked_open_rejects_pruned_replay_gaps() {
	let dir = temp_dir("historical_gaps");
	let file = dir.join("library.db");
	let uri_text = db_uri(&file);
	let uri = StorageUri::parse(&uri_text).unwrap();
	let backend = DatabaseBackend::new();
	let project = build_named_project("one");
	let uuid = uuid_of(&project);
	save_project(&backend, &project, &uri_text).unwrap();
	set_name(&project, "two");
	save_project(&backend, &project, &uri_text).unwrap();
	backend.snapshot(&uri, &uuid).unwrap();
	set_name(&project, "three");
	save_project(&backend, &project, &uri_text).unwrap();
	let revision = backend.library_revision(&uri, &uuid).unwrap();
	assert_eq!(revision.1, 3);

	// Simulate retention removing command 3 after the snapshot at command 2.
	inspect_sqlite(&file, |conn| async move {
		snapshot::Entity::delete_many()
			.filter(snapshot::Column::ProjectId.eq(revision.0))
			.filter(snapshot::Column::CommandSeq.gt(2))
			.exec(&conn)
			.await
			.unwrap();
		journal::Entity::delete_many()
			.filter(journal::Column::ProjectId.eq(revision.0))
			.filter(journal::Column::Seq.eq(3))
			.exec(&conn)
			.await
			.unwrap();
	});
	assert!(matches!(
		open_at(&backend, &uri, &uuid, revision, 3),
		Err(Error::State)
	));
	assert_eq!(
		name(&open_at(&backend, &uri, &uuid, revision, 2).unwrap()),
		"two"
	);

	// A snapshot covers earlier pruned commands; without it, the gap is fatal.
	inspect_sqlite(&file, |conn| async move {
		journal::Entity::delete_many()
			.filter(journal::Column::ProjectId.eq(revision.0))
			.filter(journal::Column::Seq.eq(2))
			.exec(&conn)
			.await
			.unwrap();
	});
	assert_eq!(
		name(&open_at(&backend, &uri, &uuid, revision, 2).unwrap()),
		"two"
	);
	inspect_sqlite(&file, |conn| async move {
		snapshot::Entity::delete_many()
			.filter(snapshot::Column::ProjectId.eq(revision.0))
			.exec(&conn)
			.await
			.unwrap();
	});
	assert!(matches!(
		open_at(&backend, &uri, &uuid, revision, 2),
		Err(Error::State)
	));
	assert_eq!(
		name(&open_at(&backend, &uri, &uuid, revision, 1).unwrap()),
		"one"
	);
}

struct NoHistory;

impl StorageBackend for NoHistory {
	fn name(&self) -> &str {
		"no-history"
	}

	fn uri_scheme(&self) -> &str {
		"mock"
	}

	fn can_handle(&self, _uri: &StorageUri) -> bool {
		false
	}

	fn load(&self, _uri: &StorageUri) -> Result<LoadResult> {
		Err(Error::Unsupported)
	}

	fn save(&self, _project: CHandle, _uri: &StorageUri, _options: u32) -> Result<()> {
		Err(Error::Unsupported)
	}
}

#[test]
fn historical_open_is_unsupported_by_default() {
	let uri = StorageUri::parse("mock://history").unwrap();
	assert!(matches!(
		NoHistory.library_open_at(&uri, "project", (1, 1), 1),
		Err(Error::Unsupported)
	));
}
