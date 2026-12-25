//! Organizations: `organization` schema checks, domain lookup, `OrgMiddleware`
//! host matching (RFC 9112 authority-first order), and infrastructure route
//! exemption (`/health`, `/openapi.json`); settings and the recovery
//! passphrase kept per organization; a user in several organizations, its
//! scopes, its sessions, its logins and its keys each organization's own; a
//! wallet, with its tags, sends, indexes and legs, its organization's alone,
//! and of a shared transaction each organization its own legs; a trigger and
//! its runs, named by a slug that is each organization's own; a log entry
//! its organization's to read, the server's own the default one's; the
//! stats what each organization keeps; a payment's job its sender's
//! organization's, the server's jobs the default one's.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Body,
    http::{Method, Request, StatusCode, header::AUTHORIZATION},
    routing::get,
};
use crypto::{mnemonic::Mnemonic, totp};
use dsql::prelude::SimpleAsyncConnection as _;
use error::ResultExt as _;
use http_body_util::BodyExt as _;
use httpio::middleware::Middleware as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::support::{
    ROOT_EMAIL, ROOT_PASSWORD,
    db::{fresh, seeded},
    scripted::{Script, container, network},
};
use crate::{
    api::{self, AppState, middleware::OrgMiddleware},
    models::{
        Client, Json as DbJson, Log, LogFilter, Organization, Session, User, Visibility, log,
        organization::{self, CATCH_ALL, OrgId},
        session::{Claimed, SessionId},
        setting, user, user_2fa, user_key, wallet_index,
    },
    usecase::{
        sessions::reason,
        users::{self, NewUser},
    },
};

/// The host of organization `a` ([`two_orgs`]).
const A_HOST: &str = "a.hashinbox.cloud";
/// The host of organization `b`.
const B_HOST: &str = "b.hashinbox.cloud";
/// The password [`member`] gives a user.
const PASSWORD: &str = "a long password";

/// Builds `AppState` and `api::router` over a seeded database.
async fn app() -> (Router, Arc<AppState>, tempfile::TempDir) {
    let (_, db, directory) = seeded().await;
    let state = Arc::new(AppState {
        container: container(&db, Arc::new(Script::default())),
        db: db.clone(),
        queue: crate::usecase::tasks::queue(db.clone()),
        actions: Arc::new(crate::usecase::workers::trigger::actions::registry()),
        logs: crate::usecase::logs::feed(),
        candles: Default::default(),
        chains: Default::default(),
        root_exists: Default::default(),
        stream: Default::default(),
    });
    let router = api::router(state.clone());
    (router, state, directory)
}

/// Inserts an organization row for tests.
async fn insert_org(db: &crate::db::Db, id: &str, domain: &str) {
    let org = Organization {
        id: OrgId::parse(id).expect("valid org id"),
        domain: domain.to_owned(),
        config: DbJson(json!({"brand": id})),
        created_at: 1_700_000_000_000,
    };
    dsql::with_conn(db, async |c| organization::db::insert(c, &org).await)
        .await
        .expect("insert organization");
}

/// Sends `request` through `router` and collects its status and JSON body.
async fn send(router: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = router.clone().oneshot(request).await.expect("a response");
    let status = response.status();
    let bytes = response.into_body().collect().await.expect("a body");
    let body = serde_json::from_slice(&bytes.to_bytes()).unwrap_or(Value::Null);
    (status, body)
}

/// `method uri` through `router` with `host` as `Host`, `token` as the
/// bearer, `totp` as `X-Totp` and `body`: its status and JSON body.
async fn call_totp(
    router: &Router,
    (method, uri): (Method, &str),
    host: Option<&str>,
    token: Option<&str>,
    totp: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(host) = host {
        request = request.header("host", host);
    }
    if let Some(token) = token {
        request = request.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(totp) = totp {
        request = request.header("x-totp", totp);
    }
    let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    send(router, request.body(body).expect("a request")).await
}

/// `method uri` through `router` with `host` as `Host`, `token` as the
/// bearer and `body`: its status and JSON body.
async fn call(
    router: &Router,
    uri: (Method, &str),
    host: Option<&str>,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    call_totp(router, uri, host, token, None, body).await
}

/// Writes organization `org`'s `instance` setting as `name`, through the
/// model.
async fn name_org(db: &crate::db::Db, org: &OrgId, name: &str) {
    let written = setting::writable("instance", json!(name)).expect("a setting");
    dsql::with_conn(db, async |c| setting::write(c, org, &written, 1).await)
        .await
        .expect("written");
}

/// Organizations `a` (on [`A_HOST`]) and `b` (on [`B_HOST`]), kept beside the
/// seeded default one: their ids.
async fn two_orgs(db: &crate::db::Db) -> (OrgId, OrgId) {
    insert_org(db, "a", A_HOST).await;
    insert_org(db, "b", B_HOST).await;
    let id = |id: &str| OrgId::parse(id).expect("valid org id");
    (id("a"), id("b"))
}

/// A new user of organization `org` holding `scopes` there, its password
/// [`PASSWORD`], kept as `POST /v1/users` keeps one.
async fn member(db: &crate::db::Db, org: &OrgId, email: &str, scopes: &str) -> User {
    let new = NewUser::new(email, email, Some(PASSWORD.to_owned()), None);
    let scopes = scopes.parse().expect("scopes");
    let user = users::user_of(new, scopes, org.clone())
        .await
        .expect("a user");
    dsql::with_conn(db, async |c| {
        dsql::begin(c, async |tx| users::insert(tx, &user, false).await).await
    })
    .await
    .expect("a new user");
    user
}

/// `user` put in organization `org` too, holding `scopes` there: no route
/// does it yet.
async fn join(db: &crate::db::Db, org: &OrgId, user: &User, scopes: &str) -> User {
    let member = User {
        org_id: org.clone(),
        scopes: scopes.parse().expect("scopes"),
        session_secret: crypto::random::<32>().expect("random").to_vec(),
        invalidated_at: None,
        disabled_at: None,
        ..user.clone()
    };
    dsql::with_conn(db, async |c| user::db::insert_member(c, &member).await)
        .await
        .expect("a member");
    member
}

/// `scopes` (space-separated) as JSON shows them: packed.
fn packed(scopes: &str) -> Value {
    let scopes: scope::Scopes = scopes.parse().expect("scopes");
    json!(scopes.pack())
}

/// A login of `email` with [`PASSWORD`] on `host`: its status and body.
async fn login(router: &Router, host: Option<&str>, email: &str) -> (StatusCode, Value) {
    let body = json!({"email": email, "password": PASSWORD});
    call(
        router,
        (Method::POST, "/v1/session"),
        host,
        None,
        Some(body),
    )
    .await
}

/// The session `email` logs in with on `host`.
async fn session(router: &Router, host: Option<&str>, email: &str) -> String {
    let (status, body) = login(router, host, email).await;
    assert_eq!(status, StatusCode::CREATED, "{email} on {host:?}: {body}");
    body["token"].as_str().expect("a token").to_owned()
}

/// A session key `id` signs with `secret` (its `his/…` text), holding
/// `scopes`, as a client of the key makes one.
fn key_session_with(id: &str, secret: &str, scopes: &str) -> String {
    let client = Client::Key(id.to_owned());
    let scopes = scopes.parse().expect("scopes");
    let id = SessionId::new().expect("an id");
    let now = crate::usecase::now().div_euclid(1000);
    Claimed::new(client, id, None, scopes, now, 600).to_jwt(secret.as_bytes())
}

/// A session key `id` signs with `secret` (its `his/…` text), holding every
/// scope, as a client of the key makes one.
fn key_session(id: &str, secret: &str) -> String {
    key_session_with(id, secret, "com.hashinbox")
}

/// Creates a key on `host` with `token` and returns a session it signed
/// holding `scopes`.
async fn issue_key(router: &Router, host: &str, token: &str, scopes: &str) -> String {
    let new = Some(json!({"name": "backend"}));
    let (status, created) = call(
        router,
        (Method::POST, "/v1/user/keys"),
        Some(host),
        Some(token),
        new,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["key"]["id"].as_str().expect("a key id");
    let secret = created["secret"].as_str().expect("a secret");
    key_session_with(id, secret, scopes)
}

/// Turns two-factor on for `user_id` on `host` with `token`, returning its
/// TOTP secret and the confirmed step.
async fn confirm_two_factor(
    router: &Router,
    db: &crate::db::Db,
    host: &str,
    token: &str,
    user_id: &str,
) -> (Vec<u8>, i64) {
    let (status, started) = call(
        router,
        (Method::POST, "/v1/user/2fa"),
        Some(host),
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    let row = dsql::with_conn(db, async |c| user_2fa::db::get(c, user_id).await)
        .await
        .expect("a pending two-factor");
    let step = crate::usecase::now().div_euclid(1000) / totp::STEP;
    let code = totp::code(&row.secret, step);
    let (status, body) = call_totp(
        router,
        (Method::POST, "/v1/user/2fa/confirm"),
        Some(host),
        Some(token),
        Some(&code),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    (row.secret, step)
}

/// `GET /v1/user` on `host` with `token`: its status and the user.
async fn whoami(router: &Router, host: Option<&str>, token: &str) -> (StatusCode, Value) {
    let (status, body) = call(router, (Method::GET, "/v1/user"), host, Some(token), None).await;
    (status, body["user"].clone())
}

/// Organizations `a` and `b` ([`two_orgs`]), each with a root logged in on
/// its host: the two sessions.
async fn two_roots(router: &Router, db: &crate::db::Db) -> (String, String) {
    let (a, b) = two_orgs(db).await;
    member(db, &a, "root-a@example.com", "com.hashinbox").await;
    member(db, &b, "root-b@example.com", "com.hashinbox").await;
    let in_a = session(router, Some(A_HOST), "root-a@example.com").await;
    let in_b = session(router, Some(B_HOST), "root-b@example.com").await;
    (in_a, in_b)
}

/// Creates a wallet of the scripted network on `host` with `token`: `kind`
/// is its `address` or its `secret` (the scripted chain's key text is its
/// address text), with an `external_id` when given.
async fn add_wallet(router: &Router, host: &str, token: &str, kind: Value) -> (StatusCode, Value) {
    let mut body = json!({"chain": "bitcoin", "network": "regtest"});
    if let (Some(body), Value::Object(kind)) = (body.as_object_mut(), kind) {
        body.extend(kind);
    }
    let uri = (Method::POST, "/v1/wallets");
    call(router, uri, Some(host), Some(token), Some(body)).await
}

/// A trigger `id` of the scripted network as a create call writes it: it
/// picks wallet index `from`, always acts, and sends a little to wallet
/// index `to`.
fn pays(id: &str, from: &str, to: &str) -> Value {
    pays_by(id, &json!({"ids": [from]}), &json!({"ids": [to]}))
}

/// As [`pays`], from the wallet indexes selector `from` picks to those `to`
/// picks.
fn pays_by(id: &str, from: &Value, to: &Value) -> Value {
    json!({
        "id": id,
        "chain": "bitcoin",
        "network": "regtest",
        "selector": from,
        "check": {"compare": {
            "of": {"this": {}},
            "aggregate": "count",
            "operator": "at_least",
            "value": {"value": "1"},
        }},
        "action": {"name": "send", "input": {
            "source": {"this": {}},
            "asset": "native",
            "destination": {"select": to},
            "amount": {"value": "0.00000001"},
        }},
    })
}

/// One trigger round of the scripted network, run to its end: its job after.
async fn round(state: &Arc<AppState>) -> tasks::Job {
    use crate::usecase::workers::{index::Target, trigger::Round};
    let target = Target {
        chain: "bitcoin".into(),
        network: "regtest".into(),
    };
    let (container, queue) = (state.container.clone(), state.queue.clone());
    let worker = Round::new(container, state.db.clone(), queue, state.actions.clone());
    super::routes::run_once(&state.queue, worker, &target).await
}

/// Looks up `host` (or `*` when `None`) and picks exact over `*`.
async fn lookup(db: &crate::db::Db, host: Option<&str>) -> Option<Organization> {
    let rows = dsql::with_conn(db, async |c| match host {
        Some(host) => organization::db::find_by_domains(c, &[host, CATCH_ALL]).await,
        None => organization::db::find_by_domains(c, &[CATCH_ALL]).await,
    })
    .await
    .expect("find organizations");
    Organization::pick(rows, host)
}

#[tokio::test(flavor = "multi_thread")]
async fn organization_db_lookup_and_constraints() {
    let (db, _directory) = fresh().await;

    // Fresh DB starts with seeded default catch-all `*`.
    let default = lookup(&db, None).await.expect("default org");
    assert!(default.id.is_default());
    assert_eq!(default.domain, CATCH_ALL);

    let fallback = lookup(&db, Some("anything.example"))
        .await
        .expect("default fallback");
    assert!(fallback.id.is_default());

    // Exact domain beats catch-all `*`, while unknown hosts still fall back.
    insert_org(&db, "upcomers", "upcomers.hashinbox.cloud").await;
    let exact = lookup(&db, Some("upcomers.hashinbox.cloud"))
        .await
        .expect("upcomers org");
    assert_eq!(exact.id.as_str(), "upcomers");
    assert_eq!(exact.config.0, json!({"brand": "upcomers"}));

    let still_default = lookup(&db, Some("other.hashinbox.cloud"))
        .await
        .expect("default fallback");
    assert!(still_default.id.is_default());

    // Without catch-all `*`, unknown and absent hosts return None; exact still matches.
    dsql::with_conn(&db, async |c| {
        organization::db::delete(c, &OrgId::default_org()).await
    })
    .await
    .expect("delete default");

    assert!(lookup(&db, None).await.is_none());
    assert!(lookup(&db, Some("other.hashinbox.cloud")).await.is_none());
    let exact = lookup(&db, Some("upcomers.hashinbox.cloud"))
        .await
        .expect("upcomers org");
    assert_eq!(exact.id.as_str(), "upcomers");

    // DB CHECK and UNIQUE constraints reject invalid slugs, non-canonical or
    // malformed domains, missing created_at, invalid JSON config, and duplicate domains.
    let mut conn = db.conn().await.expect("a connection");
    for bad_sql in [
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('Bad.Slug', 'a.example', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('', 'b.example', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('empty-dom', '', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('upper-dom', 'Upcomers.hashinbox.cloud', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('port-dom', 'acme.hashinbox.cloud:443', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('dot-end', 'acme.hashinbox.cloud.', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('dot-start', '.acme.hashinbox.cloud', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('dot-dup', 'acme..hashinbox.cloud', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('slash-dom', 'acme.hashinbox.cloud/x', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('space-dom', 'acme hashinbox.cloud', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('wild-sub', '*.hashinbox.cloud', '{}', 0)",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('bad-json', 'c.example', 'not-json', 0)",
        "INSERT INTO organization (id, domain, config) VALUES ('no-ts', 'd.example', '{}')",
        "INSERT INTO organization (id, domain, config, created_at) VALUES ('dup-dom', 'upcomers.hashinbox.cloud', '{}', 0)",
    ] {
        assert!(
            conn.batch_execute(bad_sql).await.is_err(),
            "DB must reject: {bad_sql}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn org_middleware_matches_hosts_and_exempts_infra_routes() {
    let (router, state, _directory) = app().await;
    insert_org(&state.db, "upcomers", "upcomers.hashinbox.cloud").await;
    insert_org(&state.db, "exalted", "exalted.hashinbox.cloud").await;

    let probe = Router::new()
        .route(
            "/probe",
            get(async |request: Request<Body>| {
                let org = OrgMiddleware::get(&request).expect("org in extensions");
                Json(json!({
                    "id": org.id.as_str(),
                    "domain": org.domain,
                    "config": org.config.0,
                }))
            }),
        )
        .layer(OrgMiddleware::new(state.clone()).layer());

    // Self-hosted defaults: absent, empty, localhost, IPv4, IPv6, Docker/nginx
    // underscore names, and `*` all fall back to `default` while `*` exists.
    for host in [
        None,
        Some(""),
        Some("localhost:8080"),
        Some("192.168.1.5:8080"),
        Some("[::1]:8080"),
        Some("hashinbox_app:8080"),
        Some("*"),
    ] {
        let mut req = Request::builder().method(Method::GET).uri("/probe");
        if let Some(host) = host {
            req = req.header("host", host);
        }
        let (status, body) = send(&probe, req.body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::OK, "host={host:?}: {body}");
        assert_eq!(body["id"], "default", "host={host:?}: {body}");
    }

    // Exact match with port, uppercase, and trailing dot.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/probe")
        .header("host", "UPCOMERS.HASHINBOX.CLOUD.:443")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&probe, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "upcomers");
    assert_eq!(body["config"], json!({"brand": "upcomers"}));

    // Request URI authority matches on its own and when `Host` agrees; a
    // conflicting `Host` is rejected with 400 (enforcing RFC 9112 §3.2
    // strictly rather than ignoring `Host` per §3.2.2).
    let req = Request::builder()
        .method(Method::GET)
        .uri("https://exalted.hashinbox.cloud:8443/probe")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&probe, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "exalted");

    let req = Request::builder()
        .method(Method::GET)
        .uri("https://exalted.hashinbox.cloud:8443/probe")
        .header("host", "EXALTED.HASHINBOX.CLOUD.:443")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&probe, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "exalted");

    let mismatch = Request::builder()
        .method(Method::GET)
        .uri("https://exalted.hashinbox.cloud:8443/v1/version")
        .header("host", "upcomers.hashinbox.cloud")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&router, mismatch).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "mismatched host: {body}");

    // Duplicate `Host` headers are rejected with 400 (RFC 9112 §3.2).
    let dup = Request::builder()
        .method(Method::GET)
        .uri("/v1/version")
        .header("host", "upcomers.hashinbox.cloud")
        .header("host", "exalted.hashinbox.cloud")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&router, dup).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "duplicate host: {body}");

    // Cloud setup: rebind `default` off `*` so there is no catch-all org.
    dsql::with_conn(&state.db, async |c| {
        organization::db::update_domain(c, &OrgId::default_org(), "admin.hashinbox.cloud").await
    })
    .await
    .expect("rebind default");

    // Known host succeeds on `/v1/version`.
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/version")
        .header("host", "upcomers.hashinbox.cloud")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&router, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Without `*`, absent, empty, unknown, `*`, and malformed hosts return 404.
    for host in [
        None,
        Some(""),
        Some("unknown.hashinbox.cloud"),
        Some("*"),
        Some("bad/path"),
        Some("user@upcomers.hashinbox.cloud"),
    ] {
        let mut req = Request::builder().method(Method::GET).uri("/v1/version");
        if let Some(host) = host {
            req = req.header("host", host);
        }
        let (status, body) = send(&router, req.body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "host={host:?}: {body}");
    }

    // OrgMiddleware runs before auth, so an unknown host with a bad token
    // answers 404 (not 401).
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/version")
        .header("host", "unknown.hashinbox.cloud")
        .header(AUTHORIZATION, "Bearer not-a-jwt")
        .body(Body::empty())
        .unwrap();
    let (status, body) = send(&router, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Infrastructure routes bypass OrgMiddleware so IP probes keep working.
    for (uri, expected) in [
        ("/health", StatusCode::SERVICE_UNAVAILABLE),
        ("/openapi.json", StatusCode::OK),
    ] {
        let req = Request::builder()
            .method(Method::GET)
            .uri(uri)
            .header("host", "10.0.0.5:8080")
            .body(Body::empty())
            .unwrap();
        let (status, body) = send(&router, req).await;
        assert_eq!(status, expected, "GET {uri}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_and_the_recovery_passphrase_are_per_organization() {
    const UPCOMERS: &str = "upcomers.hashinbox.cloud";
    let (router, state, _directory) = app().await;
    insert_org(&state.db, "upcomers", UPCOMERS).await;
    let upcomers = OrgId::parse("upcomers").expect("valid org id");
    // The public `instance` setting `/v1/version` answers on `host`.
    let instance = async |host: Option<&str>| {
        let (status, version) = call(&router, (Method::GET, "/v1/version"), host, None, None).await;
        assert_eq!(status, StatusCode::OK, "host={host:?}: {version}");
        version["settings"]["instance"].clone()
    };

    // A setting kept for one organization shows on its host only.
    name_org(&state.db, &upcomers, "Upcomers").await;
    assert_eq!(instance(Some(UPCOMERS)).await, json!("Upcomers"));
    assert_eq!(instance(None).await, json!("hashinbox"));

    // A write through the API changes the organization of its host only.
    let root = json!({"email": ROOT_EMAIL, "name": "root", "password": ROOT_PASSWORD});
    let users = (Method::POST, "/v1/users");
    let (status, created) = call(&router, users, None, None, Some(root)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str();
    let put = |value: Value| Some(json!({ "value": value }));
    let uri = (Method::PUT, "/v1/settings/instance");
    let (status, body) = call(&router, uri, None, token, put(json!("Shop"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(instance(None).await, json!("Shop"));
    assert_eq!(instance(Some(UPCOMERS)).await, json!("Upcomers"));
    let (status, listed) = call(&router, (Method::GET, "/v1/settings"), None, token, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["settings"][0]["value"], json!("Shop"));

    // The recovery passphrase signs in on its own organization's host only.
    let words = Mnemonic::generate().expect("words").to_string();
    let uri = (Method::PUT, "/v1/settings/recovery_passphrase");
    let (status, body) = call(&router, uri, None, token, put(json!(words))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let login = json!({"email": ROOT_EMAIL, "passphrase": words});
    let session = (Method::POST, "/v1/session");
    let (status, body) = call(&router, session.clone(), None, None, Some(login.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = call(&router, session, Some(UPCOMERS), None, Some(login)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["reason"], json!("wrong_credentials"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_setting_needs_its_organization_and_keeps_it_from_deletion() {
    let (db, _directory) = fresh().await;
    insert_org(&db, "upcomers", "upcomers.hashinbox.cloud").await;
    let upcomers = OrgId::parse("upcomers").expect("valid org id");
    name_org(&db, &upcomers, "Upcomers").await;

    // A setting of no organization, of an unknown one, or kept twice for one
    // key of an organization is refused.
    let mut conn = db.conn().await.expect("a connection");
    for bad_sql in [
        "INSERT INTO setting (key, value, public, updated_at) VALUES ('instance', '\"a\"', TRUE, 0)",
        "INSERT INTO setting (org_id, key, value, public, updated_at) VALUES ('nope', 'instance', '\"a\"', TRUE, 0)",
        "INSERT INTO setting (org_id, key, value, public, updated_at) VALUES ('upcomers', 'instance', '\"a\"', TRUE, 0)",
    ] {
        assert!(
            conn.batch_execute(bad_sql).await.is_err(),
            "DB must reject: {bad_sql}"
        );
    }
    drop(conn);

    // An organization that still has a setting is not deleted; without one
    // it is.
    let delete =
        async || dsql::with_conn(&db, async |c| organization::db::delete(c, &upcomers).await).await;
    assert!(delete().await.is_err(), "deleted with a setting kept");
    dsql::with_conn(&db, async |c| {
        setting::db::delete(c, &upcomers, "instance").await
    })
    .await
    .expect("the setting dropped");
    assert_eq!(delete().await.expect("deleted"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_and_a_login_belong_to_one_organization() {
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    let alice = member(&state.db, &a, "alice@example.com", "com.hashinbox").await;
    join(&state.db, &b, &alice, "com.hashinbox.users.keys").await;
    member(&state.db, &a, "bob@example.com", "com.hashinbox").await;

    // A user of two organizations logs in on each host, and holds on each
    // what that organization gave it.
    let in_a = session(&router, Some(A_HOST), "alice@example.com").await;
    let in_b = session(&router, Some(B_HOST), "alice@example.com").await;
    let (status, read) = whoami(&router, Some(A_HOST), &in_a).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["scopes"], packed("com.hashinbox"));
    let (status, read) = whoami(&router, Some(B_HOST), &in_b).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["scopes"], packed("com.hashinbox.users.keys"));
    assert_eq!(read["id"], json!(alice.id));

    // A session of one organization is none of another, for a user of both
    // too.
    for (host, token) in [(Some(B_HOST), &in_a), (Some(A_HOST), &in_b), (None, &in_a)] {
        let (status, read) = whoami(&router, host, token).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "host={host:?}: {read}");
    }

    // A user of one organization does not log in on another's host, and its
    // session is refused there.
    for host in [Some(B_HOST), None] {
        let (status, body) = login(&router, host, "bob@example.com").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "host={host:?}: {body}");
        assert_eq!(body["reason"], json!("wrong_credentials"));
    }
    let bob = session(&router, Some(A_HOST), "bob@example.com").await;
    for host in [Some(B_HOST), None] {
        let (status, read) = whoami(&router, host, &bob).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "host={host:?}: {read}");
    }

    // Logging out everywhere ends the user's and its keys' sessions in
    // that organization only; the user's and its keys' sessions in another
    // keep working.
    let key_a = issue_key(&router, A_HOST, &in_a, "com.hashinbox").await;
    let key_b = issue_key(&router, B_HOST, &in_b, "com.hashinbox.users.keys").await;
    for (host, token) in [(A_HOST, &key_a), (B_HOST, &key_b)] {
        let (status, read) = whoami(&router, Some(host), token).await;
        assert_eq!(status, StatusCode::OK, "{host}: {read}");
    }
    let everywhere = (Method::DELETE, "/v1/session?all=true");
    let (status, body) = call(&router, everywhere, Some(A_HOST), Some(&in_a), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    for token in [&in_a, &key_a] {
        let (status, _) = whoami(&router, Some(A_HOST), token).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    for token in [&in_b, &key_b] {
        let (status, read) = whoami(&router, Some(B_HOST), token).await;
        assert_eq!(status, StatusCode::OK, "{read}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_password_ends_the_sessions_of_every_organization() {
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    let carol = member(&state.db, &a, "carol@example.com", "com.hashinbox").await;
    join(&state.db, &b, &carol, "com.hashinbox").await;
    let in_a = session(&router, Some(A_HOST), "carol@example.com").await;
    let in_b = session(&router, Some(B_HOST), "carol@example.com").await;
    let key_a = issue_key(&router, A_HOST, &in_a, "com.hashinbox").await;
    let key_b = issue_key(&router, B_HOST, &in_b, "com.hashinbox").await;
    for (host, token) in [(A_HOST, &key_a), (B_HOST, &key_b)] {
        let (status, read) = whoami(&router, Some(host), token).await;
        assert_eq!(status, StatusCode::OK, "{host}: {read}");
    }

    let password = Some(json!({"password": "another long password"}));
    let uri = (Method::PUT, "/v1/user");
    let (status, fresh) = call(&router, uri, Some(B_HOST), Some(&in_b), password).await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    let fresh = fresh["token"].as_str().expect("a fresh session");

    for (host, token) in [
        (A_HOST, in_a.as_str()),
        (B_HOST, in_b.as_str()),
        (A_HOST, key_a.as_str()),
        (B_HOST, key_b.as_str()),
    ] {
        let (status, read) = whoami(&router, Some(host), token).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{host}: {read}");
    }
    // The fresh session is the organization's it was asked in.
    let (status, read) = whoami(&router, Some(B_HOST), fresh).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    let (status, read) = whoami(&router, Some(A_HOST), fresh).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{read}");
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_two_factor_off_ends_the_sessions_of_every_organization() {
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    let carol = member(&state.db, &a, "carol@example.com", "com.hashinbox").await;
    join(&state.db, &b, &carol, "com.hashinbox").await;
    let in_a = session(&router, Some(A_HOST), "carol@example.com").await;
    let in_b = session(&router, Some(B_HOST), "carol@example.com").await;
    let key_a = issue_key(&router, A_HOST, &in_a, "com.hashinbox").await;
    let key_b = issue_key(&router, B_HOST, &in_b, "com.hashinbox").await;
    let (secret, step) = confirm_two_factor(&router, &state.db, A_HOST, &in_a, &carol.id).await;

    for (host, token) in [
        (A_HOST, in_a.as_str()),
        (B_HOST, in_b.as_str()),
        (A_HOST, key_a.as_str()),
        (B_HOST, key_b.as_str()),
    ] {
        let (status, read) = whoami(&router, Some(host), token).await;
        assert_eq!(status, StatusCode::OK, "{host}: {read}");
    }

    let code = totp::code(&secret, step + 1);
    let (status, body) = call_totp(
        &router,
        (Method::DELETE, "/v1/user/2fa"),
        Some(A_HOST),
        Some(&in_a),
        Some(&code),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    for (host, token) in [
        (A_HOST, in_a.as_str()),
        (B_HOST, in_b.as_str()),
        (A_HOST, key_a.as_str()),
        (B_HOST, key_b.as_str()),
    ] {
        let (status, read) = whoami(&router, Some(host), token).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{host}: {read}");
    }
    let kept = dsql::with_conn(&state.db, async |c| user_2fa::db::get(c, &carol.id).await).await;
    assert!(kept.is_err(), "two-factor was not turned off");
}

#[tokio::test(flavor = "multi_thread")]
async fn users_are_listed_and_changed_in_their_own_organization() {
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    member(&state.db, &a, "root-a@example.com", "com.hashinbox").await;
    let root_b = member(&state.db, &b, "root-b@example.com", "com.hashinbox").await;
    let carol = member(
        &state.db,
        &a,
        "carol@example.com",
        "com.hashinbox.wallets:read",
    )
    .await;
    join(&state.db, &b, &carol, "com.hashinbox.users:read").await;
    let in_a = session(&router, Some(A_HOST), "root-a@example.com").await;
    let in_b = session(&router, Some(B_HOST), "root-b@example.com").await;

    // Each organization lists its own users, each with its scopes there.
    let listed = async |host: &str, token: &str| {
        let (status, body) = call(
            &router,
            (Method::GET, "/v1/users"),
            Some(host),
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{host}: {body}");
        let users = body["users"].as_array().expect("users").clone();
        let mut emails: Vec<String> = users
            .iter()
            .map(|user| user["email"].as_str().expect("an email").to_owned())
            .collect();
        emails.sort();
        let carol = users
            .iter()
            .find(|user| user["email"] == json!("carol@example.com"));
        (emails, carol.expect("carol")["scopes"].clone())
    };
    let (emails, scopes) = listed(A_HOST, &in_a).await;
    assert_eq!(emails, ["carol@example.com", "root-a@example.com"]);
    assert_eq!(scopes, packed("com.hashinbox.wallets:read"));
    let (emails, scopes) = listed(B_HOST, &in_b).await;
    assert_eq!(emails, ["carol@example.com", "root-b@example.com"]);
    assert_eq!(scopes, packed("com.hashinbox.users:read"));

    // A user of another organization is no user here: not changed, by an
    // empty change either, and not added.
    let other = format!("/v1/users/{}", root_b.id);
    for change in [json!({"disabled": true}), json!({})] {
        let uri = (Method::PATCH, other.as_str());
        let (status, body) = call(&router, uri, Some(A_HOST), Some(&in_a), Some(change)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    let (status, read) = whoami(&router, Some(B_HOST), &in_b).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    for password in [Some(PASSWORD), None] {
        let mut new = json!({"email": "root-b@example.com", "name": "taken"});
        if let Some(password) = password {
            new["password"] = json!(password);
        }
        let uri = (Method::POST, "/v1/users");
        let (status, body) = call(&router, uri, Some(A_HOST), Some(&in_a), Some(new)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(!body.to_string().contains(&root_b.id), "{body}");
    }
    let kept = dsql::with_conn(&state.db, async |c| user::db::get(c, &a, &root_b.id).await).await;
    assert!(kept.is_err(), "a user of b was put in a");

    // A change is the organization's: its scopes and its being disabled
    // there, not in the user's other organization.
    let change = json!({"scopes": packed("com.hashinbox.triggers:read"), "disabled": true});
    let uri = format!("/v1/users/{}", carol.id);
    let uri = (Method::PATCH, uri.as_str());
    let (status, changed) = call(&router, uri, Some(A_HOST), Some(&in_a), Some(change)).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["scopes"], packed("com.hashinbox.triggers:read"));
    let (status, body) = login(&router, Some(A_HOST), "carol@example.com").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let carol_in_b = session(&router, Some(B_HOST), "carol@example.com").await;
    let (status, read) = whoami(&router, Some(B_HOST), &carol_in_b).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["scopes"], packed("com.hashinbox.users:read"));
    assert_eq!(read["disabled_at"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_default_organization_is_set_up_by_its_first_visitor() {
    let (router, state, _directory) = app().await;
    two_orgs(&state.db).await;
    let version = async |host: Option<&str>| {
        let (status, version) = call(&router, (Method::GET, "/v1/version"), host, None, None).await;
        assert_eq!(status, StatusCode::OK, "host={host:?}: {version}");
        version
    };
    let root = json!({"email": ROOT_EMAIL, "name": "root", "password": ROOT_PASSWORD});
    let users = (Method::POST, "/v1/users");

    // An organization with no user, other than the default one, asks for no
    // setup and takes no user from a caller without a session.
    assert_eq!(version(Some(A_HOST)).await.get("missing_root"), None);
    let (status, body) = call(
        &router,
        users.clone(),
        Some(A_HOST),
        None,
        Some(root.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // The default one does, once: nothing of the refused call was kept, or
    // its email would be taken.
    assert_eq!(version(None).await["missing_root"], json!(true));
    let (status, created) = call(&router, users.clone(), None, None, Some(root.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(version(None).await.get("missing_root"), None);
    let (status, body) = call(&router, users, Some(A_HOST), None, Some(root)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_domain_given_to_another_organization_ends_the_sessions_made_on_it() {
    const MOVED: &str = "moved.hashinbox.cloud";
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    let alice = member(&state.db, &a, "alice@example.com", "com.hashinbox").await;
    join(&state.db, &b, &alice, "com.hashinbox").await;
    member(&state.db, &a, "bob@example.com", "com.hashinbox").await;
    let alice = session(&router, Some(A_HOST), "alice@example.com").await;
    let bob = session(&router, Some(A_HOST), "bob@example.com").await;

    // `a` moves to another host and `b` takes the one the sessions were made
    // on.
    dsql::with_conn(&state.db, async |c| {
        organization::db::update_domain(c, &a, MOVED).await?;
        organization::db::update_domain(c, &b, "old-b.hashinbox.cloud").await?;
        organization::db::update_domain(c, &b, A_HOST).await
    })
    .await
    .expect("moved");

    // On the old host they are sessions of another organization: refused,
    // for a user of both too. On the new host of `a` they still are its.
    for token in [&alice, &bob] {
        let (status, read) = whoami(&router, Some(A_HOST), token).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{read}");
        let (status, read) = whoami(&router, Some(MOVED), token).await;
        assert_eq!(status, StatusCode::OK, "{read}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_user_of_an_organization_needs_both_and_keeps_both() {
    let (db, _directory) = fresh().await;
    insert_org(&db, "a", A_HOST).await;
    let a = OrgId::parse("a").expect("valid org id");
    let scopes: scope::Scopes = "com.hashinbox".parse().expect("scopes");
    let new = |org: &OrgId, email: &str| {
        User::new(
            org.clone(),
            email.to_owned(),
            "A user".to_owned(),
            None,
            scopes.clone(),
            1,
        )
        .expect("a user")
    };
    let alice = new(&a, "alice@example.com");
    dsql::with_conn(&db, async |c| {
        user::db::insert(c, &alice).await?;
        user::db::insert_member(c, &alice).await
    })
    .await
    .expect("alice in a");

    // A user of an unknown organization, an unknown user of an organization,
    // or a user twice in one is refused.
    let unknown = OrgId::parse("nope").expect("valid org id");
    let nowhere = User {
        org_id: unknown,
        ..alice.clone()
    };
    let nobody = new(&a, "nobody@example.com");
    for member in [&nowhere, &nobody, &alice] {
        let kept = dsql::with_conn(&db, async |c| user::db::insert_member(c, member).await).await;
        assert!(kept.is_err(), "kept {} in {}", member.email, member.org_id);
    }

    // An organization that still has a user, and a user still in an
    // organization, is not deleted.
    let deleted = dsql::with_conn(&db, async |c| organization::db::delete(c, &a).await).await;
    assert!(deleted.is_err(), "an organization with a user was deleted");
    let mut conn = db.conn().await.expect("a connection");
    let person = format!("DELETE FROM \"user\" WHERE id = '{}'", alice.id);
    assert!(
        conn.batch_execute(&person).await.is_err(),
        "a user of an organization was deleted"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn of_two_organizations_adding_one_new_email_at_once_one_does() {
    const EMAIL: &str = "new@example.com";
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    member(&state.db, &a, "root-a@example.com", "com.hashinbox").await;
    member(&state.db, &b, "root-b@example.com", "com.hashinbox").await;
    let in_a = session(&router, Some(A_HOST), "root-a@example.com").await;
    let in_b = session(&router, Some(B_HOST), "root-b@example.com").await;

    let add = |host: &'static str, token: String| {
        let router = router.clone();
        tokio::spawn(async move {
            let new = json!({"email": EMAIL, "name": "new", "password": PASSWORD});
            let uri = (Method::POST, "/v1/users");
            call(&router, uri, Some(host), Some(&token), Some(new)).await
        })
    };
    let both = async { tokio::join!(add(A_HOST, in_a), add(B_HOST, in_b)) };
    // A hang (two writers waiting on each other) fails here, not the run.
    let (first, second) = tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .expect("both answered");
    let (first, second) = (first.expect("a task"), second.expect("a task"));
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::CREATED, StatusCode::CONFLICT],
        "{} / {}",
        first.1,
        second.1
    );

    // One user, in the one organization that added it: the loser kept
    // nothing, no user in no organization.
    let (in_a, in_b) = dsql::with_conn(&state.db, async |c| {
        let in_a = user::db::get_by_email(c, &a, EMAIL).await.optional()?;
        let in_b = user::db::get_by_email(c, &b, EMAIL).await.optional()?;
        Ok::<_, error::Error>((in_a, in_b))
    })
    .await
    .expect("a read");
    assert!(in_a.is_some() != in_b.is_some(), "{in_a:?} / {in_b:?}");
    let winner = if in_a.is_some() { A_HOST } else { B_HOST };
    session(&router, Some(winner), EMAIL).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_works_in_the_organization_it_was_issued_in() {
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    let alice = member(&state.db, &a, "alice@example.com", "com.hashinbox").await;
    join(&state.db, &b, &alice, "com.hashinbox").await;
    let in_a = session(&router, Some(A_HOST), "alice@example.com").await;
    let in_b = session(&router, Some(B_HOST), "alice@example.com").await;

    let keys = "/v1/user/keys";
    let new = Some(json!({"name": "backend"}));
    let (status, created) = call(
        &router,
        (Method::POST, keys),
        Some(A_HOST),
        Some(&in_a),
        new,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["key"]["id"].as_str().expect("a key id").to_owned();
    let secret = created["secret"].as_str().expect("a secret");
    let signed = key_session(&id, secret);

    // Its sessions are its organization's: refused in another one, which
    // its user is in too.
    let (status, read) = call(
        &router,
        (Method::GET, "/v1/user"),
        Some(A_HOST),
        Some(&signed),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["key"]["id"], json!(id));
    let (status, read) = whoami(&router, Some(B_HOST), &signed).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{read}");

    // It is listed, revoked and rotated in its organization only.
    let listed = async |host: &str, token: &str| {
        let (status, body) =
            call(&router, (Method::GET, keys), Some(host), Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{host}: {body}");
        let keys = body["keys"].as_array().expect("keys").clone();
        keys.iter().map(|key| key["id"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(listed(A_HOST, &in_a).await, [json!(id)]);
    assert!(listed(B_HOST, &in_b).await.is_empty());
    let one = format!("{keys}/{}", id.trim_start_matches("hip/"));
    let rotate = format!("{one}/rotate");
    for uri in [
        (Method::DELETE, one.as_str()),
        (Method::POST, rotate.as_str()),
    ] {
        let (status, body) = call(&router, uri, Some(B_HOST), Some(&in_b), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    let (status, read) = whoami(&router, Some(A_HOST), &signed).await;
    assert_eq!(status, StatusCode::OK, "{read}");

    // It goes with its user in the organization; the user's other
    // organization keeps the user.
    let mut conn = state.db.conn().await.expect("a connection");
    let leave = format!(
        "DELETE FROM organization_user WHERE org_id = 'a' AND user_id = '{}'",
        alice.id
    );
    conn.batch_execute(&leave).await.expect("alice left a");
    drop(conn);
    let kept = dsql::with_conn(&state.db, async |c| user_key::db::get(c, &a, &id).await).await;
    assert!(kept.is_err(), "the key outlived its user in a");
    let (status, read) = whoami(&router, Some(A_HOST), &signed).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{read}");
    let (status, read) = whoami(&router, Some(B_HOST), &in_b).await;
    assert_eq!(status, StatusCode::OK, "{read}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recovery_passphrase_changes_a_login_in_the_default_organization_only() {
    let (router, state, _directory) = app().await;
    let (a, _b) = two_orgs(&state.db).await;
    let alice = member(&state.db, &a, "alice@example.com", "com.hashinbox").await;
    // Organization `a`'s recovery passphrase, kept as `PUT /v1/settings`
    // keeps one.
    let words = Mnemonic::generate().expect("words").to_string();
    let written = setting::writable("recovery_passphrase", json!(words)).expect("a setting");
    let written = written.stored().await.expect("hashed");
    dsql::with_conn(&state.db, async |c| {
        setting::write(c, &a, &written, 1).await
    })
    .await
    .expect("written");

    // It signs in as a user of its organization, on its host, and the
    // session is that organization's.
    let by_words = json!({"email": "alice@example.com", "passphrase": words});
    let login = (Method::POST, "/v1/session");
    let (status, body) = call(
        &router,
        login.clone(),
        Some(A_HOST),
        None,
        Some(by_words.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let recovered = body["token"].as_str().expect("a token").to_owned();
    let (status, body) = call(&router, login.clone(), Some(B_HOST), None, Some(by_words)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let (status, read) = whoami(&router, Some(B_HOST), &recovered).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{read}");
    let (status, body) = call(
        &router,
        (Method::GET, "/v1/users"),
        Some(A_HOST),
        Some(&recovered),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Outside the default organization it changes neither the password nor
    // the two-factor of the user: refused before a code is asked for, and
    // nothing is kept.
    let password = Some(json!({"password": "another long password"}));
    for (uri, body) in [
        ((Method::PUT, "/v1/user"), password.clone()),
        ((Method::POST, "/v1/user/2fa"), None),
        ((Method::POST, "/v1/user/2fa/confirm"), None),
        ((Method::DELETE, "/v1/user/2fa"), None),
    ] {
        let (method, path) = uri.clone();
        let (status, body) = call(&router, uri, Some(A_HOST), Some(&recovered), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
    }
    let by_password = session(&router, Some(A_HOST), "alice@example.com").await;
    let started = dsql::with_conn(&state.db, async |c| user_2fa::db::get(c, &alice.id).await).await;
    assert!(started.is_err(), "a two-factor was started");

    // Once two-factor is on, a passphrase session outside the default
    // organization is still refused even with a valid code, leaving the
    // two-factor kept and the code unused.
    let (secret, step) =
        confirm_two_factor(&router, &state.db, A_HOST, &by_password, &alice.id).await;
    let fresh = totp::code(&secret, step + 1);
    for uri in [
        (Method::POST, "/v1/user/2fa/confirm"),
        (Method::DELETE, "/v1/user/2fa"),
    ] {
        let (method, path) = uri.clone();
        let (status, body) = call_totp(
            &router,
            uri,
            Some(A_HOST),
            Some(&recovered),
            Some(&fresh),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
    }
    let kept = dsql::with_conn(&state.db, async |c| user_2fa::db::get(c, &alice.id).await)
        .await
        .expect("two-factor kept");
    assert!(kept.confirmed_at.is_some());
    assert_eq!(kept.last_step, Some(step), "the code was used");
    let (status, body) = call_totp(
        &router,
        (Method::DELETE, "/v1/user/2fa"),
        Some(A_HOST),
        Some(&by_password),
        Some(&fresh),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // In the default organization (a self-hosted install) it recovers a
    // login, as before.
    let root = json!({"email": ROOT_EMAIL, "name": "root", "password": ROOT_PASSWORD});
    let (status, created) =
        call(&router, (Method::POST, "/v1/users"), None, None, Some(root)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = created["token"].as_str();
    let words = Mnemonic::generate().expect("words").to_string();
    let uri = (Method::PUT, "/v1/settings/recovery_passphrase");
    let (status, body) = call(&router, uri, None, token, Some(json!({ "value": words }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let by_words = json!({"email": ROOT_EMAIL, "passphrase": words});
    let (status, body) = call(&router, login, None, None, Some(by_words)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let recovered = body["token"].as_str();
    let (status, body) = call(
        &router,
        (Method::PUT, "/v1/user"),
        None,
        recovered,
        password,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn invalidation_never_moves_backwards() {
    let (db, _directory) = fresh().await;
    let (a, b) = two_orgs(&db).await;
    let alice = member(&db, &a, "alice@example.com", "com.hashinbox").await;
    join(&db, &b, &alice, "com.hashinbox").await;
    let secret = user_key::KeySecret::generate().expect("a secret");
    let key = user_key::UserKey::new(
        a.clone(),
        alice.id.clone(),
        "backend".to_owned(),
        "com.hashinbox".parse().expect("scopes"),
        None,
        &secret,
        1,
    )
    .expect("a key");
    dsql::with_conn(&db, async |c| user_key::db::insert(c, &key).await)
        .await
        .expect("kept");

    // Password/2FA invalidation advances every org; a stale per-org logout
    // arriving later must not roll `a` back.
    dsql::with_conn(&db, async |c| {
        assert_eq!(user::db::invalidate_all(c, &alice.id, 2_000).await?, 2);
        assert_eq!(user::db::invalidate(c, &a, &alice.id, 1_000).await?, 1);
        assert_eq!(user::db::invalidate_all(c, &alice.id, 1_500).await?, 2);
        assert_eq!(
            user_key::db::invalidate(c, &a, &alice.id, &key.id, 2_000).await?,
            1
        );
        assert_eq!(
            user_key::db::invalidate(c, &a, &alice.id, &key.id, 1_000).await?,
            1
        );
        Ok::<_, error::Error>(())
    })
    .await
    .expect("invalidated");

    let read_back = async || {
        dsql::with_conn(&db, async |c| {
            Ok::<_, error::Error>((
                user::db::get(c, &a, &alice.id).await?.invalidated_at,
                user::db::get(c, &b, &alice.id).await?.invalidated_at,
                user_key::db::get(c, &a, &key.id).await?.invalidated_at,
            ))
        })
        .await
        .expect("read back")
    };
    assert_eq!(read_back().await, (Some(2_000), Some(2_000), Some(2_000)));

    // Later timestamps still advance `invalidated_at` (per-org, all-org,
    // and key).
    dsql::with_conn(&db, async |c| {
        assert_eq!(user::db::invalidate(c, &a, &alice.id, 3_000).await?, 1);
        assert_eq!(
            user_key::db::invalidate(c, &a, &alice.id, &key.id, 3_000).await?,
            1
        );
        Ok::<_, error::Error>(())
    })
    .await
    .expect("advanced per org");
    assert_eq!(read_back().await, (Some(3_000), Some(2_000), Some(3_000)));

    dsql::with_conn(&db, async |c| {
        assert_eq!(user::db::invalidate_all(c, &alice.id, 4_000).await?, 2);
        Ok::<_, error::Error>(())
    })
    .await
    .expect("advanced all orgs");
    assert_eq!(read_back().await, (Some(4_000), Some(4_000), Some(3_000)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_duplicate_email_or_second_root_rolls_back_the_whole_write() {
    let (db, _directory) = fresh().await;
    let (a, b) = two_orgs(&db).await;
    member(&db, &a, "taken@example.com", "com.hashinbox").await;
    let new = |org: &OrgId, email: &str| {
        User::new(
            org.clone(),
            email.to_owned(),
            "Dup".to_owned(),
            None,
            "com.hashinbox".parse().expect("scopes"),
            1,
        )
        .expect("a user")
    };
    let duplicate = new(&b, "taken@example.com");
    let second_root = new(&a, "other@example.com");
    let written = setting::writable("instance", json!("ShouldRollBack")).expect("a setting");

    // Returning `Err` from `users::insert` makes `dsql::begin` roll back
    // earlier writes in the same transaction on both SQLite and Postgres:
    // both on a duplicate email and on a second root in an organization
    // that already has a user.
    for (org, user, root) in [(&b, &duplicate, false), (&a, &second_root, true)] {
        let err = dsql::with_conn(&db, async |c| {
            dsql::begin(c, async |tx| {
                setting::write(tx, org, &written, 1).await?;
                users::insert(tx, user, root).await
            })
            .await
        })
        .await
        .expect_err("conflicting insert must fail");
        assert_eq!(err.kind, error::Kind::AlreadyExists);

        let instance = dsql::with_conn(&db, async |c| setting::instance(c, org).await)
            .await
            .expect("read setting");
        assert_eq!(instance, "hashinbox");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn save_password_rejects_a_session_ended_while_hashing() {
    let (db, _directory) = fresh().await;
    let (a, b) = two_orgs(&db).await;
    let alice = member(&db, &a, "alice@example.com", "com.hashinbox").await;
    join(&db, &b, &alice, "com.hashinbox").await;
    let old_hash = alice.password_hash.clone();

    let claims = Claimed::new(
        Client::User(alice.id.clone()),
        SessionId::new().expect("an id"),
        Some(alice.id.clone()),
        alice.scopes.clone(),
        1_000,
        600,
    );
    let stale_session = Session {
        claims,
        user: alice.clone(),
        key: None,
    };

    let assert_rejected = async || {
        let err = users::save_password(&db, &stale_session, "new-hash")
            .await
            .expect_err("stale session must be rejected");
        assert_eq!(err.kind, error::Kind::Unauthenticated);
        assert_eq!(err.reason.as_deref(), Some(reason::SESSION_EXPIRED));
        let in_b = dsql::with_conn(&db, async |c| user::db::get(c, &b, &alice.id).await)
            .await
            .expect("alice in b");
        assert_eq!(in_b.password_hash, old_hash);
        assert_eq!(in_b.invalidated_at, None);
    };

    // 1. Disabled in org A before commit.
    dsql::with_conn(&db, async |c| {
        user::db::update_disabled_at(c, &a, &alice.id, Some(2_000)).await
    })
    .await
    .expect("disabled");
    assert_rejected().await;
    dsql::with_conn(&db, async |c| {
        user::db::update_disabled_at(c, &a, &alice.id, None).await
    })
    .await
    .expect("enabled");

    // 2. Invalidated in org A before commit.
    dsql::with_conn(&db, async |c| {
        user::db::invalidate(c, &a, &alice.id, 1_000_000).await
    })
    .await
    .expect("invalidated");
    assert_rejected().await;

    // 3. Membership removed in org A.
    let mut conn = db.conn().await.expect("a connection");
    conn.batch_execute(&format!(
        "DELETE FROM organization_user WHERE org_id = 'a' AND user_id = '{}'",
        alice.id
    ))
    .await
    .expect("deleted membership");
    drop(conn);
    assert_rejected().await;

    // 4. Membership recreated with a fresh secret (ABA).
    let recreated = join(&db, &a, &alice, "com.hashinbox").await;
    assert_rejected().await;

    // 5. A session bound to the current membership still commits and
    // invalidates every organization.
    let live_session = Session {
        user: recreated,
        ..stale_session
    };
    let at = users::save_password(&db, &live_session, "new-hash")
        .await
        .expect("live session commits");
    let in_b = dsql::with_conn(&db, async |c| user::db::get(c, &b, &alice.id).await)
        .await
        .expect("alice in b");
    assert_eq!(in_b.password_hash.as_deref(), Some("new-hash"));
    assert_eq!(in_b.invalidated_at, Some(at));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wallet_is_read_listed_tagged_and_sent_from_in_its_own_organization() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let (a, b) = (Some(A_HOST), Some(B_HOST));
    let (in_a, in_b) = (Some(in_a.as_str()), Some(in_b.as_str()));
    let alice = "/v1/wallets/bitcoin.regtest.alice";
    let bob = "/v1/wallets/bitcoin.regtest.bob";
    let nobody = "/v1/wallets/bitcoin.regtest.nobody";

    // Organization a watches alice and tags it, and imports bob with its key.
    let (status, kept) =
        add_wallet(&router, A_HOST, in_a.unwrap(), json!({"address": "alice"})).await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    let (status, kept) = add_wallet(&router, A_HOST, in_a.unwrap(), json!({"secret": "bob"})).await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    let tag = format!("{alice}/tags/vip");
    let (status, body) = call(&router, (Method::PUT, &tag), a, in_a, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // It reads them, lists them and lists its tag.
    let (status, read) = call(&router, (Method::GET, alice), a, in_a, None).await;
    assert_eq!((status, &read["tags"]), (StatusCode::OK, &json!(["vip"])));
    let (_, list) = call(&router, (Method::GET, "/v1/wallets"), a, in_a, None).await;
    let ids = |list: &Value| -> Vec<String> {
        let wallets = list["wallets"].as_array().expect("wallets");
        let id = |wallet: &Value| wallet["id"].as_str().expect("an id").to_owned();
        wallets.iter().map(id).collect()
    };
    assert_eq!(ids(&list), ["bitcoin.regtest.alice", "bitcoin.regtest.bob"]);
    let tags = (Method::GET, "/v1/wallets/tags");
    let (_, in_use) = call(&router, tags.clone(), a, in_a, None).await;
    assert_eq!(in_use["tags"], json!(["vip"]), "{in_use}");

    // Organization b lists none of it, and each of a's wallets answers it
    // exactly what a wallet nobody keeps answers.
    let (_, list) = call(&router, (Method::GET, "/v1/wallets"), b, in_b, None).await;
    assert_eq!(list["wallets"], json!([]), "{list}");
    let (_, in_use) = call(&router, tags, b, in_b, None).await;
    assert_eq!(in_use["tags"], json!([]), "{in_use}");
    let unknown = call(&router, (Method::GET, nobody), b, in_b, None).await;
    let theirs = call(&router, (Method::GET, alice), b, in_b, None).await;
    assert_eq!(theirs.0, StatusCode::NOT_FOUND, "{}", theirs.1);
    assert_eq!(theirs, unknown);
    for (method, tag) in [(Method::PUT, "hot"), (Method::DELETE, "vip")] {
        let of = |wallet: &str| format!("{wallet}/tags/{tag}");
        let unknown = call(&router, (method.clone(), &of(nobody)), b, in_b, None).await;
        let theirs = call(&router, (method.clone(), &of(alice)), b, in_b, None).await;
        assert_eq!(
            theirs.0,
            StatusCode::NOT_FOUND,
            "{method} {tag}: {}",
            theirs.1
        );
        assert_eq!(theirs, unknown, "{method} {tag}");
    }
    let (_, read) = call(&router, (Method::GET, alice), a, in_a, None).await;
    assert_eq!(read["tags"], json!(["vip"]), "{read}");

    // A send from a's keyed wallet: b is told what a watch-only or unknown
    // wallet is told, and nothing is queued. a is told something else: its
    // wallet holds the key, only its index is missing.
    let payment = Some(json!({"destination": "alice", "amount": "1"}));
    let from = |wallet: &str| format!("{wallet}/transactions");
    let unknown = call(
        &router,
        (Method::POST, &from(nobody)),
        b,
        in_b,
        payment.clone(),
    )
    .await;
    let theirs = call(
        &router,
        (Method::POST, &from(bob)),
        b,
        in_b,
        payment.clone(),
    )
    .await;
    assert_eq!(theirs.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", theirs.1);
    assert_eq!(theirs, unknown);
    let own = call(&router, (Method::POST, &from(bob)), a, in_a, payment).await;
    assert_eq!(own.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", own.1);
    assert_ne!(own.1, theirs.1);
    let (_, jobs) = call(&router, (Method::GET, "/v1/jobs"), a, in_a, None).await;
    assert_eq!(jobs["jobs"], json!([]), "{jobs}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_another_organization_keeps_is_refused_and_its_wallet_left_as_it_is() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    // Organization a watches alice under its own reference, and carol under none.
    let mine = json!({"address": "alice", "external_id": "cus-a"});
    let (status, kept) = add_wallet(&router, A_HOST, &in_a, mine).await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    let (status, kept) = add_wallet(&router, A_HOST, &in_a, json!({"address": "carol"})).await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");

    // Organization b cannot add either: not to watch, not with the key (which
    // would land in a's row), not with a reference of its own.
    for theirs in [
        json!({"address": "alice"}),
        json!({"secret": "alice"}),
        json!({"address": "alice", "external_id": "cus-b"}),
        json!({"address": "alice", "external_id": "cus-a"}),
        json!({"secret": "carol", "external_id": "cus-b"}),
    ] {
        let (status, error) = add_wallet(&router, B_HOST, &in_b, theirs.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{theirs}: {error}");
        assert_eq!(error["message"], "the address is already kept", "{error}");
    }
    let read = async |name: &str| {
        let uri = format!("/v1/wallets/bitcoin.regtest.{name}");
        call(
            &router,
            (Method::GET, &uri),
            Some(A_HOST),
            Some(&in_a),
            None,
        )
        .await
    };
    let (status, alice) = read("alice").await;
    assert_eq!(status, StatusCode::OK, "{alice}");
    assert_eq!(
        (&alice["keyed"], &alice["external_id"]),
        (&json!(false), &json!("cus-a"))
    );
    let (_, carol) = read("carol").await;
    assert_eq!(
        (&carol["keyed"], &carol["external_id"]),
        (&json!(false), &Value::Null)
    );
    let (_, list) = call(
        &router,
        (Method::GET, "/v1/wallets"),
        Some(B_HOST),
        Some(&in_b),
        None,
    )
    .await;
    assert_eq!(list["wallets"], json!([]), "{list}");

    // The statement itself leaves another organization's row alone, whatever
    // its caller does next: no key, no reference lands in it.
    let carol = base::Address::new(super::support::scripted::network(), "carol");
    let key = crypto::SecretBytes::new(vec![1]);
    let mut theirs =
        crate::models::Wallet::new(&carol, crypto::Curve::Secp256k1, key).expect("a wallet row");
    theirs.external_id = Some("cus-b".to_owned());
    let org_b = OrgId::parse("b").expect("valid org id");
    let created = dsql::with_conn(&state.db, async |c| {
        crate::models::wallet::db::insert(c, &org_b, &theirs).await
    })
    .await
    .expect("a write");
    assert!(!created);
    let (_, carol) = read("carol").await;
    assert_eq!(
        (&carol["keyed"], &carol["external_id"]),
        (&json!(false), &Value::Null)
    );

    // Its own organization still adds the key and the reference it lacks.
    let (status, alice) = add_wallet(&router, A_HOST, &in_a, json!({"secret": "alice"})).await;
    assert_eq!(
        (status, &alice["keyed"]),
        (StatusCode::OK, &json!(true)),
        "{alice}"
    );
    let named = json!({"address": "carol", "external_id": "cus-c"});
    let (status, carol) = add_wallet(&router, A_HOST, &in_a, named).await;
    assert_eq!(
        (status, &carol["external_id"]),
        (StatusCode::OK, &json!("cus-c")),
        "{carol}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn of_two_organizations_adding_one_new_address_at_once_one_does() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let add = |host: &'static str, token: String| {
        let router = router.clone();
        tokio::spawn(
            async move { add_wallet(&router, host, &token, json!({"secret": "dave"})).await },
        )
    };
    let both = async { tokio::join!(add(A_HOST, in_a.clone()), add(B_HOST, in_b.clone())) };
    // A hang (two writers waiting on each other) fails here, not the run.
    let (first, second) = tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .expect("both answered");
    let (first, second) = (first.expect("a task"), second.expect("a task"));
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::CREATED, StatusCode::CONFLICT],
        "{} / {}",
        first.1,
        second.1
    );

    // One wallet, read in the one organization that added it.
    let dave = (Method::GET, "/v1/wallets/bitcoin.regtest.dave");
    let (in_a, _) = call(&router, dave.clone(), Some(A_HOST), Some(&in_a), None).await;
    let (in_b, _) = call(&router, dave, Some(B_HOST), Some(&in_b), None).await;
    let mut statuses = [in_a, in_b];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::NOT_FOUND]);
    let winner = if first.0 == StatusCode::CREATED {
        in_a
    } else {
        in_b
    };
    assert_eq!(winner, StatusCode::OK, "the one that created it reads it");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_indexes_and_legs_of_a_wallet_are_its_organizations() {
    const INDEX: &str = "bitcoin.regtest.alice.native";
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let (a, b) = (Some(A_HOST), Some(B_HOST));
    let (in_a, in_b) = (Some(in_a.as_str()), Some(in_b.as_str()));
    let alice = "/v1/wallets/bitcoin.regtest.alice";
    let nobody = "/v1/wallets/bitcoin.regtest.nobody";

    // Organization a watches alice and indexes it; the index holds one leg.
    let (status, kept) =
        add_wallet(&router, A_HOST, in_a.unwrap(), json!({"address": "alice"})).await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    let indexes = |wallet: &str| format!("{wallet}/indexes");
    let native = |wallet: &str| format!("{wallet}/indexes/native");
    let new = Some(json!({"asset": "native", "start": 0}));
    let (status, index) = call(
        &router,
        (Method::POST, &indexes(alice)),
        a,
        in_a,
        new.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{index}");
    let mut conn = state.db.conn().await.expect("a connection");
    conn.batch_execute(
        "INSERT INTO leg (id, leg_index, kind, address, asset, amount, wallet_index_id,
           position, seq, total, total_received, total_sent)
         VALUES ('bitcoin.regtest.alice.native.adjustment.3.0', 0, 6, 'alice', 'native', '5',
           'bitcoin.regtest.alice.native', 3, 1, '5', '0', '0')",
    )
    .await
    .expect("a leg");
    drop(conn);
    let own = async || {
        let (status, wallet) = call(&router, (Method::GET, alice), a, in_a, None).await;
        assert_eq!(status, StatusCode::OK, "{wallet}");
        wallet["indexes"]["native"].clone()
    };
    let before = own().await;
    assert_eq!(before["state"], "indexing", "{before}");

    // In organization b each route under a's wallet answers exactly what it
    // answers for a wallet nobody keeps, and changes nothing.
    let unknown = call(
        &router,
        (Method::POST, &indexes(nobody)),
        b,
        in_b,
        new.clone(),
    )
    .await;
    let theirs = call(&router, (Method::POST, &indexes(alice)), b, in_b, new).await;
    assert_eq!(theirs.0, StatusCode::NOT_FOUND, "{}", theirs.1);
    assert_eq!(theirs, unknown);
    let set = |state: &str| Some(json!({"index_state": state}));
    let unknown = call(
        &router,
        (Method::PATCH, &native(nobody)),
        b,
        in_b,
        set("paused"),
    )
    .await;
    let theirs = call(
        &router,
        (Method::PATCH, &native(alice)),
        b,
        in_b,
        set("paused"),
    )
    .await;
    assert_eq!(theirs.0, StatusCode::NOT_FOUND, "{}", theirs.1);
    assert_eq!(theirs, unknown);
    assert_eq!(own().await, before, "b paused it");
    let (status, paused) = call(
        &router,
        (Method::PATCH, &native(alice)),
        a,
        in_a,
        set("paused"),
    )
    .await;
    assert_eq!(
        (status, &paused["state"]),
        (StatusCode::OK, &json!("paused"))
    );
    let theirs = call(
        &router,
        (Method::PATCH, &native(alice)),
        b,
        in_b,
        set("indexing"),
    )
    .await;
    assert_eq!(theirs, unknown);
    assert_eq!(own().await["state"], "paused", "b resumed it");
    let (status, resumed) = call(
        &router,
        (Method::PATCH, &native(alice)),
        a,
        in_a,
        set("indexing"),
    )
    .await;
    assert_eq!(
        (status, &resumed["state"]),
        (StatusCode::OK, &json!("indexing"))
    );

    let legs = |wallet: &str| format!("{wallet}/indexes/native/legs");
    let (status, page) = call(&router, (Method::GET, &legs(alice)), a, in_a, None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["legs"].as_array().map(Vec::len), Some(1), "{page}");
    let unknown = call(&router, (Method::GET, &legs(nobody)), b, in_b, None).await;
    let theirs = call(&router, (Method::GET, &legs(alice)), b, in_b, None).await;
    assert_eq!(theirs.0, StatusCode::OK, "{}", theirs.1);
    assert_eq!(theirs.1, json!({"legs": [], "next_cursor": null}));
    assert_eq!(theirs, unknown);

    // The scripted chain reads no balance, so a reconcile is refused before
    // any wallet is looked at: the statements under it are asked directly.
    let reconcile = |wallet: &str| format!("{wallet}/indexes/native/reconcile");
    let unknown = call(&router, (Method::POST, &reconcile(nobody)), b, in_b, None).await;
    let theirs = call(&router, (Method::POST, &reconcile(alice)), b, in_b, None).await;
    assert_eq!(theirs, unknown);
    let (org_a, org_b) = (OrgId::parse("a").unwrap(), OrgId::parse("b").unwrap());
    let (seen, changed) = dsql::with_conn(&state.db, async |c| {
        let seen = wallet_index::db::get_at_tip(c, &org_b, INDEX)
            .await
            .optional()?;
        let changed = wallet_index::db::reconcile(c, &org_b, INDEX, 0).await?;
        Ok::<_, error::Error>((seen.is_some(), changed))
    })
    .await
    .expect("a read");
    assert_eq!((seen, changed), (false, 0));
    assert_eq!(own().await, before, "b reconciled it");
    let changed = dsql::with_conn(&state.db, async |c| {
        wallet_index::db::reconcile(c, &org_a, INDEX, 0).await
    })
    .await
    .expect("a write");
    assert_eq!(changed, 1);

    // b cannot delete it; a can, and its leg goes with it.
    let unknown = call(&router, (Method::DELETE, &native(nobody)), b, in_b, None).await;
    let theirs = call(&router, (Method::DELETE, &native(alice)), b, in_b, None).await;
    assert_eq!(theirs.0, StatusCode::NOT_FOUND, "{}", theirs.1);
    assert_eq!(theirs, unknown);
    let (_, page) = call(&router, (Method::GET, &legs(alice)), a, in_a, None).await;
    assert_eq!(page["legs"].as_array().map(Vec::len), Some(1), "{page}");
    let (status, body) = call(&router, (Method::DELETE, &native(alice)), a, in_a, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(own().await, Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_shows_an_organization_its_own_legs_only() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    member(
        &state.db,
        &OrgId::default_org(),
        "root@example.com",
        "com.hashinbox",
    )
    .await;
    let in_default = session(&router, None, "root@example.com").await;
    // alice is organization a's, bob is b's. Block 0 holds t1 (alice pays
    // bob) and t3 (bob alone); t2 (alice pays bob) and t4 (alice alone) are
    // pending.
    let mut conn = state.db.conn().await.expect("a connection");
    conn.batch_execute(&super::support::db::blobs(
        "INSERT INTO wallet (id, org_id, chain, network, address) VALUES
          ('bitcoin.regtest.alice','a','bitcoin','regtest','alice'),
          ('bitcoin.regtest.bob','b','bitcoin','regtest','bob');
         INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, indexed_at,
           state) VALUES
          ('bitcoin.regtest.alice.native','bitcoin.regtest.alice','native',0,0,0,0),
          ('bitcoin.regtest.bob.native','bitcoin.regtest.bob','native',0,0,0,0);
         INSERT INTO block (id, chain, network, position, height, hash) VALUES
          ('bitcoin.regtest.00','bitcoin','regtest',0,0,x'00');
         INSERT INTO \"transaction\" (id, block, chain, network, txid, \"order\", state, bytes,
           broadcasted_at, position) VALUES
          ('bitcoin.regtest.t1','bitcoin.regtest.00','bitcoin','regtest','t1',0,1,x'00',NULL,0),
          ('bitcoin.regtest.t3','bitcoin.regtest.00','bitcoin','regtest','t3',1,1,x'00',NULL,0),
          ('bitcoin.regtest.t2',NULL,'bitcoin','regtest','t2',NULL,0,x'00',1000,NULL),
          ('bitcoin.regtest.t4',NULL,'bitcoin','regtest','t4',NULL,0,x'00',2000,NULL);
         INSERT INTO leg (id, block, \"transaction\", leg_index, kind, address, asset, amount,
           wallet_index_id, position, seq, total, total_received, total_sent) VALUES
          ('bitcoin.regtest.t1.0','bitcoin.regtest.00','bitcoin.regtest.t1',0,1,'alice','native',
            '5','bitcoin.regtest.alice.native',0,1,'-5','0','5'),
          ('bitcoin.regtest.t1.1','bitcoin.regtest.00','bitcoin.regtest.t1',1,0,'bob','native',
            '5','bitcoin.regtest.bob.native',0,1,'5','5','0'),
          ('bitcoin.regtest.t3.0','bitcoin.regtest.00','bitcoin.regtest.t3',0,0,'bob','native',
            '1','bitcoin.regtest.bob.native',0,2,'6','6','0'),
          ('bitcoin.regtest.t2.0',NULL,'bitcoin.regtest.t2',0,1,'alice','native',
            '2','bitcoin.regtest.alice.native',NULL,NULL,NULL,NULL,NULL),
          ('bitcoin.regtest.t2.1',NULL,'bitcoin.regtest.t2',1,0,'bob','native',
            '2','bitcoin.regtest.bob.native',NULL,NULL,NULL,NULL,NULL),
          ('bitcoin.regtest.t4.0',NULL,'bitcoin.regtest.t4',0,1,'alice','native',
            '3','bitcoin.regtest.alice.native',NULL,NULL,NULL,NULL,NULL);",
    ))
    .await
    .expect("seeded");
    drop(conn);

    // A list as (txid, the addresses of its legs), page by page of `limit`.
    let listed = async |host: Option<&str>, token: &str, uri: &str, limit: usize| {
        let mut seen = Vec::new();
        let mut cursor = String::new();
        loop {
            let join = if uri.contains('?') { '&' } else { '?' };
            let uri = format!("{uri}{join}limit={limit}{cursor}");
            let (status, page) = call(&router, (Method::GET, &uri), host, Some(token), None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {page}");
            for transaction in page["transactions"].as_array().expect("transactions") {
                let legs = transaction["legs"].as_array().expect("legs");
                let of = |leg: &Value| leg["address"].as_str().expect("an address").to_owned();
                let txid = transaction["txid"].as_str().expect("a txid").to_owned();
                seen.push((txid, legs.iter().map(of).collect::<Vec<_>>()));
            }
            match page["next_cursor"].as_str() {
                Some(next) => cursor = format!("&cursor={next}"),
                None => return seen,
            }
        }
    };
    let own = |txids: &[&str], address: &str| -> Vec<(String, Vec<String>)> {
        let legs = vec![address.to_owned()];
        let of = |txid: &&str| ((*txid).to_owned(), legs.clone());
        txids.iter().map(of).collect()
    };
    let all = "/v1/networks/bitcoin/regtest/transactions";
    let pending = "/v1/networks/bitcoin/regtest/transactions?pending=true";
    let block = "/v1/networks/bitcoin/regtest/blocks/0/transactions";
    let (a, b) = (Some(A_HOST), Some(B_HOST));
    for limit in [100, 1] {
        // Each organization: the transactions it has a leg in, with its legs
        // only; a page of one walks each of them once.
        assert_eq!(
            listed(a, &in_a, all, limit).await,
            own(&["t4", "t2", "t1"], "alice"),
            "a, all, pages of {limit}"
        );
        assert_eq!(
            listed(b, &in_b, all, limit).await,
            own(&["t2", "t3", "t1"], "bob"),
            "b, all, pages of {limit}"
        );
        assert_eq!(
            listed(a, &in_a, pending, limit).await,
            own(&["t2", "t4"], "alice"),
            "a, pending, pages of {limit}"
        );
        assert_eq!(
            listed(b, &in_b, pending, limit).await,
            own(&["t2"], "bob"),
            "b, pending, pages of {limit}"
        );
        assert_eq!(
            listed(a, &in_a, block, limit).await,
            own(&["t1"], "alice"),
            "a, block 0, pages of {limit}"
        );
        assert_eq!(
            listed(b, &in_b, block, limit).await,
            own(&["t1", "t3"], "bob"),
            "b, block 0, pages of {limit}"
        );
        // An organization with no wallet in them sees none.
        for uri in [all, pending, block] {
            assert_eq!(listed(None, &in_default, uri, limit).await, [], "{uri}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trigger_slug_is_each_organizations_own() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let (a, b) = (Some(A_HOST), Some(B_HOST));
    let (in_a, in_b) = (Some(in_a.as_str()), Some(in_b.as_str()));
    let sweep = "/v1/triggers/sweep";
    let create = (Method::POST, "/v1/triggers");
    let list = (Method::GET, "/v1/triggers");
    let from = |index: &str| json!({"ids": [index]});
    let batch = |from: &str| Some(json!({"triggers": [pays("sweep", from, "x")]}));

    // Both organizations name a trigger `sweep`; neither is told of the other's.
    let (status, body) = call(&router, create.clone(), a, in_a, batch("of-a")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = call(&router, create.clone(), b, in_b, batch("of-b")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = call(&router, create, a, in_a, batch("again")).await;
    assert_eq!(status, StatusCode::CONFLICT, "its own is taken: {body}");
    let named = &body["details"]["fields"][0]["field"];
    assert_eq!(named, "id", "the id, not the organization: {body}");
    for (host, token, index) in [(a, in_a, "of-a"), (b, in_b, "of-b")] {
        let (status, read) = call(&router, (Method::GET, sweep), host, token, None).await;
        assert_eq!((status, &read["selector"]), (StatusCode::OK, &from(index)));
        let (_, listed) = call(&router, list.clone(), host, token, None).await;
        let listed = listed["triggers"].as_array().expect("triggers").clone();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0]["selector"], from(index));
    }

    // Replacing a's leaves b's as it was: also were their groups one (a group
    // is a random id of one create call, so only by hand).
    let mut conn = state.db.conn().await.expect("a connection");
    conn.batch_execute(
        "UPDATE \"trigger\" SET group_id = (SELECT group_id FROM \"trigger\"
           WHERE org_id = 'a' AND id = 'sweep') WHERE org_id = 'b' AND id = 'sweep'",
    )
    .await
    .expect("one group");
    drop(conn);
    let mut replaced = pays("sweep", "of-a-2", "x");
    replaced.as_object_mut().expect("an object").remove("id");
    let (status, body) = call(
        &router,
        (Method::PUT, sweep),
        a,
        in_a,
        Some(replaced.clone()),
    )
    .await;
    assert_eq!(
        (status, &body["selector"]),
        (StatusCode::OK, &from("of-a-2"))
    );
    let (_, read) = call(&router, (Method::GET, sweep), b, in_b, None).await;
    assert_eq!(read["selector"], from("of-b"), "{read}");

    // What a round saw is kept on its own organization's trigger, and only
    // while that one is enabled: a pauses its `sweep`, and a round that read
    // it before keeps nothing, on a's or on b's.
    let mut paused = pays("sweep", "of-a-2", "x");
    let fields = paused.as_object_mut().expect("an object");
    fields.remove("id");
    fields.insert("enabled".to_owned(), json!(false));
    let (status, body) = call(&router, (Method::PUT, sweep), a, in_a, Some(paused)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let last = ::trigger::LastRound {
        at: 77,
        confirmed: 0,
        stats: ::trigger::Stats::default(),
        refused: None,
    };
    let (org_a, org_b) = (OrgId::parse("a").unwrap(), OrgId::parse("b").unwrap());
    let keep = async |org: &OrgId| {
        dsql::with_conn(&state.db, async |c| {
            crate::models::trigger::db::update_last_round(c, org, "sweep", &last).await
        })
        .await
        .expect("a write")
    };
    let last_round = async |host: Option<&str>, token: Option<&str>| {
        let (_, read) = call(&router, (Method::GET, sweep), host, token, None).await;
        read["last_round"].clone()
    };
    assert_eq!(keep(&org_a).await, 0, "a's is paused");
    assert_eq!(
        last_round(b, in_b).await,
        Value::Null,
        "b's was not a's to write"
    );
    assert_eq!(keep(&org_b).await, 1);
    assert_eq!(last_round(b, in_b).await["at"], 77);
    assert_eq!(
        last_round(a, in_a).await,
        Value::Null,
        "a's was not b's to write"
    );

    // Each has its own runs: a page of one holds its own latest, whatever
    // the other's are.
    let mut conn = state.db.conn().await.expect("a connection");
    conn.batch_execute(
        "INSERT INTO trigger_run (org_id, id, \"trigger\", started_at, jobs, stats) VALUES
          ('a','sweep.5','sweep',5,'[]','{}'),
          ('b','sweep.8','sweep',8,'[]','{}'),
          ('b','sweep.9','sweep',9,'[]','{}')",
    )
    .await
    .expect("runs");
    drop(conn);
    for (host, token, latest) in [(a, in_a, 5), (b, in_b, 9)] {
        let uri = (Method::GET, "/v1/triggers/sweep/runs?limit=1");
        let (status, page) = call(&router, uri, host, token, None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["runs"][0]["started_at"], latest, "{page}");
    }

    // A slug only b has is unknown in a, to read, replace or delete; its runs
    // page is an unknown trigger's: empty.
    let only = Some(json!({"triggers": [pays("only-b", "of-b", "x")]}));
    let (status, body) = call(&router, (Method::POST, "/v1/triggers"), b, in_b, only).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let theirs = "/v1/triggers/only-b";
    let nobodys = "/v1/triggers/nobodys";
    for (method, body) in [
        (Method::GET, None),
        (Method::PUT, Some(replaced)),
        (Method::DELETE, None),
    ] {
        let unknown = call(&router, (method.clone(), nobodys), a, in_a, body.clone()).await;
        let other = call(&router, (method.clone(), theirs), a, in_a, body).await;
        assert_eq!(other.0, StatusCode::NOT_FOUND, "{method}: {}", other.1);
        assert_eq!(other, unknown, "{method}");
    }
    let runs = |trigger: &str| format!("{trigger}/runs");
    let unknown = call(&router, (Method::GET, &runs(nobodys)), a, in_a, None).await;
    let other = call(&router, (Method::GET, &runs(theirs)), a, in_a, None).await;
    assert_eq!(other.1, json!({"runs": [], "next_cursor": null}));
    assert_eq!(other, unknown);
    let (status, read) = call(&router, (Method::GET, theirs), b, in_b, None).await;
    assert_eq!((status, &read["selector"]), (StatusCode::OK, &from("of-b")));

    // Deleting a's leaves b's.
    let (status, body) = call(&router, (Method::DELETE, sweep), a, in_a, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = call(&router, (Method::GET, sweep), a, in_a, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, read) = call(&router, (Method::GET, sweep), b, in_b, None).await;
    assert_eq!((status, &read["selector"]), (StatusCode::OK, &from("of-b")));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_organizations_triggers_of_one_slug_act_in_one_round_each_on_its_own() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    // In each organization a keyed payer and a watched payee, indexed through
    // block 0, the confirmed one.
    let mut conn = state.db.conn().await.expect("a connection");
    conn.batch_execute(&super::support::db::blobs(
        "INSERT INTO wallet (id, org_id, chain, network, address, curve, secret) VALUES
          ('bitcoin.regtest.pa','a','bitcoin','regtest','pa','secp256k1',x'01'),
          ('bitcoin.regtest.qa','a','bitcoin','regtest','qa',NULL,NULL),
          ('bitcoin.regtest.pb','b','bitcoin','regtest','pb','secp256k1',x'01'),
          ('bitcoin.regtest.qb','b','bitcoin','regtest','qb',NULL,NULL);
         INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, indexed_at,
           state) VALUES
          ('bitcoin.regtest.pa.native','bitcoin.regtest.pa','native',0,0,0,0),
          ('bitcoin.regtest.qa.native','bitcoin.regtest.qa','native',0,0,0,0),
          ('bitcoin.regtest.pb.native','bitcoin.regtest.pb','native',0,0,0,0),
          ('bitcoin.regtest.qb.native','bitcoin.regtest.qb','native',0,0,0,0);
         INSERT INTO network_index (chain, network, tip, confirmed)
           VALUES ('bitcoin','regtest',0,0)
           ON CONFLICT (chain, network) DO UPDATE SET tip = 0, confirmed = 0;",
    ))
    .await
    .expect("seeded");
    drop(conn);
    // Both name their trigger `sweep`: each pays from its payer to its payee.
    for (host, token, payer, payee) in [
        (
            A_HOST,
            &in_a,
            "bitcoin.regtest.pa.native",
            "bitcoin.regtest.qa.native",
        ),
        (
            B_HOST,
            &in_b,
            "bitcoin.regtest.pb.native",
            "bitcoin.regtest.qb.native",
        ),
    ] {
        let batch = Some(json!({"triggers": [pays("sweep", payer, payee)]}));
        let create = (Method::POST, "/v1/triggers");
        let (status, body) = call(&router, create, Some(host), Some(token), batch).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    // The jobs each organization's runs page shows, run by run, as their
    // senders; and every send job queued, as its sender.
    let runs = async |host: &str, token: &str| -> Vec<Vec<String>> {
        let uri = (Method::GET, "/v1/triggers/sweep/runs");
        let (status, page) = call(&router, uri, Some(host), Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let mut senders = Vec::new();
        for run in page["runs"].as_array().expect("runs") {
            let mut of_run = Vec::new();
            for job in run["jobs"].as_array().expect("jobs") {
                let uri = format!("/v1/jobs/{}", job["id"].as_str().expect("a job id"));
                let (_, job) =
                    call(&router, (Method::GET, &uri), Some(host), Some(token), None).await;
                of_run.push(
                    job["input"]["address"]
                        .as_str()
                        .expect("a sender")
                        .to_owned(),
                );
            }
            senders.push(of_run);
        }
        senders
    };
    let sends = async |host: &str, token: &str| -> Vec<String> {
        let uri = (Method::GET, "/v1/jobs?kind=broadcast");
        let (_, jobs) = call(&router, uri, Some(host), Some(token), None).await;
        let jobs = jobs["jobs"].as_array().expect("jobs");
        let sender = |job: &Value| {
            job["input"]["address"]
                .as_str()
                .expect("a sender")
                .to_owned()
        };
        let mut senders: Vec<String> = jobs.iter().map(sender).collect();
        senders.sort();
        senders
    };

    // One round: both act at the same moment, so their runs share one id.
    // Each queued its own send, once, and shows only its own.
    let job = round(&state).await;
    assert_eq!(job.status, tasks::Status::Done, "{:?}", job.reason);
    assert_eq!(sends(A_HOST, &in_a).await, ["pa"]);
    assert_eq!(sends(B_HOST, &in_b).await, ["pb"]);
    assert_eq!(runs(A_HOST, &in_a).await, [["pa"]]);
    assert_eq!(runs(B_HOST, &in_b).await, [["pb"]]);

    // b pauses its trigger. The next round (it waits for its network's sends
    // ahead of it, so they end first) reads a's trigger with a's own latest
    // run, of the two of that id, and its new run is a's latest only: one
    // more send, a's.
    let mut paused = pays(
        "sweep",
        "bitcoin.regtest.pb.native",
        "bitcoin.regtest.qb.native",
    );
    let fields = paused.as_object_mut().expect("an object");
    fields.remove("id");
    fields.insert("enabled".to_owned(), json!(false));
    let uri = (Method::PUT, "/v1/triggers/sweep");
    let (status, body) = call(&router, uri, Some(B_HOST), Some(&in_b), Some(paused)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut conn = state.db.conn().await.expect("a connection");
    conn.batch_execute("UPDATE q SET status = 2 WHERE kind = 'broadcast'")
        .await
        .expect("the sends ended");
    drop(conn);
    tokio::time::sleep(Duration::from_millis(5)).await;
    let job = round(&state).await;
    assert_eq!(job.status, tasks::Status::Done, "{:?}", job.reason);
    assert_eq!(sends(A_HOST, &in_a).await, ["pa", "pa"]);
    assert_eq!(sends(B_HOST, &in_b).await, ["pb"]);
    assert_eq!(runs(A_HOST, &in_a).await, [["pa"], ["pa"]]);
    assert_eq!(runs(B_HOST, &in_b).await, [["pb"]]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trigger_selects_and_pays_among_its_organizations_wallets_only() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    // In each organization keyed payers tagged `hot` (two in a, one in b) and
    // a watched payee tagged `cold`, indexed through block 0, the confirmed
    // one.
    let mut conn = state.db.conn().await.expect("a connection");
    conn.batch_execute(&super::support::db::blobs(
        "INSERT INTO wallet (id, org_id, chain, network, address, curve, secret, tags) VALUES
          ('bitcoin.regtest.pa','a','bitcoin','regtest','pa','secp256k1',x'01','[\"hot\"]'),
          ('bitcoin.regtest.pa2','a','bitcoin','regtest','pa2','secp256k1',x'02','[\"hot\"]'),
          ('bitcoin.regtest.qa','a','bitcoin','regtest','qa',NULL,NULL,'[\"cold\"]'),
          ('bitcoin.regtest.pb','b','bitcoin','regtest','pb','secp256k1',x'01','[\"hot\"]'),
          ('bitcoin.regtest.qb','b','bitcoin','regtest','qb',NULL,NULL,'[\"cold\"]');
         INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, indexed_at,
           state) VALUES
          ('bitcoin.regtest.pa.native','bitcoin.regtest.pa','native',0,0,0,0),
          ('bitcoin.regtest.pa2.native','bitcoin.regtest.pa2','native',0,0,0,0),
          ('bitcoin.regtest.qa.native','bitcoin.regtest.qa','native',0,0,0,0),
          ('bitcoin.regtest.pb.native','bitcoin.regtest.pb','native',0,0,0,0),
          ('bitcoin.regtest.qb.native','bitcoin.regtest.qb','native',0,0,0,0);
         INSERT INTO network_index (chain, network, tip, confirmed)
           VALUES ('bitcoin','regtest',0,0)
           ON CONFLICT (chain, network) DO UPDATE SET tip = 0, confirmed = 0;",
    ))
    .await
    .expect("seeded");
    drop(conn);
    // The same trigger in both: from every `hot` wallet to the `cold` one.
    // The tags are on both organizations' wallets, the selectors are equal.
    for (host, token) in [(A_HOST, &in_a), (B_HOST, &in_b)] {
        let sweep = pays_by("sweep", &json!({"tag": "hot"}), &json!({"tag": "cold"}));
        let create = (Method::POST, "/v1/triggers");
        let batch = Some(json!({"triggers": [sweep]}));
        let (status, body) = call(&router, create, Some(host), Some(token), batch).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    let job = round(&state).await;
    assert_eq!(job.status, tasks::Status::Done, "{:?}", job.reason);
    // Each organization's payers paid its own payee, and nobody else's;
    // each reads its own payments.
    let sent = async |host: &str, token: &str| {
        let uri = (Method::GET, "/v1/jobs?kind=broadcast");
        let (_, jobs) = call(&router, uri, Some(host), Some(token), None).await;
        let text = |job: &Value, field: &str| job["input"][field].as_str().expect(field).to_owned();
        let jobs = jobs["jobs"].as_array().expect("jobs");
        let pairs = jobs
            .iter()
            .map(|job| (text(job, "address"), text(job, "to")));
        let mut sent: Vec<_> = pairs.collect();
        sent.sort();
        sent
    };
    let pair = |from: &str, to: &str| (from.to_owned(), to.to_owned());
    let of_a = sent(A_HOST, &in_a).await;
    assert_eq!(of_a, [pair("pa", "qa"), pair("pa2", "qa")]);
    assert_eq!(sent(B_HOST, &in_b).await, [pair("pb", "qb")]);
    // What each organization's round saw is kept on its own trigger: its own
    // wallets, not the three that carry the tag.
    for (host, token, selected) in [(A_HOST, &in_a, 2), (B_HOST, &in_b, 1)] {
        let uri = (Method::GET, "/v1/triggers/sweep");
        let (_, trigger) = call(&router, uri, Some(host), Some(token), None).await;
        assert_eq!(trigger["last_round"]["selected"], selected, "{trigger}");
    }
}

/// A log entry `id` of event `target` with `fields`; with `org`, an `org`
/// field too, as a span of that organization's, or its event, sends.
fn entry(id: i64, target: &str, org: Option<&OrgId>, fields: &[(&str, &str)]) -> Log {
    let named = org.map(|org| ("org".to_owned(), org.to_string()));
    let fields = fields
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()));
    let fields: BTreeMap<String, String> = fields.chain(named).collect();
    let kept = Log::new(id, tracing::Level::INFO, target.to_owned(), None, fields);
    Log { id, ..kept }
}

/// A reader, the ids each of its six filters reads, and the events it may
/// filter by.
type Reads<'a> = (Visibility, [&'a [i64]; 6], &'a [&'a str]);

/// The ids of the entries `filter` reads, as its page lists them.
async fn read(db: &crate::db::Db, filter: &LogFilter) -> Vec<i64> {
    let page = dsql::Page {
        after: None,
        limit: 100,
    };
    let logs = dsql::with_conn(db, async |c| log::db::find_page(c, filter, page).await);
    let logs = logs.await.expect("a page");
    logs.into_iter().map(|log| log.id).collect()
}

#[tokio::test]
async fn an_organization_reads_its_own_log_entries_and_the_default_one_the_servers_too() {
    let (_router, state, _directory) = app().await;
    let db = &state.db;
    let (a, b) = two_orgs(db).await;
    let default = OrgId::default_org();
    let regtest = ("network", "bitcoin/regtest");
    let entries = vec![
        entry(1, "auth.login.ok", Some(&a), &[]),
        entry(2, "auth.login.ok", Some(&b), &[]),
        entry(3, "setting.changed", Some(&default), &[]),
        // A node failing inside a request of a's: the server's own.
        entry(4, "rpc.http.failed", Some(&a), &[regtest]),
        entry(5, "index.leg", Some(&a), &[regtest, ("wallet", "w1")]),
        entry(6, "index.leg", Some(&b), &[regtest, ("wallet", "w2")]),
        entry(7, "trigger.fired", Some(&a), &[("trigger_id", "sweep")]),
        entry(8, "trigger.fired", Some(&b), &[("trigger_id", "sweep")]),
        entry(9, "app.start", None, &[]),
        // Its organization was not found when it was logged: the server's own.
        entry(10, "index.leg", None, &[regtest, ("wallet", "w1")]),
    ];
    let kept = entries.clone();
    dsql::with_conn(db, async |c| log::db::insert_all(c, kept).await)
        .await
        .expect("kept");

    // Each filter of one reader: every entry, a trigger's, a wallet's, a
    // network's, an event's, and all of them oldest first.
    let filters = |visibility: &Visibility| {
        let all = || LogFilter::of(visibility.clone());
        [
            all(),
            LogFilter {
                trigger_id: Some("sweep".to_owned()),
                ..all()
            },
            LogFilter {
                wallet_id: Some("bitcoin.regtest.w1".to_owned()),
                ..all()
            },
            LogFilter {
                network: Some(network()),
                ..all()
            },
            LogFilter {
                targets: vec!["index.leg".to_owned()],
                ..all()
            },
            LogFilter {
                after: Some(0),
                ..all()
            },
        ]
    };
    let readers: [Reads<'_>; 3] = [
        (
            Visibility::for_request(a.clone()),
            [&[7, 5, 1], &[7], &[5], &[5], &[5], &[1, 5, 7]],
            &["auth.login.ok", "index.leg", "trigger.fired"],
        ),
        (
            Visibility::for_request(b.clone()),
            [&[8, 6, 2], &[8], &[], &[6], &[6], &[2, 6, 8]],
            &["auth.login.ok", "index.leg", "trigger.fired"],
        ),
        (
            Visibility::for_request(default),
            [&[10, 9, 4, 3], &[], &[10], &[10, 4], &[10], &[3, 4, 9, 10]],
            &[
                "app.start",
                "index.leg",
                "rpc.http.failed",
                "setting.changed",
            ],
        ),
    ];
    for (visibility, pages, events) in readers {
        for (filter, page) in filters(&visibility).iter().zip(pages) {
            let ids = read(db, filter).await;
            assert_eq!(ids, page, "{filter:?}");
            // The live stream's filter reads in memory what the statement reads.
            for entry in &entries {
                let (heard, listed) = (filter.matches(entry), ids.contains(&entry.id));
                assert_eq!(heard, listed, "entry {} by {filter:?}", entry.id);
            }
        }
        let targets = dsql::with_conn(db, async |c| log::db::find_targets(c, &visibility).await);
        assert_eq!(targets.await.expect("the events"), events, "{visibility:?}");
    }
}

#[tokio::test]
async fn an_organizations_entries_outside_a_job_are_pruned_by_its_own_count() {
    use tasks::{Admission, Job, Store as _, Topic};

    let (_router, state, _directory) = app().await;
    let db = &state.db;
    let (a, b) = two_orgs(db).await;
    let default = OrgId::default_org();
    let job = Job::new(Topic::parse("a-send").expect("a topic"), "k", json!({}));
    let Admission::Queued(job) = state.queue.enqueue(job, false).await.expect("queued") else {
        panic!("a new job");
    };
    let job = job.0.to_string();
    let (regtest, in_job) = (("network", "bitcoin/regtest"), ("job_id", job.as_str()));
    let outside = |ids: std::ops::RangeInclusive<i64>, org: Option<&OrgId>| {
        let event = if org.is_some() {
            "auth.login.ok"
        } else {
            "app.start"
        };
        let entries = ids.map(|id| entry(id, event, org, &[]));
        entries.collect::<Vec<_>>()
    };
    // b's few are older than any of a's: a's count never reaches them.
    let mut entries = outside(1..=3, Some(&b));
    entries.push(entry(11, "send.sign.signed", Some(&a), &[in_job]));
    entries.extend(outside(12..=18, Some(&a)));
    // a's newest are in a job: they are not counted in its entries outside one.
    entries.push(entry(19, "send.end.final", Some(&a), &[in_job]));
    entries.push(entry(20, "send.end.final", Some(&a), &[in_job]));
    entries.extend(outside(21..=26, None));
    entries.push(entry(31, "node.demoted", None, &[regtest]));
    entries.push(entry(32, "node.demoted", None, &[regtest]));
    entries.extend(outside(41..=43, Some(&default)));
    dsql::with_conn(db, async |c| log::db::insert_all(c, entries).await)
        .await
        .expect("kept");

    let pruned = dsql::with_conn(db, async |c| {
        let servers = log::db::delete_jobless_beyond_per_network(c, 4).await?;
        let theirs = log::db::delete_jobless_beyond_per_org(c, 4).await?;
        Ok::<_, error::Error>((servers, theirs))
    });
    let pruned = pruned.await.expect("pruned");
    assert_eq!(
        pruned,
        (2, 3),
        "the server's two oldest of no network, a's three oldest"
    );
    let left = |visibility: Visibility| async move {
        let mut ids = read(db, &LogFilter::of(visibility)).await;
        ids.reverse();
        ids
    };
    let of_a = left(Visibility::Org(a)).await;
    assert_eq!(
        of_a,
        [11, 15, 16, 17, 18, 19, 20],
        "its newest four outside a job, and its job's"
    );
    assert_eq!(
        left(Visibility::Org(b)).await,
        [1, 2, 3],
        "b's are counted apart"
    );
    let ours = left(Visibility::OrgAndSystem(default)).await;
    assert_eq!(
        ours,
        [23, 24, 25, 26, 31, 32, 41, 42, 43],
        "the server's per network, the default's apart"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_organizations_log_lists_and_streams_its_own_events_only() {
    use tracing::instrument::WithSubscriber as _;

    let (_, db, _directory) = seeded().await;
    let build = |feed: &crate::usecase::logs::Feed| {
        api::router(Arc::new(AppState {
            container: container(&db, Arc::new(Script::default())),
            db: db.clone(),
            queue: crate::usecase::tasks::queue(db.clone()),
            actions: Arc::new(crate::usecase::workers::trigger::actions::registry()),
            logs: feed.clone(),
            candles: Default::default(),
            chains: Default::default(),
            root_exists: Default::default(),
            stream: httpio::sse::SseStream::default().lifetime(Duration::from_millis(300)),
        }))
    };
    let feed = crate::usecase::logs::feed();
    let router = build(&feed);
    let dispatch = super::routes::subscriber(&db, feed);
    let logged = async {
        let (in_a, in_b) = two_roots(&router, &db).await;
        member(
            &db,
            &OrgId::default_org(),
            "ops@example.com",
            "com.hashinbox",
        )
        .await;
        let ours = session(&router, None, "ops@example.com").await;
        let uri = (Method::PUT, "/v1/settings/instance");
        let renamed = Some(json!({"value": "A"}));
        let (status, body) = call(&router, uri, Some(A_HOST), Some(&in_a), renamed).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // The server's own, though the span they run in is a request of a's: a
        // node's failure, a failure's cause chain, a library's line.
        tracing::info_span!("request", org = "a").in_scope(|| {
            tracing::warn!(target: "rpc.http.failed", status = "429", "A node failed");
            tracing::warn!(target: "api.error", error = "the cause chain", "A request failed");
            tracing::info!(target: "hyper_util::client", "A library's line");
        });
        (in_a, in_b, ours)
    };
    let (in_a, in_b, ours) = logged.with_subscriber(dispatch.clone()).await;
    let readers = [(Some(A_HOST), &in_a), (Some(B_HOST), &in_b), (None, &ours)];

    // The events of a reader's entries, newest first, once the last one
    // logged is stored (one writer stores them in order).
    let listed = async |host: Option<&str>, token: &str| {
        let (status, body) =
            call(&router, (Method::GET, "/v1/logs"), host, Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let logs = body["logs"].as_array().cloned().unwrap_or_default();
        let event = |log: &Value| log["target"].as_str().unwrap_or_default().to_owned();
        logs.iter().map(event).collect::<Vec<String>>()
    };
    super::support::until("the entries stored", || async {
        let events = listed(None, &ours).await;
        let last = events.iter().any(|event| event == "hyper_util::client");
        last.then_some(()).ok_or(format!("{events:?}"))
    })
    .await;
    assert_eq!(
        listed(Some(A_HOST), &in_a).await,
        ["setting.changed", "auth.login.ok"]
    );
    assert_eq!(listed(Some(B_HOST), &in_b).await, ["auth.login.ok"]);
    let servers = listed(None, &ours).await;
    for event in [
        "hyper_util::client",
        "api.error",
        "rpc.http.failed",
        "auth.login.ok",
    ] {
        assert!(
            servers.iter().any(|kept| kept == event),
            "{event}: {servers:?}"
        );
    }
    let logins = servers
        .iter()
        .filter(|event| *event == "auth.login.ok")
        .count();
    assert_eq!(logins, 1, "its own login alone: {servers:?}");
    assert!(
        !servers.iter().any(|event| event == "setting.changed"),
        "{servers:?}"
    );

    // The events a reader may filter by are those of the entries it reads.
    let events = async |host: Option<&str>, token: &str| {
        let uri = (Method::GET, "/v1/logs/targets");
        let (_, body) = call(&router, uri, host, Some(token), None).await;
        let events = body["targets"].as_array().cloned().unwrap_or_default();
        let events = events
            .iter()
            .filter_map(|event| event.as_str().map(str::to_owned));
        events.collect::<Vec<String>>()
    };
    assert_eq!(
        events(Some(A_HOST), &in_a).await,
        ["auth.login.ok", "setting.changed"]
    );
    assert_eq!(events(Some(B_HOST), &in_b).await, ["auth.login.ok"]);
    let servers = events(None, &ours).await;
    assert!(
        servers.iter().any(|event| event == "api.error"),
        "{servers:?}"
    );
    assert!(
        !servers.iter().any(|event| event == "setting.changed"),
        "{servers:?}"
    );

    // The stream, resumed from before them all: what the feed still holds,
    // then, on a server started again (a new feed), what the table holds.
    let window = async |router: &Router, uri: &str, host: Option<&str>, token: &str| {
        let bearer = format!("Bearer {token}");
        let mut headers = vec![("authorization", bearer.as_str())];
        headers.extend(host.map(|host| ("host", host)));
        let (status, sent) = super::routes::events(router, uri, &headers).await;
        assert_eq!(status, StatusCode::OK, "{sent:?}");
        let entries = sent.iter().filter(|(event, ..)| event.is_empty());
        let entries =
            entries.map(|(_, data, _)| serde_json::from_str::<Value>(data).expect("an entry"));
        let event = |log: Value| match log["message"].as_str() {
            Some(message) => message.to_owned(),
            None => log["target"].as_str().unwrap_or_default().to_owned(),
        };
        entries.map(event).collect::<Vec<String>>()
    };
    let resumed = "/v1/logs/stream?cursor=0";
    let again = build(&crate::usecase::logs::feed());
    for router in [&router, &again] {
        let heard = window(router, resumed, Some(A_HOST), &in_a).await;
        assert_eq!(
            heard,
            ["auth.login.ok", "setting.changed"],
            "a's, oldest first"
        );
        let heard = window(router, resumed, Some(B_HOST), &in_b).await;
        assert_eq!(heard, ["auth.login.ok"], "b's");
    }

    // And live: each window hears its organization's new entries, the
    // default one's the server's too.
    let open = readers.map(|(host, token)| {
        let (router, token) = (router.clone(), token.clone());
        tokio::spawn(async move { window(&router, "/v1/logs/stream", host, &token).await })
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    tracing::dispatcher::with_default(&dispatch, || {
        let failed = |org: &str, message: &str| {
            let request = tracing::info_span!("request", org);
            request.in_scope(|| tracing::info!(target: "auth.login.failed", "{message}"));
        };
        failed("a", "a's");
        failed("b", "b's");
        tracing::warn!(target: "index.reorg", "the server's");
    });
    let [of_a, of_b, of_ours] = open;
    assert_eq!(of_a.await.expect("a window"), ["a's"]);
    assert_eq!(of_b.await.expect("a window"), ["b's"]);
    assert_eq!(of_ours.await.expect("a window"), ["the server's"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_workers_do_for_an_organization_is_logged_as_its_own() {
    use base::{
        BlockStore, Decimal, Holding, WalletIndexStore,
        testing::fixtures::{block, payment, run},
    };
    use tasks::{Task, testing::claim};
    use tracing::{Instrument as _, instrument::WithSubscriber as _};

    use crate::usecase::workers::broadcast::{self, Broadcast};

    let (stores, db, _directory) = seeded().await;
    let script = Arc::new(Script::default());
    // In each organization a payer with its key and a watched payee, each
    // indexed from block 0. Kept as the store's tests keep one (in the
    // default organization), then given to its own.
    let regtest = network();
    for name in ["pa", "pb"] {
        super::storage::keep(&db, &script.keys.keyed(name)).await;
    }
    for name in ["pa", "qa", "pb", "qb"] {
        super::storage::watch(&stores, &super::storage::address(&regtest, name), 0).await;
    }
    let feed = crate::usecase::logs::feed();
    let state = Arc::new(AppState {
        container: container(&db, script),
        db: db.clone(),
        queue: crate::usecase::tasks::queue(db.clone()),
        actions: Arc::new(crate::usecase::workers::trigger::actions::registry()),
        logs: feed.clone(),
        candles: Default::default(),
        chains: Default::default(),
        root_exists: Default::default(),
        stream: Default::default(),
    });
    let router = api::router(state.clone());
    let (in_a, in_b) = two_roots(&router, &db).await;
    member(
        &db,
        &OrgId::default_org(),
        "ops@example.com",
        "com.hashinbox",
    )
    .await;
    let ours = session(&router, None, "ops@example.com").await;
    let mut conn = db.conn().await.expect("a connection");
    conn.batch_execute(
        "UPDATE wallet SET org_id = 'a' WHERE address IN ('pa', 'qa');
         UPDATE wallet SET org_id = 'b' WHERE address IN ('pb', 'qb');",
    )
    .await
    .expect("given");
    drop(conn);
    // A node, so a payment's run has one to call (the script's own
    // broadcaster takes the payment; the node is never asked).
    super::routes::stored(&state.container, &db, vec!["http://a.invalid/".to_owned()]).await;
    // Both name a trigger `sweep`, paying from its payer to its payee. a has
    // one more that picks b's payer, so nothing of a's: skipped. b has one
    // more that pays from its two wallets to its two wallets: refused.
    let index = |name: &str| format!("bitcoin.regtest.{name}.native");
    let both = json!({"ids": [index("pb"), index("qb")]});
    let of_a = [
        pays("sweep", &index("pa"), &index("qa")),
        pays("idle", &index("pb"), &index("qa")),
    ];
    let of_b = [
        pays("sweep", &index("pb"), &index("qb")),
        pays_by("tangled", &both, &both),
    ];
    for (host, token, triggers) in [(A_HOST, &in_a, of_a), (B_HOST, &in_b, of_b)] {
        let batch = Some(json!({"triggers": triggers}));
        let create = (Method::POST, "/v1/triggers");
        let (status, body) = call(&router, create, Some(host), Some(token), batch).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    let dispatch = super::routes::subscriber(&db, feed);
    let worked = async {
        // The indexer, in its network's span as its job runs it, keeps a
        // block paying each payer, then settles each payer's index: the
        // chain holds 5 more than a's legs say, and what b's say.
        let indexed = async {
            let paid = vec![
                payment(&regtest, "ta", "pa", 50, None),
                payment(&regtest, "tb", "pb", 70, None),
            ];
            let blocks = vec![block(&regtest, 0, 0, vec![]), block(&regtest, 1, 0, paid)];
            let kept = BlockStore::insert(&stores, &run(&regtest, blocks)).await;
            kept.expect("kept");
            super::storage::confirm(&db, 1).await;
            let indexes = WalletIndexStore::find_all(&stores, &regtest).await;
            let indexes = indexes.expect("the indexes");
            for (payer, amount) in [("pa", 55_u64), ("pb", 70)] {
                let index = indexes.iter().find(|index| index.address.value == payer);
                let held = Holding {
                    position: 1,
                    amount: Decimal::from(amount),
                };
                let settled = WalletIndexStore::settle(&stores, index.expect("its index"), &held);
                assert!(settled.await.expect("settled"), "{payer}");
            }
        };
        indexed
            .instrument(crate::usecase::network_span(&regtest))
            .await;
        // One round fires both triggers, each queuing its payment; then each
        // payment runs once.
        let round = round(&state).await;
        assert_eq!(round.status, tasks::Status::Done, "{:?}", round.reason);
        let worker = Arc::new(Broadcast::new(state.container.clone(), db.clone()));
        let sends = claim(&state.queue, broadcast::KIND, 2, tasks::now()).await;
        assert_eq!(sends.len(), 2, "both payments are due");
        for send in sends {
            let mut task = Task::new(worker.clone(), send, Arc::new(state.queue.clone()));
            task.run().await;
            task.update().await.expect("its run stored");
        }
    };
    worked.with_subscriber(dispatch).await;

    // The entries a reader lists at `uri`, newest first.
    let listed = async |uri: &str, host: Option<&str>, token: &str| {
        let (status, body) = call(&router, (Method::GET, uri), host, Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["logs"].as_array().cloned().unwrap_or_default()
    };
    let events = |logs: &[Value]| -> std::collections::BTreeSet<String> {
        let event = |log: &Value| log["target"].as_str().unwrap_or_default().to_owned();
        logs.iter().map(event).collect()
    };
    // Stored once b's payment, the last one run, has an entry.
    let of_b = super::support::until("the entries stored", || async {
        let logs = listed("/v1/logs?limit=100", Some(B_HOST), &in_b).await;
        let sent = events(&logs).iter().any(|event| event.starts_with("send."));
        sent.then_some(logs.clone()).ok_or(format!("{logs:?}"))
    })
    .await;
    let of_a = listed("/v1/logs?limit=100", Some(A_HOST), &in_a).await;
    let servers = listed("/v1/logs?limit=100", None, &ours).await;

    // Each organization reads what was done for its wallets and its trigger:
    // every entry names it, none another's wallet.
    for (org, logs, other) in [
        ("a", &of_a, "bitcoin.regtest.pb"),
        ("b", &of_b, "bitcoin.regtest.pa"),
    ] {
        let kinds = events(logs);
        for event in ["index.leg", "trigger.fired", "send.sign.signed"] {
            assert!(kinds.contains(event), "{org} reads its {event}: {kinds:?}");
        }
        assert!(
            kinds
                .iter()
                .all(|event| log::TENANT.contains(&event.as_str())),
            "{kinds:?}"
        );
        for log in logs {
            assert_eq!(log["fields"]["org"], org, "{log}");
            assert_ne!(log["wallet_id"], other, "{log}");
        }
    }
    let adjusted = |logs: &[Value]| events(logs).contains("index.settle.adjusted");
    assert!(
        adjusted(&of_a) && !adjusted(&of_b),
        "the settle that adjusted a's index is a's"
    );
    let unchanged = |logs: &[Value]| events(logs).contains("index.settle.unchanged");
    assert!(
        unchanged(&of_b) && !unchanged(&of_a),
        "the settle that left b's index as it was is b's"
    );
    let skipped = |logs: &[Value]| events(logs).contains("trigger.skipped");
    assert!(
        skipped(&of_a) && !skipped(&of_b),
        "a's trigger that picked nothing is a's"
    );
    let refused = |logs: &[Value]| events(logs).contains("trigger.refused");
    assert!(
        refused(&of_b) && !refused(&of_a),
        "b's trigger that was refused is b's"
    );
    // The default organization reads the server's own: the block, the round;
    // none of what was done for a or b.
    let kinds = events(&servers);
    for event in ["index.block.matched", "trigger.round.acted"] {
        assert!(kinds.contains(event), "the server's {event}: {kinds:?}");
    }
    let theirs: Vec<&String> = kinds
        .iter()
        .filter(|event| log::TENANT.contains(&event.as_str()))
        .collect();
    assert!(
        theirs.is_empty(),
        "the default organization reads {theirs:?}"
    );

    // One slug, two triggers: each reads its own trigger's entry, which
    // names its own payment's job; that job's entries are its own too.
    let fired = async |host: &str, token: &str| {
        let logs = listed("/v1/logs?trigger_id=sweep", Some(host), token).await;
        assert_eq!(
            events(&logs).into_iter().collect::<Vec<_>>(),
            ["trigger.fired"]
        );
        assert_eq!(logs.len(), 1, "{logs:?}");
        logs[0]["job_id"].as_i64().expect("its payment's job")
    };
    let (job_a, job_b) = (fired(A_HOST, &in_a).await, fired(B_HOST, &in_b).await);
    assert_ne!(job_a, job_b);
    let none = listed("/v1/logs?trigger_id=sweep", None, &ours).await;
    assert!(none.is_empty(), "{none:?}");
    let of_job = format!("/v1/logs?job_id={job_a}");
    let own = listed(&of_job, Some(A_HOST), &in_a).await;
    assert!(events(&own).contains("send.sign.signed"), "{own:?}");
    let foreign = listed(&of_job, Some(B_HOST), &in_b).await;
    assert!(foreign.is_empty(), "b reads a's payment: {foreign:?}");
    let of_wallet = "/v1/logs?wallet_id=bitcoin.regtest.pa";
    let own = listed(of_wallet, Some(A_HOST), &in_a).await;
    assert!(events(&own).contains("index.leg"), "{own:?}");
    let foreign = listed(of_wallet, Some(B_HOST), &in_b).await;
    assert!(foreign.is_empty(), "b reads a's wallet: {foreign:?}");
}

#[tokio::test]
async fn the_stats_count_what_an_organization_keeps_and_the_default_one_every_block() {
    // The newest block's stamp, on the hour: the last day of chain time
    // ends with its hour.
    const TIP: i64 = 1_800_000_000;
    const HOUR: i64 = 3_600;

    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let default = OrgId::default_org();
    member(&state.db, &default, "ops@example.com", "com.hashinbox").await;
    let ours = session(&router, None, "ops@example.com").await;
    // a keeps two keys (ka, and na, never indexed) and watches wa; b keeps
    // kb; the default organization watches wd. Block 0, older than a day,
    // pays wa. Block 1 holds t1 (ka pays kb, and its fee) and t2 (ka's,
    // reverted), block 2 t3 (kb's), block 3 t5 (wd's) and a reward of kb's,
    // block 4, the tip, a transaction with no leg kept. t4 (ka's) is
    // pending; wa's balance was adjusted once, a leg of no block.
    let stamps = [
        TIP - 30 * HOUR,
        TIP - 2 * HOUR,
        TIP - 2 * HOUR + 60,
        TIP - HOUR,
        TIP,
    ];
    let blocks = stamps.iter().enumerate().map(|(position, stamp)| {
        format!(
            "('bitcoin.regtest.0{position}','bitcoin','regtest',{position},{position},\
             x'0{position}',{stamp})"
        )
    });
    let blocks = blocks.collect::<Vec<_>>().join(",");
    let mut conn = state.db.conn().await.expect("a connection");
    conn.batch_execute(&super::support::db::blobs(&format!(
        "INSERT INTO wallet (id, org_id, chain, network, address, curve, secret, tags) VALUES
          ('bitcoin.regtest.ka','a','bitcoin','regtest','ka','secp256k1',x'01','[\"cold\",\"hot\"]'),
          ('bitcoin.regtest.na','a','bitcoin','regtest','na','secp256k1',x'02','[]'),
          ('bitcoin.regtest.wa','a','bitcoin','regtest','wa',NULL,NULL,'[\"hot\"]'),
          ('bitcoin.regtest.kb','b','bitcoin','regtest','kb','secp256k1',x'03','[\"hot\"]'),
          ('bitcoin.regtest.wd','default','bitcoin','regtest','wd',NULL,NULL,'[]');
         INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, indexed_at,
           state) VALUES
          ('bitcoin.regtest.ka.native','bitcoin.regtest.ka','native',0,0,0,0),
          ('bitcoin.regtest.ka.tok','bitcoin.regtest.ka','tok',0,0,0,0),
          ('bitcoin.regtest.wa.native','bitcoin.regtest.wa','native',0,0,0,0),
          ('bitcoin.regtest.kb.native','bitcoin.regtest.kb','native',0,0,0,0),
          ('bitcoin.regtest.wd.native','bitcoin.regtest.wd','native',0,0,0,0);
         INSERT INTO block (id, chain, network, position, height, hash, timestamp) VALUES
          {blocks};
         INSERT INTO \"transaction\" (id, block, chain, network, txid, \"order\", state, bytes,
           broadcasted_at, position) VALUES
          ('bitcoin.regtest.t0','bitcoin.regtest.00','bitcoin','regtest','t0',0,1,x'00',NULL,0),
          ('bitcoin.regtest.t1','bitcoin.regtest.01','bitcoin','regtest','t1',0,1,x'00',NULL,1),
          ('bitcoin.regtest.t2','bitcoin.regtest.01','bitcoin','regtest','t2',1,2,x'00',NULL,1),
          ('bitcoin.regtest.t3','bitcoin.regtest.02','bitcoin','regtest','t3',0,1,x'00',NULL,2),
          ('bitcoin.regtest.t5','bitcoin.regtest.03','bitcoin','regtest','t5',0,1,x'00',NULL,3),
          ('bitcoin.regtest.t6','bitcoin.regtest.04','bitcoin','regtest','t6',0,1,x'00',NULL,4),
          ('bitcoin.regtest.t4',NULL,'bitcoin','regtest','t4',NULL,0,x'00',1000,NULL);
         INSERT INTO leg (id, block, \"transaction\", leg_index, kind, address, asset, amount,
           wallet_index_id, position, seq, total, total_received, total_sent) VALUES
          ('bitcoin.regtest.t0.0','bitcoin.regtest.00','bitcoin.regtest.t0',0,0,'wa','native',
            '9','bitcoin.regtest.wa.native',0,1,'9','9','0'),
          ('bitcoin.regtest.t1.0','bitcoin.regtest.01','bitcoin.regtest.t1',0,1,'ka','native',
            '5','bitcoin.regtest.ka.native',1,1,'-5','0','5'),
          ('bitcoin.regtest.t1.1','bitcoin.regtest.01','bitcoin.regtest.t1',1,0,'kb','native',
            '5','bitcoin.regtest.kb.native',1,1,'5','5','0'),
          ('bitcoin.regtest.t1.2','bitcoin.regtest.01','bitcoin.regtest.t1',2,4,'ka','native',
            '1','bitcoin.regtest.ka.native',1,2,'-6','0','6'),
          ('bitcoin.regtest.t2.0','bitcoin.regtest.01','bitcoin.regtest.t2',0,1,'ka','tok',
            '2','bitcoin.regtest.ka.tok',1,1,'-2','0','2'),
          ('bitcoin.regtest.t3.0','bitcoin.regtest.02','bitcoin.regtest.t3',0,0,'kb','native',
            '1','bitcoin.regtest.kb.native',2,2,'6','6','0'),
          ('bitcoin.regtest.t5.0','bitcoin.regtest.03','bitcoin.regtest.t5',0,0,'wd','native',
            '4','bitcoin.regtest.wd.native',3,1,'4','4','0'),
          ('bitcoin.regtest.t4.0',NULL,'bitcoin.regtest.t4',0,1,'ka','native',
            '3','bitcoin.regtest.ka.native',NULL,NULL,NULL,NULL,NULL),
          ('bitcoin.regtest.r3.0','bitcoin.regtest.03',NULL,0,5,'kb','native',
            '1','bitcoin.regtest.kb.native',3,3,'7','7','0'),
          ('bitcoin.regtest.wa.a0',NULL,NULL,0,6,'wa','native',
            '2','bitcoin.regtest.wa.native',0,2,'11','9','0');"
    )))
    .await
    .expect("seeded");
    drop(conn);
    // a keeps two triggers, one of them paused; b one, of the same slug. a's
    // ran twice in the last day and once before it, b's once.
    let index = |name: &str| format!("bitcoin.regtest.{name}.native");
    let (of_a, of_b) = (index("ka"), index("kb"));
    let create = (Method::POST, "/v1/triggers");
    let two = json!({"triggers": [pays("one", &of_a, &of_a), pays("two", &of_a, &of_a)]});
    let (status, body) = call(
        &router,
        create.clone(),
        Some(A_HOST),
        Some(&in_a),
        Some(two),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let one = json!({"triggers": [pays("one", &of_b, &of_b)]});
    let (status, body) = call(&router, create, Some(B_HOST), Some(&in_b), Some(one)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mut paused = pays("two", &of_a, &of_a);
    let fields = paused.as_object_mut().expect("an object");
    fields.remove("id");
    fields.insert("enabled".to_owned(), json!(false));
    let uri = (Method::PUT, "/v1/triggers/two");
    let (status, body) = call(&router, uri, Some(A_HOST), Some(&in_a), Some(paused)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let now = i64::try_from(tasks::now()).expect("a time");
    let (lately, long_ago) = (now - 60_000, now - 30 * HOUR * 1_000);
    let mut conn = state.db.conn().await.expect("a connection");
    conn.batch_execute(&format!(
        "INSERT INTO trigger_run (org_id, id, \"trigger\", started_at, jobs, stats) VALUES
          ('a','one.{now}','one',{now},'[]','{{}}'),
          ('a','one.{lately}','one',{lately},'[]','{{}}'),
          ('a','one.{long_ago}','one',{long_ago},'[]','{{}}'),
          ('b','one.{now}','one',{now},'[]','{{}}')"
    ))
    .await
    .expect("runs");
    drop(conn);

    let stats = async |host: Option<&str>, token: &str| {
        let uri = (Method::GET, "/v1/stats");
        let (status, body) = call(&router, uri, host, Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    // Its counts, in the order named.
    let counts = |stats: &Value| {
        let named = [
            "wallets",
            "addresses",
            "tags",
            "blocks",
            "transactions",
            "reverted",
            "pending",
            "movements",
            "triggers",
            "enabled",
        ];
        named.map(|count| stats[count].as_u64().expect("a count"))
    };
    // The hours of its last day of chain time that hold anything, as (hours
    // before the tip's, blocks, transactions).
    let chain = |stats: &Value| -> Vec<(i64, u64, u64)> {
        let hours = stats["chain"].as_array().expect("hours");
        assert_eq!(hours.len(), 24, "{hours:?}");
        assert_eq!(hours[23]["start"], TIP, "the tip's hour, whoever reads");
        let held = hours.iter().filter_map(|hour| {
            let before = (TIP - hour["start"].as_i64()?) / HOUR;
            let (blocks, transactions) = (hour["blocks"].as_u64()?, hour["transactions"].as_u64()?);
            (blocks + transactions > 0).then_some((before, blocks, transactions))
        });
        held.collect()
    };
    // The runs of its last day of this server's time.
    let runs = |stats: &Value| -> u64 {
        let hours = stats["server"].as_array().expect("hours");
        hours.iter().filter_map(|hour| hour["runs"].as_u64()).sum()
    };

    // a: its two keys, its two indexed addresses (ka's two indexes are one),
    // its three tags; the two blocks its wallets moved in, of the five; its
    // three mined transactions (t1 once, whatever its legs), one reverted,
    // one pending; its six legs, the adjustment one of them; its triggers
    // and their runs.
    let of_a = stats(Some(A_HOST), &in_a).await;
    assert_eq!(counts(&of_a), [2, 2, 3, 2, 3, 1, 1, 6, 2, 1], "{of_a}");
    assert_eq!(chain(&of_a), [(2, 1, 2)], "{of_a}");
    assert_eq!(runs(&of_a), 2, "{of_a}");
    // b: t1 is b's too, by its own leg; block 3 by its reward, a leg of no
    // transaction.
    let of_b = stats(Some(B_HOST), &in_b).await;
    assert_eq!(counts(&of_b), [1, 1, 1, 3, 2, 0, 0, 3, 1, 1], "{of_b}");
    assert_eq!(chain(&of_b), [(2, 2, 2), (1, 1, 0)], "{of_b}");
    assert_eq!(runs(&of_b), 1, "{of_b}");
    // The default organization, which runs the server: every block and
    // every transaction kept (also the one no wallet has a leg of), and of
    // the rest what is its own.
    let of_ours = stats(None, &ours).await;
    assert_eq!(
        counts(&of_ours),
        [0, 1, 0, 5, 6, 1, 1, 1, 0, 0],
        "{of_ours}"
    );
    assert_eq!(
        chain(&of_ours),
        [(2, 2, 3), (1, 1, 1), (0, 1, 1)],
        "{of_ours}"
    );
    assert_eq!(runs(&of_ours), 0, "{of_ours}");

    // Read as one organization alone, the default one counts the block and
    // the transaction its wallet moved in, as any other does.
    let alone = Visibility::Org(default);
    let read = dsql::with_conn(&state.db, async |c| {
        crate::usecase::stats::read(c, &alone).await
    });
    let read = read.await.expect("the stats");
    assert_eq!((read.blocks, read.transactions, read.movements), (1, 1, 1));
    let blocks: u64 = read.chain.iter().map(|hour| hour.blocks).sum();
    let transactions: u64 = read.chain.iter().map(|hour| hour.transactions).sum();
    assert_eq!((blocks, transactions), (1, 1), "each in its hour");
}

#[tokio::test]
async fn a_job_is_read_by_its_payments_organization_and_the_servers_by_the_default_one() {
    let (router, state, _directory) = app().await;
    let default = OrgId::default_org();
    member(&state.db, &default, "ops@example.com", "com.hashinbox").await;
    let ours = session(&router, None, "ops@example.com").await;
    let now = tasks::now();
    // A job row: its id, topic, kind and status; every one written now.
    let job = |id: u64, topic: &str, kind: &str, status: u8| {
        let address = topic.rsplit('.').next().unwrap_or_default();
        format!(
            "({id},'{topic}','{kind}',{status},0,1,\
             '{{\"chain\":\"bitcoin\",\"network\":\"regtest\",\"address\":\"{address}\"}}',\
             {now},{now})"
        )
    };
    let queued = async |jobs: &[String]| {
        let mut conn = state.db.conn().await.expect("a connection");
        let rows = jobs.join(",");
        conn.batch_execute(&format!(
            "INSERT INTO q (id, topic, kind, status, run_at, attempts, input, created_at,
               updated_at) VALUES {rows}"
        ))
        .await
        .expect("queued");
    };
    // The ids a reader lists with `query`, page by page.
    let listed = async |host: Option<&str>, token: &str, query: &str| -> Vec<u64> {
        let (mut ids, mut cursor) = (Vec::new(), String::new());
        loop {
            let uri = format!("/v1/jobs?{query}{cursor}");
            let (status, page) = call(&router, (Method::GET, &uri), host, Some(token), None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {page}");
            for job in page["jobs"].as_array().expect("jobs") {
                let id = job["id"].as_str().expect("an id");
                ids.push(id.parse().expect("a number"));
            }
            match page["next_cursor"].as_str() {
                Some(next) => cursor = format!("&cursor={next}"),
                None => return ids,
            }
        }
    };
    // Its job counts: pending, running, succeeded, failed; and those that
    // succeeded and failed in its last day, hour by hour, summed.
    let counted = async |host: Option<&str>, token: &str| {
        let uri = (Method::GET, "/v1/stats");
        let (status, stats) = call(&router, uri, host, Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{stats}");
        let jobs = ["pending", "running", "succeeded", "failed"];
        let jobs = jobs.map(|state| stats["jobs"][state].as_u64().expect("a count"));
        let hours = stats["server"].as_array().expect("hours");
        let lately = ["succeeded", "failed"].map(|state| -> u64 {
            let counts = hours.iter().filter_map(|hour| hour[state].as_u64());
            counts.sum()
        });
        (jobs, lately)
    };

    // The default organization alone on its server: a payment from its
    // wallet pd, the server's index job, and a payment from a wallet no one
    // keeps. It reads every job, as before organizations.
    state
        .db
        .conn()
        .await
        .expect("a connection")
        .batch_execute(
            "INSERT INTO wallet (id, org_id, chain, network, address) VALUES
              ('bitcoin.regtest.pd','default','bitcoin','regtest','pd')",
        )
        .await
        .expect("a wallet");
    queued(&[
        job(904, "bitcoin:regtest.pd", "broadcast", 2),
        job(905, "bitcoin:regtest", "index", 2),
        job(907, "bitcoin:regtest.gone", "broadcast", 2),
    ])
    .await;
    assert_eq!(listed(None, &ours, "").await, [907, 905, 904]);
    assert_eq!(counted(None, &ours).await, ([0, 0, 3, 0], [3, 0]));

    // Two more organizations. a pays from pa (done) and pa2 (failed), b from
    // pb (pending). One more job of the server's, whose topic names a's
    // wallet all the same.
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    state
        .db
        .conn()
        .await
        .expect("a connection")
        .batch_execute(
            "INSERT INTO wallet (id, org_id, chain, network, address) VALUES
              ('bitcoin.regtest.pa','a','bitcoin','regtest','pa'),
              ('bitcoin.regtest.pa2','a','bitcoin','regtest','pa2'),
              ('bitcoin.regtest.pb','b','bitcoin','regtest','pb')",
        )
        .await
        .expect("wallets");
    queued(&[
        job(901, "bitcoin:regtest.pa", "broadcast", 2),
        job(902, "bitcoin:regtest.pa2", "broadcast", 3),
        job(903, "bitcoin:regtest.pb", "broadcast", 0),
        job(906, "bitcoin:regtest.pa", "index", 2),
    ])
    .await;
    let (a, b) = (Some(A_HOST), Some(B_HOST));

    // Each lists its own payments, whatever it filters by; never the
    // server's jobs.
    for (query, of_a, of_b) in [
        ("", &[902, 901][..], &[903][..]),
        ("limit=1", &[902, 901], &[903]),
        ("kind=broadcast", &[902, 901], &[903]),
        ("kind=index", &[], &[]),
        ("state=failed", &[902], &[]),
        ("state=pending", &[], &[903]),
        ("chain=bitcoin&network=regtest", &[902, 901], &[903]),
    ] {
        assert_eq!(listed(a, &in_a, query).await, of_a, "a: {query}");
        assert_eq!(listed(b, &in_b, query).await, of_b, "b: {query}");
    }
    // The default organization: the server's jobs and its own payment. No
    // longer the payment of no one's wallet: it could be another's.
    assert_eq!(listed(None, &ours, "").await, [906, 905, 904]);
    assert_eq!(listed(None, &ours, "kind=broadcast").await, [904]);

    // One job: another organization's, the server's, no one's and one that
    // never was are the same answer.
    let read = async |host: Option<&str>, token: &str, id: u64| {
        let uri = format!("/v1/jobs/{id}");
        call(&router, (Method::GET, &uri), host, Some(token), None).await
    };
    let (status, own) = read(a, &in_a, 901).await;
    assert_eq!(status, StatusCode::OK, "{own}");
    assert_eq!(own["input"]["address"], "pa", "{own}");
    let unknown = read(a, &in_a, 999).await;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND, "{}", unknown.1);
    for id in [903, 904, 905, 906, 907] {
        assert_eq!(read(a, &in_a, id).await, unknown, "job {id} for a");
    }
    for id in [901, 902, 904, 905] {
        assert_eq!(read(b, &in_b, id).await, unknown, "job {id} for b");
    }
    for (id, status) in [
        (904, StatusCode::OK),
        (905, StatusCode::OK),
        (906, StatusCode::OK),
        (901, StatusCode::NOT_FOUND),
        (903, StatusCode::NOT_FOUND),
        (907, StatusCode::NOT_FOUND),
    ] {
        let (answered, body) = read(None, &ours, id).await;
        assert_eq!(
            answered, status,
            "job {id} for the default organization: {body}"
        );
    }

    // The stats count the same jobs.
    assert_eq!(counted(a, &in_a).await, ([0, 0, 1, 1], [1, 1]));
    assert_eq!(counted(b, &in_b).await, ([1, 0, 0, 0], [0, 0]));
    assert_eq!(counted(None, &ours).await, ([0, 0, 3, 0], [3, 0]));
}

/// The routes no organization is resolved for: they stand outside its
/// middleware.
const OUTSIDE: [&str; 2] = ["GET /health", "GET /openapi.json"];

/// The routes that read and write what every organization shares: the
/// server's networks, nodes, routes, blocks, markets and assets, and the
/// log's message templates.
const SHARED: [&str; 19] = [
    "GET /v1/assets",
    "GET /v1/logs/messages",
    "GET /v1/markets",
    "PATCH /v1/markets/{name}",
    "GET /v1/markets/{name}/candles",
    "GET /v1/networks",
    "POST /v1/networks",
    "POST /v1/networks/endpoints",
    "GET /v1/networks/{chain}/{network}/blocks",
    "GET /v1/networks/{chain}/{network}/blocks/{position}",
    "GET /v1/networks/{chain}/{network}/endpoints",
    "POST /v1/networks/{chain}/{network}/endpoints",
    "PUT /v1/networks/{chain}/{network}/endpoints",
    "POST /v1/networks/{chain}/{network}/endpoints/test",
    "DELETE /v1/networks/{chain}/{network}/endpoints/{id}",
    "GET /v1/networks/{chain}/{network}/endpoints/{id}/failures",
    "PUT /v1/networks/{chain}/{network}/endpoints/{id}/state",
    "GET /v1/networks/{chain}/{network}/routes",
    "PUT /v1/networks/{chain}/{network}/routes",
];

/// The routes that answer with the request's organization's own: by its id,
/// or by its session, which is one organization's.
const OWN: [&str; 44] = [
    "GET /v1/jobs",
    "GET /v1/jobs/{id}",
    "GET /v1/logs",
    "GET /v1/logs/stream",
    "GET /v1/logs/targets",
    "GET /v1/networks/{chain}/{network}/blocks/{position}/transactions",
    "GET /v1/networks/{chain}/{network}/transactions",
    "DELETE /v1/session",
    "GET /v1/session",
    "POST /v1/session",
    "GET /v1/settings",
    "PUT /v1/settings/{key}",
    "GET /v1/stats",
    "GET /v1/triggers",
    "POST /v1/triggers",
    "DELETE /v1/triggers/{id}",
    "GET /v1/triggers/{id}",
    "PUT /v1/triggers/{id}",
    "GET /v1/triggers/{id}/runs",
    "GET /v1/user",
    "PUT /v1/user",
    "DELETE /v1/user/2fa",
    "POST /v1/user/2fa",
    "POST /v1/user/2fa/confirm",
    "GET /v1/user/keys",
    "POST /v1/user/keys",
    "DELETE /v1/user/keys/{id}",
    "POST /v1/user/keys/{id}/rotate",
    "GET /v1/users",
    "POST /v1/users",
    "PATCH /v1/users/{id}",
    "GET /v1/version",
    "GET /v1/wallets",
    "POST /v1/wallets",
    "GET /v1/wallets/tags",
    "GET /v1/wallets/{id}",
    "POST /v1/wallets/{id}/indexes",
    "DELETE /v1/wallets/{id}/indexes/{asset}",
    "PATCH /v1/wallets/{id}/indexes/{asset}",
    "GET /v1/wallets/{id}/indexes/{asset}/legs",
    "POST /v1/wallets/{id}/indexes/{asset}/reconcile",
    "DELETE /v1/wallets/{id}/tags/{tag}",
    "PUT /v1/wallets/{id}/tags/{tag}",
    "POST /v1/wallets/{id}/transactions",
];

/// A new route is put in one of the three lists on purpose, by its method
/// and path. The lists say where a route belongs; that it reads no more is
/// each route's own test, above.
#[test]
fn every_route_is_outside_shared_or_an_organizations_own() {
    let document = serde_json::to_value(api::openapi()).expect("the document");
    let paths = document["paths"].as_object().expect("paths");
    let mut routes = std::collections::BTreeSet::new();
    for (path, item) in paths {
        for method in item.as_object().expect("a path item").keys() {
            routes.insert(format!("{} {path}", method.to_uppercase()));
        }
    }
    let listed = [&OUTSIDE[..], &SHARED[..], &OWN[..]].concat();
    let once: std::collections::BTreeSet<String> =
        listed.iter().map(|route| (*route).to_owned()).collect();
    assert_eq!(once.len(), listed.len(), "each in one list, once");
    assert_eq!(once, routes);
}
