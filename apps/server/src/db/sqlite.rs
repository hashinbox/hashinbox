//! SQLite file handling and per-connection setup.

use std::{
    path::{self, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use diesel::{QueryResult, SqliteConnection, connection::SimpleConnection as _};
use error::{Context as _, Kind, Wrap as _};

use super::{Db, blocks_utils, conflicts_utils};

pub(super) const OCCUPIED_SQL: &str = "SELECT EXISTS (SELECT 1 FROM sqlite_schema) AS value";
pub(super) const INIT_SQL: &str = include_str!("../../init.lite.sql");

/// The database location for this build.
#[derive(clap::Args)]
pub(crate) struct Storage {
    /// The SQLite file; a relative path resolves against the working
    /// directory.
    #[arg(long, env = "HASHINBOX_DB", default_value = ".data/hashinbox.db")]
    pub(crate) db: PathBuf,
}

impl Storage {
    /// Resolves the CLI path against the working directory.
    fn path(&self) -> error::Result<PathBuf> {
        error::ensure!(
            !self.db.as_os_str().is_empty(),
            InvalidArgument,
            "storage path must not be empty"
        );
        path::absolute(&self.db)
            .wrap(Kind::InvalidArgument)
            .context("storage path is not resolvable against the working directory")
    }
}

impl Db {
    /// Opens the application file, installing the schema and seed for a new or empty file.
    pub(crate) async fn open(storage: &Storage) -> error::Result<Self> {
        let path = storage.path()?;
        let url = path.to_str().context("sqlite path is not UTF-8")?;
        let new = match std::fs::metadata(&path) {
            Ok(file) => file.len() == 0,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => error::bail!(
                error::Error::wrap(Kind::Unavailable, error).context("sqlite file is not readable")
            ),
        };
        let db = Self::pool_at(url)?;
        if new {
            db.migrate().await?;
            tracing::info!(target: crate::events::APP_DB_CREATED, path = %path.display());
        }
        Ok(db)
    }

    /// Opens a bare pool so explicit migration can inspect an empty database.
    pub(crate) fn open_pool(storage: &Storage) -> error::Result<Self> {
        let path = storage.path()?;
        let url = path
            .to_str()
            .ok_or_else(|| error::Error::invalid_argument("sqlite path is not UTF-8"))?;
        Self::pool_at(url)
    }

    fn pool_at(url: &str) -> error::Result<Self> {
        let path = Path::new(url);
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)
                .wrap(Kind::Unavailable)
                .context("sqlite folder was not created")?;
        }
        let mut config = dsql::Config::new(url);
        config.busy_timeout = Duration::from_secs(5);
        config.on_connect = Some(Arc::new(on_connect));
        Self::from_config(config)
    }
}

/// The server's own setup of every connection, after `dsql`'s
/// (`busy_timeout`, WAL, foreign keys): its pragmas and SQL functions.
fn on_connect(connection: &mut SqliteConnection) -> QueryResult<()> {
    connection.batch_execute("PRAGMA synchronous = FULL; PRAGMA temp_store = MEMORY;")?;
    register(connection)
}

/// Registers the queue functions (`CONFLICTS`, `BLOCKS`). The dsql pool
/// already installed its exact monetary aggregate.
///
/// # Errors
///
/// When SQLite refuses one.
fn register(connection: &mut SqliteConnection) -> QueryResult<()> {
    conflicts_utils::register_impl(connection, |a: String, b: String| {
        tasks::Topic::parse(&a)
            .zip(tasks::Topic::parse(&b))
            .is_some_and(|(a, b)| a.conflicts(&b))
    })?;
    blocks_utils::register_impl(
        connection,
        |id: i64, status: i32, run_at: i64, attempts: i32, job: i64, now: i64| {
            let unsigned = |value: i64| u64::try_from(value).unwrap_or(0);
            tasks::blocks(
                tasks::Id(unsigned(id)),
                crate::models::task::status_of(status),
                unsigned(run_at),
                u32::try_from(attempts).unwrap_or(0),
                tasks::Id(unsigned(job)),
                unsigned(now),
            )
        },
    )
}
