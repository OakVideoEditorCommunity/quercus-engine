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

//! Schema bootstrap (plan M13 §1).
//!
//! Chosen over the sea-orm-migration crate on purpose: the schema is
//! five tables, static for the whole D1 surface, and `CREATE TABLE IF
//! NOT EXISTS` is idempotent — no versioned migration machinery, no
//! extra crate in the tree.
//!
//! Two deliberate paths:
//!
//! - SQLite self-initializes: [`migrate`] runs once when a connection
//!   is first opened (`create_if_missing` already created the file, so
//!   a fresh file must become a valid empty library).
//! - PostgreSQL never auto-migrates: a client connection opens the pool
//!   as-is and fails against an uninitialized schema. The DDL is applied
//!   explicitly by the server-side initializer ([`init_postgres`]) or by
//!   tests, using [`POSTGRES_DDL`].

use crate::error;
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

/// SQLite DDL for the five tables (plan §1, SQLite dialect:
/// `INTEGER PRIMARY KEY AUTOINCREMENT` + `TIMESTAMP`).
pub(super) const SQLITE_DDL: &[&str] = &[
	"CREATE TABLE IF NOT EXISTS projects (
		id          INTEGER PRIMARY KEY AUTOINCREMENT,
		uuid        TEXT NOT NULL UNIQUE,
		name        TEXT NOT NULL,
		schema_ver  INTEGER NOT NULL,
		created_at  TIMESTAMP NOT NULL,
		modified_at TIMESTAMP NOT NULL,
		command_seq BIGINT NOT NULL DEFAULT 0
	)",
	"CREATE TABLE IF NOT EXISTS project_leases (
        project_id INTEGER PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
        session_id TEXT NOT NULL,
        owner_name TEXT NOT NULL,
        expires_at BIGINT NOT NULL
    )",
	"CREATE TABLE IF NOT EXISTS settings (
		project_id  INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
		key         TEXT NOT NULL,
		value       TEXT NOT NULL,
		PRIMARY KEY (project_id, key)
	)",
	"CREATE TABLE IF NOT EXISTS snapshots (
		project_id  INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
		command_seq BIGINT NOT NULL,
		payload     TEXT NOT NULL,
		written_at  TIMESTAMP NOT NULL,
		PRIMARY KEY (project_id, command_seq)
	)",
	"CREATE TABLE IF NOT EXISTS journal (
		project_id    INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
		seq           BIGINT NOT NULL,
		node_identity BIGINT NOT NULL,
		kind          TEXT NOT NULL,
		old_xml       TEXT,
		new_xml       TEXT,
		at            TIMESTAMP NOT NULL,
		PRIMARY KEY (project_id, seq, node_identity)
	)",
];

/// PostgreSQL DDL for the five tables — the same shape with the PG
/// dialect differences (plan D3: BIGSERIAL for the surrogate key,
/// BIGINT for the FKs; `TEXT` everywhere, matching the SQLite TEXT
/// decision — no BYTEA). `CREATE TABLE IF NOT EXISTS` makes it
/// idempotent, exactly like the SQLite side.
///
/// Client connections never run this DDL: it is the reference for the
/// explicit server-side initialization (`init_postgres`), which must
/// complete before any client connects.
pub const POSTGRES_DDL: &[&str] = &[
	"CREATE TABLE IF NOT EXISTS projects (
		id          BIGSERIAL PRIMARY KEY,
		uuid        TEXT NOT NULL UNIQUE,
		name        TEXT NOT NULL,
		schema_ver  INTEGER NOT NULL,
		created_at  TIMESTAMP NOT NULL,
		modified_at TIMESTAMP NOT NULL,
		command_seq BIGINT NOT NULL DEFAULT 0
	)",
	"CREATE TABLE IF NOT EXISTS project_leases (
        project_id BIGINT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
        session_id TEXT NOT NULL,
        owner_name TEXT NOT NULL,
        expires_at BIGINT NOT NULL
    )",
	"CREATE TABLE IF NOT EXISTS settings (
		project_id  BIGINT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
		key         TEXT NOT NULL,
		value       TEXT NOT NULL,
		PRIMARY KEY (project_id, key)
	)",
	"CREATE TABLE IF NOT EXISTS snapshots (
		project_id  BIGINT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
		command_seq BIGINT NOT NULL,
		payload     TEXT NOT NULL,
		written_at  TIMESTAMP NOT NULL,
		PRIMARY KEY (project_id, command_seq)
	)",
	"CREATE TABLE IF NOT EXISTS journal (
		project_id    BIGINT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
		seq           BIGINT NOT NULL,
		node_identity BIGINT NOT NULL,
		kind          TEXT NOT NULL,
		old_xml       TEXT,
		new_xml       TEXT,
		at            TIMESTAMP NOT NULL,
		PRIMARY KEY (project_id, seq, node_identity)
	)",
];

/// Apply the SQLite schema (idempotent; safe to run on every
/// connection open).
///
/// SQLite-only: the connect path calls this when a SQLite connection is
/// first opened. PostgreSQL is never migrated by a client connection —
/// its schema is applied explicitly via [`init_postgres`].
pub async fn migrate(db: &impl ConnectionTrait) -> error::Result<()> {
	let backend = db.get_database_backend();
	if backend != DatabaseBackend::Sqlite {
		return Err(error::Error::Failed(format!(
			"client-side migration applies to SQLite only, not {backend:?}; \
			 initialize PostgreSQL explicitly with init_postgres"
		)));
	}
	apply_ddl(db, backend, SQLITE_DDL).await
}

/// Apply the PostgreSQL schema explicitly (idempotent) — the
/// server-side / test initialization step that must run before any
/// client connects. Client connections deliberately never call this:
/// an uninitialized database surfaces a plain query error instead of
/// being silently created.
pub async fn init_postgres(db: &impl ConnectionTrait) -> error::Result<()> {
	let backend = db.get_database_backend();
	if backend != DatabaseBackend::Postgres {
		return Err(error::Error::Failed(format!(
			"init_postgres requires a PostgreSQL connection, not {backend:?}"
		)));
	}
	apply_ddl(db, backend, POSTGRES_DDL).await
}

/// Execute one DDL batch on `backend`.
async fn apply_ddl(
	db: &impl ConnectionTrait,
	backend: DatabaseBackend,
	statements: &[&str],
) -> error::Result<()> {
	for sql in statements {
		db.execute_raw(Statement::from_string(backend, sql.to_string()))
			.await
			.map_err(|e| error::Error::Io(format!("schema migration: {e}")))?;
	}
	Ok(())
}
