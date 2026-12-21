//! `user`: a person or team owner (design 096), and `organization_user`:
//! that person in one organization, with the widest scopes anything they
//! issue there (keys, sessions) may have. A [`User`] is both, for one
//! organization; read by organization and id on every authenticated request.

use diesel::prelude::*;
use scope::Scopes;
use serde::Serialize;

use error::{Error, ensure};

use super::{
    UserKey,
    json::{PackedScopes, serialize_is_some, serialize_packed},
    organization::OrgId,
    schema::{organization_user, users},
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

// A user in one organization: its `user` row and its `organization_user`
// row there (its scopes, its session secret, `invalidated_at` and
// `disabled_at` are that organization's). The doc comments of the struct
// and of its shown fields are the API's descriptions, kept as they were.
/// One `user` row. Its JSON shows neither the password hash (only whether
/// it has one, `login`) nor the session secret.
#[derive(Clone, Debug, Queryable, Selectable, Serialize, utoipa::ToSchema)]
#[diesel(table_name = users)]
pub(crate) struct User {
    /// A uuid v7.
    pub(crate) id: UserId,
    /// The organization it is read in; not shown.
    #[diesel(select_expression = organization_user::org_id)]
    #[serde(skip)]
    pub(crate) org_id: OrgId,
    /// Its login, unique.
    pub(crate) email: String,
    /// Its name, as shown.
    pub(crate) name: String,
    /// The argon2id hash of its password; `None`: no dashboard login. In
    /// JSON, `login`: whether it has one.
    #[serde(rename = "login", serialize_with = "serialize_is_some")]
    #[schema(value_type = bool)]
    pub(crate) password_hash: Option<String>,
    /// The widest scopes it may issue, packed in JSON
    /// (`{"com.hashinbox": ["wallets:read"]}`).
    #[diesel(select_expression = organization_user::scopes)]
    #[diesel(deserialize_as = PackedScopes)]
    #[serde(serialize_with = "serialize_packed")]
    #[schema(value_type = std::collections::BTreeMap<String, scope::Group>)]
    pub(crate) scopes: Scopes,
    /// 32 random bytes signing its sessions in the organization (HS256);
    /// never shown. A session of another organization does not verify.
    #[diesel(select_expression = organization_user::session_secret)]
    #[serde(skip)]
    pub(crate) session_secret: Vec<u8>,
    /// Unix ms.
    pub(crate) created_at: i64,
    /// Unix ms; every session issued in its second or before is refused.
    #[diesel(select_expression = organization_user::invalidated_at)]
    pub(crate) invalidated_at: Option<i64>,
    /// Unix ms it was disabled: it, its keys and every session refused.
    #[diesel(select_expression = organization_user::disabled_at)]
    pub(crate) disabled_at: Option<i64>,
}

impl User {
    /// A new user of organization `org_id`, created at `now` (Unix ms): a
    /// uuid v7 id and a new session secret.
    ///
    /// # Errors
    ///
    /// When the OS gives no random bytes.
    pub(crate) fn new(
        org_id: OrgId,
        email: String,
        name: String,
        password_hash: Option<String>,
        scopes: Scopes,
        now: i64,
    ) -> error::Result<Self> {
        Ok(Self {
            id: uuid::Uuid::now_v7().to_string(),
            org_id,
            email,
            name,
            password_hash,
            scopes,
            session_secret: crypto::random::<32>()?.to_vec(),
            created_at: now,
            invalidated_at: None,
            disabled_at: None,
        })
    }

    /// Whether it lets `session` (its own, or one of `key`'s) call: not
    /// disabled, not invalidated since the session was issued, and its
    /// scopes covering the session's and the key's, each expanded
    /// (`auth::DEPENDS`).
    pub(crate) fn accepts(&self, session: &Claimed, key: Option<&UserKey>) -> bool {
        let held = auth::expanded(&self.scopes);
        let covers = |scopes: &Scopes| held.first_uncovered(&auth::expanded(scopes)).is_none();
        self.disabled_at.is_none()
            && !session.is_invalidated_by(self.invalidated_at)
            && covers(&session.scopes)
            && key.is_none_or(|key| covers(&key.scopes))
    }
}

/// A page's key: its id.
impl dsql::Keyed for User {
    type Key = String;

    fn key(&self) -> String {
        self.id.clone()
    }
}

/// The `user` and `organization_user` tables' statements.
pub(crate) mod db {
    #[allow(clippy::wildcard_imports, reason = "the model file's own items")]
    use super::*;
    use dsql::{Conn, Page, prelude::RunQueryDsl};

    /// Whether organization `org` has any user.
    pub(crate) async fn any(conn: &mut Conn, org: &OrgId) -> QueryResult<bool> {
        let members = organization_user::table
            .filter(organization_user::org_id.eq(org))
            .select(organization_user::user_id);
        diesel::select(diesel::dsl::exists(members))
            .get_result(conn)
            .await
    }

    /// User `id` in organization `org`; not found unless it is in it.
    pub(crate) async fn get(conn: &mut Conn, org: &OrgId, id: &str) -> QueryResult<User> {
        organization_user::table
            .find((org, id))
            .inner_join(users::table)
            .select(User::as_select())
            .first(conn)
            .await
    }

    /// The user of organization `org` whose login is `email`; not found
    /// unless it is in it.
    pub(crate) async fn get_by_email(
        conn: &mut Conn,
        org: &OrgId,
        email: &str,
    ) -> QueryResult<User> {
        organization_user::table
            .inner_join(users::table)
            .filter(organization_user::org_id.eq(org))
            .filter(users::email.eq(email))
            .select(User::as_select())
            .first(conn)
            .await
    }

    /// Keeps the new person `user` is, in no organization yet
    /// ([`insert_member`]).
    ///
    /// # Errors
    ///
    /// A unique violation when its email is taken, in any organization.
    pub(crate) async fn insert(conn: &mut Conn, user: &User) -> QueryResult<()> {
        diesel::insert_into(users::table)
            .values((
                users::id.eq(&user.id),
                users::email.eq(&user.email),
                users::name.eq(&user.name),
                users::password_hash.eq(&user.password_hash),
                users::created_at.eq(user.created_at),
            ))
            .execute(conn)
            .await
            .map(drop)
    }

    /// Keeps `user` as a user of its organization: its scopes and its
    /// session secret there.
    ///
    /// # Errors
    ///
    /// A unique violation when it is in the organization already.
    pub(crate) async fn insert_member(conn: &mut Conn, user: &User) -> QueryResult<()> {
        diesel::insert_into(organization_user::table)
            .values((
                organization_user::org_id.eq(&user.org_id),
                organization_user::user_id.eq(&user.id),
                organization_user::scopes.eq(PackedScopes(user.scopes.clone())),
                organization_user::session_secret.eq(&user.session_secret),
            ))
            .execute(conn)
            .await
            .map(drop)
    }

    /// At most `page.limit` users of organization `org` with an id after
    /// `page.after`, by id.
    pub(crate) async fn find_page(
        conn: &mut Conn,
        org: &OrgId,
        page: Page<String>,
    ) -> QueryResult<Vec<User>> {
        organization_user::table
            .inner_join(users::table)
            .filter(organization_user::org_id.eq(org))
            .filter(organization_user::user_id.gt(page.after.unwrap_or_default()))
            .order(organization_user::user_id)
            .limit(page.limit)
            .select(User::as_select())
            .load(conn)
            .await
    }

    /// Sets user `id`'s scopes in organization `org`; how many (0: not in
    /// it).
    pub(crate) async fn update_scopes(
        conn: &mut Conn,
        org: &OrgId,
        id: &str,
        scopes: &Scopes,
    ) -> QueryResult<usize> {
        diesel::update(organization_user::table.find((org, id)))
            .set(organization_user::scopes.eq(PackedScopes(scopes.clone())))
            .execute(conn)
            .await
    }

    /// Sets user `id`'s `disabled_at` in organization `org` (`None`:
    /// enabled); how many.
    pub(crate) async fn update_disabled_at(
        conn: &mut Conn,
        org: &OrgId,
        id: &str,
        at: Option<i64>,
    ) -> QueryResult<usize> {
        diesel::update(organization_user::table.find((org, id)))
            .set(organization_user::disabled_at.eq(at))
            .execute(conn)
            .await
    }

    /// Sets user `id`'s password hash; how many. Its sessions are ended
    /// by [`invalidate_all`], in the same write.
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

    /// Invalidates every session user `id` and its keys issued in
    /// organization `org` up to `at` (Unix ms); how many. Never moves an
    /// existing `invalidated_at` backwards.
    pub(crate) async fn invalidate(
        conn: &mut Conn,
        org: &OrgId,
        id: &str,
        at: i64,
    ) -> QueryResult<usize> {
        use diesel::{
            dsl::case_when,
            sql_types::{BigInt, Nullable},
        };

        let later = case_when(
            organization_user::invalidated_at
                .is_null()
                .or(organization_user::invalidated_at.lt(at)),
            Some(at).into_sql::<Nullable<BigInt>>(),
        )
        .otherwise(organization_user::invalidated_at);
        diesel::update(organization_user::table.find((org, id)))
            .set(organization_user::invalidated_at.eq(later))
            .execute(conn)
            .await
    }

    /// Invalidates every session user `id` and its keys issued up to `at`
    /// (Unix ms) in every organization it is in; how many organizations.
    /// Never moves an existing `invalidated_at` backwards.
    pub(crate) async fn invalidate_all(conn: &mut Conn, id: &str, at: i64) -> QueryResult<usize> {
        use diesel::{
            dsl::case_when,
            sql_types::{BigInt, Nullable},
        };

        let later = case_when(
            organization_user::invalidated_at
                .is_null()
                .or(organization_user::invalidated_at.lt(at)),
            Some(at).into_sql::<Nullable<BigInt>>(),
        )
        .otherwise(organization_user::invalidated_at);
        diesel::update(organization_user::table)
            .filter(organization_user::user_id.eq(id))
            .set(organization_user::invalidated_at.eq(later))
            .execute(conn)
            .await
    }
}
