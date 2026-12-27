//! `organization_user`: a user in one organization, and what they may do
//! there besides their own scopes (`models::user`).

use diesel::prelude::*;
use scope::Scopes;
use serde::Serialize;

use super::{
    User,
    json::{PackedScopes, serialize_packed},
    organization::OrgId,
    schema::{organization, organization_user, users},
    user::UserId,
};

/// One `organization_user` row.
#[derive(Clone, Debug, Queryable, Selectable)]
#[diesel(table_name = organization_user)]
pub(crate) struct OrganizationUser {
    /// The organization.
    pub(crate) org_id: OrgId,
    /// The user in it.
    pub(crate) user_id: UserId,
    /// What they may do there: `com.hashinbox.org` or below.
    #[diesel(deserialize_as = PackedScopes)]
    pub(crate) scopes: Scopes,
    /// Unix ms they were disabled there: as if not in it.
    pub(crate) disabled_at: Option<i64>,
    /// Unix ms they were added.
    pub(crate) created_at: i64,
}

/// A user as their organization lists them: the person, and what they may do there.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[schema(as = OrgUser)]
pub(crate) struct Listed {
    /// The user's id, a uuid v7.
    id: UserId,
    /// Their login, unique.
    email: String,
    /// Their name, as shown.
    name: String,
    /// Whether they have a password.
    login: bool,
    /// What they may do in this organization, packed in JSON
    /// (`{"com.hashinbox": "org.wallets:read"}`); `com.hashinbox.org` or
    /// below.
    #[serde(serialize_with = "serialize_packed")]
    #[schema(value_type = std::collections::BTreeMap<String, scope::Group>)]
    scopes: Scopes,
    /// Unix ms they were added.
    created_at: i64,
    /// Unix ms they were disabled in this organization: they and their keys
    /// refused there.
    disabled_at: Option<i64>,
}

impl Listed {
    /// `row`, who is `user`.
    pub(crate) fn new(user: User, row: OrganizationUser) -> Self {
        Self {
            id: user.id,
            email: user.email,
            name: user.name,
            login: user.password_hash.is_some(),
            scopes: row.scopes,
            created_at: row.created_at,
            disabled_at: row.disabled_at,
        }
    }
}

/// A page's key: the user's id.
impl dsql::Keyed for Listed {
    type Key = String;

    fn key(&self) -> String {
        self.id.clone()
    }
}

/// An organization a user is in.
#[derive(Clone, Debug, Queryable, Serialize, utoipa::ToSchema)]
pub(crate) struct UserOrganization {
    /// The organization's id.
    #[schema(value_type = String)]
    pub(crate) id: OrgId,
    /// Its name.
    pub(crate) name: String,
    /// What the user may do there besides their own scopes, packed.
    #[diesel(deserialize_as = PackedScopes)]
    #[serde(serialize_with = "serialize_packed")]
    #[schema(value_type = std::collections::BTreeMap<String, scope::Group>)]
    pub(crate) scopes: Scopes,
}

/// The `organization_user` table's statements.
pub(crate) mod db {
    #[allow(clippy::wildcard_imports, reason = "the model file's own items")]
    use super::*;
    use dsql::{Conn, Page, prelude::RunQueryDsl};

    /// User `id` in organization `org`; not found unless in it.
    pub(crate) async fn get(conn: &mut Conn, org: &OrgId, id: &str) -> QueryResult<Listed> {
        organization_user::table
            .find((org, id))
            .inner_join(users::table)
            .select((User::as_select(), OrganizationUser::as_select()))
            .first(conn)
            .await
            .map(|(user, row)| Listed::new(user, row))
    }

    /// Keeps `row`.
    ///
    /// # Errors
    ///
    /// A unique violation when they are in the organization already.
    pub(crate) async fn insert(conn: &mut Conn, row: &OrganizationUser) -> QueryResult<()> {
        diesel::insert_into(organization_user::table)
            .values((
                organization_user::org_id.eq(&row.org_id),
                organization_user::user_id.eq(&row.user_id),
                organization_user::scopes.eq(PackedScopes(row.scopes.clone())),
                organization_user::created_at.eq(row.created_at),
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
    ) -> QueryResult<Vec<Listed>> {
        let rows = organization_user::table
            .inner_join(users::table)
            .filter(organization_user::org_id.eq(org))
            .filter(organization_user::user_id.gt(page.after.unwrap_or_default()))
            .order(organization_user::user_id)
            .limit(page.limit)
            .select((User::as_select(), OrganizationUser::as_select()))
            .load(conn)
            .await?;
        let listed = rows.into_iter().map(|(user, row)| Listed::new(user, row));
        Ok(listed.collect())
    }

    /// The organizations user `id` is in and not disabled in, by id.
    pub(crate) async fn find_by_user(
        conn: &mut Conn,
        id: &str,
    ) -> QueryResult<Vec<UserOrganization>> {
        organization_user::table
            .inner_join(organization::table)
            .filter(organization_user::user_id.eq(id))
            .filter(organization_user::disabled_at.is_null())
            .order(organization::id)
            .select((
                organization::id,
                organization::name,
                organization_user::scopes,
            ))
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
}
