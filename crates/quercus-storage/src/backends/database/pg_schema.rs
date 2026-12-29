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

//! Check the PostgreSQL library shape once per new pool. Do not run migrations.
//! Read pg_catalog directly because ordinary editors do not own the tables
//! and information_schema hides referenced columns from non-owners.

use std::collections::BTreeMap;

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};

use crate::error::{Error, Result};

/// `information_schema.columns.data_type` of the TIMESTAMP columns.
const TS: &str = "timestamp without time zone";

/// One required column: name, `information_schema.columns.data_type`, NOT NULL.
struct ColSpec {
	name: &'static str,
	data_type: &'static str,
	not_null: bool,
}

/// One required table of the library schema — the expected shape mirrors
/// `migration`'s PostgreSQL DDL (plan §1: five tables, TEXT payloads,
/// BIGINT keys, TIMESTAMP columns).
struct TableSpec {
	name: &'static str,
	columns: &'static [ColSpec],
	/// Exact PRIMARY KEY column list (ordered).
	pk: &'static [&'static str],
	/// Column lists that must each appear as a UNIQUE constraint.
	uniques: &'static [&'static [&'static str]],
	/// The table must carry FOREIGN KEY (project_id) REFERENCES
	/// projects(id) ON DELETE CASCADE.
	fk_to_projects: bool,
}

/// The five library tables and their required shape.
const TABLE_SPECS: &[TableSpec] = &[
	TableSpec {
		name: "projects",
		columns: &[
			ColSpec {
				name: "id",
				data_type: "bigint",
				not_null: true,
			},
			ColSpec {
				name: "uuid",
				data_type: "text",
				not_null: true,
			},
			ColSpec {
				name: "name",
				data_type: "text",
				not_null: true,
			},
			ColSpec {
				name: "schema_ver",
				data_type: "integer",
				not_null: true,
			},
			ColSpec {
				name: "created_at",
				data_type: TS,
				not_null: true,
			},
			ColSpec {
				name: "modified_at",
				data_type: TS,
				not_null: true,
			},
			ColSpec {
				name: "command_seq",
				data_type: "bigint",
				not_null: true,
			},
		],
		pk: &["id"],
		uniques: &[&["uuid"]],
		fk_to_projects: false,
	},
	TableSpec {
		name: "project_leases",
		columns: &[
			ColSpec {
				name: "project_id",
				data_type: "bigint",
				not_null: true,
			},
			ColSpec {
				name: "session_id",
				data_type: "text",
				not_null: true,
			},
			ColSpec {
				name: "owner_name",
				data_type: "text",
				not_null: true,
			},
			ColSpec {
				name: "expires_at",
				data_type: "bigint",
				not_null: true,
			},
		],
		pk: &["project_id"],
		uniques: &[],
		fk_to_projects: true,
	},
	TableSpec {
		name: "settings",
		columns: &[
			ColSpec {
				name: "project_id",
				data_type: "bigint",
				not_null: true,
			},
			ColSpec {
				name: "key",
				data_type: "text",
				not_null: true,
			},
			ColSpec {
				name: "value",
				data_type: "text",
				not_null: true,
			},
		],
		pk: &["project_id", "key"],
		uniques: &[],
		fk_to_projects: true,
	},
	TableSpec {
		name: "snapshots",
		columns: &[
			ColSpec {
				name: "project_id",
				data_type: "bigint",
				not_null: true,
			},
			ColSpec {
				name: "command_seq",
				data_type: "bigint",
				not_null: true,
			},
			ColSpec {
				name: "payload",
				data_type: "text",
				not_null: true,
			},
			ColSpec {
				name: "written_at",
				data_type: TS,
				not_null: true,
			},
		],
		pk: &["project_id", "command_seq"],
		uniques: &[],
		fk_to_projects: true,
	},
	TableSpec {
		name: "journal",
		columns: &[
			ColSpec {
				name: "project_id",
				data_type: "bigint",
				not_null: true,
			},
			ColSpec {
				name: "seq",
				data_type: "bigint",
				not_null: true,
			},
			ColSpec {
				name: "node_identity",
				data_type: "bigint",
				not_null: true,
			},
			ColSpec {
				name: "kind",
				data_type: "text",
				not_null: true,
			},
			ColSpec {
				name: "old_xml",
				data_type: "text",
				not_null: false,
			},
			ColSpec {
				name: "new_xml",
				data_type: "text",
				not_null: false,
			},
			ColSpec {
				name: "at",
				data_type: TS,
				not_null: true,
			},
		],
		pk: &["project_id", "seq", "node_identity"],
		uniques: &[],
		fk_to_projects: true,
	},
];

// One snapshot and one round trip, including for a remote library.
const CATALOG_SQL: &str = r#"
WITH tables AS (
    SELECT oid, relname::text AS tbl FROM pg_catalog.pg_class
    WHERE relname IN ('projects','settings','project_leases','snapshots','journal')
      AND relkind IN ('r','p') AND pg_catalog.pg_table_is_visible(oid)
)
SELECT t.tbl, 'column' AS kind, a.attname::text AS cols,
       pg_catalog.format_type(a.atttypid, -1) AS data_type, a.attnotnull AS required,
       NULL::text AS ref_column, false AS cascade
FROM tables t JOIN pg_catalog.pg_attribute a ON a.attrelid = t.oid
WHERE a.attnum > 0 AND NOT a.attisdropped
UNION ALL
SELECT t.tbl, k.contype::text,
       (SELECT string_agg(a.attname, ',' ORDER BY u.pos)
          FROM unnest(k.conkey) WITH ORDINALITY AS u(num,pos)
          JOIN pg_catalog.pg_attribute a ON a.attrelid=t.oid AND a.attnum=u.num),
       NULL, false, r.attname::text, k.confdeltype = 'c'
FROM tables t JOIN pg_catalog.pg_constraint k ON k.conrelid = t.oid
LEFT JOIN pg_catalog.pg_attribute r ON r.attrelid = k.confrelid AND r.attnum = k.confkey[1]
WHERE k.contype IN ('p','u') OR (k.contype='f' AND k.confrelid=to_regclass('projects'))
"#;

/// One column as read from `information_schema.columns`.
#[derive(Debug)]
struct PgColumn {
	data_type: String,
	not_null: bool,
}

/// The FK of one table (only `project_leases`/`settings`/`snapshots`/
/// `journal` carry one in the expected schema).
#[derive(Debug)]
struct PgFk {
	columns: Vec<String>,
	ref_table: String,
	ref_column: String,
	cascade: bool,
}

/// The catalog facts of one resolved table.
#[derive(Debug, Default)]
struct PgTable {
	columns: BTreeMap<String, PgColumn>,
	pk: Vec<String>,
	uniques: Vec<Vec<String>>,
	fk: Option<PgFk>,
}

/// Verify that the PostgreSQL library schema behind `conn` matches the
/// expected shape. Read-only: only catalog queries run here.
///
/// # Errors
///
/// `Error::Schema` (`QUERCUSSTORAGE_E_SCHEMA`, -100010) when a table is
/// missing from the current search_path or any required column, type,
/// NOT NULL, PRIMARY KEY, UNIQUE or FOREIGN KEY does not match.
/// Catalog query failures stay `Error::Io`.
pub(super) async fn check_schema(conn: &DatabaseConnection) -> Result<()> {
	let stmt = Statement::from_string(DatabaseBackend::Postgres, CATALOG_SQL.to_owned());
	let mut schema = BTreeMap::new();
	for row in conn.query_all_raw(stmt).await.map_err(inspect_err)? {
		let name: String = row.try_get("", "tbl").map_err(inspect_err)?;
		let Some(spec) = TABLE_SPECS.iter().find(|s| s.name == name) else {
			continue;
		};
		let table = schema.entry(spec.name).or_insert_with(PgTable::default);
		let kind: String = row.try_get("", "kind").map_err(inspect_err)?;
		let cols: String = row.try_get("", "cols").map_err(inspect_err)?;
		let columns = || cols.split(',').map(str::to_owned).collect();
		match kind.as_str() {
			"column" => {
				table.columns.insert(
					cols,
					PgColumn {
						data_type: row.try_get("", "data_type").map_err(inspect_err)?,
						not_null: row.try_get("", "required").map_err(inspect_err)?,
					},
				);
			}
			"p" => table.pk = columns(),
			"u" => table.uniques.push(columns()),
			"f" if cols == "project_id" => {
				table.fk = Some(PgFk {
					columns: columns(),
					ref_table: "projects".into(),
					ref_column: row.try_get("", "ref_column").map_err(inspect_err)?,
					cascade: row.try_get("", "cascade").map_err(inspect_err)?,
				})
			}
			_ => {}
		}
	}
	evaluate(&schema)
}

/// The schema mismatch error (dedicated code; the detail is log-only).
fn incompatible(detail: String) -> Error {
	Error::Schema(format!("postgres project library schema: {detail}"))
}

/// Query failure of a catalog read: an operational problem (permissions,
/// network), never a schema verdict.
fn inspect_err(e: sea_orm::DbErr) -> Error {
	Error::Io(format!("postgres schema inspection failed: {e}"))
}

/// Compare the fetched catalog facts against [`TABLE_SPECS`]. Pure so the
/// unit tests below exercise it without a server.
fn evaluate(schema: &BTreeMap<&'static str, PgTable>) -> Result<()> {
	for spec in TABLE_SPECS {
		let table = schema.get(spec.name).ok_or_else(|| {
			incompatible(format!(
				"table '{}' is missing from the current search_path",
				spec.name
			))
		})?;
		check_columns(spec, table)?;
		check_constraints(spec, table)?;
	}
	Ok(())
}

/// Required columns with their types and NOT NULL flags.
fn check_columns(spec: &TableSpec, table: &PgTable) -> Result<()> {
	for col in spec.columns {
		let Some(actual) = table.columns.get(col.name) else {
			return Err(incompatible(format!(
				"table '{}' is missing column '{}' (expected {}{})",
				spec.name,
				col.name,
				col.data_type,
				if col.not_null { " NOT NULL" } else { "" }
			)));
		};
		if actual.data_type != col.data_type {
			return Err(incompatible(format!(
				"column '{}.{}' has type '{}', expected '{}'",
				spec.name, col.name, actual.data_type, col.data_type
			)));
		}
		if col.not_null && !actual.not_null {
			return Err(incompatible(format!(
				"column '{}.{}' must be NOT NULL",
				spec.name, col.name
			)));
		}
	}
	Ok(())
}

/// Required PRIMARY KEY, UNIQUE and FOREIGN KEY constraints.
fn check_constraints(spec: &TableSpec, table: &PgTable) -> Result<()> {
	if !same_columns(&table.pk, spec.pk) {
		return Err(incompatible(format!(
			"table '{}' is missing its PRIMARY KEY ({})",
			spec.name,
			spec.pk.join(", ")
		)));
	}
	for unique in spec.uniques {
		if !table.uniques.iter().any(|u| same_columns(u, unique)) {
			return Err(incompatible(format!(
				"table '{}' is missing its UNIQUE constraint on ({})",
				spec.name,
				unique.join(", ")
			)));
		}
	}
	if spec.fk_to_projects {
		let ok = table.fk.as_ref().is_some_and(|fk| {
			same_columns(&fk.columns, &["project_id"])
				&& fk.ref_table == "projects"
				&& fk.ref_column == "id"
				&& fk.cascade
		});
		if !ok {
			return Err(incompatible(format!(
				"table '{}' is missing FOREIGN KEY (project_id) REFERENCES projects(id) ON DELETE CASCADE",
				spec.name
			)));
		}
	}
	Ok(())
}

/// Ordered, case-sensitive column-list equality.
fn same_columns(actual: &[String], expected: &[&str]) -> bool {
	actual.len() == expected.len()
		&& actual
			.iter()
			.map(String::as_str)
			.eq(expected.iter().copied())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::error::QUERCUSSTORAGE_E_SCHEMA;

	/// Build a valid catalog view straight from the specs.
	fn valid_schema() -> BTreeMap<&'static str, PgTable> {
		TABLE_SPECS
			.iter()
			.map(|spec| {
				let mut table = PgTable {
					columns: spec
						.columns
						.iter()
						.map(|c| {
							(
								c.name.to_string(),
								PgColumn {
									data_type: c.data_type.to_string(),
									not_null: c.not_null,
								},
							)
						})
						.collect(),
					pk: spec.pk.iter().map(|c| c.to_string()).collect(),
					uniques: spec
						.uniques
						.iter()
						.map(|u| u.iter().map(|c| c.to_string()).collect())
						.collect(),
					..PgTable::default()
				};
				if spec.fk_to_projects {
					table.fk = Some(PgFk {
						columns: vec!["project_id".to_string()],
						ref_table: "projects".to_string(),
						ref_column: "id".to_string(),
						cascade: true,
					});
				}
				(spec.name, table)
			})
			.collect()
	}

	fn assert_schema_error(result: Result<()>, needle: &str) {
		let err = result.expect_err("schema mismatch must be rejected");
		assert_eq!(err.code(), QUERCUSSTORAGE_E_SCHEMA);
		assert!(
			err.to_string().contains(needle),
			"error message {err} must mention {needle}"
		);
	}

	#[test]
	fn valid_schema_passes() {
		assert!(evaluate(&valid_schema()).is_ok());
	}

	#[test]
	fn missing_table_is_a_schema_error() {
		let mut schema = valid_schema();
		schema.remove("journal");
		assert_schema_error(evaluate(&schema), "journal");
	}

	#[test]
	fn missing_column_is_a_schema_error() {
		let mut schema = valid_schema();
		schema.get_mut("settings").unwrap().columns.remove("value");
		assert_schema_error(evaluate(&schema), "value");
	}

	#[test]
	fn wrong_column_type_is_a_schema_error() {
		let mut schema = valid_schema();
		schema
			.get_mut("projects")
			.unwrap()
			.columns
			.get_mut("command_seq")
			.unwrap()
			.data_type = "integer".to_string();
		assert_schema_error(evaluate(&schema), "command_seq");
	}

	#[test]
	fn nullable_required_column_is_a_schema_error() {
		let mut schema = valid_schema();
		schema
			.get_mut("settings")
			.unwrap()
			.columns
			.get_mut("key")
			.unwrap()
			.not_null = false;
		assert_schema_error(evaluate(&schema), "NOT NULL");
	}

	#[test]
	fn missing_composite_pk_is_a_schema_error() {
		let mut schema = valid_schema();
		schema.get_mut("journal").unwrap().pk.pop();
		assert_schema_error(evaluate(&schema), "PRIMARY KEY");
	}

	#[test]
	fn missing_uuid_unique_is_a_schema_error() {
		let mut schema = valid_schema();
		schema.get_mut("projects").unwrap().uniques.clear();
		assert_schema_error(evaluate(&schema), "UNIQUE");
	}

	#[test]
	fn fk_without_cascade_is_a_schema_error() {
		let mut schema = valid_schema();
		schema
			.get_mut("snapshots")
			.unwrap()
			.fk
			.as_mut()
			.unwrap()
			.cascade = false;
		assert_schema_error(evaluate(&schema), "FOREIGN KEY");
	}

	#[test]
	fn fk_to_wrong_table_is_a_schema_error() {
		let mut schema = valid_schema();
		schema
			.get_mut("project_leases")
			.unwrap()
			.fk
			.as_mut()
			.unwrap()
			.ref_table = "other_projects".to_string();
		assert_schema_error(evaluate(&schema), "FOREIGN KEY");
	}

	#[test]
	fn schema_error_uses_the_dedicated_code() {
		assert_eq!(QUERCUSSTORAGE_E_SCHEMA, -100010);
		assert_eq!(
			Error::Schema("drift".to_string()).code(),
			QUERCUSSTORAGE_E_SCHEMA
		);
	}
}
