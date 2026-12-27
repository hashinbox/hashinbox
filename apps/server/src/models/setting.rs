//! `setting`: an organization's settings, one row per key written; a key
//! with no row is its default. Every key is declared here, in code, by
//! `settings!`: its description, type, default, visibility (public or
//! private) and its check. A row's `public` mirrors the declaration on each
//! write and is never taken from a request.

use std::collections::BTreeMap;

use diesel::prelude::*;
use dsql::Conn;
use error::{Context as _, Kind, ResultExt as _, Wrap as _};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{organization::OrgId, schema::setting};
use error::Error;

/// Declares the settings, each as
///
/// ```text
/// /// Its description (every doc line, joined).
/// name: Type = default, public | private, valid = |value: &Type| -> bool,
/// ```
///
/// and generates, from them:
/// - `name(conn, org)`: the key's typed value in organization `org`, its
///   default when no row is kept (the doc comment is the function's);
/// - [`writable`]: a key's JSON value parsed into its type, reading
///   nothing; an unknown key or a wrong type is
///   [`Error::invalid_argument`]; [`write`] keeps it;
/// - [`Setting::validate`]: its value checked by its key's `valid`, a
///   failed check [`Error::invalid_argument`];
/// - [`list`]: every key of an organization, as a [`Setting`].
///
/// `Type` is (de)serialized by serde. `public` means its value may be sent
/// in any response, to anyone (`GET /api/org`); `private`, only to a
/// caller holding `settings:read`. A key's name must not be `write`, `writable`,
/// `list` or `public`, nor a statement's (`get`, `find_all`, `delete`,
/// `upsert`).
macro_rules! settings {
    (@visibility public) => { Visibility::Public };
    (@visibility private) => { Visibility::Private };
    (
        $(
            $(#[doc = $doc:literal])+
            $key:ident: $type:ty = $default:expr, $visibility:ident, valid = $valid:expr
        ),+ $(,)?
    ) => {
        $(
            $(#[doc = $doc])+
            ///
            /// Its default when no row is kept.
            ///
            /// # Errors
            ///
            /// The read, or a kept value that is not its type.
            #[allow(dead_code, reason = "a reader is there for each key, used or not")]
            pub(crate) async fn $key(conn: &mut Conn, org: &OrgId) -> error::Result<$type> {
                let kept =
                    error::ResultExt::optional(db::get(conn, org, stringify!($key)).await)?;
                value_of(stringify!($key), kept.as_deref(), || $default)
            }
        )+

        /// The setting `value` makes `key`, once it parses as the key's
        /// type, unchecked ([`Setting::validate`]): what `PUT
        /// /api/org/settings/{key}` and the bootstrap write ([`write`]). Reads
        /// nothing.
        ///
        /// # Errors
        ///
        /// [`Error::invalid_argument`] for an unknown key or a wrong type.
        pub(crate) fn writable(key: &str, value: Value) -> Result<Setting, Error> {
            $(
                if key == stringify!($key) {
                    let description = description(&[$($doc),+]);
                    let typed: $type = typed(key, stringify!($type), value)?;
                    let visibility = settings!(@visibility $visibility);
                    return Ok(Setting {
                        key: key.to_owned(),
                        value: serde_json::to_value(&typed).wrap(Kind::Internal)?,
                        default: serde_json::to_value::<$type>($default).wrap(Kind::Internal)?,
                        public: visibility == Visibility::Public,
                        description,
                        type_name: stringify!($type).to_owned(),
                    });
                }
            )+
            Err(Error::invalid_argument(format!("no setting {key}")))
        }

        impl Setting {
            /// Checks its value by its key's check, reading nothing.
            ///
            /// # Errors
            ///
            /// [`Error::invalid_argument`] for an unknown key, a wrong type or
            /// a failed check.
            pub(crate) fn validate(&self) -> Result<(), Error> {
                let key = self.key.as_str();
                $(
                    if key == stringify!($key) {
                        let description = description(&[$($doc),+]);
                        let typed: $type = typed(key, stringify!($type), self.value.clone())?;
                        let valid: fn(&$type) -> bool = $valid;
                        error::ensure!(
                            valid(&typed),
                            Error::invalid_argument(format!(
                                "setting {key}: the value is refused. {description}"
                            ))
                            .field("value", "refused by the setting's check")
                        );
                        return Ok(());
                    }
                )+
                Err(Error::invalid_argument(format!("no setting {key}")))
            }
        }

        /// Every key of organization `org`, in declaration order, with its
        /// value (its default when no row is kept); one read.
        ///
        /// # Errors
        ///
        /// The read, or a kept value that is not its key's type.
        pub(crate) async fn list(conn: &mut Conn, org: &OrgId) -> error::Result<Vec<Setting>> {
            let kept = db::find_all(conn, org).await?;
            Ok(vec![$({
                let (key, visibility) = (stringify!($key), settings!(@visibility $visibility));
                let description = description(&[$($doc),+]);
                let kept = kept.get(key).map(String::as_str);
                Setting {
                    key: key.to_owned(),
                    value: serde_json::to_value(value_of::<$type>(key, kept, || $default)?)
                        .wrap(Kind::Internal)?,
                    default: serde_json::to_value::<$type>($default).wrap(Kind::Internal)?,
                    public: visibility == Visibility::Public,
                    description,
                    type_name: stringify!($type).to_owned(),
                }
            },)+])
        }
    };
}

/// Keeps `setting` (from [`writable`], validated) as organization `org`'s at `now` (Unix ms); a `null` value drops its row:
/// the key reads its default again.
///
/// # Errors
///
/// The store.
pub(crate) async fn write(
    conn: &mut Conn,
    org: &OrgId,
    setting: &Setting,
    now: i64,
) -> Result<(), Error> {
    if setting.value.is_null() {
        db::delete(conn, org, &setting.key).await?;
        return Ok(());
    }
    let value = setting.value.to_string();
    db::upsert(conn, org, &setting.key, &value, setting.public, now).await?;
    Ok(())
}

/// Organization `org`'s public settings' values, by key (the default when
/// never written).
///
/// # Errors
///
/// The store.
pub(crate) async fn public(conn: &mut Conn, org: &OrgId) -> Result<BTreeMap<String, Value>, Error> {
    let settings = list(conn, org).await?.into_iter();
    let public = settings.filter(|setting| setting.public);
    Ok(public.map(|setting| (setting.key, setting.value)).collect())
}

settings! {
    /// The instance's name: shown in the top-left corner of the dashboard and its page title.
    instance: String = "hashinbox".to_owned(), public, valid = |name: &String| (1..=64).contains(&name.chars().count()),
}

/// `value` as `key`'s type (named `type_name`).
///
/// # Errors
///
/// [`Error::invalid_argument`] on field `value` for a wrong type.
fn typed<T: DeserializeOwned>(key: &str, type_name: &str, value: Value) -> Result<T, Error> {
    serde_json::from_value(value)
        .wrap(Kind::InvalidArgument)
        .context(format_args!("setting {key} must be a {type_name}"))
        .field("value", format!("not a {type_name}"))
}

/// Who may see a setting's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visibility {
    /// Anyone, in any response (`GET /api/org`).
    Public,
    /// A caller holding `settings:read`.
    #[allow(dead_code, reason = "no private setting is declared yet")]
    Private,
}

/// A setting as listed: its key, value, default and declaration.
#[derive(Clone, Debug, PartialEq, Serialize, utoipa::ToSchema)]
pub(crate) struct Setting {
    /// Its name: `instance`.
    pub(crate) key: String,
    /// Its value, JSON of its type; the default when never written.
    pub(crate) value: Value,
    /// Its default, JSON of its type.
    pub(crate) default: Value,
    /// Whether its value may be sent in any response, to anyone.
    pub(crate) public: bool,
    /// What it is for: its declaration's doc comment.
    pub(crate) description: String,
    /// Its Rust type, as declared: `String`.
    #[serde(rename = "type")]
    pub(crate) type_name: String,
}

/// A declaration's doc lines, joined by spaces.
fn description(lines: &[&str]) -> String {
    let lines = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty());
    lines.collect::<Vec<_>>().join(" ")
}

/// `kept` (key `key`'s stored JSON) as its type; `default()` when `None`.
///
/// # Errors
///
/// When the kept JSON is not that type.
fn value_of<T: DeserializeOwned>(
    key: &str,
    kept: Option<&str>,
    default: impl FnOnce() -> T,
) -> error::Result<T> {
    use error::Context as _;
    kept.map_or_else(
        || Ok(default()),
        |kept| {
            serde_json::from_str(kept)
                .wrap(error::Kind::Internal)
                .with_context(|| format!("kept setting {key} is not its type"))
        },
    )
}

/// The `setting` table's statements.
pub(crate) mod db {
    #[allow(clippy::wildcard_imports, reason = "the model file's own items")]
    use super::*;
    use diesel::upsert::excluded;
    use dsql::{Conn, prelude::RunQueryDsl};

    /// Organization `org`'s kept JSON of key `key`; not found unless written.
    pub(crate) async fn get(conn: &mut Conn, org: &OrgId, key: &str) -> QueryResult<String> {
        setting::table
            .find((org, key))
            .select(setting::value)
            .first(conn)
            .await
    }

    /// Organization `org`'s every kept JSON, by key.
    pub(crate) async fn find_all(
        conn: &mut Conn,
        org: &OrgId,
    ) -> QueryResult<BTreeMap<String, String>> {
        let rows = setting::table
            .filter(setting::org_id.eq(org))
            .select((setting::key, setting::value))
            .load::<(String, String)>(conn)
            .await?;
        Ok(rows.into_iter().collect())
    }

    /// Drops organization `org`'s row of key `key` (its default again):
    /// whether one was kept.
    pub(crate) async fn delete(conn: &mut Conn, org: &OrgId, key: &str) -> QueryResult<bool> {
        diesel::delete(setting::table.find((org, key)))
            .execute(conn)
            .await
            .map(|deleted| deleted == 1)
    }

    /// Keeps `value` (JSON) as organization `org`'s key `key` at `now` (Unix
    /// ms), `public` as declared; replaces the row when there is one.
    pub(crate) async fn upsert(
        conn: &mut Conn,
        org: &OrgId,
        key: &str,
        value: &str,
        public: bool,
        now: i64,
    ) -> QueryResult<()> {
        diesel::insert_into(setting::table)
            .values((
                setting::org_id.eq(org),
                setting::key.eq(key),
                setting::value.eq(value),
                setting::public.eq(public),
                setting::updated_at.eq(now),
            ))
            .on_conflict((setting::org_id, setting::key))
            .do_update()
            .set((
                setting::value.eq(excluded(setting::value)),
                setting::public.eq(excluded(setting::public)),
                setting::updated_at.eq(excluded(setting::updated_at)),
            ))
            .execute(conn)
            .await
            .map(drop)
    }
}
