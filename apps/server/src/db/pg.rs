//! PostgreSQL pool configuration and initialization SQL.

use super::Db;

pub(super) const OCCUPIED_SQL: &str = "
    SELECT EXISTS (
        SELECT 1
        FROM pg_catalog.pg_class AS relation
        JOIN pg_catalog.pg_namespace AS namespace ON namespace.oid = relation.relnamespace
        WHERE namespace.nspname = current_schema()
    ) AS value";
pub(super) const INIT_SQL: &str = include_str!("../../init.pg.sql");

/// The database location for this build.
#[derive(clap::Args)]
pub(crate) struct Storage {
    /// The PostgreSQL connection string. The database must already exist.
    #[arg(long, env = "HASHINBOX_DB", hide_env_values = true)]
    pub(crate) db: String,
}

impl Db {
    /// Opens the application pool in an existing PostgreSQL database.
    pub(crate) async fn open(storage: &Storage) -> error::Result<Self> {
        Self::open_pool(storage)
    }

    /// Builds the pool without installing the schema or seed.
    pub(crate) fn open_pool(storage: &Storage) -> error::Result<Self> {
        error::ensure!(
            !storage.db.trim().is_empty(),
            InvalidArgument,
            "database connection must not be empty"
        );
        Self::from_config(dsql::Config::new(&storage.db))
    }
}
