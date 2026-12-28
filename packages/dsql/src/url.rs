//! [`Url`]: the database's URL, the pool's settings in its parameters.

use std::{fmt, ops::Deref, path::PathBuf, time::Duration};

use error::Wrap as _;

/// The parameters that are ours, not Postgres's.
const OURS: [&str; 3] = [EMBEDDED, MAX_SIZE, WAIT_TIMEOUT];
const EMBEDDED: &str = "embedded";
const MAX_SIZE: &str = "max_size";
const WAIT_TIMEOUT: &str = "wait_timeout_ms";

/// A Postgres database's URL: `postgres://user:password@host/database`. Its
/// parameters are the pool's, and Postgres' own (`sslmode`: `disable`, `prefer`
/// or `require` TLS). With `embedded=folder` the pool runs that Postgres itself,
/// kept in the folder.
///
/// It never shows its password: as text ([`fmt::Display`], [`fmt::Debug`]) it
/// is without it.
#[derive(Clone)]
pub struct Url(::url::Url);

impl Url {
    /// `text` as a URL; [`Url::validate`] checks it.
    ///
    /// # Errors
    ///
    /// Invalid when it is none. Never holds `text`: it may have a password.
    pub fn parse(text: &str) -> error::Result<Self> {
        text.parse().map(Self).wrap(error::Kind::InvalidArgument)
    }

    /// Whether it names a Postgres database, its parameters well formed;
    /// nothing is opened.
    ///
    /// # Errors
    ///
    /// Invalid when it does not.
    pub fn validate(&self) -> error::Result<()> {
        self.config()?;
        self.embedded()?;
        self.max_size()?;
        self.wait_timeout()?;
        Ok(())
    }

    /// How to connect to the database it names, with Postgres' own parameters.
    ///
    /// # Errors
    ///
    /// Invalid when it names none.
    pub(crate) fn config(&self) -> error::Result<tokio_postgres::Config> {
        error::ensure!(
            matches!(self.scheme(), "postgres" | "postgresql"),
            InvalidArgument,
            "a Postgres database is postgres://user:password@host/database"
        );
        let ours = |pair: &str| OURS.contains(&pair.split('=').next().unwrap_or_default());
        // The others stay as written: encoded again, a space would turn to `+`.
        let rest: Vec<&str> = (self.query().unwrap_or_default().split('&'))
            .filter(|pair| !pair.is_empty() && !ours(pair))
            .collect();
        let mut url = self.0.clone();
        url.set_query((!rest.is_empty()).then(|| rest.join("&")).as_deref());
        url.as_str().parse().wrap(error::Kind::InvalidArgument)
    }

    /// This URL with `port` replacing any port it carried.
    ///
    /// # Errors
    ///
    /// Invalid when the URL cannot take a port.
    pub(crate) fn with_port(&self, port: u16) -> error::Result<Self> {
        let mut url = self.0.clone();
        url.set_port(Some(port))
            .map_err(|()| error::Error::invalid_argument("database URL cannot take a port"))?;
        Ok(Self(url))
    }

    /// `embedded`: the folder of the Postgres the pool runs; `None`: it runs
    /// none.
    ///
    /// # Errors
    ///
    /// Invalid when it is empty, or the host is not this machine.
    pub fn embedded(&self) -> error::Result<Option<PathBuf>> {
        let Some((_, folder)) = self.query_pairs().find(|(name, _)| name == EMBEDDED) else {
            return Ok(None);
        };
        error::ensure!(
            !folder.is_empty(),
            InvalidArgument,
            "the URL's embedded must be a folder"
        );
        error::ensure!(
            matches!(self.host_str(), Some("localhost" | "127.0.0.1")),
            InvalidArgument,
            "an embedded Postgres runs on this machine: its host is localhost"
        );
        Ok(Some(PathBuf::from(&*folder)))
    }

    /// `max_size`: connections open at most; by default one per CPU, 2 to 16.
    ///
    /// # Errors
    ///
    /// Invalid when it is not a number from 1.
    pub fn max_size(&self) -> error::Result<usize> {
        let cpus = || std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 16));
        Ok(self
            .number(MAX_SIZE)?
            .map_or_else(cpus, |size| size as usize))
    }

    /// `wait_timeout_ms`: how long a free connection is waited for; by default
    /// 5 s.
    ///
    /// # Errors
    ///
    /// Invalid when it is not a number from 1.
    pub fn wait_timeout(&self) -> error::Result<Duration> {
        let millis = self.number(WAIT_TIMEOUT)?.unwrap_or(5_000);
        Ok(Duration::from_millis(millis.into()))
    }

    /// The number query parameter `key` holds, `None` without one.
    ///
    /// # Errors
    ///
    /// Invalid when it is not a number from 1 to `i32::MAX`.
    fn number(&self, key: &str) -> error::Result<Option<u32>> {
        let Some((_, value)) = self.query_pairs().find(|(name, _)| name == key) else {
            return Ok(None);
        };
        let max = i32::MAX.unsigned_abs();
        let number = value.parse().ok().filter(|n| (1..=max).contains(n));
        error::ensure!(
            number.is_some(),
            InvalidArgument,
            "the URL's {key} must be a number from 1 to {max}"
        );
        Ok(number)
    }

    /// Without its user, password, query and fragment, to log.
    fn redacted(&self) -> String {
        let mut place = self.0.clone();
        let _none = place.set_username("");
        let _none = place.set_password(None);
        place.set_query(None);
        place.set_fragment(None);
        place.into()
    }
}

/// Everything a plain URL has; its `as_str` holds the password.
impl Deref for Url {
    type Target = ::url::Url;

    fn deref(&self) -> &::url::Url {
        &self.0
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted())
    }
}

impl fmt::Debug for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_gets_the_url_without_the_pools_parameters() {
        let given = "postgres://u:p@h/d?max_size=2&options=-c%20a%3Db&sslmode=require";
        let url = Url::parse(given).unwrap();
        url.validate().unwrap();
        assert_eq!(url.max_size().unwrap(), 2);
        let config = url.config().unwrap();
        assert_eq!(config.get_options(), Some("-c a=b"));
        assert_eq!(
            config.get_ssl_mode(),
            tokio_postgres::config::SslMode::Require
        );
    }

    #[test]
    fn a_bad_url_is_refused_without_its_text() {
        for refused in [
            "other://u:secret@h/d",
            "postgres://u:secret@h/d?max_size=0",
            "postgres://u:secret@h/d?max_size=2147483648",
            "postgres://u:secret@h/d?wait_timeout_ms=x",
            "postgres://u:secret@h/d?sslmode=x",
            "postgres://u:secret@localhost/d?embedded=",
            "postgres://u:secret@elsewhere/d?embedded=folder",
        ] {
            let error = Url::parse(refused).unwrap().validate().unwrap_err();
            assert_eq!(error.kind, error::Kind::InvalidArgument, "{refused}");
            assert!(!format!("{error:#} {error:?}").contains("secret"));
        }
    }

    #[test]
    fn an_embedded_postgres_is_one_with_a_folder() {
        for (text, folder) in [
            (
                "postgres://localhost/d?embedded=.data/a%20b",
                Some(".data/a b"),
            ),
            (
                "postgres://localhost/d?max_size=2&embedded=/data",
                Some("/data"),
            ),
            ("postgres://localhost/d", None),
        ] {
            let url = Url::parse(text).unwrap();
            url.validate().unwrap();
            assert_eq!(url.embedded().unwrap(), folder.map(PathBuf::from));
        }
    }

    #[test]
    fn a_shown_url_has_no_password() {
        let url = Url::parse("postgres://u:secret@h/d?password=secret").unwrap();
        assert_eq!(format!("{url} {url:?}"), "postgres://h/d postgres://h/d");
    }

    #[test]
    fn with_port_replaces_the_urls_port() {
        for given in [
            "postgres://u:p@localhost/d?options=-c%20a%3Db&embedded=.data/pg",
            "postgres://u:p@localhost:5432/d?options=-c%20a%3Db&embedded=.data/pg",
        ] {
            let config = Url::parse(given)
                .unwrap()
                .with_port(41_234)
                .unwrap()
                .config()
                .unwrap();
            assert_eq!(config.get_ports(), &[41_234], "{given}");
            assert_eq!(config.get_options(), Some("-c a=b"), "{given}");
        }
    }
}
