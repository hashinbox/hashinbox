//! HS256 JSON Web Tokens: [`decode`] reads one without its key (so a claim
//! can pick the key), [`verify`] checks its signature, [`sign`] makes one;
//! and [`JwtMiddleware`]: the request's bearer JWT ([`BearerMiddleware`]'s
//! token) parsed and its time claims checked, its signature left to a later
//! layer that knows the key.

use std::{
    marker::PhantomData,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{extract::Request, middleware::Next, response::Response};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize, de::DeserializeOwned, de::IgnoredAny};

use super::{BearerMiddleware, HasExtensions, Middleware};

/// Why a JWT was refused: the app maps each to its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejected {
    /// A JWT, but not HS256, or its claims are not `C`.
    Malformed,
    /// Its `nbf` or `iat` is later than now plus the leeway.
    NotYetValid,
    /// Its `exp` is now or past (no leeway).
    Expired,
}

/// The time claims checked, Unix seconds; each optional.
#[derive(Deserialize)]
struct Times {
    exp: Option<i64>,
    nbf: Option<i64>,
    iat: Option<i64>,
}

/// Parses the bearer JWT and puts it in the request
/// ([`JwtMiddleware::get`]): its header, claims `C` and text, its
/// signature not checked (the key is its issuer's, known to a later layer:
/// [`verify`]). No token passes; any other token must be a JWT. Checked in
/// order: decoded (else [`Rejected::Malformed`]); `nbf`, `iat`; `exp`. A
/// refusal is answered `reject(why)` ([`BearerMiddleware::refuse`]).
#[derive(Clone)]
pub struct JwtMiddleware<C> {
    reject: fn(Rejected) -> Response,
    leeway: i64,
    claims: PhantomData<fn() -> C>,
}

impl<C> JwtMiddleware<C>
where
    C: DeserializeOwned + Clone + Send + Sync + 'static,
{
    /// A refusal answered `reject(why)`. No leeway.
    #[must_use]
    pub const fn new(reject: fn(Rejected) -> Response) -> Self {
        Self {
            reject,
            leeway: 0,
            claims: PhantomData,
        }
    }

    /// `nbf` and `iat` may be up to `seconds` ahead (an issuer's clock).
    #[must_use]
    pub const fn with_leeway(mut self, seconds: i64) -> Self {
        self.leeway = seconds;
        self
    }

    /// The JWT parsed from `request`.
    pub fn get(request: &impl HasExtensions) -> Option<&Parsed<C>> {
        request.extensions().get::<Parsed<C>>()
    }

    /// `token` parsed and its times checked at `now` (Unix seconds).
    fn parse(&self, token: &str, now: i64) -> Result<Parsed<C>, Rejected> {
        let parsed = decode::<C>(token).map_err(|_| Rejected::Malformed)?;
        let times = decode::<Times>(token).map_err(|_| Rejected::Malformed)?;
        let Times { exp, nbf, iat } = times.claims;
        let early = [nbf, iat]
            .into_iter()
            .flatten()
            .any(|at| at > now + self.leeway);
        if early {
            return Err(Rejected::NotYetValid);
        }
        if exp.is_some_and(|exp| exp <= now) {
            return Err(Rejected::Expired);
        }
        Ok(parsed)
    }
}

impl<C> Middleware for JwtMiddleware<C>
where
    C: DeserializeOwned + Clone + Send + Sync + 'static,
{
    type Output = Response;

    async fn run(self, mut request: Request, next: Next) -> Response {
        let Some(token) = BearerMiddleware::get(&request) else {
            return next.run(request).await;
        };
        match self.parse(token, now()) {
            Ok(parsed) => {
                request.extensions_mut().insert(parsed);
                next.run(request).await
            }
            Err(why) => BearerMiddleware::refuse(&request, (self.reject)(why)),
        }
    }
}

/// Unix seconds.
fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
    })
}

/// A token's header fields, claims and text, its signature not checked.
#[derive(Clone, Debug)]
pub struct Parsed<C> {
    /// The header's `kid`.
    pub kid: Option<String>,
    /// The header's `typ`.
    pub typ: Option<String>,
    /// The claims.
    pub claims: C,
    /// The token as sent: what [`verify`] checks.
    pub token: String,
}

/// Why a token was not decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Malformed {
    /// Not a JWT, or its claims are not `C`.
    NotJwt,
    /// Its `alg` is not HS256.
    NotHs256,
}

/// HS256 only, none of `jsonwebtoken`'s own claim checks, leeway 0.
fn validation() -> Validation {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 0;
    validation.validate_exp = false;
    validation.validate_nbf = false;
    validation.validate_aud = false;
    validation.required_spec_claims.clear();
    validation
}

/// `token`'s header and claims, without its key.
///
/// # Errors
///
/// [`Malformed`] when it is not an HS256 JWT of claims `C`.
pub fn decode<C: DeserializeOwned>(token: &str) -> Result<Parsed<C>, Malformed> {
    let mut unverified = validation();
    unverified.insecure_disable_signature_validation();
    let key = DecodingKey::from_secret(&[]);
    let decoded =
        jsonwebtoken::decode::<C>(token, &key, &unverified).map_err(|_| Malformed::NotJwt)?;
    if decoded.header.alg != Algorithm::HS256 {
        return Err(Malformed::NotHs256);
    }
    Ok(Parsed {
        kid: decoded.header.kid,
        typ: decoded.header.typ,
        claims: decoded.claims,
        token: token.to_owned(),
    })
}

/// Whether `key` signed `token`, HS256 only.
#[must_use]
pub fn verify(token: &str, key: &[u8]) -> bool {
    let key = DecodingKey::from_secret(key);
    jsonwebtoken::decode::<IgnoredAny>(token, &key, &validation()).is_ok()
}

/// `claims` as a token signed HS256 with `key`, typed `JWT`, its `kid`
/// `kid`. Empty when `claims` do not serialize to a JSON object.
#[must_use]
pub fn sign<C: Serialize>(kid: &str, claims: &C, key: &[u8]) -> String {
    let header = Header {
        kid: Some(kid.to_owned()),
        ..Header::new(Algorithm::HS256)
    };
    jsonwebtoken::encode(&header, claims, &EncodingKey::from_secret(key)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Body,
        http::{StatusCode, header::AUTHORIZATION},
        response::IntoResponse as _,
        routing::get,
    };
    use serde::Deserialize;
    use serde::Serialize;
    use tower::ServiceExt as _;

    #[derive(Clone, Deserialize, Serialize)]
    struct Claims {
        iss: String,
        exp: i64,
        iat: i64,
    }

    /// Each refusal as its own status, to tell them apart.
    fn reject(why: Rejected) -> Response {
        let status = match why {
            Rejected::Malformed => StatusCode::BAD_REQUEST,
            Rejected::NotYetValid => StatusCode::TOO_EARLY,
            Rejected::Expired => StatusCode::GONE,
        };
        status.into_response()
    }

    type Jwt = JwtMiddleware<Claims>;

    /// The handler answers the parsed token's `kid` and `iss`.
    async fn call(token: Option<&str>) -> (StatusCode, String) {
        let jwt = Jwt::new(reject).with_leeway(60);
        let handler = |request: Request| async move {
            Jwt::get(&request).map_or_else(String::new, |parsed| {
                let kid = parsed.kid.clone().unwrap_or_default();
                format!("{kid} {}", parsed.claims.iss)
            })
        };
        let router = Router::new()
            .route("/", get(handler))
            .layer(jwt.layer())
            .layer(BearerMiddleware::new(|| StatusCode::UNAUTHORIZED.into_response()).layer());
        let mut request = Request::builder().uri("/");
        if let Some(token) = token {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = router
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// Issued `iat` seconds from now, expiring `exp` seconds from now.
    fn token(kid: &str, iat: i64, exp: i64, key: &[u8]) -> String {
        let iss = "me".into();
        let (iat, exp) = (now() + iat, now() + exp);
        sign(kid, &Claims { iss, exp, iat }, key)
    }

    #[tokio::test]
    async fn a_valid_token_is_parsed_whatever_its_key() {
        let ok = call(Some(&token("me", 0, 60, b"any key"))).await;
        assert_eq!(ok, (StatusCode::OK, "me me".into()));
    }

    #[tokio::test]
    async fn an_expired_or_early_token_is_refused() {
        let status = async |token: &str| call(Some(token)).await.0;
        assert_eq!(status(&token("me", 0, 0, b"key")).await, StatusCode::GONE);
        assert_eq!(
            status(&token("me", 61, 120, b"key")).await,
            StatusCode::TOO_EARLY
        );
    }

    #[tokio::test]
    async fn a_malformed_token_is_refused() {
        let status = async |token: &str| call(Some(token)).await.0;
        let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS384);
        let claims = Claims {
            iss: "me".into(),
            exp: now() + 60,
            iat: now(),
        };
        let key = jsonwebtoken::EncodingKey::from_secret(b"key");
        let hs384 = jsonwebtoken::encode(&header, &claims, &key).unwrap();
        assert_eq!(status(&hs384).await, StatusCode::BAD_REQUEST);
        let other = sign("me", &Issued { iss: "me".into() }, b"key");
        assert_eq!(status(&other).await, StatusCode::BAD_REQUEST, "not `C`");
    }

    #[tokio::test]
    async fn no_token_passes_and_one_not_a_jwt_is_refused() {
        assert_eq!(call(None).await, (StatusCode::OK, String::new()));
        let (status, _) = call(Some("his/raw-secret")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[derive(Debug, Deserialize, Serialize, PartialEq)]
    struct Issued {
        iss: String,
    }

    #[test]
    fn a_signed_token_decodes_and_verifies_with_its_key_only() {
        let claims = Issued { iss: "me".into() };
        let token = sign("me", &claims, b"key");
        let decoded = decode::<Issued>(&token).unwrap();
        assert_eq!(decoded.claims, claims);
        assert_eq!(
            (decoded.kid.as_deref(), decoded.typ.as_deref()),
            (Some("me"), Some("JWT"))
        );
        assert!(verify(&token, b"key"));
        assert!(!verify(&token, b"other"));
        assert_eq!(decode::<Issued>("nope").unwrap_err(), Malformed::NotJwt);
    }

    #[test]
    fn another_algorithm_is_refused() {
        let header = Header::new(Algorithm::HS384);
        let claims = Issued { iss: "me".into() };
        let token = jsonwebtoken::encode(&header, &claims, &EncodingKey::from_secret(b"key"));
        let token = token.unwrap();
        assert_eq!(decode::<Issued>(&token).unwrap_err(), Malformed::NotHs256);
        assert!(!verify(&token, b"key"));
    }
}
