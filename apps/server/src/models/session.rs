//! [`Session`]: a JWT's claims ([`Claimed`], design 096) and who they
//! belong to (its user, and its key when a key signed it). No table:
//! every JWT is a session, HS256, issued by a user (the server signs
//! it at login with the user's `session_secret`) or by a key (signed with
//! its secret's text, `his/…`), told apart by its [`Client`]. A user's names
//! no organization: what it may do is read on every request, from the user
//! and, on `/api/org`, from what they may do there. A key's is its organization's.
//! `httpio::middleware::jwt` encodes it; `httpio`'s `JwtMiddleware` parses
//! it and checks its times, `api::middleware::auth` its issuer's signature.

use std::fmt;

use httpio::middleware::jwt::{self, Parsed};
use scope::Scopes;
use serde::{Deserialize, Serialize};

use super::{OrganizationUser, User, UserKey, user::UserId, user_key::UserKeyId};
use crate::auth;

/// How far in the future a session's `iat` may be: clock skew, seconds.
pub(crate) const SKEW: i64 = 60;
/// The prefix of a user's client id.
const USER_PREFIX: &str = "user/";
/// The prefix of a key's client id (part of its id).
const KEY_PREFIX: &str = "hip/";
/// A session id's characters: base 58, as key ids.
const ID_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
/// A session id's length: 16 characters, ~93 bits.
const ID_LENGTH: usize = 16;

/// A session's id, its JWT's `jti`: 16 base-58 characters. Logged with
/// every request the session makes; renewal keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionId(String);

impl SessionId {
    /// A new random one.
    ///
    /// # Errors
    ///
    /// When the OS gives no random bytes.
    pub(crate) fn new() -> error::Result<Self> {
        let mut id = String::with_capacity(ID_LENGTH);
        while id.len() < ID_LENGTH {
            // Under 232 (4 × 58), a byte picks a character unbiased.
            let picked = crypto::random::<32>()?
                .into_iter()
                .filter(|byte| *byte < 232);
            let chars = picked.map(|byte| char::from(ID_ALPHABET[usize::from(byte % 58)]));
            id.extend(chars.take(ID_LENGTH - id.len()));
        }
        Ok(Self(id))
    }

    /// The id `text` is; `None` unless 16 base-58 characters.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let valid = text.len() == ID_LENGTH && text.bytes().all(|byte| ID_ALPHABET.contains(&byte));
        valid.then(|| Self(text.to_owned()))
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

/// Who issued a session: its public client id, the JWT's `kid` and `iss`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Client {
    /// `user/{id}`: a user, signed with its `session_secret`.
    User(UserId),
    /// `hip/…`: a key, signed with its secret.
    Key(UserKeyId),
}

impl Client {
    /// The client `id` names; `None` for neither kind.
    fn parse(id: &str) -> Option<Self> {
        if let Some(user) = id.strip_prefix(USER_PREFIX) {
            return (!user.is_empty()).then(|| Self::User(user.to_owned()));
        }
        let key = id.strip_prefix(KEY_PREFIX)?;
        (!key.is_empty()).then(|| Self::Key(id.to_owned()))
    }
}

impl fmt::Display for Client {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User(id) => write!(out, "{USER_PREFIX}{id}"),
            Self::Key(id) => out.write_str(id),
        }
    }
}

/// How a user session's login proved who it is: the JWT's standard `amr`
/// claim (RFC 8176), each method once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Amr {
    /// The user's password.
    Pwd,
    /// The user's recovery passphrase (12 BIP39 words).
    Passphrase,
    /// A two-factor (TOTP) code.
    Otp,
}

impl Amr {
    /// Its claim value: `pwd`, `passphrase` or `otp`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pwd => "pwd",
            Self::Passphrase => "passphrase",
            Self::Otp => "otp",
        }
    }
}

/// A JWT's claims, its fields fixed.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Claims {
    /// The issuer's client id, as the header's `kid`.
    iss: String,
    /// A key's session: anything its third party wants (a customer);
    /// a user's: its id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sub: Option<String>,
    /// Unix seconds.
    iat: i64,
    /// Unix seconds.
    exp: i64,
    /// Its id ([`SessionId`]).
    jti: String,
    /// What it may do, packed (`Scopes::pack`); absent: all its issuer may.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scopes: Option<scope::Packed>,
    /// How its login proved who it is; none for a key's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    amr: Vec<Amr>,
}

/// What a session JWT claims: who issued it, what it may do and when.
#[derive(Clone, Debug)]
pub(crate) struct Claimed {
    /// Who issued it (`kid`, `iss`).
    pub(crate) client: Client,
    /// `sub`: logged, grants nothing.
    pub(crate) sub: Option<String>,
    /// The scopes it asked for; `None`: all its issuer holds, as they change.
    pub(crate) scopes: Option<Scopes>,
    /// `iat`, Unix seconds.
    pub(crate) issued_at: i64,
    /// `exp`, Unix seconds.
    pub(crate) expires_at: i64,
    /// `jti`: its id, logged with each request.
    pub(crate) id: SessionId,
    /// `amr`: how its login proved who it is (`pwd` or `passphrase`, then
    /// `otp` when a code was used); empty for a key's.
    pub(crate) amr: Vec<Amr>,
}

impl Claimed {
    /// A new session `id` of `client`, issued at `now` (Unix seconds) for
    /// `ttl` seconds.
    pub(crate) fn new(
        client: Client,
        id: SessionId,
        sub: Option<String>,
        scopes: Option<Scopes>,
        now: i64,
        ttl: i64,
    ) -> Self {
        Self {
            client,
            sub,
            scopes,
            issued_at: now,
            expires_at: now.saturating_add(ttl),
            id,
            amr: Vec::new(),
        }
    }

    /// The session `token` claims, its signature and times not checked
    /// here: `None` unless typed `JWT`, its `kid` its `iss`, a client id,
    /// its `jti` a [`SessionId`], and its scopes parse.
    pub(crate) fn parse(token: &Parsed<Claims>) -> Option<Self> {
        let claims = &token.claims;
        let named = token.typ.as_deref() == Some("JWT") && token.kid.as_ref() == Some(&claims.iss);
        if !named {
            return None;
        }
        let client = Client::parse(&claims.iss)?;
        let id = SessionId::parse(&claims.jti)?;
        let scopes = claims.scopes.as_ref().map(Scopes::unpack);
        let scopes = scopes.transpose().ok()?;
        Some(Self {
            client,
            sub: claims.sub.clone(),
            scopes,
            issued_at: claims.iat,
            expires_at: claims.exp,
            id,
            amr: claims.amr.clone(),
        })
    }

    /// Its JWT, HS256 with `key` (a user's `session_secret`, or a key's
    /// secret text `his/…` as it is), `kid` its issuer.
    pub(crate) fn to_jwt(&self, key: &[u8]) -> String {
        let claims = Claims {
            iss: self.client.to_string(),
            sub: self.sub.clone(),
            iat: self.issued_at,
            exp: self.expires_at,
            jti: self.id.to_string(),
            scopes: self.scopes.as_ref().map(Scopes::pack),
            amr: self.amr.clone(),
        };
        // HMAC takes any key, and the claims have no map with non-text
        // keys: it never fails.
        jwt::sign(&claims.iss, &claims, key)
    }

    /// Whether `invalidated_at` (Unix ms, its issuer's) refuses it: a JWT
    /// issued in that second or before.
    pub(crate) fn is_invalidated_by(&self, invalidated_at: Option<i64>) -> bool {
        let issued = self.issued_at;
        invalidated_at.is_some_and(|at| issued <= at.div_euclid(1000))
    }
}

/// A session: what its JWT claims, its user, their row in the
/// request's organization, and its key when a key signed it. A handler only
/// sees one its issuer has checked (`api::middleware`).
#[derive(Clone, Debug)]
pub(crate) struct Session {
    /// What it claims.
    pub(crate) claims: Claimed,
    /// What it may do on this request, expanded (`auth::DEPENDS`).
    pub(crate) scopes: Scopes,
    /// The user: the session's, or its key's.
    pub(crate) user: User,
    /// The user in the request's organization, when in it and not disabled
    /// there; `None` outside `/api/org`.
    pub(crate) org_user: Option<OrganizationUser>,
    /// The key that signed it, if a key did.
    pub(crate) key: Option<UserKey>,
}

impl Session {
    /// The session of `claims`: `user`'s, `org_user` them in the request's
    /// organization, signed by `key` if one did. It may do what the user
    /// may, there and everywhere, of what the key and the claims allow.
    fn new(
        claims: Claimed,
        user: User,
        org_user: Option<OrganizationUser>,
        key: Option<UserKey>,
    ) -> Self {
        let org_user = org_user.filter(|org_user| org_user.disabled_at.is_none());
        let there = org_user.iter().flat_map(|org_user| org_user.scopes.iter());
        let held: Scopes = user.scopes.iter().chain(there).cloned().collect();
        let limits = [key.as_ref().map(|key| &key.scopes), claims.scopes.as_ref()];
        let scopes = limits
            .into_iter()
            .flatten()
            .fold(auth::expanded(&held), |held, limit| {
                held.common(&auth::expanded(limit))
            });
        Self {
            claims,
            scopes,
            user,
            org_user,
            key,
        }
    }

    /// What signs it: its key's secret, else its user's session secret.
    pub(crate) fn secret(&self) -> &[u8] {
        self.key
            .as_ref()
            .map_or(self.user.session_secret.as_slice(), |key| {
                key.secret.as_bytes()
            })
    }

    /// Whether it is still accepted at `now` (Unix ms): by its key, if any
    /// (not revoked, scopes covered, its user still in its organization),
    /// and by its user (not disabled, not ended since).
    pub(crate) fn accepts(&self, now: i64) -> bool {
        let by_key = |key: &UserKey| self.org_user.is_some() && key.accepts(&self.claims, now);
        self.key.as_ref().is_none_or(by_key) && self.user.accepts(&self.claims)
    }

    /// Whether it may act in the request's organization at all: its user is
    /// in it, or holds something in every organization.
    pub(crate) fn enters(&self) -> bool {
        self.org_user.is_some() || self.user.enters_all()
    }
}

impl scope::Granted for Session {
    /// The scopes that count.
    fn scopes(&self) -> &Scopes {
        &self.scopes
    }
}

/// The session claims name.
pub(crate) mod db {
    use diesel::{
        BoolExpressionMethods as _, ExpressionMethods as _, JoinOnDsl as _,
        NullableExpressionMethods as _, QueryDsl as _, SelectableHelper as _,
    };
    use dsql::{Conn, prelude::RunQueryDsl as _};
    use error::ResultExt as _;

    use super::{Claimed, Client, Session};
    use crate::models::{
        OrganizationUser, User,
        organization::OrgId,
        schema::{organization_user, users},
        user_key,
    };

    /// The session `claims` name, in one read: with its user (`user/{id}`)
    /// and their row in `org`, the request's organization if it has
    /// one; or its key and the key's user (`hip/…`), in the key's
    /// organization only. `None` unless kept.
    pub(crate) async fn get(
        conn: &mut Conn,
        org: Option<&OrgId>,
        claims: Claimed,
    ) -> error::Result<Option<Session>> {
        let found = match (&claims.client, org) {
            (Client::User(id), org) => {
                let org_user = organization_user::user_id
                    .eq(users::id)
                    .and(organization_user::org_id.nullable().eq(org));
                let user = users::table.find(id);
                user.left_join(organization_user::table.on(org_user))
                    .select((User::as_select(), Option::<OrganizationUser>::as_select()))
                    .first::<(User, Option<OrganizationUser>)>(conn)
                    .await
                    .optional()?
                    .map(|(user, org_user)| (user, org_user, None))
            }
            (Client::Key(id), Some(org)) => user_key::db::get_with_user(conn, org, id)
                .await
                .optional()?
                .map(|(key, user, org_user)| (user, Some(org_user), Some(key))),
            (Client::Key(_), None) => None,
        };
        Ok(found.map(|(user, org_user, key)| Session::new(claims, user, org_user, key)))
    }
}

#[cfg(test)]
mod tests {
    use httpio::middleware::jwt;
    use jsonwebtoken::{Algorithm, EncodingKey, Header};

    use super::{Amr, Claimed, Client, SessionId};
    use crate::models::user_key::KeySecret;

    fn scopes(text: &str) -> scope::Scopes {
        text.parse().unwrap()
    }

    fn id() -> SessionId {
        SessionId::new().unwrap()
    }

    #[test]
    fn a_session_id_is_16_random_base58_characters() {
        let (one, other) = (id(), id());
        assert_ne!(one, other);
        assert_eq!(SessionId::parse(&one.to_string()), Some(one.clone()));
        assert_eq!(one.to_string().len(), 16);
        for refused in [
            "123456789ABCDEF",
            "123456789ABCDEFGH",
            "023456789ABCDEFG",
            "l23456789ABCDEFG",
        ] {
            assert_eq!(SessionId::parse(refused), None, "{refused}");
        }
    }

    /// The session `token` claims.
    fn claimed(token: &str) -> Option<Claimed> {
        Claimed::parse(&jwt::decode(token).ok()?)
    }

    #[test]
    fn a_user_session_round_trips_and_checks_its_secret() {
        let client = Client::User("0193".to_owned());
        let session = Claimed::new(
            client.clone(),
            id(),
            None,
            Some(scopes("com.hashinbox.org.wallets:read")),
            1000,
            60,
        );
        let jwt = session.to_jwt(b"secret");
        let decoded = claimed(&jwt).unwrap();
        assert_eq!(decoded.client, client);
        assert_eq!(
            decoded.scopes,
            Some(scopes("com.hashinbox.org.wallets:read"))
        );
        assert_eq!((decoded.issued_at, decoded.expires_at), (1000, 1060));
        assert_eq!(decoded.id, session.id);
        assert!(decoded.amr.is_empty());
        let mut with_amr = session.clone();
        with_amr.amr = vec![Amr::Passphrase, Amr::Otp];
        let amr = claimed(&with_amr.to_jwt(b"secret")).unwrap().amr;
        assert_eq!(amr, [Amr::Passphrase, Amr::Otp]);
        assert!(jwt::verify(&jwt, b"secret"));
        assert!(!jwt::verify(&jwt, b"other"));
    }

    #[test]
    fn a_key_session_is_hs256_with_its_secret_text_and_may_last_long() {
        let secret = KeySecret::generate().unwrap();
        let key = secret.reveal().as_bytes();
        let client = Client::Key("hip/abc".to_owned());
        let sub = Some("customer-1".to_owned());
        let session = Claimed::new(
            client.clone(),
            id(),
            sub.clone(),
            Some(scopes("")),
            1000,
            60,
        );
        let jwt = session.to_jwt(key);
        let decoded = claimed(&jwt).unwrap();
        assert_eq!((&decoded.client, &decoded.sub), (&client, &sub));
        assert!(jwt::verify(&jwt, key));
        let other = KeySecret::generate().unwrap();
        assert!(!jwt::verify(&jwt, other.reveal().as_bytes()));
        let year = 365 * 24 * 60 * 60;
        let long = Claimed::new(client, id(), None, None, 1000, year);
        let decoded = claimed(&long.to_jwt(key)).unwrap();
        assert_eq!(decoded.expires_at, 1000 + year);
    }

    #[test]
    fn a_jwt_of_another_algorithm_is_refused() {
        let claims = serde_json::json!({
            "iss": "user/u", "iat": 1000, "exp": 1060, "jti": "123456789ABCDEFG", "scopes": {}
        });
        let key = EncodingKey::from_secret(b"secret");
        let sign = |alg| {
            let header = Header {
                kid: Some("user/u".to_owned()),
                ..Header::new(alg)
            };
            jsonwebtoken::encode(&header, &claims, &key).unwrap()
        };
        let hs256 = sign(Algorithm::HS256);
        assert!(claimed(&hs256).is_some() && jwt::verify(&hs256, b"secret"));
        assert!(claimed(&sign(Algorithm::HS384)).is_none());
    }

    /// The signing vectors the clients read
    /// (`apps/server/clients/_golden/session.json`): a fixed key secret and
    /// claims, and the exact JWT this server makes of them. Fails when the
    /// file is stale; `BLESS=1` rewrites it.
    #[test]
    fn signing_vectors_are_current() {
        let mut bytes: Vec<u8> = (1..=32).collect();
        bytes.extend(crypto::crc32(&bytes).to_be_bytes());
        let secret = format!("his/{}", crypto::base58::encode(&bytes));
        let id = format!("hip/{}", crypto::base58::encode(&[7; 16]));
        let session =
            |client: Client, sub: Option<&str>, text: &str, ttl: i64, jti: &str, amr: Vec<Amr>| {
                Claimed {
                    client,
                    sub: sub.map(str::to_owned),
                    scopes: Some(scopes(text)),
                    issued_at: 1_700_000_000,
                    expires_at: 1_700_000_000 + ttl,
                    id: SessionId::parse(jti).unwrap(),
                    amr,
                }
            };
        let key = |sub: Option<&str>, text: &str, ttl: i64, jti: &str| {
            let made = session(Client::Key(id.clone()), sub, text, ttl, jti, Vec::new());
            serde_json::json!({
                "sub": sub,
                "scopes": text,
                "iat": made.issued_at,
                "exp": made.expires_at,
                "jti": jti,
                "token": made.to_jwt(secret.as_bytes()),
            })
        };
        let user = session(
            Client::User("0193a".to_owned()),
            Some("0193a"),
            "com.hashinbox 123.a:read",
            3600,
            "Us3rSess9nJt2Abc",
            vec![Amr::Pwd, Amr::Otp],
        );
        let vectors = serde_json::json!({
            "id": id,
            "secret": secret,
            "sessions": [
                key(
                    None,
                    "com.hashinbox.org.wallets[ethereum.mainnet.0xabc]:read",
                    900,
                    "7Hq2mX9pLr4TbN3k",
                ),
                key(
                    Some("customer-1"),
                    "com.hashinbox.org.wallets[a,b%5D%20c%25d]:read com.hashinbox.org.triggers \
                     com.hashinbox.org.wallets[é].tags:read other.thing 123.a:read",
                    86_400,
                    "Ac8Fz2Pq9WxLm4Rt",
                ),
                key(Some("\"quoted\" \\ ü"), "", 60, "Zp3Kd8Nw2Qr7Ty5B"),
            ],
            "user": {
                "token": user.to_jwt(b"user secret"),
                "iss": "user/0193a",
                "sub": "0193a",
                "iat": user.issued_at,
                "exp": user.expires_at,
                "jti": "Us3rSess9nJt2Abc",
                "scopes": scopes("com.hashinbox 123.a:read").compress().to_string(),
                "amr": ["pwd", "otp"],
            },
        });
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/clients/_golden/session.json");
        let text = serde_json::to_string_pretty(&vectors).unwrap() + "\n";
        if std::env::var_os("BLESS").is_some() {
            std::fs::write(path, &text).unwrap();
            return;
        }
        let kept = std::fs::read_to_string(path).unwrap_or_default();
        assert!(kept == text, "{path} is stale: run with BLESS=1");
    }

    #[test]
    fn invalidation_refuses_sessions_issued_in_its_second_or_before() {
        let session = Claimed::new(Client::User("u".to_owned()), id(), None, None, 1000, 60);
        assert!(session.is_invalidated_by(Some(1_000_999)));
        assert!(session.is_invalidated_by(Some(1_001_000)));
        assert!(!session.is_invalidated_by(Some(999_999)));
        assert!(!session.is_invalidated_by(None));
    }
}
