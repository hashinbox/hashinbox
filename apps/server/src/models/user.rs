//! `user`: a person (design 110), with one login for every organization
//! they are in (`models::organization_user`) and the scopes they hold everywhere. Read
//! by id on every authenticated request.

use diesel::prelude::*;
use scope::Scopes;
use serde::Serialize;

use error::{Error, ensure};

use super::{
    json::{PackedScopes, serialize_is_some, serialize_packed},
    schema::users,
    session::Claimed,
};
use crate::auth;

/// The fewest characters a password has.
const MIN_PASSWORD: usize = 8;

/// Checks `password` as every new one is checked (at signup, on a
/// change): 8 characters at least.
///
/// # Errors
///
/// [`Error::invalid_argument`] when it is shorter.
pub(crate) fn check_password(password: &str) -> Result<(), Error> {
    ensure!(
        password.chars().count() >= MIN_PASSWORD,
        InvalidArgument,
        field = "password",
        "a password needs {MIN_PASSWORD} characters at least"
    );
    Ok(())
}

/// Checks `name` (a user's or a key's, trimmed): 1 to 128 characters.
///
/// # Errors
///
/// [`Error::invalid_argument`] naming the field `name`.
pub(crate) fn check_name(name: &str) -> Result<(), Error> {
    ensure!(
        (1..=128).contains(&name.chars().count()),
        InvalidArgument,
        field = "name",
        "must be 1 to 128 characters"
    );
    Ok(())
}

/// A user's id: a uuid v7. Its client id is `user/{id}`.
pub(crate) type UserId = String;

/// One `user` row. Its JSON shows no hash (only whether it has one: `login`,
/// `recovery`) nor the session secret.
#[derive(Clone, Debug, Queryable, Selectable, Serialize, utoipa::ToSchema)]
#[diesel(table_name = users)]
pub(crate) struct User {
    /// A uuid v7.
    pub(crate) id: UserId,
    /// Its login, unique.
    pub(crate) email: String,
    /// Its name, as shown.
    pub(crate) name: String,
    /// The argon2id hash of its password; `None`: no password login. In
    /// JSON, `login`: whether it has one.
    #[serde(rename = "login", serialize_with = "serialize_is_some")]
    #[schema(value_type = bool)]
    pub(crate) password_hash: Option<String>,
    /// The argon2id hash of its recovery passphrase's words. In JSON,
    /// `recovery`: whether it has one.
    #[serde(rename = "recovery", serialize_with = "serialize_is_some")]
    #[schema(value_type = bool)]
    pub(crate) recovery_hash: Option<String>,
    /// What it may do everywhere, packed in JSON
    /// (`{"com.hashinbox": "logs:read"}`); in one organization, that one's
    /// scopes besides.
    #[diesel(deserialize_as = PackedScopes)]
    #[serde(serialize_with = "serialize_packed")]
    #[schema(value_type = std::collections::BTreeMap<String, scope::Group>)]
    pub(crate) scopes: Scopes,
    /// 32 random bytes signing its sessions (HS256); never shown.
    #[serde(skip)]
    pub(crate) session_secret: Vec<u8>,
    /// Unix ms; every session issued in its second or before is refused.
    pub(crate) invalidated_at: Option<i64>,
    /// Unix ms it was disabled: it, its keys and every session refused.
    pub(crate) disabled_at: Option<i64>,
    /// Unix ms.
    pub(crate) created_at: i64,
}

impl User {
    /// Whether it may act in every organization, in it or not: it holds
    /// something of theirs itself.
    pub(crate) fn enters_all(&self) -> bool {
        !self.scopes.common(&auth::organization()).is_empty()
    }

    /// A new user holding `scopes` everywhere, created at `now` (Unix ms):
    /// a uuid v7 id and a new session secret.
    ///
    /// # Errors
    ///
    /// When the OS gives no random bytes.
    pub(crate) fn new(
        email: String,
        name: String,
        password_hash: Option<String>,
        recovery_hash: Option<String>,
        scopes: Scopes,
        now: i64,
    ) -> error::Result<Self> {
        Ok(Self {
            id: uuid::Uuid::now_v7().to_string(),
            email,
            name,
            password_hash,
            recovery_hash,
            scopes,
            session_secret: crypto::random::<32>()?.to_vec(),
            invalidated_at: None,
            disabled_at: None,
            created_at: now,
        })
    }

    /// Whether it lets `session` (its own, or one of its keys') call: not
    /// disabled, not invalidated since the session was issued.
    pub(crate) fn accepts(&self, session: &Claimed) -> bool {
        self.disabled_at.is_none() && !session.is_invalidated_by(self.invalidated_at)
    }
}

/// A page's key: its id.
impl dsql::Keyed for User {
    type Key = String;

    fn key(&self) -> String {
        self.id.clone()
    }
}

/// The `user` table's statements.
pub(crate) mod db {
    #[allow(clippy::wildcard_imports, reason = "the model file's own items")]
    use super::*;
    use diesel::{
        dsl::case_when,
        sql_types::{BigInt, Nullable},
    };
    use dsql::{Conn, Page, prelude::RunQueryDsl};

    /// Whether there is any user.
    pub(crate) async fn any(conn: &mut Conn) -> QueryResult<bool> {
        diesel::select(diesel::dsl::exists(users::table.select(users::id)))
            .get_result(conn)
            .await
    }

    /// User `id`.
    pub(crate) async fn get(conn: &mut Conn, id: &str) -> QueryResult<User> {
        users::table
            .find(id)
            .select(User::as_select())
            .first(conn)
            .await
    }

    /// The user whose login is `email`.
    pub(crate) async fn get_by_email(conn: &mut Conn, email: &str) -> QueryResult<User> {
        users::table
            .filter(users::email.eq(email))
            .select(User::as_select())
            .first(conn)
            .await
    }

    /// At most `page.limit` users with an id after `page.after`, by id.
    pub(crate) async fn find_page(conn: &mut Conn, page: Page<String>) -> QueryResult<Vec<User>> {
        users::table
            .filter(users::id.gt(page.after.unwrap_or_default()))
            .order(users::id)
            .limit(page.limit)
            .select(User::as_select())
            .load(conn)
            .await
    }

    /// Keeps the new `user`, in no organization yet (`organization_user::db::insert`).
    ///
    /// # Errors
    ///
    /// A unique violation when its email is taken.
    pub(crate) async fn insert(conn: &mut Conn, user: &User) -> QueryResult<()> {
        diesel::insert_into(users::table)
            .values((
                users::id.eq(&user.id),
                users::email.eq(&user.email),
                users::name.eq(&user.name),
                users::password_hash.eq(&user.password_hash),
                users::recovery_hash.eq(&user.recovery_hash),
                users::scopes.eq(PackedScopes(user.scopes.clone())),
                users::session_secret.eq(&user.session_secret),
                users::created_at.eq(user.created_at),
            ))
            .execute(conn)
            .await
            .map(drop)
    }

    /// Sets user `id`'s password hash; how many. Its sessions are ended
    /// by [`invalidate`], in the same write.
    pub(crate) async fn update_password_hash(
        conn: &mut Conn,
        id: &str,
        hash: &str,
    ) -> QueryResult<usize> {
        diesel::update(users::table.find(id))
            .set(users::password_hash.eq(hash))
            .execute(conn)
            .await
    }

    /// Sets user `id`'s recovery passphrase's hash (`None`: none); how many.
    pub(crate) async fn update_recovery_hash(
        conn: &mut Conn,
        id: &str,
        hash: Option<&str>,
    ) -> QueryResult<usize> {
        diesel::update(users::table.find(id))
            .set(users::recovery_hash.eq(hash))
            .execute(conn)
            .await
    }

    /// Invalidates every session user `id` and its keys issued up to `at`
    /// (Unix ms); how many. Never moves an existing `invalidated_at`
    /// backwards.
    pub(crate) async fn invalidate(conn: &mut Conn, id: &str, at: i64) -> QueryResult<usize> {
        let later = case_when(
            users::invalidated_at
                .is_null()
                .or(users::invalidated_at.lt(at)),
            Some(at).into_sql::<Nullable<BigInt>>(),
        )
        .otherwise(users::invalidated_at);
        diesel::update(users::table.find(id))
            .set(users::invalidated_at.eq(later))
            .execute(conn)
            .await
    }
}
