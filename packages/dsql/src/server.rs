//! [`Server`]: a Postgres this process runs, all of it in one folder.

use std::{
    fs::{self, File},
    path::PathBuf,
    time::Duration,
};

use diesel::sql_types::Text;
use error::{Context as _, Kind, Wrap as _};
use flate2::read::GzDecoder;
use postgresql_embedded::{
    BOOTSTRAP_DATABASE, BOOTSTRAP_SUPERUSER, PostgreSQL, Settings, Status, VersionReq,
};
use sha2::{Digest as _, Sha256};
use tokio_postgres::{
    NoTls,
    config::{Config, SslMode},
};

use crate::{Conn, Url, prelude::*};

/// The Postgres run. A folder's data is of one major version: another one does
/// not open it.
const VERSION: &str = "18.7.0";

/// Where its archives are.
const RELEASES: &str = "https://github.com/theseus-rs/postgresql-binaries/releases/download";

/// [`VERSION`]'s archive for each platform and its SHA-256, written here once
/// its signature was checked (`gh attestation verify`): nothing else is
/// unpacked. A new version needs new ones.
const ARCHIVES: [(&str, &str); 6] = [
    (
        "aarch64-apple-darwin",
        "86456c0ed99d2466524eaa074db6580cf7d748b91042e252c83eaca9a9d216e7",
    ),
    (
        "aarch64-unknown-linux-gnu",
        "6fcf45163aa044fe58597885b0e27c4b1614c53ad088d4d0ebbbfdf5df510eaf",
    ),
    (
        "aarch64-unknown-linux-musl",
        "5bb1730daec296f2162ab32f7f6ac418920a565ce9110675103c70d1f25d47a0",
    ),
    (
        "x86_64-apple-darwin",
        "9cd649259d6bf4af60a235e772c83853df215b63f4c1967c2eed7f9376aefb89",
    ),
    (
        "x86_64-unknown-linux-gnu",
        "53ca01952cb581145e4fb16b6b3b675da345a82879f350707b9f65863a0642f4",
    ),
    (
        "x86_64-unknown-linux-musl",
        "d1aa6f1a7bd9b746897562e73e99c0e66a099038faeda69d60c3cb00c157faa1",
    ),
];

/// Where it listens: this machine only, `localhost` too.
const HOST: &str = "localhost";

/// How long Postgres may take to make its files, to start or to stop.
const TIMEOUT: Duration = Duration::from_secs(60);

/// The Postgres of a URL's `embedded` folder. [`Server::run`] starts it;
/// dropped, it is stopped.
pub(crate) struct Server {
    folder: PathBuf,
    /// As given: its port, and what `database` is made from again as it starts.
    url: Url,
    /// How to connect to it: the URL's, completed as it starts.
    database: Config,
    /// Made only with the folder's lock, and dropped before it: dropping a
    /// [`PostgreSQL`] stops whatever runs on its data.
    running: Option<(PostgreSQL, File)>,
}

impl Server {
    /// The server `url` asks for, not started; `None` when it names no
    /// folder.
    ///
    /// # Errors
    ///
    /// Invalid when `url` is.
    pub(crate) fn from_url(url: &Url) -> error::Result<Option<Self>> {
        let Some(folder) = url.embedded()? else {
            return Ok(None);
        };
        Ok(Some(Self {
            // Absolute: Postgres' programs do not run in this directory.
            folder: std::path::absolute(folder).wrap(Kind::InvalidArgument)?,
            url: url.clone(),
            database: url.config()?,
            running: None,
        }))
    }

    /// Starts it. The first time it is downloaded, and its data, the URL's
    /// user and database created.
    ///
    /// # Errors
    ///
    /// A failed precondition when another process runs it, or the download is
    /// not the one trusted; unavailable when it does not download or start.
    pub(crate) async fn run(&mut self) -> error::Result<()> {
        let lock = self.lock()?;
        let programs = self.ensure_binary().await?;
        let mut postgres = PostgreSQL::new(self.settings(programs)?);
        // Left by a process that was killed: none holds the lock.
        if postgres.status() == Status::Started {
            let _already_gone = postgres.stop().await;
        }
        postgres
            .setup()
            .await
            .wrap(Kind::Unavailable)
            .context("the embedded Postgres did not create its data")?;
        #[cfg(unix)]
        fs::set_permissions(
            &postgres.settings().password_file,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .wrap(Kind::Unavailable)?;
        postgres
            .start()
            .await
            .wrap(Kind::Unavailable)
            .context("the embedded Postgres did not start")?;
        self.ensure_database(postgres.settings()).await?;
        self.running = Some((postgres, lock));
        Ok(())
    }

    /// How to connect to it, once it runs.
    pub(crate) fn database(&self) -> &Config {
        &self.database
    }

    /// Stops it, its connections closed.
    ///
    /// # Errors
    ///
    /// Unavailable when it does not stop.
    pub(crate) async fn stop(&self) -> error::Result<()> {
        let Some((postgres, _lock)) = &self.running else {
            return Ok(());
        };
        postgres
            .stop()
            .await
            .wrap(Kind::Unavailable)
            .context("the embedded Postgres did not stop")
    }

    /// Makes the folder, only this user's, and takes it for this process.
    fn lock(&self) -> error::Result<File> {
        let mut private = fs::DirBuilder::new();
        private.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
        private
            .create(&self.folder)
            .wrap(Kind::Unavailable)
            .context("the embedded Postgres' folder was not created")?;
        let lock = File::create(self.folder.join("lock")).wrap(Kind::Unavailable)?;
        lock.try_lock()
            .wrap(Kind::FailedPrecondition)
            .context("another process runs this folder's Postgres")?;
        Ok(lock)
    }

    /// Postgres' programs, downloaded and checked the first time.
    async fn ensure_binary(&self) -> error::Result<PathBuf> {
        let system = match std::env::consts::OS {
            "macos" => "apple-darwin",
            "linux" if cfg!(target_env = "musl") => "unknown-linux-musl",
            "linux" => "unknown-linux-gnu",
            other => other,
        };
        let platform = format!("{}-{system}", std::env::consts::ARCH);
        let Some((_, sha256)) = ARCHIVES.iter().find(|(name, _)| *name == platform) else {
            error::bail!(
                FailedPrecondition,
                "no embedded Postgres for {platform}: use a URL without `embedded`"
            );
        };
        let name = format!("postgresql-{VERSION}-{platform}");
        let programs = self.folder.join(&name);
        if programs.exists() {
            return Ok(programs);
        }
        let url = format!("{RELEASES}/{VERSION}/{name}.tar.gz");
        let archive = async { reqwest::get(url).await?.error_for_status()?.bytes().await }
            .await
            .wrap(Kind::Unavailable)
            .context("the embedded Postgres was not downloaded")?;
        let found = format!("{:x}", Sha256::digest(&archive));
        error::ensure!(
            found == *sha256,
            FailedPrecondition,
            "the downloaded Postgres is not the one this build trusts: its SHA-256 is {found}, not {sha256}"
        );
        // Moved into place once whole: a half-unpacked one is never run.
        let partial = self.folder.join("unpacking");
        let unpack = || {
            if partial.exists() {
                fs::remove_dir_all(&partial)?;
            }
            tar::Archive::new(GzDecoder::new(&*archive)).unpack(&partial)?;
            fs::rename(partial.join(&name), &programs)?;
            fs::remove_dir(&partial)
        };
        unpack()
            .wrap(Kind::Unavailable)
            .context("the embedded Postgres was not unpacked")?;
        Ok(programs)
    }

    /// How it is run, from its `programs`.
    fn settings(&self, programs: PathBuf) -> error::Result<Settings> {
        let password_file = self.folder.join("password");
        // The superuser's, made with the data, which keeps it.
        let given = (self.database.get_password()).filter(|_| {
            self.database
                .get_user()
                .is_none_or(|user| user == BOOTSTRAP_SUPERUSER)
        });
        let password = match given {
            _ if password_file.exists() => {
                fs::read_to_string(&password_file).wrap(Kind::Unavailable)?
            }
            Some(given) => String::from_utf8_lossy(given).into_owned(),
            None => uuid::Uuid::new_v4().to_string(),
        };
        let set = |key: &str, value: &str| (key.to_owned(), value.to_owned());
        Ok(Settings {
            // Unpacked already: the crate downloads nothing.
            installation_dir: programs,
            trust_installation_dir: true,
            releases_url: String::new(),
            version: VersionReq::STAR,
            password_file,
            password,
            data_dir: self.folder.join("data"),
            // `true` deletes the data when dropped.
            temporary: false,
            host: HOST.to_owned(),
            // 0: any free one (`tokio_postgres` fills 5432 on an omitted port).
            port: self.url.port().unwrap_or(0),
            username: BOOTSTRAP_SUPERUSER.to_owned(),
            timeout: Some(TIMEOUT),
            configuration: [
                // The crate starts Postgres with it off: a power cut could then
                // break the database.
                set("fsync", "on"),
                set("listen_addresses", HOST),
            ]
            .into(),
        })
    }

    /// Completes `database` from the started server's `settings`, and creates
    /// its user and database unless they are there.
    async fn ensure_database(&mut self, settings: &Settings) -> error::Result<()> {
        #[derive(diesel::QueryableByName)]
        struct Statement {
            #[diesel(sql_type = Text)]
            sql: String,
        }

        // Made again on the port it started on: `Config::port` only adds one.
        self.database = self.url.with_port(settings.port)?.config()?;
        let database = &mut self.database;
        if database.get_password().is_none() {
            database.password(&settings.password);
        }
        // It has no certificate, and never leaves this machine.
        database.ssl_mode(SslMode::Disable);
        let user = (database.get_user())
            .unwrap_or(BOOTSTRAP_SUPERUSER)
            .to_owned();
        let name = database.get_dbname().unwrap_or(&user).to_owned();
        database.user(&user).dbname(&name);
        let password = String::from_utf8_lossy(database.get_password().unwrap_or_default());

        let (client, connection) = Config::new()
            .host(&settings.host)
            .port(settings.port)
            .user(BOOTSTRAP_SUPERUSER)
            .password(&settings.password)
            .dbname(BOOTSTRAP_DATABASE)
            .connect(NoTls)
            .await
            .wrap(Kind::Unavailable)?;
        let mut conn = Conn::try_from_client_and_connection(client, connection)
            .await
            .wrap(Kind::Unavailable)?;
        // Each answers the statement to run, if any: Postgres quotes the names.
        for (missing, first, second) in [
            (
                "SELECT format('CREATE ROLE %I LOGIN PASSWORD %L', $1, $2) AS sql
                 WHERE NOT EXISTS (SELECT FROM pg_roles WHERE rolname = $1)",
                &*user,
                &*password,
            ),
            (
                "SELECT format('CREATE DATABASE %I OWNER %I', $1, $2) AS sql
                 WHERE NOT EXISTS (SELECT FROM pg_database WHERE datname = $1)",
                &*name,
                &*user,
            ),
        ] {
            let create: Option<Statement> = diesel::sql_query(missing)
                .bind::<Text, _>(first)
                .bind::<Text, _>(second)
                .get_result(&mut conn)
                .await
                .optional()?;
            if let Some(Statement { sql }) = create {
                conn.batch_execute(&sql).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_port_asks_embedded_postgres_for_a_free_port() {
        for (port, expected) in [("", 0), (":0", 0), (":5432", 5432)] {
            let given = format!("postgres://localhost{port}/d?embedded=.data/pg");
            let server = Server::from_url(&Url::parse(&given).unwrap())
                .unwrap()
                .unwrap();
            let settings = server.settings(PathBuf::new()).unwrap();
            assert_eq!(settings.port, expected, "{given}");
        }
    }
}
