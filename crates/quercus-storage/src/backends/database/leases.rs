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

//! Project-scoped, database-clock writer leases. All participating mutations
//! lock the project row before inspecting the lease, including legacy saves.
use super::entities::lease;
use super::*;
use sea_orm::{DatabaseBackend as Dialect, DatabaseTransaction, Statement};

/// Session IDs are freshly generated for every open, never derived from a name.
#[derive(Clone, Copy)]
pub enum Action {
	/// Claim an available project for the supplied editing session.
	Acquire,
	/// Extend the current session's unexpired lease.
	Renew,
	/// Give up this session's lease so another editor can write immediately.
	Release,
}

/// An unavailable lease exposes the display name, never a reusable session ID.
#[derive(Debug, PartialEq)]
pub enum Outcome {
	/// The requested lease operation succeeded.
	Granted,
	/// The project is already leased. Includes the owner's display name and seconds left.
	Busy(String, i64),
}

async fn locked(tx: &DatabaseTransaction, uuid: &str) -> Result<Option<project::Model>> {
	// A write first prevents a SQLite read-transaction upgrade race. PG waits
	// for any preceding claimant before the next statement sees its changes.
	let changed = project::Entity::update_many()
		.col_expr(
			project::Column::CommandSeq,
			Expr::col(project::Column::CommandSeq).into(),
		)
		.filter(project::Column::Uuid.eq(uuid))
		.exec(tx)
		.await
		.map_err(db_err)?;
	if changed.rows_affected == 0 {
		return Ok(None);
	}
	project::Entity::find()
		.filter(project::Column::Uuid.eq(uuid))
		.one(tx)
		.await
		.map_err(db_err)
}

async fn now(tx: &DatabaseTransaction) -> Result<i64> {
	let backend = tx.get_database_backend();
	let sql = match backend {
		Dialect::Postgres => "SELECT FLOOR(EXTRACT(EPOCH FROM clock_timestamp()))::BIGINT AS ticks",
		Dialect::Sqlite => "SELECT CAST(strftime('%s','now') AS INTEGER) AS ticks",
		_ => return Err(Error::Unsupported),
	};
	tx.query_one_raw(Statement::from_string(backend, sql))
		.await
		.map_err(db_err)?
		.ok_or(Error::State)?
		.try_get("", "ticks")
		.map_err(db_err)
}

pub(super) async fn guard(
	tx: &DatabaseTransaction,
	uuid: &str,
	token: Option<&str>,
) -> Result<Option<project::Model>> {
	let Some(row) = locked(tx, uuid).await? else {
		return if token.is_none() {
			Ok(None)
		} else {
			Err(Error::State)
		};
	};
	let lease = lease::Entity::find_by_id(row.id)
		.one(tx)
		.await
		.map_err(db_err)?;
	let clock = now(tx).await?;
	let active = lease.as_ref().filter(|l| l.expires_at > clock);
	if active.map(|l| l.session_id.as_str()) != token {
		return Err(Error::State);
	}
	Ok(Some(row))
}

impl DatabaseBackend {
	/// Acquire only the version the user saw. Renewal ignores the version
	/// because the same editor may have saved while a heartbeat was in flight.
	pub fn writer_lease(
		&self,
		uri: &StorageUri,
		uuid: &str,
		revision: (i64, i64),
		session: &str,
		owner: &str,
		action: Action,
	) -> Result<Outcome> {
		if revision.0 <= 0
			|| revision.1 < 0
			|| session.len() != 32
			|| !session.bytes().all(|c| c.is_ascii_hexdigit())
			|| owner.len() > 256
			|| owner.chars().any(char::is_control)
			|| (matches!(action, Action::Acquire) && owner.trim().is_empty())
		{
			return Err(Error::Invalid);
		}
		let key = db_key_of(&parse_target(uri)?);
		let (uuid, session, owner) = (uuid.to_owned(), session.to_owned(), owner.to_owned());
		self.run(key, move |conn| async move {
			let tx = conn.begin().await.map_err(db_err)?;
			let row = locked(&tx, &uuid).await?.ok_or(Error::NotFound)?;
			if row.id != revision.0 {
				return Err(Error::State);
			}
			let existing = lease::Entity::find_by_id(row.id)
				.one(&tx)
				.await
				.map_err(db_err)?;
			let clock = now(&tx).await?;
			match action {
				Action::Acquire => {
					if let Some(current) = existing {
						if current.expires_at > clock {
							return Ok(Outcome::Busy(
								current.owner_name,
								current.expires_at.saturating_sub(clock),
							));
						}
						lease::Entity::delete_by_id(row.id)
							.exec(&tx)
							.await
							.map_err(db_err)?;
					}
					if row.command_seq != revision.1 {
						return Err(Error::State);
					}
					lease::Entity::insert(lease::ActiveModel {
						project_id: Set(row.id),
						session_id: Set(session),
						owner_name: Set(owner),
						expires_at: Set(clock + 90),
					})
					.exec(&tx)
					.await
					.map_err(db_err)?;
				}
				Action::Renew | Action::Release => {
					let current = existing.ok_or(Error::State)?;
					if current.session_id != session {
						return Err(Error::State);
					}
					if matches!(action, Action::Renew) {
						if current.expires_at <= clock {
							return Err(Error::State);
						}
						let mut next: lease::ActiveModel = current.into();
						next.expires_at = Set(clock + 90);
						next.update(&tx).await.map_err(db_err)?;
					} else {
						lease::Entity::delete_by_id(row.id)
							.exec(&tx)
							.await
							.map_err(db_err)?;
					}
				}
			}
			tx.commit().await.map_err(db_err)?;
			Ok(Outcome::Granted)
		})
	}

	/// A missing or expired lease always rejects this save, even when the
	/// revision still matches and no other writer has taken over.
	pub fn save_leased(
		&self,
		project: &ProjectArc,
		uri: &StorageUri,
		uuid: &str,
		revision: (i64, i64),
		session: &str,
	) -> Result<i64> {
		self.save_checked(
			project,
			uri,
			Some((uuid, revision)),
			Some(session.to_owned()),
		)
	}
}
