//! `organization`: the owner of everything below but the market's rows and
//! people. A request names one with `X-Org` (`api::middleware::OrgMiddleware`).

use std::{fmt, str::FromStr};

use diesel::{deserialize::FromSqlRow, expression::AsExpression, prelude::*, sql_types::Text};
use error::ensure;

use super::schema::organization;

/// The organization seeded into every fresh database: a self-hosted
/// install's only one.
pub(crate) const DEFAULT: &str = "default";

/// An organization's id, also its subdomain: 1 to 63 of `[a-z0-9-]`, no
/// `-` first or last.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    AsExpression,
    FromSqlRow,
    serde::Serialize,
    serde::Deserialize,
)]
#[diesel(sql_type = Text)]
#[serde(try_from = "String")]
pub(crate) struct OrgId(String);

dsql::text!(OrgId);

impl OrgId {
    /// `text` as an id.
    ///
    /// # Errors
    ///
    /// [`error::Kind::InvalidArgument`] when it is none.
    pub(crate) fn parse(text: &str) -> error::Result<Self> {
        let known = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
        ensure!(
            (1..=63).contains(&text.len())
                && text.bytes().all(known)
                && !text.starts_with('-')
                && !text.ends_with('-'),
            InvalidArgument,
            "an organization id is 1 to 63 of [a-z0-9-], no `-` first or last: {text:?}"
        );
        Ok(Self(text.to_owned()))
    }

    /// The seeded organization's id (`"default"`).
    pub(crate) fn default_org() -> Self {
        Self(DEFAULT.to_owned())
    }

    /// The id's text.
    #[must_use]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for OrgId {
    type Err = error::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl TryFrom<String> for OrgId {
    type Error = error::Error;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text)
    }
}

impl fmt::Display for OrgId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Whose rows a read takes. Never an `Option` whose `None` reads everything:
/// a read says which.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Rows {
    /// One organization's: every `/api/org` route.
    Of(OrgId),
    /// The server's own, no organization's: `?org=none`.
    Server,
    /// Every one: `/api/logs`, `/api/jobs`, `/api/stats`.
    All,
}

impl Rows {
    /// Whether it takes a row of `owner` (`None`: the server's own), as
    /// [`rows_of`] does.
    #[must_use]
    pub(crate) fn takes(&self, owner: Option<&OrgId>) -> bool {
        match self {
            Self::Of(org) => owner == Some(org),
            Self::Server => owner.is_none(),
            Self::All => true,
        }
    }
}

/// `$query`, boxed, on the rows `$rows` (a `&Rows`) takes, by the
/// organization in their column `$org_id`.
macro_rules! rows_of {
    ($query:expr, $org_id:expr, $rows:expr) => {{
        let query = $query.into_boxed();
        match $rows {
            $crate::models::Rows::Of(org) => query.filter($org_id.eq(org)),
            $crate::models::Rows::Server => query.filter($org_id.is_null()),
            $crate::models::Rows::All => query,
        }
    }};
}
pub(crate) use rows_of;

/// One `organization` row.
#[derive(Clone, Debug, PartialEq, Eq, Queryable, Selectable, Insertable)]
#[diesel(table_name = organization, check_for_backend(dsql::Backend))]
pub(crate) struct Organization {
    /// Its id; never changes.
    pub(crate) id: OrgId,
    /// Its name, as shown.
    pub(crate) name: String,
    /// Unix ms; `0` for the seeded one.
    #[allow(dead_code, reason = "kept with the row; no route shows it")]
    pub(crate) created_at: i64,
}

/// `organization` statements.
pub(crate) mod db {
    use dsql::{Conn, prelude::*};

    use super::{OrgId, Organization, organization};

    /// Organization `id`.
    pub(crate) async fn get(conn: &mut Conn, id: &OrgId) -> QueryResult<Organization> {
        organization::table
            .find(id)
            .select(Organization::as_select())
            .first(conn)
            .await
    }

    /// Every organization's id, in order.
    pub(crate) async fn find_ids(conn: &mut Conn) -> QueryResult<Vec<OrgId>> {
        organization::table
            .select(organization::id)
            .order(organization::id)
            .load(conn)
            .await
    }

    /// Inserts `org`. Its networks, assets and nodes are made with it, by the
    /// schema (`init.sql`'s `organization_networks_made`).
    #[cfg(test)]
    pub(crate) async fn insert(conn: &mut Conn, org: &Organization) -> QueryResult<usize> {
        diesel::insert_into(organization::table)
            .values(org)
            .execute(conn)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::OrgId;

    #[test]
    fn an_org_id_is_a_subdomain() {
        for valid in ["a", "default", "upcomers", "org-1", &"a".repeat(63)] {
            assert_eq!(OrgId::parse(valid).expect("an id").as_str(), valid);
        }
        for invalid in [
            "",
            "Default",
            "up.comers",
            "up_comers",
            "up comers",
            "-a",
            "a-",
            "*",
            &"a".repeat(64),
        ] {
            assert!(OrgId::parse(invalid).is_err(), "must reject {invalid:?}");
        }
    }
}
