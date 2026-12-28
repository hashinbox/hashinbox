//! The command line: what the server needs before it can open the database
//! (its URL and its binding), each flag with
//! an environment fallback. Everything else is in the database.

use std::{env, error::Error, net::SocketAddr};

use error::{Context as _, Kind, Wrap as _, bail, ensure};
use tracing::level_filters::LevelFilter;

/// This build's version: `HASHINBOX_VERSION` at build time, else
/// `git describe --tags --always --dirty`, else the crate version (`build.rs`).
pub(crate) const VERSION: &str = env!("HASHINBOX_VERSION");

pub(crate) type AnyError = Box<dyn Error + Send + Sync>;

/// The command line.
#[derive(clap::Parser)]
#[command(
    name = "hashinbox",
    version = VERSION
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Run the server on a database `migration` made.
    Serve(Serve),
    /// Create the schema in the database and exit; once, before `serve`.
    Migration(Storage),
    /// Print the OpenAPI document and exit, so a typed client can be
    /// generated without a node, a database, or a bound port.
    Openapi,
}

/// The database.
#[derive(clap::Args)]
pub(crate) struct Storage {
    /// The Postgres database's URL: `postgres://user:password@host/database`.
    /// With `?embedded=folder` this process runs that Postgres, kept in the
    /// folder. Its parameters `max_size` and `wait_timeout_ms` set the
    /// connection pool.
    #[arg(
        long,
        env = "HASHINBOX_DB",
        hide_env_values = true,
        default_value = DB
    )]
    db: String,
}

/// The database when none is given.
const DB: &str = "postgres://localhost/hashinbox?embedded=.data/postgres";

impl Storage {
    /// The database's URL.
    ///
    /// # Errors
    ///
    /// When it is no Postgres database's; said without its text, which may hold a password
    /// (clap's own parser would print it).
    pub(crate) fn url(&self) -> error::Result<dsql::Url> {
        dsql::Url::parse(&self.db)
            .and_then(|url| url.validate().map(|()| url))
            .with_context(|| format!("--db (HASHINBOX_DB) must be a URL, as {DB}"))
    }
}

/// `serve`'s flags.
#[derive(clap::Args)]
pub(crate) struct Serve {
    #[command(flatten)]
    pub(crate) storage: Storage,
    /// The address the API listens on.
    #[arg(long, env = "HASHINBOX_BIND", default_value = "127.0.0.1:8080")]
    pub(crate) bind: SocketAddr,
    /// TLS is terminated by a proxy in front, so a non-loopback `bind` is
    /// accepted.
    #[arg(long, env = "HASHINBOX_TLS_TERMINATED_UPSTREAM")]
    tls_terminated_upstream: bool,
    /// Many organizations, each at its own subdomain of this domain
    /// (`example.com`): a request names its own with `X-Org`, which the proxy
    /// in front sets, and one login opens all of a user's. Without it there
    /// is one, `default`.
    #[arg(long, env = "HASHINBOX_MULTITENANT", value_name = "DOMAIN")]
    pub(crate) multitenant: Option<String>,
    /// The least severe event logged: off, error, warn, info, debug or
    /// trace.
    #[arg(long, env = "HASHINBOX_LOG_LEVEL", default_value = "info")]
    pub(crate) log_level: LevelFilter,
    /// One event's own level, `TARGET=LEVEL` (`rpc.http=debug`); repeatable.
    #[arg(long = "log", value_parser = target_level)]
    pub(crate) log: Vec<(String, LevelFilter)>,
    /// One event's level in the `log` table, `TARGET=LEVEL`; repeatable.
    /// The rest are kept from `debug`; a failed or broken `rpc.http.*` always is.
    #[arg(long = "log-db", value_parser = target_level)]
    pub(crate) log_db: Vec<(String, LevelFilter)>,
    /// A preset for an empty database: inline JSON (starting with `{`) or
    /// a JSON file's path, `{"root": {email, name, password,
    /// recovery_passphrase}, "settings": {key: value}}`, the passphrase
    /// optional. Not read once a user exists.
    #[arg(long = "config", env = "HASHINBOX_CONFIG", hide_env_values = true)]
    pub(crate) bootstrap: Option<String>,
}

/// Parses `TARGET=LEVEL` the way `--log` and `--log-db` take it.
fn target_level(text: &str) -> error::Result<(String, LevelFilter)> {
    let Some((target, level)) = text.split_once('=') else {
        bail!(InvalidArgument, "`{text}` is not TARGET=LEVEL");
    };
    let level = level
        .parse()
        .wrap(Kind::InvalidArgument)
        .context(format_args!("`{level}` is not a log level"))?;
    Ok((target.to_owned(), level))
}

impl Serve {
    /// Refuses a non-loopback `bind` without `--tls-terminated-upstream`,
    /// and `--multitenant` that is no domain or on an embedded database.
    ///
    /// # Errors
    ///
    /// When it is one, or the database's URL is none.
    pub(crate) fn validate(&self) -> Result<(), AnyError> {
        ensure!(
            self.bind.ip().is_loopback() || self.tls_terminated_upstream,
            "a non-loopback listener requires upstream TLS termination"
        );
        let Some(domain) = &self.multitenant else {
            return Ok(());
        };
        let known = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "-.".contains(c);
        ensure!(
            domain.contains('.')
                && domain.chars().all(known)
                && domain.split('.').all(|label| !label.is_empty()),
            "--multitenant (HASHINBOX_MULTITENANT) must be a domain, as example.com"
        );
        ensure!(
            self.storage.url()?.embedded()?.is_none(),
            "--multitenant needs a Postgres of its own, not ?embedded="
        );
        Ok(())
    }
}

/// Where the browser page sends its API calls, from `HASHINBOX_UI_API_BASE`.
/// Unset or empty means the page's own origin, which is right whenever
/// this server serves the page; set it when a proxy or another origin
/// fronts the API.
pub(crate) fn api_base() -> Result<String, AnyError> {
    let base = env::var("HASHINBOX_UI_API_BASE").unwrap_or_default();
    let base = base.trim().trim_end_matches('/');
    let absolute = base.starts_with("https://") || base.starts_with("http://");
    ensure!(
        base.is_empty() || absolute || base.starts_with('/'),
        "HASHINBOX_UI_API_BASE must be an http(s) URL or a path starting with /"
    );
    Ok(base.to_owned())
}
