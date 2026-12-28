//! A cookie a browser keeps for the server: read, set and cleared.

use axum::http::{
    HeaderMap, HeaderName, HeaderValue,
    header::{COOKIE, SET_COOKIE},
};
use error::{Kind, Wrap as _};

/// The one `Set-Cookie` of a response, as a handler answers it.
pub type SetCookie = [(HeaderName, HeaderValue); 1];

/// A cookie: its name and who gets it. No script of a page reads it, only
/// https carries it, and no other site's form sends it (`HttpOnly`,
/// `Secure`, `SameSite=Lax`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cookie {
    name: &'static str,
    domain: Option<String>,
}

impl Cookie {
    /// The cookie `name`, of the host that sets it alone.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        Self { name, domain: None }
    }

    /// Of `domain` and its subdomains; `None`: the host's alone.
    #[must_use]
    pub fn with_domain(mut self, domain: Option<String>) -> Self {
        self.domain = domain;
        self
    }

    /// Its value in a request's `headers`; `None` when absent or empty.
    #[must_use]
    pub fn get<'a>(&self, headers: &'a HeaderMap) -> Option<&'a str> {
        let sent = headers.get_all(COOKIE).iter();
        let mut pairs = sent
            .filter_map(|header| header.to_str().ok())
            .flat_map(|header| header.split(';'))
            .filter_map(|pair| pair.trim().split_once('='));
        let (_, value) = pairs.find(|(name, value)| *name == self.name && !value.is_empty())?;
        Some(value)
    }

    /// Keeps `value` in the browser for `ttl` seconds.
    ///
    /// # Errors
    ///
    /// When `value` or the domain holds a character no header does.
    pub fn set(&self, value: &str, ttl: i64) -> error::Result<SetCookie> {
        let name = self.name;
        let domain = self.domain.as_ref();
        let domain = domain.map_or_else(String::new, |domain| format!("; Domain={domain}"));
        let cookie = format!(
            "{name}={value}; Path=/; Max-Age={ttl}{domain}; HttpOnly; Secure; SameSite=Lax"
        );
        let cookie = HeaderValue::from_str(&cookie).wrap(Kind::Internal)?;
        Ok([(SET_COOKIE, cookie)])
    }

    /// Drops it from the browser.
    ///
    /// # Errors
    ///
    /// As [`Cookie::set`].
    pub fn clear(&self) -> error::Result<SetCookie> {
        self.set("", 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_read_by_its_name() {
        let cookie = Cookie::new("session");
        let read = |sent: &'static str| {
            let headers = HeaderMap::from_iter([(COOKIE, HeaderValue::from_static(sent))]);
            cookie.get(&headers).map(str::to_owned)
        };
        assert_eq!(read("a=1; session=c; b=2"), Some("c".into()));
        for none in ["a=1", "session=", "xsession=c"] {
            assert_eq!(read(none), None, "{none}");
        }
    }

    #[test]
    fn it_is_set_and_cleared_where_it_was_set() {
        let text = |set: error::Result<SetCookie>| {
            let [(name, value)] = set.unwrap();
            assert_eq!(name, SET_COOKIE);
            value.to_str().unwrap().to_owned()
        };
        let host = Cookie::new("session");
        assert_eq!(
            text(host.set("c", 60)),
            "session=c; Path=/; Max-Age=60; HttpOnly; Secure; SameSite=Lax"
        );
        let wide = host.with_domain(Some("example.com".into()));
        assert_eq!(
            text(wide.clear()),
            "session=; Path=/; Max-Age=0; Domain=example.com; HttpOnly; Secure; SameSite=Lax"
        );
        assert!(wide.set("a\nb", 60).is_err());
    }
}
