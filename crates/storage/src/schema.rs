//! Checking a database's migrations without running them.
//!
//! A node that shares another node's Postgres, or reads its own read-only
//! standby, must never migrate: the schema belongs to the primary's own
//! server. It still must not run against a schema it was not built for. So
//! instead of migrating it reads sqlx's `_sqlx_migrations` table and
//! compares it with the migrations embedded in this build: the same
//! versions, each recorded once and applied successfully from SQL with the
//! same checksum.
//! See [`PostgresStore::connect_verified`](crate::PostgresStore::connect_verified).

use std::fmt;

use sqlx::migrate::Migrator;
use thiserror::Error;

/// sqlx's table of applied migrations, which [`Migrator::run`] creates.
pub(crate) const MIGRATIONS_TABLE: &str = "_sqlx_migrations";

/// One migration, as `0006 alert outbox`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationName {
    pub version: i64,
    pub description: String,
}

impl fmt::Display for MigrationName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04} {}", self.version, self.description)
    }
}

/// How a database's applied migrations differ from this build's. When
/// several apply, the first listed here is reported.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum SchemaMismatch {
    /// No `_sqlx_migrations` table, or an empty one.
    #[error("the database was never migrated; run `uptimefish migrate` against the primary first")]
    NeverMigrated,
    /// Versions recorded more than once, which the table's primary key
    /// forbids, so it was lost, as by a partial restore.
    #[error(
        "the database records migration{} more than once; repair _sqlx_migrations on the primary",
        List(.0)
    )]
    Duplicate(Vec<MigrationName>),
    /// Migrations recorded as failed, which left the schema half changed.
    #[error(
        "the database is dirty, with failed migration{}; repair it on the primary",
        List(.0)
    )]
    Failed(Vec<MigrationName>),
    /// Migrations applied from different SQL than this build embeds.
    #[error(
        "the database has migration{} applied from different SQL than this build's (checksum mismatch)",
        List(.0)
    )]
    Changed(Vec<MigrationName>),
    /// Migrations this build does not know: the database is newer.
    #[error(
        "the database has migration{} that this build does not know; it is newer, so upgrade this node",
        List(.0)
    )]
    Extra(Vec<MigrationName>),
    /// Migrations this build needs that the database lacks: it is older.
    #[error(
        "the database lacks migration{}; run `uptimefish migrate` against the primary first",
        List(.0)
    )]
    Missing(Vec<MigrationName>),
}

/// A row of `_sqlx_migrations`.
pub(crate) struct Applied {
    pub version: i64,
    pub description: String,
    pub success: bool,
    pub checksum: Vec<u8>,
}

/// Compares `applied`, the database's migrations, with `migrator`'s.
pub(crate) fn compare(migrator: &Migrator, applied: &[Applied]) -> Result<(), SchemaMismatch> {
    if applied.is_empty() {
        return Err(SchemaMismatch::NeverMigrated);
    }
    let name = |version, description: &str| MigrationName {
        version,
        description: description.to_owned(),
    };
    let embedded: Vec<_> = migrator
        .iter()
        .filter(|m| m.migration_type.is_up_migration())
        .collect();

    let mut duplicate: Vec<MigrationName> = Vec::new();
    for (i, a) in applied.iter().enumerate() {
        let again = applied[..i].iter().any(|b| b.version == a.version);
        if again && !duplicate.iter().any(|d| d.version == a.version) {
            duplicate.push(name(a.version, &a.description));
        }
    }
    if !duplicate.is_empty() {
        return Err(SchemaMismatch::Duplicate(duplicate));
    }

    let failed: Vec<_> = applied
        .iter()
        .filter(|a| !a.success)
        .map(|a| name(a.version, &a.description))
        .collect();
    if !failed.is_empty() {
        return Err(SchemaMismatch::Failed(failed));
    }

    let changed: Vec<_> = applied
        .iter()
        .filter(|a| {
            embedded
                .iter()
                .any(|m| m.version == a.version && *m.checksum != *a.checksum)
        })
        .map(|a| name(a.version, &a.description))
        .collect();
    if !changed.is_empty() {
        return Err(SchemaMismatch::Changed(changed));
    }

    let extra: Vec<_> = applied
        .iter()
        .filter(|a| !embedded.iter().any(|m| m.version == a.version))
        .map(|a| name(a.version, &a.description))
        .collect();
    if !extra.is_empty() {
        return Err(SchemaMismatch::Extra(extra));
    }

    let missing: Vec<_> = embedded
        .iter()
        .filter(|m| !applied.iter().any(|a| a.version == m.version))
        .map(|m| name(m.version, &m.description))
        .collect();
    if !missing.is_empty() {
        return Err(SchemaMismatch::Missing(missing));
    }
    Ok(())
}

/// Migration names joined with commas.
struct List<'a>(&'a [MigrationName]);

impl fmt::Display for List<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.len() > 1 {
            f.write_str("s")?;
        }
        for (i, name) in self.0.iter().enumerate() {
            f.write_str(if i == 0 { " " } else { ", " })?;
            write!(f, "{name}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use sqlx::SqlSafeStr;
    use sqlx::migrate::{Migration, MigrationType};

    use super::*;

    fn migrator() -> Migrator {
        Migrator::with_migrations(
            [(1, "initial"), (2, "groups"), (3, "agents")]
                .into_iter()
                .map(|(version, description)| {
                    Migration::new(
                        version,
                        Cow::Borrowed(description),
                        MigrationType::Simple,
                        sqlx::AssertSqlSafe(format!("SELECT {version}")).into_sql_str(),
                        false,
                    )
                })
                .collect(),
        )
    }

    fn applied(migrator: &Migrator) -> Vec<Applied> {
        migrator
            .iter()
            .map(|m| Applied {
                version: m.version,
                description: m.description.to_string(),
                success: true,
                checksum: m.checksum.to_vec(),
            })
            .collect()
    }

    #[test]
    fn the_same_migrations_match() {
        let migrator = migrator();
        assert_eq!(compare(&migrator, &applied(&migrator)), Ok(()));
    }

    /// A build from before the alert outbox (0.8.0, through `0005 agents`)
    /// finds the outbox, its index, the spool and the status page theme
    /// migrations applied by a newer one: it keeps running if it checked at
    /// its own start, but refuses to start again.
    #[test]
    fn a_build_before_the_outbox_sees_it_as_extra() {
        let outbox = || {
            vec![
                MigrationName {
                    version: 6,
                    description: "alert outbox".into(),
                },
                MigrationName {
                    version: 7,
                    description: "deliveries outbox index".into(),
                },
                MigrationName {
                    version: 8,
                    description: "spool".into(),
                },
                MigrationName {
                    version: 9,
                    description: "status page theme".into(),
                },
                MigrationName {
                    version: 10,
                    description: "indexes".into(),
                },
                MigrationName {
                    version: 11,
                    description: "extra checks".into(),
                },
            ]
        };
        for full in [
            sqlx::migrate!("./migrations/postgres"),
            sqlx::migrate!("./migrations/sqlite"),
        ] {
            let before = Migrator::with_migrations(
                full.iter().filter(|m| m.version <= 5).cloned().collect(),
            );
            let applied = applied(&full);
            assert_eq!(compare(&full, &applied), Ok(()));
            assert_eq!(
                compare(&before, &applied),
                Err(SchemaMismatch::Extra(outbox()))
            );
            // And the newer build refuses a database still on 0005.
            assert_eq!(
                compare(&full, &applied[..5]),
                Err(SchemaMismatch::Missing(outbox()))
            );
        }
    }

    #[test]
    fn each_difference_is_named() {
        let migrator = migrator();
        assert_eq!(compare(&migrator, &[]), Err(SchemaMismatch::NeverMigrated));

        let mut rows = applied(&migrator);
        rows.pop();
        let error = compare(&migrator, &rows).unwrap_err();
        assert_eq!(
            error,
            SchemaMismatch::Missing(vec![MigrationName {
                version: 3,
                description: "agents".into()
            }])
        );
        assert!(error.to_string().contains("lacks migration 0003 agents;"));

        let mut rows = applied(&migrator);
        rows.extend([7, 8].map(|version| Applied {
            version,
            description: "future".into(),
            success: true,
            checksum: vec![0],
        }));
        let error = compare(&migrator, &rows).unwrap_err();
        assert!(matches!(&error, SchemaMismatch::Extra(names) if names.len() == 2));
        assert!(
            error
                .to_string()
                .contains("migrations 0007 future, 0008 future that"),
            "{error}"
        );

        let mut rows = applied(&migrator);
        rows[1].checksum = vec![0; 48];
        let error = compare(&migrator, &rows).unwrap_err();
        assert!(matches!(&error, SchemaMismatch::Changed(names) if names[0].version == 2));

        // A version recorded twice, identically, is refused too, and named
        // once.
        let mut rows = applied(&migrator);
        for _ in 0..2 {
            rows.push(Applied {
                checksum: rows[1].checksum.clone(),
                description: rows[1].description.clone(),
                ..rows[1]
            });
        }
        let error = compare(&migrator, &rows).unwrap_err();
        assert_eq!(
            error,
            SchemaMismatch::Duplicate(vec![MigrationName {
                version: 2,
                description: "groups".into()
            }])
        );
        assert!(
            error
                .to_string()
                .contains("records migration 0002 groups more than once"),
            "{error}"
        );
        // Even when the duplicate stands in for a missing migration.
        let mut rows = applied(&migrator);
        rows[2] = Applied {
            checksum: rows[1].checksum.clone(),
            description: rows[1].description.clone(),
            ..rows[1]
        };
        assert!(matches!(
            compare(&migrator, &rows),
            Err(SchemaMismatch::Duplicate(_))
        ));

        let mut rows = applied(&migrator);
        rows[2].success = false;
        let error = compare(&migrator, &rows).unwrap_err();
        assert!(matches!(&error, SchemaMismatch::Failed(names) if names[0].version == 3));
        assert!(error.to_string().contains("dirty"), "{error}");
    }
}
