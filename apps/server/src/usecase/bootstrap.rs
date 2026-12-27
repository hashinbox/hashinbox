//! The preset an empty database is seeded with (`--config`,
//! `HASHINBOX_CONFIG`): the root user (its recovery passphrase
//! too, if it has one) and the default organization's settings, in one write, each checked and stored as `POST /api/org/users` and
//! `PUT /api/org/settings/{key}` do. Once a user exists it is not read. Its
//! content is never logged; its errors name the field, never the password
//! or the words.

use std::collections::BTreeMap;

use error::{Context as _, Kind, Wrap as _, bail};
use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::Value;

use super::{
    now,
    users::{self, NewUser},
};
use crate::{
    auth,
    db::Db,
    events,
    models::{organization::OrgId, setting, user},
};

/// The preset: `{"root": {…}, "settings": {…}}`, both optional.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// The root user, as `POST /api/org/users` takes it.
    #[serde(default)]
    root: Option<Root>,
    /// Values by key, as `PUT /api/org/settings/{key}` takes each.
    #[serde(default)]
    settings: BTreeMap<String, Value>,
}

/// The root user asked for.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Root {
    email: String,
    name: String,
    password: Secret,
    /// Its recovery passphrase, 12 BIP39 words.
    #[serde(default)]
    recovery_passphrase: Option<Secret>,
}

/// A string whose wrong type is refused without echoing the value.
struct Secret(String);

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::String(text) => Ok(Self(text)),
            _ => Err(D::Error::custom("must be a string")),
        }
    }
}

impl Config {
    /// `text` as a preset: inline JSON when it starts with `{` (trimmed),
    /// else a JSON file's path.
    fn parse(text: &str) -> error::Result<Self> {
        let text = text.trim();
        let json = if text.starts_with('{') {
            text.to_owned()
        } else {
            std::fs::read_to_string(text)
                .wrap(Kind::InvalidArgument)
                .with_context(|| format!("config file {text}"))?
        };
        let mut json = serde_json::Deserializer::from_str(&json);
        serde_path_to_error::deserialize(&mut json)
            .wrap(Kind::InvalidArgument)
            .context("config")
    }
}

/// Whether there is a user, once `config`
/// (`--config`'s text) has seeded an empty database: its root created and
/// its settings kept in one write, logged. With a user, `config` is not
/// read; without `config`, nothing changes.
///
/// # Errors
///
/// Any problem with `config`, naming the field; nothing is written then.
/// A config with no `root` while no user exists. The store.
pub(crate) async fn bootstrap(db: &Db, config: Option<&str>) -> error::Result<bool> {
    let exists = user::db::any(&mut *db.conn().await?).await?;
    let Some(config) = config else {
        return Ok(exists);
    };
    if exists {
        return Ok(true);
    }
    let Config { root, settings } = Config::parse(config)?;
    let Some(root) = root else {
        bail!(
            InvalidArgument,
            "config root: needed while no user exists (settings alone are not applied)"
        );
    };
    let new = NewUser {
        recovery: root.recovery_passphrase.map(|words| words.0),
        ..NewUser::new(&root.email, &root.name, Some(root.password.0), None)
    };
    new.validate().context("config root")?;
    let root = users::user_of(new, auth::everything())
        .await
        .context("config root")?;
    let keys: Vec<String> = settings.keys().cloned().collect();
    let mut written = Vec::with_capacity(settings.len());
    for (key, value) in settings {
        let context = || format!("config settings.{key}");
        let setting = setting::writable(&key, value).with_context(context)?;
        setting.validate().with_context(context)?;
        written.push(setting);
    }
    let (org, at) = (OrgId::default_org(), now());
    let mut conn = db.conn().await?;
    dsql::begin(&mut conn, async |tx| {
        users::insert_root(tx, &root, org.clone())
            .await
            .context("config root")?;
        for written in &written {
            setting::write(tx, &org, written, at)
                .await
                .with_context(|| format!("config settings.{}", written.key))?;
        }
        Ok::<_, error::Error>(())
    })
    .await?;
    let settings = if keys.is_empty() {
        "none".to_owned()
    } else {
        keys.join(", ")
    };
    tracing::info!(target: events::APP_BOOTSTRAP, email = root.email, settings);
    Ok(true)
}
