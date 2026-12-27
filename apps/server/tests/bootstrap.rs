//! `--config` (`usecase::bootstrap`): inline JSON or a file seeds an empty
//! database with the root user and settings, the passphrase then signing
//! in; a second start changes nothing; every bad config stops the start,
//! naming the field, never echoing the password or the words, and writes
//! nothing.

use crypto::mnemonic::Mnemonic;
use dsql::Page;
use error::ResultExt as _;
use serde_json::{Value, json};

use super::support::db::fresh;
use crate::{
    auth,
    db::Db,
    models::{organization::OrgId, organization_user, setting, user},
    usecase::{
        bootstrap::bootstrap,
        sessions::{self, Credential, Login},
    },
};

const EMAIL: &str = "ops@shop.io";
const PASSWORD: &str = "a secret password";

/// A preset of `EMAIL`, `PASSWORD`, `instance` and `words`.
fn preset(instance: &str, words: &str) -> Value {
    json!({
        "root": {"email": EMAIL, "name": "Ops", "password": PASSWORD,
            "recovery_passphrase": words},
        "settings": {"instance": instance},
    })
}

/// Whether `credential` signs in as `EMAIL`.
async fn signs_in(db: &Db, credential: Credential) -> bool {
    let login = Login {
        org: None,
        email: EMAIL.to_owned(),
        credential,
        totp: None,
        scopes: None,
        ttl: None,
    };
    sessions::login(db, login).await.is_ok()
}

/// The users kept and the default organization's `instance` setting.
async fn kept(db: &Db) -> (Option<user::User>, String) {
    let org = OrgId::default_org();
    let mut conn = db.conn().await.expect("a connection");
    dsql::read(&mut conn, async |tx| {
        Ok::<_, error::Error>((
            user::db::get_by_email(tx, EMAIL).await.optional()?,
            setting::instance(tx, &org).await?,
        ))
    })
    .await
    .expect("a read")
}

/// `config` seeds `db`: the root with every scope, `instance` "Shop", the
/// passphrase `words` and the password signing in.
async fn seeds(db: &Db, config: &str, words: &str) {
    assert!(bootstrap(db, Some(config)).await.expect("bootstrapped"));
    let (root, instance) = kept(db).await;
    let root = root.expect("the root user");
    assert_eq!(root.name, "Ops");
    assert_eq!(root.scopes, auth::everything());
    assert_eq!(instance, "Shop");
    let mut conn = db.conn().await.expect("a connection");
    let owned = organization_user::db::find_by_user(&mut conn, &root.id).await;
    let owned = owned.expect("a read").remove(0);
    assert_eq!(owned.id.as_str(), "default");
    assert_eq!(owned.scopes, auth::organization());
    assert!(signs_in(db, Credential::Password(PASSWORD.to_owned())).await);
    assert!(signs_in(db, Credential::Passphrase(words.to_owned())).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn inline_json_and_a_file_seed_the_root_and_settings() {
    let words = Mnemonic::generate().expect("words").to_string();
    let (db, _directory) = fresh().await;
    seeds(&db, &format!("  {}", preset("Shop", &words)), &words).await;

    let (db, directory) = fresh().await;
    let path = directory.path().join("bootstrap.json");
    std::fs::write(&path, preset("Shop", &words).to_string()).expect("written");
    seeds(&db, path.to_str().expect("a path"), &words).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_start_changes_nothing_and_no_config_nothing() {
    let words = Mnemonic::generate().expect("words").to_string();
    let (db, _directory) = fresh().await;
    assert!(!bootstrap(&db, None).await.expect("no config"));
    seeds(&db, &preset("Shop", &words).to_string(), &words).await;

    let other = Mnemonic::generate().expect("words").to_string();
    let mut changed = preset("Changed", &other);
    changed["root"]["password"] = json!("another password");
    for config in [changed.to_string(), "/no/such/file.json".to_owned()] {
        assert!(bootstrap(&db, Some(&config)).await.expect("skipped"));
    }
    let (_, instance) = kept(&db).await;
    assert_eq!(instance, "Shop");
    assert!(signs_in(&db, Credential::Passphrase(words)).await);
    assert!(!signs_in(&db, Credential::Passphrase(other)).await);
    let password = Credential::Password("another password".to_owned());
    assert!(!signs_in(&db, password).await);
    let page = Page {
        after: None,
        limit: 10,
    };
    let mut conn = db.conn().await.expect("a connection");
    let users = user::db::find_page(&mut conn, page).await.expect("a read");
    assert_eq!(users.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_config_stops_the_start_naming_the_field() {
    let words = Mnemonic::generate().expect("words").to_string();
    let good = preset("Shop", &words);
    let with = |pointer: &str, value: Value| {
        let mut config = good.clone();
        *config.pointer_mut(pointer).expect("a field") = value;
        config.to_string()
    };
    let mut unknown = good.clone();
    unknown["root"]["role"] = json!("admin");
    let mut top = good.clone();
    top["users"] = json!([]);
    let mut colour = good.clone();
    colour["settings"]["colour"] = json!("red");
    let abandon = ["abandon"; 12].join(" ");
    let cases = [
        ("/no/such/bootstrap.json".to_owned(), "config file"),
        (r#"{"root": {"email": "#.to_owned(), "config"),
        (unknown.to_string(), "`role`"),
        (top.to_string(), "`users`"),
        (with("/root/password", json!("seven77")), "password"),
        (with("/root/password", json!(12_345_678)), "root.password"),
        (with("/root/email", json!("nope")), "email"),
        (with("/settings/instance", json!("")), "settings.instance"),
        (with("/settings/instance", json!(5)), "settings.instance"),
        (colour.to_string(), "settings.colour"),
        (
            with("/root/recovery_passphrase", json!(abandon)),
            "recovery_passphrase",
        ),
        (
            with("/root/recovery_passphrase", json!(5)),
            "recovery_passphrase",
        ),
        (
            json!({"settings": {"instance": "Shop"}}).to_string(),
            "config root",
        ),
    ];
    for (config, field) in cases {
        let (db, _directory) = fresh().await;
        let error = bootstrap(&db, Some(&config)).await.err();
        let error = format!("{:#}", error.expect("refused"));
        assert!(error.contains(field), "{field}: {error}");
        for secret in [PASSWORD, &words, "seven77", "12345678", "abandon"] {
            assert!(!error.contains(secret), "{error}");
        }
        let (root, instance) = kept(&db).await;
        assert!(root.is_none() && instance == "hashinbox", "{error}");
    }
}
