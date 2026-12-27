//! `hashinbox migration`: creates the schema, once, before `serve`.

use tracing::{instrument::WithSubscriber as _, level_filters::LevelFilter};
use tracing_subscriber::{Layer as _, layer::SubscriberExt as _};

use crate::{config::AnyError, db::Db, usecase::logs::Line};

/// What the migration runs on.
pub(crate) struct Migrate {
    /// The empty database.
    pub(crate) db: dsql::Url,
}

/// Creates the schema, logged on stdout as `serve` does by default.
///
/// # Errors
///
/// When the database does not open or close, or has the schema already.
pub(crate) async fn migrate(input: Migrate) -> Result<(), AnyError> {
    let lines = tracing_subscriber::fmt::layer().event_format(Line);
    let stdout = tracing_subscriber::registry().with(lines.with_filter(LevelFilter::INFO));
    let db = Db::migrate(input.db).with_subscriber(stdout).await?;
    Ok(db.close().await?)
}
