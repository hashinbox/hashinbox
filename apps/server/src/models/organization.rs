//! `organization`: one tenant of the server, matched on API requests by its
//! `domain` (or the catch-all `*` row on self-hosted installs). `config` holds
//! branding JSON.

use std::{borrow::Cow, fmt, str::FromStr};

use diesel::{deserialize::FromSqlRow, expression::AsExpression, prelude::*, sql_types::Text};
use error::ensure;

use super::{Json, schema::organization, wallet::is_tag};

/// The default organization seeded into every fresh database.
pub(crate) const DEFAULT: &str = "default";

/// The catch-all domain matched when no row matches the request host.
pub(crate) const CATCH_ALL: &str = "*";

/// An organization slug: 1 to 64 of `[a-z0-9-]`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, AsExpression, FromSqlRow)]
#[diesel(sql_type = Text)]
pub(crate) struct OrgId(String);

dsql::text!(OrgId);

impl OrgId {
    /// Checks `text` against the slug rule (`1..=64` of `[a-z0-9-]`).
    ///
    /// # Errors
    ///
    /// [`error::Kind::InvalidArgument`] when `text` is not a valid slug.
    pub(crate) fn parse(text: &str) -> error::Result<Self> {
        ensure!(
            is_tag(text),
            InvalidArgument,
            "an organization id is 1 to 64 of [a-z0-9-]: {text:?}"
        );
        Ok(Self(text.to_owned()))
    }

    /// The seeded default organization's id (`"default"`).
    pub(crate) fn default_org() -> Self {
        Self(DEFAULT.to_owned())
    }

    /// Whether this id is `"default"`.
    #[must_use]
    pub(crate) fn is_default(&self) -> bool {
        self.0 == DEFAULT
    }

    /// The slug text.
    #[must_use]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OrgId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Which rows a read takes where an organization's rows stand beside rows
/// that are no organization's: the log (`org_id`, none on the server's own
/// entries) and, in the stats, the blocks and transactions every
/// organization shares. Never an `Option` whose `None` reads everything: a
/// read says which.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Visibility {
    /// The organization's rows alone.
    Org(OrgId),
    /// The organization's rows and the server's own.
    OrgAndSystem(OrgId),
}

impl Visibility {
    /// What a request of `org` reads: the default organization, which runs
    /// the server, its own rows and the server's; any other, its own alone.
    #[must_use]
    pub(crate) fn for_request(org: OrgId) -> Self {
        if org.is_default() {
            Self::OrgAndSystem(org)
        } else {
            Self::Org(org)
        }
    }

    /// The organization reading.
    #[must_use]
    pub(crate) const fn org(&self) -> &OrgId {
        match self {
            Self::Org(org) | Self::OrgAndSystem(org) => org,
        }
    }

    /// Whether it reads a row of `owner` (`None`: the server's own), as the
    /// statements it filters do.
    #[must_use]
    pub(crate) fn allows(&self, owner: Option<&OrgId>) -> bool {
        match (self, owner) {
            (Self::Org(org) | Self::OrgAndSystem(org), Some(owner)) => org == owner,
            (Self::OrgAndSystem(_), None) => true,
            (Self::Org(_), None) => false,
        }
    }
}

impl FromStr for OrgId {
    type Err = error::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

/// Normalizes a parsed authority's host for domain lookup: strips one trailing
/// dot, refuses empty or `*`, and lowercases ASCII letters only when needed.
#[must_use]
pub(crate) fn normalize_host(host: &str) -> Option<Cow<'_, str>> {
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() || host == CATCH_ALL {
        return None;
    }
    if host.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Some(Cow::Owned(host.to_ascii_lowercase()))
    } else {
        Some(Cow::Borrowed(host))
    }
}

/// One tenant row in `organization`.
#[derive(Clone, Debug, PartialEq, Eq, Queryable, Selectable, Insertable)]
#[diesel(table_name = organization, check_for_backend(dsql::Backend))]
pub(crate) struct Organization {
    /// Its slug (`"default"`, `"upcomers"`, …).
    pub(crate) id: OrgId,
    /// Its matched host, or `"*"` for the catch-all fallback row.
    pub(crate) domain: String,
    /// Branding JSON (`{}` by default).
    #[allow(dead_code, reason = "kept with the row; no route reads it yet")]
    pub(crate) config: Json<serde_json::Value>,
    /// Unix ms when created; `0` for the seeded default row.
    #[allow(dead_code, reason = "kept with the row; no route reads it yet")]
    pub(crate) created_at: i64,
}

impl Organization {
    /// Picks the exact match for `host` from `rows` when present, otherwise
    /// the catch-all row (`*`), if any.
    #[must_use]
    pub(crate) fn pick(mut rows: Vec<Self>, host: Option<&str>) -> Option<Self> {
        let target = host
            .and_then(|host| rows.iter().position(|org| org.domain == host))
            .or_else(|| rows.iter().position(|org| org.domain == CATCH_ALL))?;
        Some(rows.swap_remove(target))
    }
}

/// `organization` statements.
pub(crate) mod db {
    use dsql::{Conn, prelude::*};

    use super::{Organization, organization};

    /// The organizations whose `domain` is in `domains`.
    pub(crate) async fn find_by_domains(
        conn: &mut Conn,
        domains: &[&str],
    ) -> QueryResult<Vec<Organization>> {
        organization::table
            .filter(organization::domain.eq_any(domains))
            .select(Organization::as_select())
            .load(conn)
            .await
    }

    /// Inserts `org`.
    #[cfg(test)]
    pub(crate) async fn insert(conn: &mut Conn, org: &Organization) -> QueryResult<usize> {
        diesel::insert_into(organization::table)
            .values(org)
            .execute(conn)
            .await
    }

    /// Updates `id`'s matched `domain`; how many rows changed (0 or 1).
    #[cfg(test)]
    pub(crate) async fn update_domain(
        conn: &mut Conn,
        id: &super::OrgId,
        domain: &str,
    ) -> QueryResult<usize> {
        diesel::update(organization::table.find(id))
            .set(organization::domain.eq(domain))
            .execute(conn)
            .await
    }

    /// Deletes organization `id`; how many rows went (0 or 1).
    #[cfg(test)]
    pub(crate) async fn delete(conn: &mut Conn, id: &super::OrgId) -> QueryResult<usize> {
        diesel::delete(organization::table.find(id))
            .execute(conn)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use serde_json::json;

    use super::{CATCH_ALL, Json, OrgId, Organization, normalize_host};

    fn org(id: &str, domain: &str) -> Organization {
        Organization {
            id: OrgId::parse(id).expect("valid org id"),
            domain: domain.to_owned(),
            config: Json(json!({})),
            created_at: 0,
        }
    }

    #[test]
    fn org_id_follows_slug_rule() {
        assert!(OrgId::default_org().is_default());
        for valid in ["a", "default", "upcomers", "org-1", &"a".repeat(64)] {
            let parsed = OrgId::parse(valid).expect("valid org id");
            assert_eq!(parsed.as_str(), valid);
        }
        for invalid in [
            "",
            "Default",
            "up.comers",
            "up_comers",
            "up comers",
            "*",
            &"a".repeat(65),
        ] {
            assert!(OrgId::parse(invalid).is_err(), "must reject {invalid:?}");
        }
    }

    #[test]
    fn normalize_host_strips_trailing_dot_and_lowercases() {
        assert!(matches!(
            normalize_host("upcomers.hashinbox.cloud"),
            Some(Cow::Borrowed("upcomers.hashinbox.cloud"))
        ));
        assert!(matches!(
            normalize_host("upcomers.hashinbox.cloud."),
            Some(Cow::Borrowed("upcomers.hashinbox.cloud"))
        ));
        assert!(matches!(
            normalize_host("hashinbox_app"),
            Some(Cow::Borrowed("hashinbox_app"))
        ));
        assert!(matches!(
            normalize_host("UPCOMERS.HASHINBOX.CLOUD."),
            Some(Cow::Owned(ref host)) if host == "upcomers.hashinbox.cloud"
        ));
        for rejected in ["", ".", "*", "*."] {
            assert_eq!(normalize_host(rejected), None, "must ignore {rejected:?}");
        }
    }

    #[test]
    fn pick_only_returns_exact_or_catch_all() {
        let exalted = org("exalted", "exalted.hashinbox.cloud");
        let upcomers = org("upcomers", "upcomers.hashinbox.cloud");
        let default = org("default", CATCH_ALL);

        assert_eq!(
            Organization::pick(vec![exalted.clone()], Some("upcomers.hashinbox.cloud")),
            None
        );
        assert_eq!(Organization::pick(vec![exalted.clone()], None), None);
        assert_eq!(
            Organization::pick(
                vec![exalted, default.clone()],
                Some("upcomers.hashinbox.cloud")
            ),
            Some(default.clone())
        );
        assert_eq!(
            Organization::pick(
                vec![default, upcomers.clone()],
                Some("upcomers.hashinbox.cloud")
            ),
            Some(upcomers)
        );
    }
}
