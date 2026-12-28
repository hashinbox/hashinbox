//! The request's bearer token: a cookie's
//! ([`BearerMiddleware::with_cookie`]), else `Authorization: Bearer …`.

use std::fmt;

use axum::{
    extract::Request,
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::Response,
};

use super::{HasExtensions, Middleware};
use crate::Cookie;

/// The token found; `Debug` is redacted.
#[derive(Clone, PartialEq, Eq)]
struct Bearer {
    token: String,
    /// The cookie that carried it, if one did.
    cookie: Option<Cookie>,
}

impl fmt::Debug for Bearer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Bearer([REDACTED])")
    }
}

/// An `Authorization` header that is not `Bearer <token>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Malformed;

/// Puts the request's bearer token in it. None passes; a malformed
/// `Authorization` is answered `reject()`.
#[derive(Clone)]
pub struct BearerMiddleware {
    reject: fn() -> Response,
    cookie: Option<Cookie>,
}

impl BearerMiddleware {
    /// A malformed `Authorization` answered `reject()`.
    #[must_use]
    pub const fn new(reject: fn() -> Response) -> Self {
        Self {
            reject,
            cookie: None,
        }
    }

    /// `cookie` carries a token too, read before `Authorization`.
    #[must_use]
    pub fn with_cookie(mut self, cookie: Cookie) -> Self {
        self.cookie = Some(cookie);
        self
    }

    /// The token it found in `request`, as sent.
    pub fn get(request: &impl HasExtensions) -> Option<&str> {
        let bearer = request.extensions().get::<Bearer>()?;
        Some(&bearer.token)
    }

    /// The cookie the token it found in `request` came in, if one.
    pub fn cookie(request: &impl HasExtensions) -> Option<&Cookie> {
        request.extensions().get::<Bearer>()?.cookie.as_ref()
    }

    /// `response` to `request`, refusing its token: a 401 clears the cookie
    /// the token came in. No script of a page can, and the browser would
    /// send it with every request, the login too.
    pub fn refuse(request: &impl HasExtensions, mut response: Response) -> Response {
        if response.status() == StatusCode::UNAUTHORIZED
            && let Some(cookie) = Self::cookie(request)
            && let Ok([(name, cleared)]) = cookie.clear()
        {
            response.headers_mut().insert(name, cleared);
        }
        response
    }

    /// The token `headers` carry, if any: the cookie's, else
    /// `Authorization`'s.
    fn token(&self, headers: &HeaderMap) -> Result<Option<Bearer>, Malformed> {
        if let Some(cookie) = &self.cookie
            && let Some(token) = cookie.get(headers)
        {
            return Ok(Some(Bearer {
                token: token.to_owned(),
                cookie: Some(cookie.clone()),
            }));
        }
        let token = authorization(headers)?;
        Ok(token.map(|token| Bearer {
            token,
            cookie: None,
        }))
    }
}

/// `Authorization`'s token; [`Malformed`] when it is not `Bearer <token>`.
fn authorization(headers: &HeaderMap) -> Result<Option<String>, Malformed> {
    let Some(header) = headers.get(AUTHORIZATION) else {
        return Ok(None);
    };
    let header = header.to_str().map_err(|_| Malformed)?;
    let (scheme, token) = header.split_once(' ').ok_or(Malformed)?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(Malformed);
    }
    Ok(Some(token.to_owned()))
}

impl Middleware for BearerMiddleware {
    type Output = Response;

    async fn run(self, mut request: Request, next: Next) -> Response {
        match self.token(request.headers()) {
            Ok(Some(bearer)) => {
                request.extensions_mut().insert(bearer);
            }
            Ok(None) => {}
            Err(Malformed) => return (self.reject)(),
        }
        next.run(request).await
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::header::{COOKIE, SET_COOKIE},
        response::IntoResponse as _,
    };

    use super::*;

    /// The token found in `cookie` and `authorization`, and whether it is
    /// the cookie's.
    fn found(
        cookie: Option<&'static str>,
        authorization: Option<&'static str>,
    ) -> Result<Option<(String, bool)>, Malformed> {
        let sent = [(COOKIE, cookie), (AUTHORIZATION, authorization)];
        let sent = sent
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?.parse().unwrap())));
        let bearer = BearerMiddleware::new(Response::default).with_cookie(Cookie::new("session"));
        let token = bearer.token(&HeaderMap::from_iter(sent))?;
        Ok(token.map(|bearer| (bearer.token, bearer.cookie.is_some())))
    }

    #[test]
    fn the_cookie_is_first_then_the_header() {
        let (cookie, header) = (Some("a=1; session=c; b=2"), Some("bearer  h "));
        assert_eq!(found(cookie, header), Ok(Some(("c".into(), true))));
        assert_eq!(found(cookie, None), Ok(Some(("c".into(), true))));
        for other in [None, Some("a=1"), Some("session=")] {
            assert_eq!(found(other, header), Ok(Some(("h".into(), false))));
            assert_eq!(found(other, None), Ok(None));
        }
    }

    #[test]
    fn a_cookie_is_read_only_when_named() {
        let headers = HeaderMap::from_iter([(COOKIE, "session=c".parse().unwrap())]);
        let unnamed = BearerMiddleware::new(Response::default);
        assert_eq!(unnamed.token(&headers), Ok(None));
    }

    #[test]
    fn only_a_401_clears_only_the_tokens_cookie() {
        let clears = |cookie: Option<Cookie>, status: StatusCode| {
            let mut request = Request::new(Body::empty());
            let token = "t".to_owned();
            request.extensions_mut().insert(Bearer { token, cookie });
            let refused = BearerMiddleware::refuse(&request, status.into_response());
            refused.headers().contains_key(SET_COOKIE)
        };
        let cookie = Some(Cookie::new("session"));
        assert!(clears(cookie.clone(), StatusCode::UNAUTHORIZED));
        assert!(!clears(cookie, StatusCode::SERVICE_UNAVAILABLE));
        assert!(!clears(None, StatusCode::UNAUTHORIZED));
    }

    #[test]
    fn a_header_not_bearer_is_malformed() {
        for header in ["Basic abc", "Bearer", "Bearer  ", "abc"] {
            assert_eq!(found(None, Some(header)), Err(Malformed), "{header}");
        }
    }
}
