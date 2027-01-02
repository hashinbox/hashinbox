//! Organizations (design 110): `organization`'s checks; the organization a
//! request is in, by `X-Org`, in both modes; one login for every
//! organization a user is in, what they may do read on each request; a
//! recovery passphrase each user's own; a key its organization's; every
//! `/api/org` route closed to who is not in it, and every scoped `/api`
//! route to an organization's owner; settings kept per organization; a
//! wallet, with its tags, sends, indexes, legs and transactions, its
//! organization's alone; a trigger and its runs too; a log entry, a job and
//! the stats read by their organization, or all of them above it.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode, header::AUTHORIZATION},
};
use crypto::{mnemonic::Mnemonic, totp};
use dsql::prelude::SimpleAsyncConnection as _;
use error::ResultExt as _;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use tracing::{Instrument as _, instrument::WithSubscriber as _};

use super::support::{
    ROOT_EMAIL, ROOT_PASSWORD,
    db::{fresh, seeded},
    scripted::{Script, network, running_each},
};
use crate::{
    api::{self, AppState},
    models::{
        Client, Log, LogFilter, OrganizationUser, Rows, User, log,
        organization::{self, OrgId, Organization},
        organization_user,
        session::{self, Claimed, SessionId},
        setting, user, user_2fa, user_key, wallet_index,
    },
    usecase::{
        sessions::reason,
        users::{self, Change, NewUser},
    },
};

/// Organization `a`'s `X-Org` ([`two_orgs`]).
const A: &str = "a";
/// Organization `b`'s.
const B: &str = "b";
/// The password [`person`] gives a user.
const PASSWORD: &str = "a long password";
/// Every scope of an organization: its owner's.
const OWNER: &str = "com.hashinbox.org";

/// The routes and their state over a seeded database, multitenant when
/// `domain` says so.
async fn app_of(domain: Option<&str>) -> (Router, Arc<AppState>, tempfile::TempDir) {
    let (_, db, directory) = seeded().await;
    let state = Arc::new(AppState {
        containers: running_each(&db, &Arc::default(), &["default", A, B]),
        db: db.clone(),
        queue: crate::usecase::tasks::queue(db.clone()),
        logs: crate::usecase::logs::feed(),
        candles: Default::default(),
        multitenant: domain.map(str::to_owned),
        root_exists: Default::default(),
        stream: Default::default(),
    });
    let router = api::router(state.clone());
    (router, state, directory)
}

/// [`app_of`] many organizations.
async fn app() -> (Router, Arc<AppState>, tempfile::TempDir) {
    app_of(Some("hashinbox.example")).await
}

/// Organization `id` inserted: no route does it.
async fn insert_org(db: &crate::db::Db, id: &str) -> OrgId {
    let org = Organization {
        id: OrgId::parse(id).expect("an id"),
        name: format!("The {id}"),
        created_at: 1_700_000_000_000,
    };
    let inserted = dsql::with_conn(db, async |c| organization::db::insert(c, &org).await);
    inserted.await.expect("an organization");
    org.id
}

/// Organizations `a` and `b`, beside the seeded default one.
async fn two_orgs(db: &crate::db::Db) -> (OrgId, OrgId) {
    (insert_org(db, A).await, insert_org(db, B).await)
}

/// Sends `request` through `router`: its status, headers and JSON body.
async fn sent(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = router.clone().oneshot(request).await.expect("a response");
    let (status, headers) = (response.status(), response.headers().clone());
    let bytes = response.into_body().collect().await.expect("a body");
    let body = serde_json::from_slice(&bytes.to_bytes()).unwrap_or(Value::Null);
    (status, headers, body)
}

/// `method uri` through `router` in `org` (`None`: `default` on an `/api/org` route, no
/// `X-Org` elsewhere), `token`
/// the bearer, `totp` as `X-Totp`, and `body`: its status and JSON body.
async fn call_totp(
    router: &Router,
    (method, uri): (Method, &str),
    org: Option<&str>,
    token: Option<&str>,
    totp: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(org) = org.or(in_org(uri).then_some(organization::DEFAULT)) {
        request = request.header("x-org", org);
    }
    if let Some(token) = token {
        request = request.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(totp) = totp {
        request = request.header("x-totp", totp);
    }
    let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    let (status, _, body) = sent(router, request.body(body).expect("a request")).await;
    (status, body)
}

/// [`call_totp`] without a code.
async fn call(
    router: &Router,
    uri: (Method, &str),
    org: Option<&str>,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    call_totp(router, uri, org, token, None, body).await
}

/// Writes organization `org`'s `instance` setting as `name`, through the
/// model.
async fn name_org(db: &crate::db::Db, org: &OrgId, name: &str) {
    let written = setting::writable("instance", json!(name)).expect("a setting");
    dsql::with_conn(db, async |c| setting::write(c, org, &written, 1).await)
        .await
        .expect("written");
}

/// A new user holding `everywhere`, in no organization, its password
/// [`PASSWORD`], as the console registers one.
async fn person(db: &crate::db::Db, email: &str, everywhere: &str) -> User {
    let new = NewUser::new(email, email, Some(PASSWORD.to_owned()), None);
    let user = users::user_of(new, everywhere.parse().expect("scopes")).await;
    let user = user.expect("a user");
    dsql::with_conn(db, async |c| user::db::insert(c, &user).await)
        .await
        .expect("a new user");
    user
}

/// `user` put in `org`, holding `scopes` there: no route does it.
async fn join(db: &crate::db::Db, org: &OrgId, user: &User, scopes: &str) {
    let added = OrganizationUser {
        org_id: org.clone(),
        user_id: user.id.clone(),
        scopes: scopes.parse().expect("scopes"),
        disabled_at: None,
        created_at: 1,
    };
    dsql::with_conn(db, async |c| organization_user::db::insert(c, &added).await)
        .await
        .expect("added");
}

/// `user` out of `org`: no route does it.
async fn leave(db: &crate::db::Db, org: &OrgId, user: &User) {
    let mut conn = db.conn().await.expect("a connection");
    conn.batch_execute(&format!(
        "DELETE FROM organization_user WHERE org_id = '{org}' AND user_id = '{}'",
        user.id
    ))
    .await
    .expect("removed");
}

/// A session of a user in no organization who may read every log, job and
/// stat: support's.
async fn support(router: &Router, db: &crate::db::Db) -> String {
    let scopes = "com.hashinbox.logs:read com.hashinbox.jobs:read com.hashinbox.stats:read";
    person(db, "support@example.com", scopes).await;
    session(router, "support@example.com").await
}

/// A new user in `org` alone, holding `scopes` there.
async fn org_user(db: &crate::db::Db, org: &OrgId, email: &str, scopes: &str) -> User {
    let user = person(db, email, "").await;
    join(db, org, &user, scopes).await;
    user
}

/// `scopes` (space-separated) as JSON shows them: packed.
fn packed(scopes: &str) -> Value {
    let scopes: scope::Scopes = scopes.parse().expect("scopes");
    json!(scopes.pack())
}

/// The session `email` logs in with, by [`PASSWORD`].
async fn session(router: &Router, email: &str) -> String {
    let body = json!({"email": email, "password": PASSWORD});
    let login = (Method::POST, "/api/session");
    let (status, body) = call(router, login, None, None, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{email}: {body}");
    body["token"].as_str().expect("a token").to_owned()
}

/// A session key `id` signs with `secret` (its `his/…` text), holding
/// `scopes`, as a client of the key makes one.
fn key_session(id: &str, secret: &str, scopes: &str) -> String {
    let scopes = Some(scopes.parse().expect("scopes"));
    let client = Client::Key(id.to_owned());
    let id = SessionId::new().expect("an id");
    let now = crate::usecase::now().div_euclid(1000);
    Claimed::new(client, id, None, scopes, now, 600).to_jwt(secret.as_bytes())
}

/// Creates a key in `org` with `token`: its id and secret.
async fn issue_key(router: &Router, org: &str, token: &str) -> (String, String) {
    let new = Some(json!({"name": "backend"}));
    let uri = (Method::POST, "/api/org/keys");
    let (status, created) = call(router, uri, Some(org), Some(token), new).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let text = |value: &Value| value.as_str().expect("text").to_owned();
    (text(&created["key"]["id"]), text(&created["secret"]))
}

/// `GET uri` in `org` with `token`: its status alone.
async fn status_of(router: &Router, uri: &str, org: &str, token: &str) -> StatusCode {
    call(router, (Method::GET, uri), Some(org), Some(token), None)
        .await
        .0
}

/// Organizations `a` and `b` ([`two_orgs`]), each with an owner logged in:
/// the two sessions.
async fn two_roots(router: &Router, db: &crate::db::Db) -> (String, String) {
    let (a, b) = two_orgs(db).await;
    org_user(db, &a, "root-a@example.com", OWNER).await;
    org_user(db, &b, "root-b@example.com", OWNER).await;
    let in_a = session(router, "root-a@example.com").await;
    let in_b = session(router, "root-b@example.com").await;
    (in_a, in_b)
}

/// Every operation of the OpenAPI document: its method, path (every
/// parameter `1`) and security scopes (`None`: no `security`).
fn operations() -> Vec<(Method, String, Option<Vec<String>>)> {
    let document = serde_json::to_value(api::openapi()).expect("the document");
    let mut operations = Vec::new();
    for (path, item) in document["paths"].as_object().expect("paths") {
        let steps = path.split('/');
        let steps: Vec<&str> = steps
            .map(|step| if step.starts_with('{') { "1" } else { step })
            .collect();
        for (method, operation) in item.as_object().expect("operations") {
            let method = Method::from_bytes(method.to_uppercase().as_bytes()).expect("a method");
            let security = operation["security"].as_array().map(|security| {
                let scopes = security.iter().filter_map(|each| each["bearer"].as_array());
                let scopes = scopes.flatten().filter_map(Value::as_str);
                scopes.map(str::to_owned).collect()
            });
            operations.push((method, steps.join("/"), security));
        }
    }
    operations
}

/// Whether `path` is a route in an organization.
fn in_org(path: &str) -> bool {
    path == "/api/org" || path.starts_with("/api/org/")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_organization_id_is_a_subdomain_none_of_ours() {
    let (db, _directory) = fresh().await;
    let default = dsql::with_conn(&db, async |c| {
        organization::db::get(c, &OrgId::default_org()).await
    });
    assert_eq!(default.await.expect("seeded").id, OrgId::default_org());
    insert_org(&db, "acme-1").await;
    let mut conn = db.conn().await.expect("a connection");
    let long = "a".repeat(64);
    for refused in [
        "", "Bad", "a.b", "a_b", "-a", "a-", "acme-1", "www", "api", "admin", "console", "docs",
        "mail", "market", "prune", &long,
    ] {
        let insert =
            format!("INSERT INTO organization (id, name, created_at) VALUES ('{refused}', 'x', 0)");
        assert!(conn.batch_execute(&insert).await.is_err(), "{refused:?}");
    }
}

/// `GET /api/org` sending each of `orgs` as an `X-Org`: its status and body.
async fn org_of(router: &Router, orgs: &[&str]) -> (StatusCode, Value) {
    let mut request = Request::builder().uri("/api/org");
    for org in orgs {
        request = request.header("x-org", *org);
    }
    let request = request.body(Body::empty()).expect("a request");
    let (status, _, body) = sent(router, request).await;
    (status, body)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_of_one_organization_refuses_another() {
    let (router, state, _directory) = app_of(None).await;
    two_orgs(&state.db).await;
    for orgs in [&[][..], &["default"]] {
        let (status, body) = org_of(&router, orgs).await;
        assert_eq!((status, &body["id"]), (StatusCode::OK, &json!("default")));
    }
    for orgs in [&["a"][..], &["acme"], &[""], &["default", "a"]] {
        let (status, body) = org_of(&router, orgs).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{orgs:?}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_multitenant_request_names_its_organization() {
    let (router, state, _directory) = app().await;
    let (a, _) = two_orgs(&state.db).await;
    name_org(&state.db, &a, "Acme").await;
    let (status, body) = org_of(&router, &["a"]).await;
    let read = json!({"id": "a", "name": "The a", "settings": {"instance": "Acme"}});
    assert_eq!((status, body), (StatusCode::OK, read));
    let (_, body) = org_of(&router, &["b"]).await;
    assert_eq!(body["settings"], json!({"instance": "hashinbox"}));
    let (status, _) = org_of(&router, &["default"]).await;
    assert_eq!(status, StatusCode::OK, "one like any other");
    for (orgs, expected) in [
        (&[][..], StatusCode::BAD_REQUEST),
        (&["a", "b"], StatusCode::BAD_REQUEST),
        (&["acme"], StatusCode::NOT_FOUND),
        (&["A"], StatusCode::BAD_REQUEST),
        (&["www"], StatusCode::NOT_FOUND),
    ] {
        let (status, body) = org_of(&router, orgs).await;
        assert_eq!(status, expected, "{orgs:?}: {body}");
    }
    // Above organizations none is needed.
    for path in ["/api/version", "/api/logs/messages", "/openapi.json"] {
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        assert_eq!(sent(&router, request).await.0, StatusCode::OK, "{path}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_route_in_an_organization_is_closed_to_another_ones_owner() {
    let (router, state, _directory) = app().await;
    let (in_a, _) = two_roots(&router, &state.db).await;
    // One who reads every log, and is in no organization, enters none.
    person(&state.db, "support@example.com", "com.hashinbox.users:read").await;
    let support = session(&router, "support@example.com").await;
    let mut closed = 0;
    for (method, path, security) in operations() {
        if !in_org(&path) || security.is_none() {
            continue;
        }
        for token in [&in_a, &support] {
            let uri = (method.clone(), path.as_str());
            let body = Some(json!({}));
            let (status, body) = call(&router, uri, Some(B), Some(token), body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
        }
        closed += 1;
    }
    assert!(closed > 40, "{closed} routes");
}

#[tokio::test(flavor = "multi_thread")]
async fn every_route_in_an_organization_needs_one_named() {
    let (router, state, _directory) = app().await;
    person(&state.db, "root@example.com", "com.hashinbox").await;
    let root = session(&router, "root@example.com").await;
    for (method, path, _) in operations() {
        if !in_org(&path) {
            continue;
        }
        let request = Request::builder()
            .method(method.clone())
            .uri(&path)
            .header("content-type", "application/json")
            .header(AUTHORIZATION, format!("Bearer {root}"))
            .body(Body::from("{}"));
        let (status, _, body) = sent(&router, request.expect("a request")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {path}: {body}");
        let message = body["message"].as_str().unwrap_or_default();
        assert!(message.starts_with("X-Org"), "{method} {path}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_opens_no_route_above_organizations() {
    let (router, state, _directory) = app().await;
    let (in_a, _) = two_roots(&router, &state.db).await;
    let (id, secret) = issue_key(&router, A, &in_a).await;
    let key = key_session(&id, &secret, OWNER);
    let wallets = "/api/org/wallets";
    assert_eq!(status_of(&router, wallets, A, &key).await, StatusCode::OK);
    let mut closed = 0;
    for (method, path, security) in operations() {
        if in_org(&path) || security.is_none() {
            continue;
        }
        let uri = (method.clone(), path.as_str());
        let (status, body) = call(&router, uri, Some(A), Some(&key), Some(json!({}))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}: {body}");
        closed += 1;
    }
    assert!(closed > 10, "{closed} routes");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_organization_not_yours_is_one_that_is_not_there() {
    let (router, state, _directory) = app().await;
    let (in_a, _) = two_roots(&router, &state.db).await;
    person(&state.db, "root@example.com", "com.hashinbox").await;
    let read = (Method::GET, "/api/org");
    let theirs = call(&router, read.clone(), Some(B), Some(&in_a), None).await;
    let absent = call(&router, read.clone(), Some("acme"), Some(&in_a), None).await;
    assert_eq!(theirs.0, StatusCode::NOT_FOUND);
    assert_eq!(theirs, absent);
    let (status, _) = call(&router, read, Some(A), Some(&in_a), None).await;
    assert_eq!(status, StatusCode::OK);

    // Logging in there answers as a wrong password does.
    let login = async |org: &'static str, email: &str, password: &str| {
        let body = Some(json!({"email": email, "password": password}));
        let uri = (Method::POST, "/api/session");
        let (status, body) = call(&router, uri, Some(org), None, body).await;
        (status, body["reason"].clone())
    };
    let wrong = login(A, "root-a@example.com", "not the password").await;
    assert_eq!(wrong.0, StatusCode::UNAUTHORIZED);
    assert_eq!(login(B, "root-a@example.com", PASSWORD).await, wrong);
    let created = StatusCode::CREATED;
    assert_eq!(login(A, "root-a@example.com", PASSWORD).await.0, created);
    assert_eq!(login(B, "root@example.com", PASSWORD).await.0, created);
    let nowhere = login("acme", "root-a@example.com", PASSWORD).await.0;
    assert_eq!(nowhere, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_one_organizations_and_an_address_anyones() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let (key, address) = (json!({"secret": "alice"}), json!({"address": "alice"}));
    let (status, _) = add_wallet(&router, A, &in_a, key.clone()).await;
    assert_eq!(status, StatusCode::CREATED);
    // As a new wallet, then as the key of one watched.
    let (status, body) = add_wallet(&router, B, &in_b, key.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = add_wallet(&router, B, &in_b, address).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = add_wallet(&router, B, &in_b, key.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let alice = (Method::GET, "/api/org/wallets/bitcoin.regtest.alice");
    let (_, kept) = call(&router, alice, Some(B), Some(&in_b), None).await;
    assert_eq!(kept["keyed"], json!(false), "{kept}");
    // Its own organization's again is as before.
    let (status, _) = add_wallet(&router, A, &in_a, key).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_scoped_route_above_organizations_is_closed_to_an_owner() {
    let (router, state, _directory) = app().await;
    let (in_a, _) = two_roots(&router, &state.db).await;
    let mut closed = 0;
    for (method, path, security) in operations() {
        if in_org(&path) || security.is_none_or(|scopes| scopes.is_empty()) {
            continue;
        }
        let uri = (method.clone(), path.as_str());
        let (status, body) = call(&router, uri, Some(A), Some(&in_a), Some(json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        closed += 1;
    }
    assert!(closed >= 2, "{closed} routes");
}

#[tokio::test(flavor = "multi_thread")]
async fn one_login_opens_every_organization_a_user_is_in() {
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    let alice = org_user(&state.db, &a, "alice@example.com", OWNER).await;
    join(&state.db, &b, &alice, "com.hashinbox.org.networks:read").await;
    let token = session(&router, "alice@example.com").await;
    let (networks, wallets) = ("/api/org/networks", "/api/org/wallets");

    // Each organization's scopes count there alone.
    assert_eq!(
        status_of(&router, networks, A, &token).await,
        StatusCode::OK
    );
    assert_eq!(status_of(&router, wallets, A, &token).await, StatusCode::OK);
    assert_eq!(
        status_of(&router, networks, B, &token).await,
        StatusCode::OK
    );
    let forbidden = StatusCode::FORBIDDEN;
    assert_eq!(status_of(&router, wallets, B, &token).await, forbidden);
    let (_, read) = call(
        &router,
        (Method::GET, "/api/user"),
        None,
        Some(&token),
        None,
    )
    .await;
    assert_eq!(
        read["organizations"],
        json!([
            {"id": "a", "name": "The a", "scopes": packed(OWNER)},
            {"id": "b", "name": "The b", "scopes": packed("com.hashinbox.org.networks:read")},
        ])
    );
    assert_eq!(read["user"]["scopes"], json!({}));

    // A session asking for less holds that where the user does.
    let body = json!({"email": "alice@example.com", "password": PASSWORD,
        "scopes": packed("com.hashinbox.org.wallets:read")});
    let login = (Method::POST, "/api/session");
    let (status, narrow) = call(&router, login.clone(), None, None, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{narrow}");
    let narrow = narrow["token"].as_str().expect("a token");
    assert_eq!(status_of(&router, wallets, A, narrow).await, StatusCode::OK);
    assert_eq!(status_of(&router, networks, A, narrow).await, forbidden);
    assert_eq!(status_of(&router, networks, B, narrow).await, forbidden);
    let wide = json!({"email": "alice@example.com", "password": PASSWORD,
        "scopes": packed("com.hashinbox.markets")});
    let (status, body) = call(&router, login, None, None, Some(wide)).await;
    assert_eq!(status, forbidden, "{body}");

    // Narrowed, disabled or removed in one, the other stays, and the same
    // session follows.
    let set = async |body: Value| {
        let root = person(&state.db, "root@example.com", "com.hashinbox").await;
        let uri = format!("/api/org/users/{}", alice.id);
        let root = session(&router, &root.email).await;
        let patch = (Method::PATCH, uri.as_str());
        let (status, body) = call(&router, patch, Some(A), Some(&root), Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut conn = state.db.conn().await.unwrap();
        let gone = "DELETE FROM \"user\" WHERE email = 'root@example.com'";
        conn.batch_execute(gone).await.unwrap();
    };
    set(json!({"scopes": packed("com.hashinbox.org.wallets:read")})).await;
    assert_eq!(status_of(&router, networks, A, &token).await, forbidden);
    assert_eq!(status_of(&router, wallets, A, &token).await, StatusCode::OK);
    set(json!({"disabled": true})).await;
    let gone = StatusCode::NOT_FOUND;
    assert_eq!(status_of(&router, wallets, A, &token).await, gone);
    assert_eq!(status_of(&router, "/api/org/assets", A, &token).await, gone);
    assert_eq!(
        status_of(&router, networks, B, &token).await,
        StatusCode::OK
    );
    set(json!({"disabled": false})).await;
    assert_eq!(status_of(&router, wallets, A, &token).await, StatusCode::OK);
    leave(&state.db, &a, &alice).await;
    assert_eq!(status_of(&router, wallets, A, &token).await, gone);
    assert_eq!(
        status_of(&router, networks, B, &token).await,
        StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_admin_changes_a_user_in_their_organization_only() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let users = (Method::POST, "/api/org/users");
    let new = |email: &str, scopes: &str| {
        Some(json!({"email": email, "name": "n", "password": PASSWORD, "scopes": packed(scopes)}))
    };
    let read = "com.hashinbox.org.wallets:read";
    let body = new("carol@example.com", read);
    let (status, made) = call(&router, users.clone(), Some(A), Some(&in_a), body).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["user"]["scopes"], packed(read));
    let id = made["user"]["id"].as_str().expect("an id");
    // A person who exists, in whichever organization, is refused.
    for (org, token) in [(A, &in_a), (B, &in_b)] {
        let body = new("carol@example.com", read);
        let (status, body) = call(&router, users.clone(), Some(org), Some(token), body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }
    // A scope above organizations is no organization user's or key's, whoever gives it.
    let root = person(&state.db, "root@example.com", "com.hashinbox").await;
    join(&state.db, &OrgId::parse(A).unwrap(), &root, OWNER).await;
    let root = session(&router, "root@example.com").await;
    let one = format!("/api/org/users/{id}");
    for wide in ["com.hashinbox", "com.hashinbox.markets"] {
        for token in [&in_a, &root] {
            let create = (users.clone(), new("dave@example.com", wide));
            let patch = (
                (Method::PATCH, one.as_str()),
                Some(json!({"scopes": packed(wide)})),
            );
            let key = Some(json!({"name": "k", "scopes": packed(wide)}));
            let key = ((Method::POST, "/api/org/keys"), key);
            for (uri, body) in [create, patch, key] {
                let (status, body) = call(&router, uri, Some(A), Some(token), body).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{wide}: {body}");
            }
        }
    }
    // What the caller does not hold there is not theirs to give.
    let carol = session(&router, "carol@example.com").await;
    let (status, _) = call(
        &router,
        users,
        Some(A),
        Some(&carol),
        new("e@example.com", ""),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Only what they may do there is changed, and only its organization's.
    for body in [
        json!({"name": "x"}),
        json!({"password": "another password"}),
    ] {
        let patch = (Method::PATCH, one.as_str());
        let (status, body) = call(&router, patch, Some(A), Some(&in_a), Some(body)).await;
        assert!(status.is_client_error(), "{status} {body}");
    }
    let patch = (Method::PATCH, one.as_str());
    let body = Some(json!({"disabled": true}));
    let (status, body) = call(&router, patch, Some(B), Some(&in_b), body).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Each lists its own; every person is listed above.
    let emails = async |uri: &str, org: &str, token: &str| {
        let (_, body) = call(&router, (Method::GET, uri), Some(org), Some(token), None).await;
        let listed = body["users"].as_array().cloned().expect("users");
        let email = |user: &Value| user["email"].as_str().expect("an email").to_owned();
        let mut emails: Vec<String> = listed.iter().map(email).collect();
        emails.sort();
        emails
    };
    assert_eq!(
        emails("/api/org/users", A, &in_a).await,
        [
            "carol@example.com",
            "root-a@example.com",
            "root@example.com"
        ]
    );
    assert_eq!(
        emails("/api/org/users", B, &in_b).await,
        ["root-b@example.com"]
    );
    assert_eq!(emails("/api/users", A, &root).await.len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_user_holds_everything_and_owns_the_requests_organization() {
    let (router, state, _directory) = app().await;
    two_orgs(&state.db).await;
    let create = (Method::POST, "/api/org/users");
    let root = json!({"email": ROOT_EMAIL, "name": "root", "password": ROOT_PASSWORD});
    let body = Some(root.clone());
    let (status, created) = call(&router, create.clone(), Some(A), None, body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["user"]["scopes"], packed(OWNER));
    let token = created["token"].as_str().expect("a token");
    let (_, read) = call(&router, (Method::GET, "/api/user"), None, Some(token), None).await;
    assert_eq!(read["user"]["scopes"], packed("com.hashinbox"));
    assert_eq!(read["organizations"].as_array().map(Vec::len), Some(1));
    // It enters an organization it is not in; a key it gets where it is.
    assert_eq!(
        status_of(&router, "/api/org/wallets", B, token).await,
        StatusCode::OK
    );
    let key = (Method::POST, "/api/org/keys");
    let body = Some(json!({"name": "k"}));
    let (status, _) = call(&router, key, Some(B), Some(token), body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    issue_key(&router, A, token).await;
    // One first user, whatever the organization.
    let mut second = root;
    second["email"] = json!("second@example.com");
    let (status, body) = call(&router, create, Some(B), None, Some(second)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_works_in_its_organization_alone() {
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    let alice = org_user(&state.db, &a, "alice@example.com", OWNER).await;
    join(&state.db, &b, &alice, OWNER).await;
    let token = session(&router, "alice@example.com").await;
    let (id, secret) = issue_key(&router, A, &token).await;
    let (other_id, _) = issue_key(&router, B, &token).await;
    let signed = key_session(&id, &secret, OWNER);
    let wallets = "/api/org/wallets";
    let unauthorized = StatusCode::UNAUTHORIZED;
    assert_eq!(
        status_of(&router, wallets, A, &signed).await,
        StatusCode::OK
    );
    for uri in [wallets, "/api/org", "/api/org/assets"] {
        assert_eq!(
            status_of(&router, uri, B, &signed).await,
            unauthorized,
            "{uri}"
        );
    }
    for uri in ["/api/user", "/api/session", "/api/users", "/api/markets"] {
        assert_eq!(
            status_of(&router, uri, A, &signed).await,
            unauthorized,
            "{uri}"
        );
    }
    // Each organization lists and revokes its own.
    let (_, listed) = call(
        &router,
        (Method::GET, "/api/org/keys"),
        Some(B),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(listed["keys"].as_array().map(Vec::len), Some(1), "{listed}");
    assert_eq!(listed["keys"][0]["id"], json!(other_id));
    let one = format!("/api/org/keys/{}", id.trim_start_matches("hip/"));
    let revoke = (Method::DELETE, one.as_str());
    let (status, _) = call(&router, revoke, Some(B), Some(&token), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Its user narrowed there, it is too; its user gone, so is it.
    dsql::with_conn(&state.db, async |c| {
        let less = "com.hashinbox.org.networks".parse().expect("scopes");
        organization_user::db::update_scopes(c, &a, &alice.id, &less).await
    })
    .await
    .expect("narrowed");
    assert_eq!(
        status_of(&router, wallets, A, &signed).await,
        StatusCode::FORBIDDEN
    );
    let networks = "/api/org/networks";
    assert_eq!(
        status_of(&router, networks, A, &signed).await,
        StatusCode::OK
    );
    dsql::with_conn(&state.db, async |c| {
        organization_user::db::update_disabled_at(c, &a, &alice.id, Some(1)).await
    })
    .await
    .expect("disabled");
    assert_eq!(status_of(&router, networks, A, &signed).await, unauthorized);
    leave(&state.db, &a, &alice).await;
    let kept = dsql::with_conn(&state.db, async |c| user_key::db::get(c, &a, &id).await).await;
    assert!(kept.is_err(), "the key outlived its user there");
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_words_are_one_users_and_ask_for_the_current_login() {
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    let alice = org_user(&state.db, &a, "alice@example.com", OWNER).await;
    org_user(&state.db, &a, "bob@example.com", OWNER).await;
    org_user(&state.db, &b, "carol@example.com", OWNER).await;
    let token = session(&router, "alice@example.com").await;
    let words = || Mnemonic::generate().expect("words").to_string();
    let (first, second) = (words(), words());
    let put = (Method::PUT, "/api/user/recovery");
    let ask = async |uri: (Method, &str), token: &str, body: Value| {
        call(&router, uri, None, Some(token), Some(body)).await
    };
    let by = |email: &str, words: &str| json!({"email": email, "passphrase": words});
    let login = async |body: Value| {
        call(
            &router,
            (Method::POST, "/api/session"),
            None,
            None,
            Some(body),
        )
        .await
    };

    // The session alone sets nothing.
    let unauthorized = StatusCode::UNAUTHORIZED;
    for (body, expected) in [
        (json!({"passphrase": first}), StatusCode::BAD_REQUEST),
        (
            json!({"passphrase": first, "current_password": "wrong"}),
            unauthorized,
        ),
        (
            json!({"passphrase": first, "current_passphrase": first}),
            unauthorized,
        ),
        (
            json!({"passphrase": "abandon", "current_password": PASSWORD}),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, body) = ask(put.clone(), &token, body).await;
        assert_eq!(status, expected, "{body}");
    }
    let set = json!({"passphrase": first, "current_password": PASSWORD});
    let (status, fresh) = ask(put.clone(), &token, set).await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    assert_eq!(fresh["user"]["recovery"], json!(false), "as it was read");
    let users = "/api/org/users";
    assert_eq!(
        status_of(&router, users, A, &token).await,
        unauthorized,
        "ended"
    );
    let kept = dsql::with_conn(&state.db, async |c| user::db::get(c, &alice.id).await)
        .await
        .expect("alice");
    let hash = kept.recovery_hash.expect("kept");
    assert!(hash.starts_with("$argon2id$") && !hash.contains(&first));

    // They sign in her alone, typed any way, wherever she is; nobody else,
    // in her organization or another.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let typed = first.to_uppercase().replace(' ', "  ");
    let (status, body) = login(by("alice@example.com", &typed)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let recovered = body["token"].as_str().expect("a token").to_owned();
    assert_eq!(
        status_of(&router, users, A, &recovered).await,
        StatusCode::OK
    );
    for email in ["bob@example.com", "carol@example.com", "no@example.com"] {
        let (status, body) = login(by(email, &first)).await;
        assert_eq!(status, unauthorized, "{email}: {body}");
        assert_eq!(body["reason"], json!("wrong_credentials"));
    }
    // An admin of her organization neither sees nor sets them.
    let (_, listed) = call(
        &router,
        (Method::GET, users),
        Some(A),
        Some(&recovered),
        None,
    )
    .await;
    assert!(!listed.to_string().contains("recovery"), "{listed}");

    // Replaced by the words themselves: the old ones end.
    let replace = json!({"passphrase": second, "current_passphrase": first});
    let (status, body) = ask(put, &recovered, replace).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(login(by("alice@example.com", &first)).await.0, unauthorized);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (_, body) = login(by("alice@example.com", &second)).await;
    let recovered = body["token"].as_str().expect("a token").to_owned();

    // What they are for: a new password.
    let body = json!({"password": "another password"});
    let (status, body) = ask((Method::PUT, "/api/user"), &recovered, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let by_password = json!({"email": "alice@example.com", "password": "another password"});
    let (status, body) = login(by_password).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = body["token"].as_str().expect("a token").to_owned();

    // Removed, by the current login again; the session stays.
    let delete = (Method::DELETE, "/api/user/recovery");
    let (status, _) = ask(delete.clone(), &token, json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let proof = json!({"current_password": "another password"});
    let (status, body) = ask(delete, &token, proof).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        login(by("alice@example.com", &second)).await.0,
        unauthorized
    );
    assert_eq!(status_of(&router, users, A, &token).await, StatusCode::OK);
}

/// `method uri` in `org` with the session cookie `cookie` and, when given,
/// `kind` as the content type: its status and headers.
async fn by_cookie(
    router: &Router,
    (method, uri): (Method, &str),
    org: &str,
    cookie: &str,
    kind: Option<&str>,
) -> (StatusCode, HeaderMap) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-org", org)
        .header("cookie", format!("theme=dark; hashinbox_session={cookie}"));
    if let Some(kind) = kind {
        request = request.header("content-type", kind);
    }
    let request = request.body(Body::empty()).expect("a request");
    let (status, headers, _) = sent(router, request).await;
    (status, headers)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browsers_cookie_is_its_session_in_every_organization() {
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    let alice = org_user(&state.db, &a, "alice@example.com", OWNER).await;
    join(&state.db, &b, &alice, OWNER).await;
    let login = |body: Value| {
        Request::builder()
            .method(Method::POST)
            .uri("/api/session")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("a request")
    };
    let body = json!({"email": "alice@example.com", "password": PASSWORD, "ttl": 600});
    let (_, headers, body) = sent(&router, login(body)).await;
    let token = body["token"].as_str().expect("a token");
    let set = |headers: &HeaderMap| {
        let set = headers.get("set-cookie").map(|value| value.to_str());
        set.expect("a cookie").expect("text").to_owned()
    };
    // The password check may take the login into the next second.
    assert_eq!(
        set(&headers).replace("Max-Age=599", "Max-Age=600"),
        format!(
            "hashinbox_session={token}; Path=/; Max-Age=600; Domain=hashinbox.example; \
             HttpOnly; Secure; SameSite=Lax"
        )
    );
    let wallets = (Method::GET, "/api/org/wallets");
    for org in [A, B] {
        let (status, _) = by_cookie(&router, wallets.clone(), org, token, None).await;
        assert_eq!(status, StatusCode::OK, "{org}");
    }

    // One no longer good is refused, and dropped: the next request has none.
    let public = (Method::GET, "/api/org");
    for bad in ["not-a-jwt", &format!("{token}x")] {
        for uri in [public.clone(), wallets.clone()] {
            let (status, headers) = by_cookie(&router, uri, A, bad, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{bad}");
            assert!(set(&headers).starts_with("hashinbox_session=; Path=/; Max-Age=0;"));
        }
    }
    // A wrong password says nothing of it: it stays.
    let both = |uri: &str, method: Method, authorization: &str, body: Value| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("x-org", A)
            .header("content-type", "application/json")
            .header("cookie", format!("hashinbox_session={token}"))
            .header(AUTHORIZATION, authorization)
            .body(Body::from(body.to_string()))
            .expect("a request")
    };
    let wrong = json!({"email": "alice@example.com", "password": "not the password"});
    let wrong = both("/api/session", Method::POST, "Bearer nope", wrong);
    let (status, headers, _) = sent(&router, wrong).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.get("set-cookie").is_none());
    // The cookie wins over the header.
    let request = both("/api/org/wallets", Method::GET, "Bearer nope", json!(null));
    assert_eq!(sent(&router, request).await.0, StatusCode::OK);

    // Past half its lifetime it is renewed as it came.
    let now = crate::usecase::now().div_euclid(1000);
    let id = SessionId::new().expect("an id");
    let amr = vec![session::Amr::Pwd];
    let (old, _) = crate::usecase::sessions::issue(&alice, id, None, 600, amr, now - 400);
    let (status, headers) = by_cookie(&router, wallets.clone(), A, &old, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("x-session").is_none());
    let renewed = set(&headers);
    assert!(
        renewed.contains("Max-Age=600") && !renewed.contains(&old),
        "{renewed}"
    );
    let (status, body) = call(&router, wallets, Some(A), Some(&old), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Logging out drops it.
    let out = (Method::DELETE, "/api/session");
    let (status, headers) = by_cookie(&router, out, A, token, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(set(&headers).starts_with("hashinbox_session=; Path=/; Max-Age=0;"));

    // One organization: this host's cookie alone.
    let (router, state, _directory) = app_of(None).await;
    org_user(&state.db, &OrgId::default_org(), "alice@example.com", OWNER).await;
    let body = json!({"email": "alice@example.com", "password": PASSWORD});
    let (_, headers, _) = sent(&router, login(body)).await;
    assert!(!set(&headers).contains("Domain"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_password_login_changes_its_password_with_the_current_one() {
    let (router, state, _directory) = app().await;
    let (a, _b) = two_orgs(&state.db).await;
    org_user(&state.db, &a, "alice@example.com", OWNER).await;
    let token = session(&router, "alice@example.com").await;
    let other = session(&router, "alice@example.com").await;
    let update = (Method::PUT, "/api/user");
    let read = async |token: &str| {
        let user = (Method::GET, "/api/user");
        call(&router, user, None, Some(token), None).await.0
    };

    // Left out: only a login with the recovery words may.
    let new = Some(json!({"password": "another password"}));
    let (status, body) = call(&router, update.clone(), None, Some(&token), new).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["details"]["fields"][0]["field"],
        json!("current_password")
    );

    // Wrong, as a browser sends it: nothing changes, no session ends, the
    // cookie stays.
    let wrong = json!({"password": "another password", "current_password": "not the password"});
    let request = Request::builder()
        .method(Method::PUT)
        .uri("/api/user")
        .header("content-type", "application/json")
        .header("cookie", format!("hashinbox_session={token}"))
        .body(Body::from(wrong.to_string()))
        .expect("a request");
    let (status, headers, body) = sent(&router, request).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["reason"], json!(reason::WRONG_CREDENTIALS));
    assert!(headers.get("set-cookie").is_none(), "{headers:?}");
    for kept in [&token, &other] {
        assert_eq!(read(kept).await, StatusCode::OK);
    }
    session(&router, "alice@example.com").await;

    // Right: changed, a fresh session, every other one ended.
    let right = json!({"password": "another password", "current_password": PASSWORD});
    let (status, fresh) = call(&router, update, None, Some(&token), Some(right)).await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    for ended in [&token, &other] {
        assert_eq!(read(ended).await, StatusCode::UNAUTHORIZED);
    }
    let fresh = fresh["token"].as_str().expect("a token");
    assert_eq!(read(fresh).await, StatusCode::OK);
    // The new password logs in, the old one no more.
    let at = (Method::POST, "/api/session");
    let login = async |password: &str| {
        let body = json!({"email": "alice@example.com", "password": password});
        call(&router, at.clone(), None, None, Some(body)).await
    };
    assert_eq!(login("another password").await.0, StatusCode::CREATED);
    let (status, body) = login(PASSWORD).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["reason"], json!(reason::WRONG_CREDENTIALS));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_password_or_two_factor_off_ends_the_sessions_everywhere() {
    let (router, state, _directory) = app().await;
    let (a, b) = two_orgs(&state.db).await;
    let alice = org_user(&state.db, &a, "alice@example.com", OWNER).await;
    join(&state.db, &b, &alice, OWNER).await;
    let token = session(&router, "alice@example.com").await;
    let (id, secret) = issue_key(&router, B, &token).await;
    let signed = key_session(&id, &secret, OWNER);
    let ended = async |token: &str| {
        for org in [A, B] {
            let status = status_of(&router, "/api/org/wallets", org, token).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{org}");
        }
    };
    let update = (Method::PUT, "/api/user");
    let new = Some(json!({"password": PASSWORD, "current_password": PASSWORD}));
    let (status, fresh) = call(&router, update, None, Some(&token), new).await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    ended(&token).await;
    ended(&signed).await;

    let token = fresh["token"].as_str().expect("a token");
    let start = (Method::POST, "/api/user/2fa");
    let (status, _) = call(&router, start, None, Some(token), None).await;
    assert_eq!(status, StatusCode::CREATED);
    let row = dsql::with_conn(&state.db, async |c| user_2fa::db::get(c, &alice.id).await)
        .await
        .expect("a pending two-factor");
    let step = crate::usecase::now().div_euclid(1000) / totp::STEP;
    let confirm = (Method::POST, "/api/user/2fa/confirm");
    let stop = (Method::DELETE, "/api/user/2fa");
    // The fresh session is of the next second: stopping ends it from there.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    for (uri, step) in [(confirm, step), (stop, step + 1)] {
        let code = totp::code(&row.secret, step);
        let (status, body) = call_totp(&router, uri, None, Some(token), Some(&code), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    ended(token).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn of_two_organizations_adding_one_new_email_at_once_one_does() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let add = |org: &'static str, token: String| {
        let router = router.clone();
        tokio::spawn(async move {
            let new = json!({"email": "new@example.com", "name": "New", "password": PASSWORD});
            let uri = (Method::POST, "/api/org/users");
            call(&router, uri, Some(org), Some(&token), Some(new)).await
        })
    };
    let both = async { tokio::join!(add(A, in_a), add(B, in_b)) };
    // A hang (two writers waiting on each other) fails here, not the run.
    let (first, second) = tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .expect("both answered");
    let mut statuses = [first.expect("a task").0, second.expect("a task").0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT]);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalidation_never_moves_backwards() {
    let (db, _directory) = fresh().await;
    let (a, _b) = two_orgs(&db).await;
    let alice = org_user(&db, &a, "alice@example.com", OWNER).await;
    let secret = user_key::KeySecret::generate().expect("a secret");
    let key = user_key::UserKey::new(
        a.clone(),
        alice.id.clone(),
        "backend".to_owned(),
        OWNER.parse().expect("scopes"),
        None,
        &secret,
        1,
    )
    .expect("a key");
    dsql::with_conn(&db, async |c| {
        user_key::db::insert(c, &key).await?;
        for (at, kept) in [(2_000, 2_000), (1_000, 2_000), (3_000, 3_000)] {
            assert_eq!(user::db::invalidate(c, &alice.id, at).await?, 1);
            let changed = user_key::db::invalidate(c, &a, &alice.id, &key.id, at).await?;
            assert_eq!(changed, 1);
            let user = user::db::get(c, &alice.id).await?.invalidated_at;
            let key = user_key::db::get(c, &a, &key.id).await?.invalidated_at;
            assert_eq!((user, key), (Some(kept), Some(kept)), "at {at}");
        }
        Ok::<_, error::Error>(())
    })
    .await
    .expect("invalidated");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_duplicate_email_or_second_root_rolls_back_the_whole_write() {
    let (db, _directory) = fresh().await;
    let (a, b) = two_orgs(&db).await;
    org_user(&db, &a, "taken@example.com", OWNER).await;
    let new = |email: &str| {
        User::new(
            email.to_owned(),
            "Dup".to_owned(),
            None,
            None,
            Default::default(),
            1,
        )
        .expect("a user")
    };
    let written = setting::writable("instance", json!("ShouldRollBack")).expect("a setting");
    for (user, root) in [
        (new("taken@example.com"), false),
        (new("other@example.com"), true),
    ] {
        let err = dsql::with_conn(&db, async |c| {
            dsql::begin(c, async |tx| {
                setting::write(tx, &b, &written, 1).await?;
                if root {
                    users::insert_root(tx, &user, b.clone()).await
                } else {
                    users::insert(tx, &user, b.clone(), Default::default()).await
                }
            })
            .await
        })
        .await
        .expect_err("conflicting insert must fail");
        assert_eq!(err.kind, error::Kind::AlreadyExists);
        let instance = dsql::with_conn(&db, async |c| setting::instance(c, &b).await)
            .await
            .expect("read setting");
        assert_eq!(instance, "hashinbox");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_is_not_changed_by_a_session_ended_while_hashing() {
    let (db, _directory) = fresh().await;
    let alice = person(&db, "alice@example.com", "").await;
    let client = Client::User(alice.id.clone());
    let id = SessionId::new().expect("an id");
    let claims = Claimed::new(client, id, None, None, 1_000, 600);
    let session = dsql::with_conn(&db, async |c| session::db::get(c, None, claims).await)
        .await
        .expect("a read")
        .expect("alice's");
    let mut conn = db.conn().await.expect("a connection");
    for ended in [
        "disabled_at = 2000",
        "disabled_at = NULL, invalidated_at = 1000000",
    ] {
        let end = format!("UPDATE \"user\" SET {ended}");
        conn.batch_execute(&end).await.expect("ended");
        for change in [Change::Password("new"), Change::Recovery(Some("new"))] {
            let err = users::save(&db, &session, change).await.expect_err(ended);
            assert_eq!(err.reason.as_deref(), Some(reason::SESSION_EXPIRED));
        }
        let kept = user::db::get(&mut conn, &alice.id).await.expect("alice");
        assert_eq!(kept.password_hash, alice.password_hash);
        assert_eq!(kept.recovery_hash, None);
    }
    let live = "UPDATE \"user\" SET invalidated_at = NULL";
    conn.batch_execute(live).await.expect("live again");
    let change = Change::Password("new");
    let at = users::save(&db, &session, change).await.expect("saved");
    let kept = user::db::get(&mut conn, &alice.id).await.expect("alice");
    assert_eq!(kept.password_hash.as_deref(), Some("new"));
    assert_eq!(kept.invalidated_at, Some(at));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_setting_needs_its_organization_and_keeps_it_from_deletion() {
    let (db, _directory) = fresh().await;
    let a = insert_org(&db, A).await;
    name_org(&db, &a, "Acme").await;
    let mut conn = db.conn().await.expect("a connection");
    for refused in [
        "INSERT INTO setting (org_id, key, value, public, updated_at)
         VALUES ('nobody', 'instance', '\"x\"', TRUE, 0)",
        "DELETE FROM organization WHERE id = 'a'",
    ] {
        assert!(conn.batch_execute(refused).await.is_err(), "{refused}");
    }
}

/// Creates a wallet of the scripted network on `host` with `token`: `kind`
/// is its `address` or its `secret` (the scripted chain's key text is its
/// address text), with an `external_id` when given.
async fn add_wallet(router: &Router, host: &str, token: &str, kind: Value) -> (StatusCode, Value) {
    let mut body = json!({"chain": "bitcoin", "network": "regtest"});
    if let (Some(body), Value::Object(kind)) = (body.as_object_mut(), kind) {
        body.extend(kind);
    }
    let uri = (Method::POST, "/api/org/wallets");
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

/// Keeps in `org` each of `wallets` (its address, whether it holds a key, its
/// tag, `""` for none), indexed through block 0, the confirmed one.
async fn payers(db: &crate::db::Db, org: &str, wallets: &[(&str, bool, &str)]) {
    let kept = wallets.iter().map(|(name, keyed, tag)| {
        let key = if *keyed {
            "'secp256k1',x'01'"
        } else {
            "NULL,NULL"
        };
        let tags = if tag.is_empty() {
            json!([])
        } else {
            json!([tag])
        };
        format!(
            "INSERT INTO wallet (id, org_id, chain, network, address, curve, secret, tags) VALUES
              ('bitcoin.regtest.{name}','{org}','bitcoin','regtest','{name}',{key},'{tags}');
             INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, indexed_at,
               state) VALUES
              ('bitcoin.regtest.{name}.native','bitcoin.regtest.{name}','native',0,0,0,0);"
        )
    });
    let kept: String = kept.collect();
    let confirmed = "INSERT INTO network_index (chain, network, tip, confirmed)
           VALUES ('bitcoin','regtest',0,0)
           ON CONFLICT (chain, network) DO NOTHING";
    let mut conn = db.conn().await.expect("a connection");
    let rows = super::support::db::rows(org, &format!("{kept}{confirmed}"));
    conn.batch_execute(&rows).await.expect("seeded");
}

/// One trigger round of the scripted network of `org`, run to its end: its
/// job after.
async fn round(state: &Arc<AppState>, org: &str) -> tasks::Job {
    use crate::usecase::workers::trigger::{Round, Target};
    let target = Target::new(OrgId::parse(org).expect("an id"), &network());
    let (containers, queue) = (state.containers.clone(), state.queue.clone());
    let worker = Round::new(containers, state.db.clone(), queue);
    super::routes::run_once(&state.queue, worker, &target).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wallet_is_read_listed_tagged_and_sent_from_in_its_own_organization() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let (a, b) = (Some(A), Some(B));
    let (in_a, in_b) = (Some(in_a.as_str()), Some(in_b.as_str()));
    let alice = "/api/org/wallets/bitcoin.regtest.alice";
    let bob = "/api/org/wallets/bitcoin.regtest.bob";
    let nobody = "/api/org/wallets/bitcoin.regtest.nobody";

    // Organization a watches alice and tags it, and imports bob with its key.
    let (status, kept) = add_wallet(&router, A, in_a.unwrap(), json!({"address": "alice"})).await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    let (status, kept) = add_wallet(&router, A, in_a.unwrap(), json!({"secret": "bob"})).await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    let tag = format!("{alice}/tags/vip");
    let (status, body) = call(&router, (Method::PUT, &tag), a, in_a, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // It reads them, lists them and lists its tag.
    let (status, read) = call(&router, (Method::GET, alice), a, in_a, None).await;
    assert_eq!((status, &read["tags"]), (StatusCode::OK, &json!(["vip"])));
    let (_, list) = call(&router, (Method::GET, "/api/org/wallets"), a, in_a, None).await;
    let ids = |list: &Value| -> Vec<String> {
        let wallets = list["wallets"].as_array().expect("wallets");
        let id = |wallet: &Value| wallet["id"].as_str().expect("an id").to_owned();
        wallets.iter().map(id).collect()
    };
    assert_eq!(ids(&list), ["bitcoin.regtest.alice", "bitcoin.regtest.bob"]);
    let tags = (Method::GET, "/api/org/wallets/tags");
    let (_, in_use) = call(&router, tags.clone(), a, in_a, None).await;
    assert_eq!(in_use["tags"], json!(["vip"]), "{in_use}");

    // Organization b lists none of it, and each of a's wallets answers it
    // exactly what a wallet nobody keeps answers.
    let (_, list) = call(&router, (Method::GET, "/api/org/wallets"), b, in_b, None).await;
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
    let (_, jobs) = call(&router, (Method::GET, "/api/org/jobs"), a, in_a, None).await;
    assert_eq!(jobs["jobs"], json!([]), "{jobs}");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_organizations_keep_one_address_each_its_own_wallet() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    // Both add alice at once: a to watch, b with its key, each under its own
    // reference and tag. Neither waits on, or hears of, the other.
    let add = |org: &'static str, token: &str, kind: Value| {
        let (router, token) = (router.clone(), token.to_owned());
        tokio::spawn(async move { add_wallet(&router, org, &token, kind).await })
    };
    let watched = add(
        A,
        &in_a,
        json!({"address": "alice", "external_id": "cus-a"}),
    );
    let keyed = add(B, &in_b, json!({"secret": "alice", "external_id": "cus-b"}));
    let both = async { tokio::join!(watched, keyed) };
    let (first, second) = tokio::time::timeout(Duration::from_secs(60), both)
        .await
        .expect("both answered");
    for (status, body) in [first.expect("a task"), second.expect("a task")] {
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let alice = "/api/org/wallets/bitcoin.regtest.alice";
    let tag = format!("{alice}/tags/vip");
    let (status, _) = call(&router, (Method::PUT, &tag), Some(A), Some(&in_a), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let read = async |org: &'static str, token: &str| {
        let (status, wallet) =
            call(&router, (Method::GET, alice), Some(org), Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{wallet}");
        json!([wallet["keyed"], wallet["external_id"], wallet["tags"]])
    };
    assert_eq!(read(A, &in_a).await, json!([false, "cus-a", ["vip"]]));
    assert_eq!(read(B, &in_b).await, json!([true, "cus-b", []]));

    // Both index it; b's index is b's alone to pause and delete.
    let native = format!("{alice}/indexes/native");
    for (org, token) in [(A, &in_a), (B, &in_b)] {
        let uri = format!("{alice}/indexes");
        let new = Some(json!({"asset": "native", "start": 0}));
        let (status, body) = call(&router, (Method::POST, &uri), Some(org), Some(token), new).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let state_of = async || {
        let (_, wallet) = call(&router, (Method::GET, alice), Some(A), Some(&in_a), None).await;
        wallet["indexes"]["native"]["state"].clone()
    };
    let paused = Some(json!({"index_state": "paused"}));
    let (status, body) = call(
        &router,
        (Method::PATCH, &native),
        Some(B),
        Some(&in_b),
        paused,
    )
    .await;
    assert_eq!((status, &body["state"]), (StatusCode::OK, &json!("paused")));
    assert_eq!(state_of().await, "indexing", "a's is left as it is");
    let (status, body) = call(
        &router,
        (Method::DELETE, &native),
        Some(B),
        Some(&in_b),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(state_of().await, "indexing", "a's is still there");
}

/// Two organizations with one address on one network, each block of it kept
/// by both: a leg, a block, a coin and a balance of one are never the
/// other's, and what one deletes the other keeps.
#[tokio::test]
async fn one_address_on_one_network_is_indexed_apart_for_two_organizations() {
    use base::{
        BlockStore as _,
        testing::fixtures::{block, payment, run},
    };

    use crate::{models::leg, usecase::sdk::ServerStores};

    let (_router, state, _directory) = app().await;
    let db = &state.db;
    let (a, b) = two_orgs(db).await;
    let regtest = network();
    let alice = super::storage::address(&regtest, "alice");
    let stores = |org: &OrgId| {
        super::support::db::TestStores::new(db.clone(), org.clone(), Default::default())
    };
    let server = ServerStores::new(db.clone(), Default::default());
    // Both organizations watch `alice` on the shared chain; `a` pauses after
    // block 0 (+5), while `b` continues through block 1 (+7).
    let paid = |position: u64, txid: &str, amount: u64| {
        let paid = payment(&regtest, txid, "alice", amount, None);
        block(&regtest, position, 0, vec![paid])
    };
    super::storage::watch(&stores(&a), &alice, 0).await;
    super::storage::watch(&stores(&b), &alice, 0).await;
    server
        .insert(&run(&regtest, vec![paid(0, "t0", 5)]))
        .await
        .expect("block 0");
    dsql::with_conn(db, async |c| {
        wallet_index::db::pause(c, &a, "bitcoin.regtest.alice.native").await
    })
    .await
    .expect("paused a");
    server
        .insert(&run(&regtest, vec![paid(1, "t1", 7)]))
        .await
        .expect("block 1");
    let held = async |org: &OrgId| {
        let read = dsql::with_conn(db, async |c| {
            let index =
                wallet_index::db::get_at_tip(c, org, "bitcoin.regtest.alice.native").await?;
            let page = dsql::Page {
                after: None,
                limit: 10,
            };
            let legs = leg::db::find_page(c, org, "bitcoin.regtest.alice.native", page).await?;
            let coins = leg::db::find_unspent(c, org, &regtest, &["alice"]).await?;
            let shown = serde_json::to_value((&index, &legs)).expect("JSON");
            let blocks = crate::models::block::db::count(c).await?;
            Ok::<_, error::Error>((
                shown[1][0]["total"].clone(),
                legs.len(),
                coins.len(),
                blocks,
            ))
        });
        read.await.expect("a read")
    };
    let (of_a, of_b) = (held(&a).await, held(&b).await);
    assert_eq!((of_a.1, of_a.2, of_a.3), (1, 1, 2), "a's: {of_a:?}");
    assert_eq!((of_b.1, of_b.2, of_b.3), (2, 2, 2), "b's: {of_b:?}");
    assert_ne!(of_a.0, of_b.0, "each its own balance");
    // Shared chain reorganizes from block 0: both organizations unwind atomically.
    let deleted = dsql::with_conn(db, async |c| {
        dsql::begin(c, async |tx| {
            crate::usecase::blocks::delete_from(tx, &regtest, 0).await
        })
        .await
    });
    deleted.await.expect("deleted");
    let (left_a, left_b) = (held(&a).await, held(&b).await);
    assert_eq!((left_a.1, left_a.2, left_a.3), (0, 0, 0), "a's: {left_a:?}");
    assert_eq!((left_b.1, left_b.2, left_b.3), (0, 0, 0), "b's: {left_b:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_indexes_and_legs_of_a_wallet_are_its_organizations() {
    const INDEX: &str = "bitcoin.regtest.alice.native";
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let (a, b) = (Some(A), Some(B));
    let (in_a, in_b) = (Some(in_a.as_str()), Some(in_b.as_str()));
    let alice = "/api/org/wallets/bitcoin.regtest.alice";
    let nobody = "/api/org/wallets/bitcoin.regtest.nobody";

    // Organization a watches alice and indexes it; the index holds one leg.
    let (status, kept) = add_wallet(&router, A, in_a.unwrap(), json!({"address": "alice"})).await;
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
    conn.batch_execute(&super::support::db::rows(
        A,
        "INSERT INTO leg (id, leg_index, kind, address, asset, amount, wallet_index_id,
           position, seq, total, total_received, total_sent)
         VALUES ('bitcoin.regtest.alice.native.adjustment.3.0', 0, 6, 'alice', 'native', '5',
           'bitcoin.regtest.alice.native', 3, 1, '5', '0', '0')",
    ))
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
    org_user(&state.db, &OrgId::default_org(), "root@example.com", OWNER).await;
    let in_default = session(&router, "root@example.com").await;
    // alice is organization a's, bob is b's. Block 0 holds t1 (alice pays
    // bob) and t3 (bob alone); t2 (alice pays bob) and t4 (alice alone) are
    // pending. Each organization indexed the block and keeps the
    // transactions it has a leg in, with its legs.
    let of_a = "
         INSERT INTO wallet (org_id, id, chain, network, address) VALUES
          ('a','bitcoin.regtest.alice','bitcoin','regtest','alice');
         INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, indexed_at,
           state) VALUES
          ('bitcoin.regtest.alice.native','bitcoin.regtest.alice','native',0,0,0,0);
         INSERT INTO \"transaction\" (id, block, chain, network, txid, \"order\", state, bytes,
           broadcasted_at, position) VALUES
          ('bitcoin.regtest.t1','bitcoin.regtest.00','bitcoin','regtest','t1',0,1,x'00',NULL,0),
          ('bitcoin.regtest.t2',NULL,'bitcoin','regtest','t2',NULL,0,x'00',1000,NULL),
          ('bitcoin.regtest.t4',NULL,'bitcoin','regtest','t4',NULL,0,x'00',2000,NULL);
         INSERT INTO leg (id, block, \"transaction\", leg_index, kind, address, asset, amount,
           wallet_index_id, position, seq, total, total_received, total_sent) VALUES
          ('bitcoin.regtest.t1.0','bitcoin.regtest.00','bitcoin.regtest.t1',0,1,'alice','native',
            '5','bitcoin.regtest.alice.native',0,1,'-5','0','5'),
          ('bitcoin.regtest.t2.0',NULL,'bitcoin.regtest.t2',0,1,'alice','native',
            '2','bitcoin.regtest.alice.native',NULL,NULL,NULL,NULL,NULL),
          ('bitcoin.regtest.t4.0',NULL,'bitcoin.regtest.t4',0,1,'alice','native',
            '3','bitcoin.regtest.alice.native',NULL,NULL,NULL,NULL,NULL)";
    let of_b = "
         INSERT INTO wallet (org_id, id, chain, network, address) VALUES
          ('b','bitcoin.regtest.bob','bitcoin','regtest','bob');
         INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, indexed_at,
           state) VALUES
          ('bitcoin.regtest.bob.native','bitcoin.regtest.bob','native',0,0,0,0);
         INSERT INTO \"transaction\" (id, block, chain, network, txid, \"order\", state, bytes,
           broadcasted_at, position) VALUES
          ('bitcoin.regtest.t1','bitcoin.regtest.00','bitcoin','regtest','t1',0,1,x'00',NULL,0),
          ('bitcoin.regtest.t3','bitcoin.regtest.00','bitcoin','regtest','t3',1,1,x'00',NULL,0),
          ('bitcoin.regtest.t2',NULL,'bitcoin','regtest','t2',NULL,0,x'00',1000,NULL);
         INSERT INTO leg (id, block, \"transaction\", leg_index, kind, address, asset, amount,
           wallet_index_id, position, seq, total, total_received, total_sent) VALUES
          ('bitcoin.regtest.t1.1','bitcoin.regtest.00','bitcoin.regtest.t1',1,0,'bob','native',
            '5','bitcoin.regtest.bob.native',0,1,'5','5','0'),
          ('bitcoin.regtest.t3.0','bitcoin.regtest.00','bitcoin.regtest.t3',0,0,'bob','native',
            '1','bitcoin.regtest.bob.native',0,2,'6','6','0'),
          ('bitcoin.regtest.t2.1',NULL,'bitcoin.regtest.t2',1,0,'bob','native',
            '2','bitcoin.regtest.bob.native',NULL,NULL,NULL,NULL,NULL)";
    let mut conn = state.db.conn().await.expect("a connection");
    let block = "INSERT INTO block (id, chain, network, position, height, hash) VALUES
      ('bitcoin.regtest.00','bitcoin','regtest',0,0,x'00');";
    conn.batch_execute(&super::support::db::blobs(block))
        .await
        .expect("block");
    for (org, own) in [(A, of_a), (B, of_b)] {
        let rows = super::support::db::rows(org, own);
        conn.batch_execute(&rows).await.expect("seeded");
    }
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
    let all = "/api/org/networks/bitcoin/regtest/transactions";
    let pending = "/api/org/networks/bitcoin/regtest/transactions?pending=true";
    let block = "/api/org/networks/bitcoin/regtest/blocks/0/transactions";
    let (a, b) = (Some(A), Some(B));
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
    let (a, b) = (Some(A), Some(B));
    let (in_a, in_b) = (Some(in_a.as_str()), Some(in_b.as_str()));
    let sweep = "/api/org/triggers/sweep";
    let create = (Method::POST, "/api/org/triggers");
    let list = (Method::GET, "/api/org/triggers");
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
        let uri = (Method::GET, "/api/org/triggers/sweep/runs?limit=1");
        let (status, page) = call(&router, uri, host, token, None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["runs"][0]["started_at"], latest, "{page}");
    }

    // A slug only b has is unknown in a, to read, replace or delete; its runs
    // page is an unknown trigger's: empty.
    let only = Some(json!({"triggers": [pays("only-b", "of-b", "x")]}));
    let (status, body) = call(&router, (Method::POST, "/api/org/triggers"), b, in_b, only).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let theirs = "/api/org/triggers/only-b";
    let nobodys = "/api/org/triggers/nobodys";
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
async fn two_organizations_triggers_of_one_slug_act_each_in_its_own_round() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    // In each organization a keyed payer and a watched payee, indexed through
    // block 0, the confirmed one.
    payers(&state.db, A, &[("pa", true, ""), ("qa", false, "")]).await;
    payers(&state.db, B, &[("pb", true, ""), ("qb", false, "")]).await;
    // Both name their trigger `sweep`: each pays from its payer to its payee.
    for (host, token, payer, payee) in [
        (
            A,
            &in_a,
            "bitcoin.regtest.pa.native",
            "bitcoin.regtest.qa.native",
        ),
        (
            B,
            &in_b,
            "bitcoin.regtest.pb.native",
            "bitcoin.regtest.qb.native",
        ),
    ] {
        let batch = Some(json!({"triggers": [pays("sweep", payer, payee)]}));
        let create = (Method::POST, "/api/org/triggers");
        let (status, body) = call(&router, create, Some(host), Some(token), batch).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    // The jobs each organization's runs page shows, run by run, as their
    // senders; and every send job queued, as its sender.
    let runs = async |host: &str, token: &str| -> Vec<Vec<String>> {
        let uri = (Method::GET, "/api/org/triggers/sweep/runs");
        let (status, page) = call(&router, uri, Some(host), Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let mut senders = Vec::new();
        for run in page["runs"].as_array().expect("runs") {
            let mut of_run = Vec::new();
            for job in run["jobs"].as_array().expect("jobs") {
                let uri = format!("/api/org/jobs/{}", job["id"].as_str().expect("a job id"));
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
        let uri = (Method::GET, "/api/org/jobs?kind=broadcast");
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

    // A round of each: it queued its own organization's send, once, and shows
    // only its own.
    let job = round(&state, A).await;
    assert_eq!(job.status, tasks::Status::Done, "{:?}", job.reason);
    assert_eq!(sends(A, &in_a).await, ["pa"]);
    assert!(sends(B, &in_b).await.is_empty(), "b's was not looked at");
    let job = round(&state, B).await;
    assert_eq!(job.status, tasks::Status::Done, "{:?}", job.reason);
    assert_eq!(sends(A, &in_a).await, ["pa"]);
    assert_eq!(sends(B, &in_b).await, ["pb"]);
    assert_eq!(runs(A, &in_a).await, [["pa"]]);
    assert_eq!(runs(B, &in_b).await, [["pb"]]);

    // b pauses its trigger. The next round of each (it waits for its network's
    // sends ahead of it, so they end first): one more send, a's.
    let mut paused = pays(
        "sweep",
        "bitcoin.regtest.pb.native",
        "bitcoin.regtest.qb.native",
    );
    let fields = paused.as_object_mut().expect("an object");
    fields.remove("id");
    fields.insert("enabled".to_owned(), json!(false));
    let uri = (Method::PUT, "/api/org/triggers/sweep");
    let (status, body) = call(&router, uri, Some(B), Some(&in_b), Some(paused)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut conn = state.db.conn().await.expect("a connection");
    conn.batch_execute("UPDATE q SET status = 2 WHERE kind = 'broadcast'")
        .await
        .expect("the sends ended");
    drop(conn);
    tokio::time::sleep(Duration::from_millis(5)).await;
    let job = round(&state, A).await;
    assert_eq!(job.status, tasks::Status::Done, "{:?}", job.reason);
    let job = round(&state, B).await;
    assert_eq!(job.status, tasks::Status::Idle, "{:?}", job.reason);
    assert_eq!(sends(A, &in_a).await, ["pa", "pa"]);
    assert_eq!(sends(B, &in_b).await, ["pb"]);
    assert_eq!(runs(A, &in_a).await, [["pa"], ["pa"]]);
    assert_eq!(runs(B, &in_b).await, [["pb"]]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trigger_selects_and_pays_among_its_organizations_wallets_only() {
    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    // In each organization keyed payers tagged `hot` (two in a, one in b) and
    // a watched payee tagged `cold`, indexed through block 0, the confirmed
    // one.
    let of_a = [
        ("pa", true, "hot"),
        ("pa2", true, "hot"),
        ("qa", false, "cold"),
    ];
    payers(&state.db, A, &of_a).await;
    payers(&state.db, B, &[("pb", true, "hot"), ("qb", false, "cold")]).await;
    // The same trigger in both: from every `hot` wallet to the `cold` one.
    // The tags are on both organizations' wallets, the selectors are equal.
    for (host, token) in [(A, &in_a), (B, &in_b)] {
        let sweep = pays_by("sweep", &json!({"tag": "hot"}), &json!({"tag": "cold"}));
        let create = (Method::POST, "/api/org/triggers");
        let batch = Some(json!({"triggers": [sweep]}));
        let (status, body) = call(&router, create, Some(host), Some(token), batch).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    for org in [A, B] {
        let job = round(&state, org).await;
        assert_eq!(job.status, tasks::Status::Done, "{:?}", job.reason);
    }
    // Each organization's payers paid its own payee, and nobody else's;
    // each reads its own payments.
    let sent = async |host: &str, token: &str| {
        let uri = (Method::GET, "/api/org/jobs?kind=broadcast");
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
    let of_a = sent(A, &in_a).await;
    assert_eq!(of_a, [pair("pa", "qa"), pair("pa2", "qa")]);
    assert_eq!(sent(B, &in_b).await, [pair("pb", "qb")]);
    // What each organization's round saw is kept on its own trigger: its own
    // wallets, not the three that carry the tag.
    for (host, token, selected) in [(A, &in_a, 2), (B, &in_b, 1)] {
        let uri = (Method::GET, "/api/org/triggers/sweep");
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

/// Whose entries, the ids each of six filters reads of them, and their
/// events.
type Reads<'a> = (Rows, [&'a [i64]; 6], &'a [&'a str]);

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
async fn a_log_read_takes_an_organizations_entries_the_servers_or_all() {
    let (_router, state, _directory) = app().await;
    let db = &state.db;
    let (a, b) = two_orgs(db).await;
    let regtest = ("network", "bitcoin/regtest");
    let entries = vec![
        entry(1, "setting.changed", Some(&a), &[]),
        entry(2, "setting.changed", Some(&b), &[]),
        // A login is no organization's.
        entry(3, "auth.login.ok", None, &[]),
        // A node of a's failing, in a request or a job of a's.
        entry(4, "rpc.http.failed", Some(&a), &[regtest]),
        entry(5, "index.leg", Some(&a), &[regtest, ("wallet", "w1")]),
        entry(6, "index.leg", Some(&b), &[regtest, ("wallet", "w1")]),
        entry(7, "trigger.fired", Some(&a), &[("trigger_id", "sweep")]),
        entry(8, "trigger.fired", Some(&b), &[("trigger_id", "sweep")]),
        entry(9, "app.start", None, &[]),
    ];
    let kept = entries.clone();
    dsql::with_conn(db, async |c| log::db::insert_all(c, kept).await)
        .await
        .expect("kept");

    // Each filter of one reader: every entry, a trigger's, a wallet's, a
    // network's, an event's, and all of them oldest first.
    let filters = |rows: &Rows| {
        let all = || LogFilter::of(rows.clone());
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
    let of_a: &[&str] = &[
        "index.leg",
        "rpc.http.failed",
        "setting.changed",
        "trigger.fired",
    ];
    let of_b: &[&str] = &["index.leg", "setting.changed", "trigger.fired"];
    let every: &[&str] = &[
        "app.start",
        "auth.login.ok",
        "index.leg",
        "rpc.http.failed",
        "setting.changed",
        "trigger.fired",
    ];
    let reads: [Reads<'_>; 4] = [
        (
            Rows::Of(a),
            [&[7, 5, 4, 1], &[7], &[5], &[5, 4], &[5], &[1, 4, 5, 7]],
            of_a,
        ),
        (
            Rows::Of(b),
            [&[8, 6, 2], &[8], &[6], &[6], &[6], &[2, 6, 8]],
            of_b,
        ),
        (
            Rows::Server,
            [&[9, 3], &[], &[], &[], &[], &[3, 9]],
            &["app.start", "auth.login.ok"],
        ),
        (
            Rows::All,
            [
                &[9, 8, 7, 6, 5, 4, 3, 2, 1],
                &[8, 7],
                &[6, 5],
                &[6, 5, 4],
                &[6, 5],
                &[1, 2, 3, 4, 5, 6, 7, 8, 9],
            ],
            every,
        ),
    ];
    for (rows, pages, events) in reads {
        for (filter, page) in filters(&rows).iter().zip(pages) {
            let ids = read(db, filter).await;
            assert_eq!(ids, page, "{filter:?}");
            // The live stream's filter reads in memory what the statement reads.
            for entry in &entries {
                let (heard, listed) = (filter.matches(entry), ids.contains(&entry.id));
                assert_eq!(heard, listed, "entry {} by {filter:?}", entry.id);
            }
        }
        let targets = dsql::with_conn(db, async |c| log::db::find_targets(c, &rows).await);
        assert_eq!(targets.await.expect("the events"), events, "{rows:?}");
    }
}

#[tokio::test]
async fn an_organizations_entries_outside_a_job_are_pruned_by_its_own_count() {
    use tasks::{Admission, Job, Store as _, Topic};

    let (_router, state, _directory) = app().await;
    let db = &state.db;
    let (a, b) = two_orgs(db).await;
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
    // A node of a's failing over and over: counted apart from what its users did.
    entries.extend((31..=36).map(|id| entry(id, "node.demoted", Some(&a), &[regtest])));
    dsql::with_conn(db, async |c| log::db::insert_all(c, entries).await)
        .await
        .expect("kept");

    let pruned = dsql::with_conn(db, async |c| {
        log::db::delete_jobless_beyond_per_network(c, 4).await
    });
    let pruned = pruned.await.expect("pruned");
    assert_eq!(pruned, 7, "three and two of a's, two of the server's");
    let left = |rows: Rows| async move {
        let mut ids = read(db, &LogFilter::of(rows)).await;
        ids.reverse();
        ids
    };
    assert_eq!(
        left(Rows::Of(a)).await,
        [11, 15, 16, 17, 18, 19, 20, 33, 34, 35, 36],
        "its newest four outside a job, its network's, and its job's"
    );
    assert_eq!(left(Rows::Of(b)).await, [1, 2, 3], "b's are counted apart");
    assert_eq!(left(Rows::Server).await, [23, 24, 25, 26]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_organizations_log_lists_and_streams_its_own_events_only() {
    use tracing::instrument::WithSubscriber as _;

    let (_, db, _directory) = seeded().await;
    let build = |feed: &crate::usecase::logs::Feed| {
        api::router(Arc::new(AppState {
            containers: running_each(&db, &Arc::default(), &["default", A, B]),
            db: db.clone(),
            queue: crate::usecase::tasks::queue(db.clone()),
            logs: feed.clone(),
            candles: Default::default(),
            multitenant: Some("hashinbox.example".to_owned()),
            root_exists: Default::default(),
            stream: httpio::sse::SseStream::default().lifetime(Duration::from_millis(300)),
        }))
    };
    let feed = crate::usecase::logs::feed();
    let router = build(&feed);
    let dispatch = super::routes::subscriber(&db, feed);
    let logged = async {
        let (in_a, in_b) = two_roots(&router, &db).await;
        let all = support(&router, &db).await;
        let uri = (Method::PUT, "/api/org/settings/instance");
        let renamed = Some(json!({"value": "A"}));
        let (status, body) = call(&router, uri, Some(A), Some(&in_a), renamed).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // What a request of a's met on its way: its node failing, a failure
        // with its cause.
        tracing::info_span!("request", org = "a").in_scope(|| {
            tracing::warn!(target: "rpc.http.failed", status = "429", "A node failed");
            tracing::warn!(target: "api.error", kind = "internal", error = "the cause chain");
        });
        tracing::info!(target: "app.start", "The server started");
        (in_a, in_b, all)
    };
    let (in_a, in_b, all) = logged.with_subscriber(dispatch.clone()).await;

    // The entries at `uri`, newest first.
    let listed = async |uri: &str, org: &str, token: &str| {
        let (status, body) = call(&router, (Method::GET, uri), Some(org), Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        body["logs"].as_array().cloned().unwrap_or_default()
    };
    let events = |logs: &[Value]| -> Vec<String> {
        let event = |log: &Value| log["target"].as_str().unwrap_or_default().to_owned();
        logs.iter().map(event).collect()
    };
    // Every entry, once the last one logged is stored (one writer stores them
    // in order).
    let every = super::support::until("the entries stored", || async {
        let logs = listed("/api/logs", A, &all).await;
        let last = events(&logs).iter().any(|event| event == "app.start");
        last.then_some(logs.clone()).ok_or(format!("{logs:?}"))
    })
    .await;
    let own = ["api.error", "rpc.http.failed", "setting.changed"];
    let of_a = listed("/api/org/logs", A, &in_a).await;
    assert_eq!(events(&of_a), own);
    assert_eq!(
        events(&listed("/api/org/logs", B, &in_b).await),
        Vec::<String>::new()
    );
    // The failure's cause is for who runs the server, not for a tenant.
    assert_eq!(of_a[0]["fields"]["kind"], "internal", "{of_a:?}");
    assert_eq!(of_a[0]["fields"]["error"], Value::Null, "{of_a:?}");
    let cause = every.iter().find(|log| log["target"] == "api.error");
    assert_eq!(cause.expect("it")["fields"]["error"], "the cause chain");
    // Above organizations: one's, the server's own (its logins), or every one.
    assert_eq!(events(&listed("/api/logs?org=a", B, &all).await), own);
    let servers = events(&listed("/api/logs?org=none", A, &all).await);
    let logins = servers.iter().filter(|event| *event == "auth.login.ok");
    assert_eq!(
        logins.count(),
        3,
        "a login is no organization's: {servers:?}"
    );
    assert!(
        own.iter()
            .all(|event| !servers.iter().any(|kept| kept == event))
    );
    assert_eq!(every.len(), own.len() + servers.len(), "{every:?}");

    // The events to filter by are those of the entries read.
    let targets = async |uri: &str, org: &str, token: &str| {
        let (_, body) = call(&router, (Method::GET, uri), Some(org), Some(token), None).await;
        body["targets"].clone()
    };
    assert_eq!(targets("/api/org/logs/targets", A, &in_a).await, json!(own));
    assert_eq!(targets("/api/org/logs/targets", B, &in_b).await, json!([]));
    assert_eq!(
        targets("/api/logs/targets?org=a", B, &all).await,
        json!(own)
    );

    // The stream, resumed from before them all: what the feed still holds,
    // then, on a server started again (a new feed), what the table holds.
    let window = async |router: &Router, uri: &str, org: &str, token: &str| {
        let bearer = format!("Bearer {token}");
        let headers = [("authorization", bearer.as_str()), ("x-org", org)];
        let (status, sent) = super::routes::events(router, uri, &headers).await;
        assert_eq!(status, StatusCode::OK, "{sent:?}");
        let entries = sent.iter().filter(|(event, ..)| event.is_empty());
        let entries = entries.map(|(_, data, _)| serde_json::from_str(data).expect("an entry"));
        entries.collect::<Vec<Value>>()
    };
    let resumed = "/api/org/logs/stream?cursor=0";
    let again = build(&crate::usecase::logs::feed());
    for router in [&router, &again] {
        let heard = window(router, resumed, A, &in_a).await;
        let oldest_first: Vec<&str> = own.into_iter().rev().collect();
        assert_eq!(events(&heard), oldest_first, "a's, oldest first");
        assert_eq!(heard[2]["fields"]["error"], Value::Null, "{heard:?}");
        assert!(window(router, resumed, B, &in_b).await.is_empty(), "b's");
        let heard = window(router, "/api/logs/stream?cursor=0", A, &all).await;
        assert_eq!(heard.len(), every.len());
    }

    // And live: each window hears its organization's new entries, support's
    // every one.
    let readers = [
        ("/api/org/logs/stream", A, &in_a),
        ("/api/org/logs/stream", B, &in_b),
        ("/api/logs/stream", A, &all),
    ];
    let open = readers.map(|(uri, org, token)| {
        let (router, token) = (router.clone(), token.clone());
        tokio::spawn(async move { window(&router, uri, org, &token).await })
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    tracing::dispatcher::with_default(&dispatch, || {
        for org in [A, B] {
            let request = tracing::info_span!("request", org);
            request.in_scope(|| tracing::info!(target: "auth.denied", scope = org));
        }
        tracing::info!(target: "app.stop", "the server's");
    });
    let [of_a, of_b, of_all] = open;
    let scopes = |logs: Vec<Value>| -> Vec<Value> {
        logs.iter()
            .map(|log| log["fields"]["scope"].clone())
            .collect()
    };
    assert_eq!(scopes(of_a.await.expect("a window")), ["a"]);
    assert_eq!(scopes(of_b.await.expect("a window")), ["b"]);
    let heard = scopes(of_all.await.expect("a window"));
    assert_eq!(heard, [json!("a"), json!("b"), Value::Null]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_workers_do_for_an_organization_is_logged_as_its_own() {
    use base::{
        BlockStore, Decimal, Holding, WalletIndexStore,
        testing::fixtures::{block, payment, run},
    };
    use tasks::{Task, testing::claim};
    use tracing::{Instrument as _, instrument::WithSubscriber as _};

    use crate::usecase::{
        sdk::ServerStores,
        workers::broadcast::{self, Broadcast},
    };

    let (_, db, _directory) = seeded().await;
    let script = Arc::new(Script::default());
    let regtest = network();
    let feed = crate::usecase::logs::feed();
    let state = Arc::new(AppState {
        containers: running_each(&db, &script, &["default", A, B]),
        db: db.clone(),
        queue: crate::usecase::tasks::queue(db.clone()),
        logs: feed.clone(),
        candles: Default::default(),
        multitenant: Some("hashinbox.example".to_owned()),
        root_exists: Default::default(),
        stream: Default::default(),
    });
    let router = api::router(state.clone());
    let (in_a, in_b) = two_roots(&router, &db).await;
    org_user(&db, &OrgId::default_org(), "ops@example.com", OWNER).await;
    let ours = session(&router, "ops@example.com").await;
    // In each organization a payer with its key and a watched payee, each
    // indexed from block 0; and a node, so a payment's run has one to call
    // (the script's own broadcaster takes the payment; the node is never
    // asked).
    let stores = |org: &str| {
        let org = OrgId::parse(org).expect("an id");
        super::support::db::TestStores::new(db.clone(), org, Default::default())
    };
    for (org, payer, payee) in [(A, "pa", "qa"), (B, "pb", "qb")] {
        let id = OrgId::parse(org).expect("an id");
        let key = script.keys.keyed(payer);
        let row = crate::models::Wallet::try_from(&key as &dyn base::Wallet).expect("a row");
        let kept = dsql::with_conn(&db, async |c| {
            crate::models::wallet::db::insert(c, &id, &row).await
        });
        assert!(kept.await.expect("kept"));
        for name in [payer, payee] {
            let address = super::storage::address(&regtest, name);
            super::storage::watch(&stores(org), &address, 0).await;
        }
        let container = state.containers.get(&id).await.expect("its container");
        let node = vec!["http://a.invalid/".to_owned()];
        super::routes::stored_in(&container, &db, &id, node).await;
    }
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
    for (host, token, triggers) in [(A, &in_a, of_a), (B, &in_b, of_b)] {
        let batch = Some(json!({"triggers": triggers}));
        let create = (Method::POST, "/api/org/triggers");
        let (status, body) = call(&router, create, Some(host), Some(token), batch).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    let server = ServerStores::new(db.clone(), Default::default());
    let dispatch = super::routes::subscriber(&db, feed);
    let worked = async {
        // The shared indexer, in its server network span, keeps one block
        // paying both payers, then settles each index at position 2: the chain
        // holds 5 more than a's legs say, and what b's say.
        let indexed = async {
            let paid = vec![
                payment(&regtest, "ta", "pa", 50, None),
                payment(&regtest, "tb", "pb", 70, None),
            ];
            let blocks = vec![block(&regtest, 0, 0, vec![]), block(&regtest, 1, 0, paid)];
            let kept = BlockStore::insert(&server, &run(&regtest, blocks)).await;
            kept.expect("kept");
            super::storage::confirm(&db, 1).await;
            let indexes = WalletIndexStore::find_all(&server, &regtest)
                .await
                .expect("the indexes");
            for (payer, held) in [("pa", 55_u64), ("pb", 70)] {
                let index = indexes
                    .iter()
                    .find(|index| index.address.value == payer)
                    .expect("its index");
                let held = Holding {
                    position: 2,
                    amount: Decimal::from(held),
                };
                let settled = WalletIndexStore::settle(&server, index, held.position + 1, &held);
                assert!(settled.await.expect("settled"), "{payer}");
            }
        };
        let span = crate::usecase::server_network_span(&regtest);
        indexed.instrument(span).await;
        for org in [A, B] {
            // Its round fires its trigger, queuing its payment.
            let round = round(&state, org).await;
            assert_eq!(round.status, tasks::Status::Done, "{:?}", round.reason);
        }
        // Then each payment runs once.
        let worker = Arc::new(Broadcast::new(state.containers.clone(), db.clone()));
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
        let logs = listed("/api/org/logs?limit=100", Some(B), &in_b).await;
        let sent = events(&logs).iter().any(|event| event.starts_with("send."));
        sent.then_some(logs.clone()).ok_or(format!("{logs:?}"))
    })
    .await;
    let of_a = listed("/api/org/logs?limit=100", Some(A), &in_a).await;
    let servers = listed("/api/org/logs?limit=100", None, &ours).await;

    // Each organization reads what was done for its wallets and its trigger:
    // every entry names it, none another's wallet.
    for (org, logs, other) in [
        ("a", &of_a, "bitcoin.regtest.pb"),
        ("b", &of_b, "bitcoin.regtest.pa"),
    ] {
        let kinds = events(logs);
        for event in [
            "index.leg",
            "trigger.round.acted",
            "trigger.fired",
            "send.sign.signed",
            "job.run",
        ] {
            assert!(kinds.contains(event), "{org} reads its {event}: {kinds:?}");
        }
        assert!(
            !kinds.contains("index.block.matched") && !kinds.contains("index.block.unmatched"),
            "{org} must not see server block logs: {kinds:?}"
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
    // None of it is the default organization's, or the server's own.
    let kinds = events(&servers);
    let theirs = ["index.", "trigger.", "send.", "job."];
    let theirs = |event: &String| theirs.iter().any(|kind| event.starts_with(kind));
    assert!(!kinds.iter().any(theirs), "{kinds:?}");
    let all = support(&router, &db).await;
    let server_only = events(&listed("/api/logs?org=none&limit=500", None, &all).await);
    assert!(
        server_only.contains("index.block.matched"),
        "shared block log is server-owned: {server_only:?}"
    );
    let org_only = ["index.leg", "index.settle.", "trigger.", "send.", "job."];
    let org_only = |event: &String| org_only.iter().any(|kind| event.starts_with(kind));
    assert!(!server_only.iter().any(org_only), "{server_only:?}");

    // One slug, two triggers: each reads its own trigger's entry, which
    // names its own payment's job; that job's entries are its own too.
    let fired = async |host: &str, token: &str| {
        let logs = listed("/api/org/logs?trigger_id=sweep", Some(host), token).await;
        assert_eq!(
            events(&logs).into_iter().collect::<Vec<_>>(),
            ["trigger.fired"]
        );
        assert_eq!(logs.len(), 1, "{logs:?}");
        logs[0]["job_id"].as_i64().expect("its payment's job")
    };
    let (job_a, job_b) = (fired(A, &in_a).await, fired(B, &in_b).await);
    assert_ne!(job_a, job_b);
    let none = listed("/api/org/logs?trigger_id=sweep", None, &ours).await;
    assert!(none.is_empty(), "{none:?}");
    let of_job = format!("/api/org/logs?job_id={job_a}");
    let own = listed(&of_job, Some(A), &in_a).await;
    assert!(events(&own).contains("send.sign.signed"), "{own:?}");
    let foreign = listed(&of_job, Some(B), &in_b).await;
    assert!(foreign.is_empty(), "b reads a's payment: {foreign:?}");
    let of_wallet = "/api/org/logs?wallet_id=bitcoin.regtest.pa";
    let own = listed(of_wallet, Some(A), &in_a).await;
    assert!(events(&own).contains("index.leg"), "{own:?}");
    let foreign = listed(of_wallet, Some(B), &in_b).await;
    assert!(foreign.is_empty(), "b reads a's wallet: {foreign:?}");
}

#[tokio::test]
async fn the_stats_count_what_an_organization_keeps() {
    // The newest block's stamp, on the hour: the last day of chain time
    // ends with its hour.
    const TIP: i64 = 1_800_000_000;
    const HOUR: i64 = 3_600;

    let (router, state, _directory) = app().await;
    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let default = OrgId::default_org();
    org_user(&state.db, &default, "ops@example.com", OWNER).await;
    let ours = session(&router, "ops@example.com").await;
    // a keeps two keys (ka, and na, never indexed) and watches wa; b keeps
    // kb; the default organization watches wd. Each indexed the same five
    // blocks, and keeps the transactions it has a leg in. Block 0, older than
    // a day, pays wa. Block 1 holds t1 (ka pays kb, and its fee) and t2
    // (ka's, reverted), block 2 t3 (kb's), block 3 t5 (wd's) and a reward of
    // kb's, block 4, the tip, t6, no leg of it kept. t4 (ka's) is pending;
    // wa's balance was adjusted once, a leg of no block.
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
    let of_a = "INSERT INTO wallet (id, chain, network, address, curve, secret, tags) VALUES
          ('bitcoin.regtest.ka','bitcoin','regtest','ka','secp256k1',x'01','[\"cold\",\"hot\"]'),
          ('bitcoin.regtest.na','bitcoin','regtest','na','secp256k1',x'02','[]'),
          ('bitcoin.regtest.wa','bitcoin','regtest','wa',NULL,NULL,'[\"hot\"]');
         INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, indexed_at,
           state) VALUES
          ('bitcoin.regtest.ka.native','bitcoin.regtest.ka','native',0,0,0,0),
          ('bitcoin.regtest.ka.tok','bitcoin.regtest.ka','tok',0,0,0,0),
          ('bitcoin.regtest.wa.native','bitcoin.regtest.wa','native',0,0,0,0);
         INSERT INTO \"transaction\" (id, block, chain, network, txid, \"order\", state, bytes,
           broadcasted_at, position) VALUES
          ('bitcoin.regtest.t0','bitcoin.regtest.00','bitcoin','regtest','t0',0,1,x'00',NULL,0),
          ('bitcoin.regtest.t1','bitcoin.regtest.01','bitcoin','regtest','t1',0,1,x'00',NULL,1),
          ('bitcoin.regtest.t2','bitcoin.regtest.01','bitcoin','regtest','t2',1,2,x'00',NULL,1),
          ('bitcoin.regtest.t4',NULL,'bitcoin','regtest','t4',NULL,0,x'00',1000,NULL);
         INSERT INTO leg (id, block, \"transaction\", leg_index, kind, address, asset, amount,
           wallet_index_id, position, seq, total, total_received, total_sent) VALUES
          ('bitcoin.regtest.t0.0','bitcoin.regtest.00','bitcoin.regtest.t0',0,0,'wa','native',
            '9','bitcoin.regtest.wa.native',0,1,'9','9','0'),
          ('bitcoin.regtest.t1.0','bitcoin.regtest.01','bitcoin.regtest.t1',0,1,'ka','native',
            '5','bitcoin.regtest.ka.native',1,1,'-5','0','5'),
          ('bitcoin.regtest.t1.2','bitcoin.regtest.01','bitcoin.regtest.t1',2,4,'ka','native',
            '1','bitcoin.regtest.ka.native',1,2,'-6','0','6'),
          ('bitcoin.regtest.t2.0','bitcoin.regtest.01','bitcoin.regtest.t2',0,1,'ka','tok',
            '2','bitcoin.regtest.ka.tok',1,1,'-2','0','2'),
          ('bitcoin.regtest.t4.0',NULL,'bitcoin.regtest.t4',0,1,'ka','native',
            '3','bitcoin.regtest.ka.native',NULL,NULL,NULL,NULL,NULL),
          ('bitcoin.regtest.wa.a0',NULL,NULL,0,6,'wa','native',
            '2','bitcoin.regtest.wa.native',0,2,'11','9','0')";
    let of_b = "INSERT INTO wallet (id, chain, network, address, curve, secret, tags) VALUES
          ('bitcoin.regtest.kb','bitcoin','regtest','kb','secp256k1',x'03','[\"hot\"]');
         INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, indexed_at,
           state) VALUES
          ('bitcoin.regtest.kb.native','bitcoin.regtest.kb','native',0,0,0,0);
         INSERT INTO \"transaction\" (id, block, chain, network, txid, \"order\", state, bytes,
           broadcasted_at, position) VALUES
          ('bitcoin.regtest.t1','bitcoin.regtest.01','bitcoin','regtest','t1',0,1,x'00',NULL,1),
          ('bitcoin.regtest.t3','bitcoin.regtest.02','bitcoin','regtest','t3',0,1,x'00',NULL,2);
         INSERT INTO leg (id, block, \"transaction\", leg_index, kind, address, asset, amount,
           wallet_index_id, position, seq, total, total_received, total_sent) VALUES
          ('bitcoin.regtest.t1.1','bitcoin.regtest.01','bitcoin.regtest.t1',1,0,'kb','native',
            '5','bitcoin.regtest.kb.native',1,1,'5','5','0'),
          ('bitcoin.regtest.t3.0','bitcoin.regtest.02','bitcoin.regtest.t3',0,0,'kb','native',
            '1','bitcoin.regtest.kb.native',2,2,'6','6','0'),
          ('bitcoin.regtest.r3.0','bitcoin.regtest.03',NULL,0,5,'kb','native',
            '1','bitcoin.regtest.kb.native',3,3,'7','7','0')";
    let of_default = "INSERT INTO wallet (id, chain, network, address) VALUES
          ('bitcoin.regtest.wd','bitcoin','regtest','wd');
         INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, indexed_at,
           state) VALUES
          ('bitcoin.regtest.wd.native','bitcoin.regtest.wd','native',0,0,0,0);
         INSERT INTO \"transaction\" (id, block, chain, network, txid, \"order\", state, bytes,
           broadcasted_at, position) VALUES
          ('bitcoin.regtest.t5','bitcoin.regtest.03','bitcoin','regtest','t5',0,1,x'00',NULL,3),
          ('bitcoin.regtest.t6','bitcoin.regtest.04','bitcoin','regtest','t6',0,1,x'00',NULL,4);
         INSERT INTO leg (id, block, \"transaction\", leg_index, kind, address, asset, amount,
           wallet_index_id, position, seq, total, total_received, total_sent) VALUES
          ('bitcoin.regtest.t5.0','bitcoin.regtest.03','bitcoin.regtest.t5',0,0,'wd','native',
            '4','bitcoin.regtest.wd.native',3,1,'4','4','0')";
    let mut conn = state.db.conn().await.expect("a connection");
    let block_sql = format!(
        "INSERT INTO block (id, chain, network, position, height, hash, timestamp) VALUES
          {blocks};"
    );
    conn.batch_execute(&super::support::db::blobs(&block_sql))
        .await
        .expect("blocks");
    for (org, own) in [(A, of_a), (B, of_b), ("default", of_default)] {
        let rows = super::support::db::rows(org, own);
        conn.batch_execute(&rows).await.expect("seeded");
    }
    drop(conn);
    // a keeps two triggers, one of them paused; b one, of the same slug. a's
    // ran twice in the last day and once before it, b's once.
    let index = |name: &str| format!("bitcoin.regtest.{name}.native");
    let (of_a, of_b) = (index("ka"), index("kb"));
    let create = (Method::POST, "/api/org/triggers");
    let two = json!({"triggers": [pays("one", &of_a, &of_a), pays("two", &of_a, &of_a)]});
    let (status, body) = call(&router, create.clone(), Some(A), Some(&in_a), Some(two)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let one = json!({"triggers": [pays("one", &of_b, &of_b)]});
    let (status, body) = call(&router, create, Some(B), Some(&in_b), Some(one)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mut paused = pays("two", &of_a, &of_a);
    let fields = paused.as_object_mut().expect("an object");
    fields.remove("id");
    fields.insert("enabled".to_owned(), json!(false));
    let uri = (Method::PUT, "/api/org/triggers/two");
    let (status, body) = call(&router, uri, Some(A), Some(&in_a), Some(paused)).await;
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
        let uri = (Method::GET, "/api/org/stats");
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
    // its three tags; the five blocks it indexed; its three mined
    // transactions, one reverted, one pending; its six legs, the adjustment
    // one of them; its triggers and their runs.
    let of_a = stats(Some(A), &in_a).await;
    assert_eq!(counts(&of_a), [2, 2, 3, 5, 3, 1, 1, 6, 2, 1], "{of_a}");
    let hours = [(2, 2, 2), (1, 1, 0), (0, 1, 0)];
    assert_eq!(chain(&of_a), hours, "{of_a}");
    assert_eq!(runs(&of_a), 2, "{of_a}");
    // b: t1 is b's too, by its own leg; the reward is a movement of no
    // transaction.
    let of_b = stats(Some(B), &in_b).await;
    assert_eq!(counts(&of_b), [1, 1, 1, 5, 2, 0, 0, 3, 1, 1], "{of_b}");
    assert_eq!(chain(&of_b), hours, "{of_b}");
    assert_eq!(runs(&of_b), 1, "{of_b}");
    // The default organization: its own, and nothing of a's or b's.
    let of_ours = stats(None, &ours).await;
    let counted = counts(&of_ours);
    assert_eq!(counted, [0, 1, 0, 5, 2, 0, 0, 1, 0, 0], "{of_ours}");
    let hours = [(2, 2, 0), (1, 1, 1), (0, 1, 1)];
    assert_eq!(chain(&of_ours), hours, "{of_ours}");
    assert_eq!(runs(&of_ours), 0, "{of_ours}");
    // Above organizations: all of them summed, one of them, or none's.
    let all = support(&router, &state.db).await;
    let above = async |uri: &str| {
        let (status, body) = call(&router, (Method::GET, uri), None, Some(&all), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    };
    let every = above("/api/stats").await;
    assert_eq!(counts(&every), [3, 4, 4, 5, 7, 1, 1, 10, 3, 2], "{every}");
    assert_eq!(runs(&every), 3, "{every}");
    assert_eq!(above("/api/stats?org=b").await, of_b);
    let servers = above("/api/stats?org=none").await;
    assert_eq!(
        counts(&servers),
        [0, 0, 0, 5, 0, 0, 0, 0, 0, 0],
        "{servers}"
    );
}

#[tokio::test]
async fn a_job_is_read_by_its_organization_and_the_servers_above_them() {
    let (router, state, _directory) = app().await;
    let default = OrgId::default_org();
    org_user(&state.db, &default, "ops@example.com", OWNER).await;
    let ours = session(&router, "ops@example.com").await;
    let now = tasks::now();
    // A job row: its id, organization (`None`: the server's), kind and
    // status; every one written now.
    let job = |id: u64, org: Option<&str>, kind: &str, status: u8| {
        let named = org.map_or("NULL".to_owned(), |org| format!("'{org}'"));
        let topic = format!("{}.{kind}.{id}", org.unwrap_or("server"));
        format!(
            "({id},{named},'{topic}','{kind}',{status},0,1,\
             '{{\"chain\":\"bitcoin\",\"network\":\"regtest\"}}',{now},{now})"
        )
    };
    let queued = async |jobs: &[String]| {
        let mut conn = state.db.conn().await.expect("a connection");
        let rows = jobs.join(",");
        conn.batch_execute(&format!(
            "INSERT INTO q (id, org_id, topic, kind, status, run_at, attempts, input, created_at,
               updated_at) VALUES {rows}"
        ))
        .await
        .expect("queued");
    };
    // The ids a reader lists at `path` with `query`, page by page.
    let listed_at = async |path: &str, host: Option<&str>, token: &str, query: &str| {
        let (mut ids, mut cursor) = (Vec::<u64>::new(), String::new());
        loop {
            let uri = format!("{path}?{query}{cursor}");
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
    let listed = async |host: Option<&str>, token: &str, query: &str| {
        listed_at("/api/org/jobs", host, token, query).await
    };
    // Its job counts: pending, running, succeeded, failed; and those that
    // succeeded and failed in its last day, hour by hour, summed.
    let counted = async |host: Option<&str>, token: &str| {
        let uri = (Method::GET, "/api/org/stats");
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

    let (in_a, in_b) = two_roots(&router, &state.db).await;
    let (a, b) = (Some(A), Some(B));
    queued(&[
        job(901, a, "broadcast", 2),
        job(902, a, "broadcast", 3),
        job(903, b, "broadcast", 0),
        job(904, Some("default"), "broadcast", 2),
        job(905, None, "market", 2),
        job(906, a, "index", 2),
    ])
    .await;

    // Each lists its own jobs, whatever it filters by; never the server's.
    for (query, of_a, of_b) in [
        ("", &[906, 902, 901][..], &[903][..]),
        ("limit=1", &[906, 902, 901], &[903]),
        ("kind=broadcast", &[902, 901], &[903]),
        ("kind=index", &[906], &[]),
        ("state=failed", &[902], &[]),
        ("state=pending", &[], &[903]),
        ("chain=bitcoin&network=regtest", &[906, 902, 901], &[903]),
    ] {
        assert_eq!(listed(a, &in_a, query).await, of_a, "a: {query}");
        assert_eq!(listed(b, &in_b, query).await, of_b, "b: {query}");
    }
    // The default organization is one like any other.
    assert_eq!(listed(None, &ours, "").await, [904]);
    assert_eq!(listed(None, &ours, "kind=broadcast").await, [904]);

    // Above them: every one, one organization's, or the server's own.
    let all = support(&router, &state.db).await;
    for (query, ids) in [
        ("", &[906, 905, 904, 903, 902, 901][..]),
        ("org=a", &[906, 902, 901]),
        ("org=none", &[905]),
        ("org=nobody", &[]),
    ] {
        assert_eq!(
            listed_at("/api/jobs", None, &all, query).await,
            ids,
            "{query}"
        );
    }
    for (id, status) in [
        (901, StatusCode::OK),
        (905, StatusCode::OK),
        (999, StatusCode::NOT_FOUND),
    ] {
        let uri = format!("/api/jobs/{id}");
        assert_eq!(status_of(&router, &uri, A, &all).await, status, "job {id}");
    }
    let refused = status_of(&router, "/api/jobs?org=No%20Id", A, &all).await;
    assert_eq!(refused, StatusCode::BAD_REQUEST);

    // One job: another organization's, the server's and one that never was are the same answer.
    let read = async |host: Option<&str>, token: &str, id: u64| {
        let uri = format!("/api/org/jobs/{id}");
        call(&router, (Method::GET, &uri), host, Some(token), None).await
    };
    let (status, own) = read(a, &in_a, 901).await;
    assert_eq!(status, StatusCode::OK, "{own}");
    assert_eq!(own["input"]["chain"], "bitcoin", "{own}");
    let unknown = read(a, &in_a, 999).await;
    assert_eq!(unknown.0, StatusCode::NOT_FOUND, "{}", unknown.1);
    for id in [903, 904, 905] {
        assert_eq!(read(a, &in_a, id).await, unknown, "job {id} for a");
    }
    for id in [901, 902, 904, 905, 906] {
        assert_eq!(read(b, &in_b, id).await, unknown, "job {id} for b");
    }
    for (id, status) in [
        (904, StatusCode::OK),
        (905, StatusCode::NOT_FOUND),
        (901, StatusCode::NOT_FOUND),
        (903, StatusCode::NOT_FOUND),
    ] {
        let (answered, body) = read(None, &ours, id).await;
        assert_eq!(
            answered, status,
            "job {id} for the default organization: {body}"
        );
    }

    // The stats count the same jobs.
    assert_eq!(counted(a, &in_a).await, ([0, 0, 2, 1], [2, 1]));
    assert_eq!(counted(b, &in_b).await, ([1, 0, 0, 0], [0, 0]));
    assert_eq!(counted(None, &ours).await, ([0, 0, 1, 0], [1, 0]));
}

/// The view the website reads counts one organization's own.
#[tokio::test]
async fn an_organizations_stats_view_counts_its_own() {
    use diesel::{ExpressionMethods as _, QueryDsl as _};
    use dsql::prelude::RunQueryDsl as _;

    let (_router, state, _directory) = app().await;
    let (a, _) = two_orgs(&state.db).await;
    org_user(&state.db, &a, "alice@example.com", OWNER).await;
    let mut conn = state.db.conn().await.expect("a connection");
    let stats: (i64, i64, i64, i64) = organization_stats::table
        .filter(organization_stats::org_id.eq("a"))
        .select((
            organization_stats::users,
            organization_stats::networks,
            organization_stats::wallets,
            organization_stats::triggers,
        ))
        .first(&mut conn)
        .await
        .expect("a's counts");
    // 9 seeded global networks (including bitcoin/mainnet) + 1 scripted bitcoin/regtest = 10.
    assert_eq!(stats, (1, 10, 0, 0));
}

diesel::table! {
    /// The view the website reads; no statement of the server's does.
    organization_stats (org_id) {
        org_id -> Text,
        users -> BigInt,
        networks -> BigInt,
        wallets -> BigInt,
        triggers -> BigInt,
    }
}

/// A loopback JSON-RPC server answering every call with `answer` and counting
/// how many HTTP requests it received.
async fn counting_rpc(answer: u64) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let reply = move |axum::Json(call): axum::Json<Value>| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::Relaxed);
            axum::Json(json!({ "jsonrpc": "2.0", "id": call["id"], "result": answer }))
        }
    };
    let node = Router::new().route("/", axum::routing::post(reply));
    tokio::spawn(async move { axum::serve(listener, node).await });
    (url, hits)
}

/// Test #1 (D24): Built-in networks (including `bitcoin/mainnet`), assets, and
/// platform endpoints (`org_id IS NULL`) are seeded once globally and never
/// duplicated when new organizations are created.
#[tokio::test]
async fn global_networks_are_seeded_once_and_not_replicated_per_org() {
    use diesel::{ExpressionMethods as _, QueryDsl as _};
    use dsql::prelude::RunQueryDsl as _;

    let (db, _directory) = fresh().await;
    insert_org(&db, "acme").await;
    insert_org(&db, "beta").await;

    let mut conn = db.conn().await.expect("a connection");
    let networks = crate::models::network::db::find_all(&mut conn)
        .await
        .expect("networks");
    assert_eq!(networks.len(), 9, "9 built-in global networks");
    assert!(networks.iter().all(|n| n.enabled), "all seeded enabled");

    let btc = networks
        .iter()
        .find(|n| n.chain == "bitcoin" && n.network == "mainnet")
        .expect("bitcoin/mainnet seeded");
    assert_eq!(btc.confirmations, 5);
    assert_eq!(btc.max_depth, None, "init.sql keeps max_depth NULL");
    assert_eq!(btc.settings, json!({"batch": 1}));
    assert_eq!(btc.assets.len(), 1);
    assert_eq!(btc.assets[0].ticker, "BTC");
    assert_eq!(btc.assets[0].decimals, 8);
    assert_eq!(btc.endpoints.len(), 1);
    assert_eq!(
        btc.endpoints[0].url.url,
        "https://api.zan.top/public/btc-mainnet"
    );

    let asset_count: usize = networks.iter().map(|n| n.assets.len()).sum();
    assert_eq!(asset_count, 21, "21 built-in global assets");

    let platform_endpoints: usize = networks.iter().map(|n| n.endpoints.len()).sum();
    assert_eq!(
        platform_endpoints, 10,
        "10 platform endpoints (org_id IS NULL)"
    );

    for org in ["default", "acme", "beta"] {
        let org_id = OrgId::parse(org).expect("org id");
        let custom = crate::models::endpoint::db::find_all_of_org(&mut conn, &org_id)
            .await
            .expect("org endpoints");
        assert!(custom.is_empty(), "{org} must have 0 replicated endpoints");

        let count: i64 = organization_stats::table
            .filter(organization_stats::org_id.eq(org))
            .select(organization_stats::networks)
            .first(&mut conn)
            .await
            .expect("org stats");
        assert_eq!(count, 9, "{org} organization_stats.networks");
    }
}

/// Test #2 (D24): Booting with multiple organizations seeds exactly one global
/// `index` job per enabled network (`org_id IS NULL`, topic `index:{c}:{n}`).
#[tokio::test]
async fn one_global_index_job_is_seeded_per_enabled_network() {
    use diesel::{ExpressionMethods as _, QueryDsl as _};
    use dsql::prelude::RunQueryDsl as _;
    use tasks::Worker as _;

    use crate::{
        models::schema::q,
        usecase::{Containers, workers::index::Index},
    };

    let (db, _directory) = fresh().await;
    insert_org(&db, "acme").await;
    insert_org(&db, "beta").await;

    let queue = crate::usecase::tasks::queue(db.clone());
    let containers = Arc::new(Containers::new(
        db.clone(),
        queue.clone(),
        Default::default(),
        Default::default(),
    ));
    let worker = Index::new(containers, db.clone(), queue.clone());
    worker.before(&queue).await.expect("seeded index jobs");

    let mut conn = db.conn().await.expect("a connection");
    let rows: Vec<(Option<String>, String)> = q::table
        .filter(q::kind.eq(Index::KIND))
        .select((q::org_id, q::topic))
        .order(q::topic.asc())
        .load(&mut conn)
        .await
        .expect("jobs");
    assert_eq!(
        rows.len(),
        9,
        "one global index job per enabled network: {rows:?}"
    );
    for (org_id, topic) in &rows {
        assert_eq!(org_id, &None, "index job must have org_id = NULL: {topic}");
        assert!(topic.starts_with("index:"), "global topic format: {topic}");
    }
}

/// Test #3 (D24): One global indexer step stores one shared `block` row and
/// demuxes matching transactions, legs, balances, seqs, and `index.leg` logs
/// cleanly across two organizations watching the same address (`shared`) plus
/// an org-exclusive address (`only-acme`).
#[tokio::test(flavor = "multi_thread")]
async fn shared_global_indexer_demuxes_same_address_across_orgs_and_isolates_private_addresses() {
    use base::{
        Indexer, Line, WalletIndexer,
        testing::{
            Served,
            fixtures::{block, payment},
        },
    };
    use tracing::instrument::WithSubscriber as _;

    use crate::{
        models::{block as block_model, leg, transaction},
        usecase::sdk::ServerStores,
    };

    let (_, db, _directory) = seeded().await;
    let acme = insert_org(&db, "acme").await;
    let beta = insert_org(&db, "beta").await;
    let regtest = network();
    let shared = super::storage::address(&regtest, "shared");
    let only_acme = super::storage::address(&regtest, "only-acme");

    let acme_stores =
        super::support::db::TestStores::new(db.clone(), acme.clone(), Default::default());
    let beta_stores =
        super::support::db::TestStores::new(db.clone(), beta.clone(), Default::default());
    super::storage::watch(&acme_stores, &shared, 0).await;
    super::storage::watch(&acme_stores, &only_acme, 0).await;
    super::storage::watch(&beta_stores, &shared, 0).await;

    let b0 = block(
        &regtest,
        0,
        0,
        vec![
            payment(&regtest, "tx-shared", "shared", 10, None),
            payment(&regtest, "tx-acme", "only-acme", 25, None),
        ],
    );
    let chain = Arc::new(Served::new(vec![b0], 0).with_line(Line::Depth(100)));
    let server = ServerStores::storage(db.clone(), Default::default());
    let wallets = WalletIndexer::new(server.indexes.clone(), chain.clone(), None);
    let indexer = Indexer::new(
        chain,
        server.blocks.clone(),
        vec![Arc::new(wallets)],
        Duration::from_secs(1),
    );

    let feed = crate::usecase::logs::feed();
    let dispatch = super::routes::subscriber(&db, feed);
    indexer
        .next()
        .with_subscriber(dispatch)
        .await
        .expect("indexed");
    super::storage::confirm(&db, 0).await;

    let mut conn = db.conn().await.expect("a connection");
    assert_eq!(
        block_model::db::count(&mut conn).await.expect("count"),
        1,
        "only one global block row"
    );

    // Acme sees both `shared` (10) and `only-acme` (25).
    let acme_shared =
        wallet_index::db::get_at_tip(&mut conn, &acme, "bitcoin.regtest.shared.native")
            .await
            .expect("acme shared");
    let acme_only =
        wallet_index::db::get_at_tip(&mut conn, &acme, "bitcoin.regtest.only-acme.native")
            .await
            .expect("acme only");
    assert_eq!(acme_shared.balance_confirmed.as_deref(), Some("10"));
    assert_eq!(acme_only.balance_confirmed.as_deref(), Some("25"));
    assert!(
        transaction::db::get(&mut conn, &acme, "bitcoin.regtest.tx-acme")
            .await
            .is_ok()
    );

    // Beta sees `shared` (10) and zero trace of `tx-acme` or `only-acme`.
    let beta_shared =
        wallet_index::db::get_at_tip(&mut conn, &beta, "bitcoin.regtest.shared.native")
            .await
            .expect("beta shared");
    assert_eq!(beta_shared.balance_confirmed.as_deref(), Some("10"));
    assert!(
        transaction::db::get(&mut conn, &beta, "bitcoin.regtest.tx-acme")
            .await
            .is_err(),
        "beta must not see acme's transaction"
    );
    let beta_legs = leg::db::find_page(
        &mut conn,
        &beta,
        "bitcoin.regtest.shared.native",
        dsql::Page {
            after: None,
            limit: 10,
        },
    )
    .await
    .expect("beta legs");
    assert_eq!(beta_legs.len(), 1);
    assert_eq!(beta_legs[0].leg.seq, Some(1));

    // Logs: `index.block.matched` is server-owned (`org_id IS NULL`), while
    // `index.leg` is scoped per org so beta never sees acme's legs.
    super::support::until("index logs flushed", || {
        let db = db.clone();
        let acme = acme.clone();
        let beta = beta.clone();
        async move {
            let mut c = db.conn().await.expect("conn");
            let server_logs = log::db::find_page(
                &mut c,
                &LogFilter::of(Rows::Server),
                dsql::Page {
                    after: None,
                    limit: 50,
                },
            )
            .await
            .expect("server logs");
            let acme_logs = log::db::find_page(
                &mut c,
                &LogFilter::of(Rows::Of(acme)),
                dsql::Page {
                    after: None,
                    limit: 50,
                },
            )
            .await
            .expect("acme logs");
            let beta_logs = log::db::find_page(
                &mut c,
                &LogFilter::of(Rows::Of(beta)),
                dsql::Page {
                    after: None,
                    limit: 50,
                },
            )
            .await
            .expect("beta logs");
            if !server_logs
                .iter()
                .any(|l| l.target == "index.block.matched")
                || acme_logs.len() < 2
                || beta_logs.is_empty()
            {
                return Err("waiting for logs".to_owned());
            }
            assert!(
                acme_logs.iter().all(|l| l.target == "index.leg"),
                "acme only gets business index.leg logs: {acme_logs:?}"
            );
            assert!(
                beta_logs.iter().all(|l| l.target == "index.leg"),
                "beta only gets business index.leg logs: {beta_logs:?}"
            );
            assert_eq!(acme_logs.len(), 2, "acme has 2 legs");
            assert_eq!(beta_logs.len(), 1, "beta has 1 leg");
            Ok(())
        }
    })
    .await;
}

/// Test #4 (D24): A global reorg unwinds both organizations atomically in one
/// SQL transaction, deleting unbroadcast transactions while returning an org's
/// own broadcast send to `pending` so its spendable balance reservation holds.
#[tokio::test]
async fn multi_org_atomic_reorg_rewinds_all_orgs_and_preserves_sent_reservation() {
    use base::{
        BlockStore as _, Decimal, Leg, Transaction, TransactionId, TransactionState,
        testing::fixtures::{block, payment, run},
    };

    use crate::{
        models::{block as block_model, transaction},
        usecase::sdk::ServerStores,
    };

    let (_, db, _directory) = seeded().await;
    let acme = insert_org(&db, "acme").await;
    let beta = insert_org(&db, "beta").await;
    let regtest = network();
    let shared = super::storage::address(&regtest, "shared");
    let sender = super::storage::address(&regtest, "sender");

    let acme_stores =
        super::support::db::TestStores::new(db.clone(), acme.clone(), Default::default());
    let beta_stores =
        super::support::db::TestStores::new(db.clone(), beta.clone(), Default::default());
    super::storage::watch(&acme_stores, &shared, 0).await;
    super::storage::watch(&acme_stores, &sender, 0).await;
    super::storage::watch(&beta_stores, &shared, 0).await;

    let server = ServerStores::new(db.clone(), Default::default());
    // Block 0 funds acme's sender with 10 and shared with 5.
    let b0 = block(
        &regtest,
        0,
        0,
        vec![
            payment(&regtest, "fund-sender", "sender", 10, None),
            payment(&regtest, "fund-shared", "shared", 5, None),
        ],
    );
    server.insert(&run(&regtest, vec![b0])).await.expect("b0");
    super::storage::confirm(&db, 0).await;

    // Acme records a broadcast send of 4 from sender (broadcasted_at != NULL).
    let asset = base::Asset::native(regtest.clone());
    let sent_tx = Transaction {
        id: TransactionId::new(regtest.clone(), "tx-sent"),
        order: Some(1),
        state: TransactionState::Succeeded,
        legs: vec![Leg::Spent {
            address: sender.clone(),
            asset,
            amount: Decimal::from(4),
            coin: None,
        }],
        bytes: vec![0x01],
        expires_height: None,
    };
    {
        let mut conn = db.conn().await.expect("conn");
        let mut pending = transaction::Transaction::try_from(&sent_tx).expect("tx");
        dsql::begin(&mut conn, async |tx| {
            transaction::db::insert_pending(tx, &acme, &mut pending, 1).await
        })
        .await
        .expect("recorded pending");
    }

    // Block 1 mines an external payment to shared AND acme's broadcast send.
    let b1 = block(
        &regtest,
        1,
        0,
        vec![payment(&regtest, "tx-ext", "shared", 9, None), sent_tx],
    );
    server.insert(&run(&regtest, vec![b1])).await.expect("b1");

    // Confirm block 0 is behind reorg point 1; reorg deletes block 1 across both orgs.
    server.delete(&regtest, 1).await.expect("reorg from 1");

    let mut conn = db.conn().await.expect("conn");
    assert_eq!(block_model::db::count(&mut conn).await.expect("count"), 1);

    // Both orgs rewound `indexed_at` back to 0.
    for (org, label) in [(&acme, "acme"), (&beta, "beta")] {
        let idx = wallet_index::db::get_at_tip(&mut conn, org, "bitcoin.regtest.shared.native")
            .await
            .expect("shared index");
        assert_eq!(idx.indexed_at, Some(0), "{label} rewound to 0");
        assert_eq!(
            idx.balance_confirmed.as_deref(),
            Some("5"),
            "{label} balance"
        );
        assert!(
            transaction::db::get(&mut conn, org, "bitcoin.regtest.tx-ext")
                .await
                .is_err(),
            "{label} external tx deleted"
        );
    }

    // Acme's broadcast send returned to pending (block = NULL, state = 0),
    // keeping its 4-unit reservation out of `balance_pending`.
    let kept = transaction::db::get(&mut conn, &acme, "bitcoin.regtest.tx-sent")
        .await
        .expect("acme sent tx preserved");
    assert_eq!(kept.block, None, "back to pending");
    assert_eq!(kept.state, 0, "state pending");
    let sender_idx =
        wallet_index::db::get_at_tip(&mut conn, &acme, "bitcoin.regtest.sender.native")
            .await
            .expect("sender index");
    assert_eq!(sender_idx.indexed_at, Some(0));
    assert_eq!(sender_idx.balance_confirmed.as_deref(), Some("10"));
    assert_eq!(
        sender_idx.balance_pending.as_deref(),
        Some("6"),
        "pending spend reservation preserved across reorg"
    );
}

/// Test #5 (D24): Settling an address shared by two lagging organizations
/// with different stored totals issues a single RPC `balance` read and writes
/// distinct per-org `adjustment` legs and `index.settle.adjusted` logs.
#[tokio::test(flavor = "multi_thread")]
async fn multi_org_settle_uses_one_rpc_balance_read_for_divergent_org_ledgers() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use base::{
        Balances, Decimal, Holding, Indexer, Line, WalletIndexer,
        testing::{
            Served,
            fixtures::{block, payment},
        },
    };
    use tracing::instrument::WithSubscriber as _;

    use crate::usecase::sdk::ServerStores;

    struct CountingBalances {
        network: base::Network,
        amount: u64,
        calls: AtomicUsize,
    }

    impl base::Networked for CountingBalances {
        fn network(&self) -> &base::Network {
            &self.network
        }
    }

    #[async_trait::async_trait]
    impl Balances for CountingBalances {
        async fn balance(
            &self,
            _address: &base::Address,
            _asset: &base::Asset,
            position: u64,
        ) -> error::Result<Option<Holding>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(Some(Holding {
                position,
                amount: Decimal::from(self.amount),
            }))
        }
    }

    let (_, db, _directory) = seeded().await;
    let acme = insert_org(&db, "acme").await;
    let beta = insert_org(&db, "beta").await;
    let regtest = network();
    let shared = super::storage::address(&regtest, "shared");

    let acme_stores =
        super::support::db::TestStores::new(db.clone(), acme.clone(), Default::default());
    let beta_stores =
        super::support::db::TestStores::new(db.clone(), beta.clone(), Default::default());
    super::storage::watch(&acme_stores, &shared, 0).await;
    super::storage::watch(&beta_stores, &shared, 0).await;

    let blocks: Vec<_> = (0..=10)
        .map(|p| {
            let txs = if p == 0 {
                vec![payment(&regtest, "t0", "shared", 1, None)]
            } else {
                vec![]
            };
            block(&regtest, p, 0, txs)
        })
        .collect();
    // Insert real block 0 through ServerStores so its stored hash matches
    // `Served`, then add divergent adjustment legs so acme = 3 and beta = 7.
    let server_store = ServerStores::new(db.clone(), Default::default());
    base::BlockStore::insert(
        &server_store,
        &base::testing::fixtures::run(&regtest, vec![blocks[0].clone()]),
    )
    .await
    .expect("b0");
    let mut conn = db.conn().await.expect("conn");
    for (org, delta, total) in [("acme", 2, 3), ("beta", 6, 7)] {
        conn.batch_execute(&super::support::db::rows(
            org,
            &format!(
                "INSERT INTO leg (id, leg_index, kind, address, asset, amount, wallet_index_id,
                   position, seq, total, total_received, total_sent)
                 VALUES ('bitcoin.regtest.shared.native.adjustment.0.0', 0, 6, 'shared', 'native',
                   '{delta}', 'bitcoin.regtest.shared.native', 0, 2, '{total}', '1', '0');"
            ),
        ))
        .await
        .expect("seeded leg");
    }
    drop(conn);

    // Chain tip is at 10 (`Line::Final` -> final = 10); both orgs are behind (next = 1 < 10).
    let chain = Arc::new(Served::new(blocks, 0).with_line(Line::Final));
    let balances = Arc::new(CountingBalances {
        network: regtest.clone(),
        amount: 20,
        calls: AtomicUsize::new(0),
    });
    let server = ServerStores::storage(db.clone(), Default::default());
    let wallets = WalletIndexer::new(
        server.indexes.clone(),
        chain.clone(),
        Some(balances.clone()),
    );
    let indexer = Indexer::new(
        chain,
        server.blocks.clone(),
        vec![Arc::new(wallets)],
        Duration::from_secs(1),
    );

    let feed = crate::usecase::logs::feed();
    let dispatch = super::routes::subscriber(&db, feed);
    indexer
        .next()
        .with_subscriber(dispatch)
        .await
        .expect("settled");
    super::storage::confirm(&db, 10).await;

    assert_eq!(
        balances.calls.load(Ordering::Relaxed),
        1,
        "one RPC balance call must settle both orgs"
    );

    let mut conn = db.conn().await.expect("conn");
    for (org, expected_delta) in [(&acme, "17"), (&beta, "13")] {
        let idx = wallet_index::db::get_at_tip(&mut conn, org, "bitcoin.regtest.shared.native")
            .await
            .expect("index");
        assert_eq!(idx.indexed_at, Some(10));
        assert_eq!(idx.balance_confirmed.as_deref(), Some("20"));
        let legs = crate::models::leg::db::find_page(
            &mut conn,
            org,
            "bitcoin.regtest.shared.native",
            dsql::Page {
                after: None,
                limit: 10,
            },
        )
        .await
        .expect("legs");
        assert_eq!(legs[0].leg.amount.to_string(), expected_delta, "{org}");
        assert_eq!(
            legs[0]
                .leg
                .total
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("20")
        );
    }

    super::support::until("per-org settle logs written", || {
        let db = db.clone();
        let acme = acme.clone();
        let beta = beta.clone();
        async move {
            let mut c = db.conn().await.expect("conn");
            for org in [acme, beta] {
                let logs = log::db::find_page(
                    &mut c,
                    &LogFilter::of(Rows::Of(org.clone())),
                    dsql::Page {
                        after: None,
                        limit: 20,
                    },
                )
                .await
                .expect("org logs");
                if !logs.iter().any(|l| l.target == "index.settle.adjusted") {
                    return Err(format!("waiting for {org} settle log"));
                }
            }
            Ok(())
        }
    })
    .await;
}

/// Test #6 (D24): Platform endpoints (`org_id IS NULL`) never leak secrets to
/// `/api/org/networks`, deduplicate via `UNIQUE NULLS NOT DISTINCT`, allow
/// per-org custom TX overrides isolated from global indexing and other orgs,
/// reject cross-tenant/platform route hijacks, and revert to platform fallback
/// when an org removes its last custom node.
#[tokio::test(flavor = "multi_thread")]
async fn nullable_network_endpoints_hide_platform_secrets_and_route_org_tx_overrides() {
    use std::sync::atomic::Ordering;

    let (_router, state, _directory) = app().await;
    let acme = insert_org(&state.db, "acme").await;
    let beta = insert_org(&state.db, "beta").await;
    let containers = running_each(&state.db, &Arc::default(), &["default", "acme", "beta"]);
    let state = Arc::new(AppState {
        containers,
        db: state.db.clone(),
        queue: state.queue.clone(),
        logs: state.logs.clone(),
        candles: Default::default(),
        multitenant: Some("hashinbox.example".to_owned()),
        root_exists: Default::default(),
        stream: Default::default(),
    });
    let router = api::router(state.clone());

    person(&state.db, "super@example.com", "com.hashinbox").await;
    org_user(&state.db, &acme, "acme@example.com", OWNER).await;
    org_user(&state.db, &beta, "beta@example.com", OWNER).await;
    let super_tok = session(&router, "super@example.com").await;
    let acme_tok = session(&router, "acme@example.com").await;
    let beta_tok = session(&router, "beta@example.com").await;

    let (plat_base, plat_hits) = counting_rpc(100).await;
    let (acme_base, acme_hits) = counting_rpc(200).await;
    let plat_url = format!("{plat_base}?key=PLATFORM_SECRET");

    // Superadmin adds paid platform node (`org_id IS NULL`), then PUTs it again:
    // `UNIQUE NULLS NOT DISTINCT` updates in place (same id, still 1 row), and a
    // raw duplicate INSERT is refused by Postgres.
    let global_ep = "/api/networks/bitcoin/regtest/endpoints";
    let (status, added) = call(
        &router,
        (Method::POST, global_ep),
        None,
        Some(&super_tok),
        Some(json!({ "endpoints": [plat_url] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    let platform_id = added["endpoints"][0]["id"].as_i64().expect("platform id");
    let (status, added_again) = call(
        &router,
        (Method::PUT, global_ep),
        None,
        Some(&super_tok),
        Some(json!({ "endpoints": [plat_url] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added_again}");
    assert_eq!(
        added_again["endpoints"].as_array().unwrap().len(),
        1,
        "UNIQUE NULLS NOT DISTINCT prevents duplicate org_id IS NULL rows"
    );
    assert_eq!(added_again["endpoints"][0]["id"], json!(platform_id));
    let mut dup_conn = state.db.conn().await.expect("conn");
    let dup = dup_conn
        .batch_execute(&format!(
            "INSERT INTO network_endpoint (org_id, chain, network, url, position) \
             VALUES (NULL, 'bitcoin', 'regtest', '{plat_url}', 1)"
        ))
        .await;
    assert!(dup.is_err(), "duplicate NULL org_id URL rejected by UNIQUE");
    drop(dup_conn);

    // Tenant sees `served: true`, `endpoints: []`, zero secret leak.
    let (status, acme_nets) = call(
        &router,
        (Method::GET, "/api/org/networks"),
        Some("acme"),
        Some(&acme_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{acme_nets}");
    assert!(
        !acme_nets.to_string().contains("PLATFORM_SECRET"),
        "platform secret must never leak to tenant"
    );
    let regtest_view = acme_nets["networks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["chain"] == "bitcoin" && n["network"] == "regtest")
        .expect("regtest");
    assert_eq!(regtest_view["endpoints"], json!([]));
    assert_eq!(regtest_view["served"], json!(true));

    // Acme adds its own custom node (`org_id = 'acme'`).
    let org_ep = "/api/org/networks/bitcoin/regtest/endpoints";
    let (status, acme_added) = call(
        &router,
        (Method::POST, org_ep),
        Some("acme"),
        Some(&acme_tok),
        Some(json!({ "endpoints": [acme_base] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{acme_added}");
    let acme_node_id = acme_added["endpoints"][0]["id"].as_i64().expect("acme id");
    assert_ne!(acme_node_id, platform_id);

    // Beta still sees no custom endpoints.
    let (_, beta_eps) = call(
        &router,
        (Method::GET, org_ep),
        Some("beta"),
        Some(&beta_tok),
        None,
    )
    .await;
    assert_eq!(beta_eps["endpoints"], json!([]));

    // Cross-tenant / platform route hijack refused.
    let org_routes = "/api/org/networks/bitcoin/regtest/routes";
    let (status, body) = call(
        &router,
        (Method::PUT, org_routes),
        Some("acme"),
        Some(&acme_tok),
        Some(json!({ "routes": [{ "method": "m", "endpoint_ids": [platform_id] }] })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "cannot hijack platform node: {body}"
    );
    let (status, body) = call(
        &router,
        (Method::PUT, org_routes),
        Some("beta"),
        Some(&beta_tok),
        Some(json!({ "routes": [{ "method": "m", "endpoint_ids": [acme_node_id] }] })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "cannot hijack acme node: {body}"
    );

    // Routing check: acme hits acme_node (200), beta and global indexer hit platform_node (100).
    let ask_org = async |org: &OrgId| {
        let c = state.containers.get(org).await.expect("org container");
        let client = base::Transport::client(&*c.transport(&network()).expect("transport"));
        client
            .request(rpc::Request::new("m", json!([])))
            .await
            .expect("rpc")
            .deserialize::<u64>()
            .expect("u64")
    };
    let ask_global = async || {
        let c = state.containers.server().await.expect("server container");
        let client = base::Transport::client(&*c.transport(&network()).expect("transport"));
        client
            .request(rpc::Request::new("m", json!([])))
            .await
            .expect("rpc")
            .deserialize::<u64>()
            .expect("u64")
    };
    assert_eq!(ask_org(&acme).await, 200, "acme uses its custom override");
    assert_eq!(ask_org(&beta).await, 100, "beta falls back to platform");
    assert_eq!(ask_global().await, 100, "global indexer stays on platform");
    assert!(acme_hits.load(Ordering::Relaxed) >= 1);
    assert!(plat_hits.load(Ordering::Relaxed) >= 2);

    // Acme deletes its last custom node -> 200 OK and falls back to platform!
    let (status, deleted) = call(
        &router,
        (Method::DELETE, &format!("{org_ep}/{acme_node_id}")),
        Some("acme"),
        Some(&acme_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["endpoints"], json!([]));
    assert_eq!(
        ask_org(&acme).await,
        100,
        "acme reverted to platform fallback"
    );

    // Platform cannot delete its last node -> 422 Unprocessable Entity.
    let (status, body) = call(
        &router,
        (Method::DELETE, &format!("{global_ep}/{platform_id}")),
        None,
        Some(&super_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

/// Test #7 (D24): Enforces Cloud role matrix (Superadmin, Platform Ops,
/// Support, Network Reader without endpoints, Tenant Admin), blocks API-key
/// scope escalation, and verifies zero platform RPC/node/index logs or jobs
/// leak into `/api/org/logs` or `/api/org/jobs` even during TX fallback.
#[tokio::test(flavor = "multi_thread")]
async fn cloud_roles_enforce_platform_vs_tenant_boundaries_and_log_job_isolation() {
    use tracing::instrument::WithSubscriber as _;

    use crate::usecase::workers::index::{Index, Target};

    let (_, db, _directory) = seeded().await;
    let acme = insert_org(&db, "acme").await;
    let feed = crate::usecase::logs::feed();
    let containers = running_each(&db, &Arc::default(), &["default", "acme"]);
    let queue = crate::usecase::tasks::queue(db.clone());
    let state = Arc::new(AppState {
        containers: containers.clone(),
        db: db.clone(),
        queue: queue.clone(),
        logs: feed.clone(),
        candles: Default::default(),
        multitenant: Some("hashinbox.example".to_owned()),
        root_exists: Default::default(),
        stream: Default::default(),
    });
    let router = api::router(state.clone());

    // 1. Superadmin (`com.hashinbox`)
    person(&db, "super@example.com", "com.hashinbox").await;
    let super_tok = session(&router, "super@example.com").await;

    // 2. Cloud Platform Ops (no `org` scope -> `enters_all() == false`)
    let ops_scopes = "com.hashinbox.networks com.hashinbox.markets com.hashinbox.logs:read com.hashinbox.jobs:read com.hashinbox.stats:read com.hashinbox.users:read";
    person(&db, "ops@example.com", ops_scopes).await;
    let ops_tok = session(&router, "ops@example.com").await;

    // 3. Cloud Support (no `networks` scope, no `org` scope)
    let support_scopes = "com.hashinbox.logs:read com.hashinbox.jobs:read com.hashinbox.stats:read com.hashinbox.users:read";
    person(&db, "sup@example.com", support_scopes).await;
    let sup_tok = session(&router, "sup@example.com").await;

    // 4. Read-only platform network reader (`com.hashinbox.networks:read`
    // covers `networks.endpoints:read` by subtree inheritance, but cannot
    // mutate endpoints or enter tenant organizations).
    person(&db, "netread@example.com", "com.hashinbox.networks:read").await;
    let netread_tok = session(&router, "netread@example.com").await;

    // 5. Cloud Tenant Admin (explicit org scopes, NO `org.networks.endpoints`)
    let tenant_admin_scopes = "com.hashinbox.org.wallets com.hashinbox.org.triggers com.hashinbox.org.users:read com.hashinbox.org.keys com.hashinbox.org.settings com.hashinbox.org.stats:read com.hashinbox.org.networks:read com.hashinbox.org.networks.transactions:read com.hashinbox.org.jobs:read com.hashinbox.org.logs:read";
    org_user(&db, &acme, "tenant@example.com", tenant_admin_scopes).await;
    let tenant_tok = session(&router, "tenant@example.com").await;

    let (plat_base, _) = counting_rpc(42).await;
    let plat_url = format!("{plat_base}?key=TOP_SECRET");

    // Superadmin & Platform Ops manage platform networks.
    let (status, _) = call(
        &router,
        (Method::POST, "/api/networks/bitcoin/regtest/endpoints"),
        None,
        Some(&ops_tok),
        Some(json!({ "endpoints": [plat_url] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for tok in [&super_tok, &ops_tok] {
        for uri in ["/api/networks", "/api/logs", "/api/jobs"] {
            let (status, _) = call(&router, (Method::GET, uri), None, Some(tok), None).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
        }
    }
    // Platform Ops cannot enter tenant org routes (`enters_all() == false` -> 404).
    let (status, _) = call(
        &router,
        (Method::GET, "/api/org/wallets"),
        Some("acme"),
        Some(&ops_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Cloud Support cannot read `/api/networks` (403) or enter orgs (404).
    let (status, _) = call(
        &router,
        (Method::GET, "/api/networks"),
        None,
        Some(&sup_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &router,
        (Method::GET, "/api/org/wallets"),
        Some("acme"),
        Some(&sup_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // `com.hashinbox.networks:read` covers reading `/api/networks`, but cannot
    // mutate platform endpoints (`POST` -> 403) or enter tenant orgs (`404`).
    let (status, body) = call(
        &router,
        (Method::GET, "/api/networks"),
        None,
        Some(&netread_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = call(
        &router,
        (Method::POST, "/api/networks/bitcoin/regtest/endpoints"),
        None,
        Some(&netread_tok),
        Some(json!({ "endpoints": [plat_url] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &router,
        (Method::GET, "/api/org/wallets"),
        Some("acme"),
        Some(&netread_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Tenant Admin sees global networks via `/api/org/networks` with ZERO platform URLs/secrets.
    let (status, body) = call(
        &router,
        (Method::GET, "/api/org/networks"),
        Some("acme"),
        Some(&tenant_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains("TOP_SECRET"), "{body}");

    // Tenant Admin is blocked from all platform routes.
    for (method, uri) in [
        (Method::GET, "/api/networks"),
        (Method::POST, "/api/networks"),
        (Method::GET, "/api/logs"),
        (Method::GET, "/api/jobs"),
        (Method::GET, "/api/users"),
    ] {
        let (status, _) = call(&router, (method, uri), None, Some(&tenant_tok), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }
    // Tenant Admin cannot escalate via `POST /api/org/keys`.
    let (status, body) = call(
        &router,
        (Method::POST, "/api/org/keys"),
        Some("acme"),
        Some(&tenant_tok),
        Some(json!({
            "name": "escalate",
            "scopes": packed("com.hashinbox.org.networks.endpoints"),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Run global `Index` job AND a tenant RPC call falling back to platform transport
    // inside `org = acme` span; verify ZERO system/RPC/node/index logs or jobs leak to acme!
    let dispatch = super::routes::subscriber(&db, feed);
    let worker = Index::new(containers.clone(), db.clone(), queue.clone());
    let target = Target::new(&network());
    super::routes::run_once(&queue, worker, &target)
        .with_subscriber(dispatch.clone())
        .await;

    let acme_container = containers.get(&acme).await.expect("acme container");
    let client = base::Transport::client(&*acme_container.transport(&network()).expect("t"));
    let _ = tracing::Instrument::instrument(
        client.request(rpc::Request::new("m", json!([]))),
        tracing::info_span!("request", org = %acme),
    )
    .with_subscriber(dispatch)
    .await
    .expect("fallback rpc ok");

    // Wait until server logs contain `index.step` and `rpc.http.ok`.
    super::support::until("server logs flushed", || {
        let router = router.clone();
        let ops_tok = ops_tok.clone();
        async move {
            let (_, body) = call(
                &router,
                (Method::GET, "/api/logs?limit=100"),
                None,
                Some(&ops_tok),
                None,
            )
            .await;
            let logs = body["logs"].as_array().cloned().unwrap_or_default();
            let has_step = logs.iter().any(|l| l["target"] == "index.step");
            let has_rpc = logs
                .iter()
                .any(|l| l["target"].as_str().is_some_and(|t| t.starts_with("rpc.")));
            (has_step && has_rpc)
                .then_some(())
                .ok_or_else(|| body.to_string())
        }
    })
    .await;

    // Tenant's `/api/org/logs` and `/api/org/jobs` must have ZERO platform entries.
    let (_, org_logs) = call(
        &router,
        (Method::GET, "/api/org/logs?limit=100"),
        Some("acme"),
        Some(&tenant_tok),
        None,
    )
    .await;
    for entry in org_logs["logs"].as_array().expect("logs") {
        let target = entry["target"].as_str().unwrap_or_default();
        assert!(
            !target.starts_with("rpc.")
                && !target.starts_with("node.")
                && !target.starts_with("endpoint.")
                && !target.starts_with("index.block.")
                && target != "index.step",
            "platform log leaked into /api/org/logs: {entry}"
        );
    }
    let (_, org_jobs) = call(
        &router,
        (Method::GET, "/api/org/jobs?limit=100"),
        Some("acme"),
        Some(&tenant_tok),
        None,
    )
    .await;
    assert!(
        org_jobs["jobs"]
            .as_array()
            .expect("jobs")
            .iter()
            .all(|j| j["kind"] != "index"),
        "global index job leaked into /api/org/jobs: {org_jobs}"
    );
}

/// Test #8 (D24 / Q1 Option B): Under `--multitenant`, `Chains::config` applies
/// default `max_depth` backfill caps (`bitcoin = 1008`, `tron = 28800`) when
/// DB `max_depth` is `NULL`, while single-org (self-hosted) keeps `None`.
#[tokio::test]
async fn multitenant_caps_bitcoin_and_tron_max_depth_when_db_null() {
    let (db, _directory) = fresh().await;
    let mut conn = db.conn().await.expect("conn");
    let btc = crate::models::network::db::get(
        &mut conn,
        &base::Network::new(base::Chain::new("bitcoin"), "mainnet"),
    )
    .await
    .expect("bitcoin/mainnet");
    let tron = crate::models::network::db::get(
        &mut conn,
        &base::Network::new(base::Chain::new("tron"), "mainnet"),
    )
    .await
    .expect("tron/mainnet");
    let eth = crate::models::network::db::get(
        &mut conn,
        &base::Network::new(base::Chain::new("ethereum"), "mainnet"),
    )
    .await
    .expect("ethereum/mainnet");
    assert_eq!(btc.max_depth, None);
    assert_eq!(tron.max_depth, None);

    let single = crate::usecase::Chains::default().with_multitenant(false);
    assert_eq!(single.config(&btc).max_depth, None);
    assert_eq!(single.config(&tron).max_depth, None);

    let multi = crate::usecase::Chains::default().with_multitenant(true);
    assert_eq!(multi.config(&btc).max_depth, Some(1_008));
    assert_eq!(multi.config(&tron).max_depth, Some(28_800));
    assert_eq!(multi.config(&eth).max_depth, None);

    // End-to-end check on `wallets::create_index`: with tip = 2000 and
    // multitenant cap 1008, `start = 500` is rejected (`< 992`) while single
    // mode (`max_depth = None`) accepts it.
    let (_, sdb, _sdir) = seeded().await;
    let chain_blocks: Vec<_> = (0..=1_100)
        .map(|p| base::testing::fixtures::block(&network(), p, 0, vec![]))
        .collect();
    let served = base::testing::Served::new(chain_blocks, 0);
    let script = Arc::new(Script {
        chain: Some(served),
        ..Script::default()
    });
    let capped = super::support::scripted::limited_org(
        &sdb,
        &OrgId::default_org(),
        script.clone(),
        Some(1_008),
    );
    let uncapped = super::support::scripted::limited_org(&sdb, &OrgId::default_org(), script, None);
    let org = OrgId::default_org();
    let alice = super::storage::address(&network(), "alice");
    let wallet_id = crate::models::wallet::WalletId::of(&alice).expect("id");
    let wallet = crate::models::Wallet::from_address(&alice).expect("wallet");
    dsql::with_conn(&sdb, async |c| {
        crate::models::wallet::db::insert(c, &org, &wallet).await
    })
    .await
    .expect("wallet");

    let refused =
        crate::usecase::wallets::create_index(&capped, &sdb, &org, &wallet_id, "native", Some(50))
            .await;
    assert!(refused.is_err(), "deep start refused under multitenant cap");
    assert!(
        refused.unwrap_err().message.contains("start at 92"),
        "expected floor 1100 - 1008 = 92"
    );
    let allowed = crate::usecase::wallets::create_index(
        &uncapped,
        &sdb,
        &org,
        &wallet_id,
        "native",
        Some(50),
    )
    .await;
    assert!(
        allowed.is_ok(),
        "deep start allowed in single-org mode: {allowed:?}"
    );
}

/// Phase 5 (PR B / TD-01) E2E SSRF verification:
/// - Self-hosted (`Policy::Any`) allows loopback EVM and Tron nodes.
/// - Multitenant (`Policy::Public`) blocks loopback, IMDS, RFC 1918, IPv6,
///   obfuscated literals, `localhost`, and dotless hostnames on all 4 endpoint
///   routes for both EVM (`rpc::Http`) and Tron (`chain_tron::Rest`) with zero
///   TCP hits and zero DB writes.
/// - `Transport::load` under `Policy::Public` refuses stored private URLs.
/// - `Guard` + `Transport::walk` disables a node on `InvalidConfiguration`
///   (DNS rebinding) and fails over to the next healthy node.
#[tokio::test(flavor = "multi_thread")]
async fn multitenant_blocks_ssrf_urls_on_all_endpoint_routes_for_evm_and_tron_while_self_hosted_allows_loopback()
 {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Trap listener (must receive 0 TCP connections in multitenant tests).
    let trap = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_port = trap.local_addr().unwrap().port();
    let trap_hits = Arc::new(AtomicUsize::new(0));
    let seen = trap_hits.clone();
    tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = trap.accept().await {
                seen.fetch_add(1, Ordering::Relaxed);
                let _ = tokio::io::AsyncWriteExt::write_all(
                    &mut stream,
                    b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                )
                .await;
            }
        }
    });

    // 2. Mock loopback EVM mainnet node (`chain_id = 0x1`, tip = 16).
    let evm_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let evm_url = format!("http://{}/", evm_listener.local_addr().unwrap());
    let evm_app = Router::new().route(
        "/",
        axum::routing::post(|axum::Json(call): axum::Json<Value>| async move {
            let result = if call["method"] == "eth_chainId" {
                "0x1"
            } else {
                "0x10"
            };
            axum::Json(json!({"jsonrpc": "2.0", "id": call["id"], "result": result}))
        }),
    );
    tokio::spawn(async move { axum::serve(evm_listener, evm_app).await });

    // 3. Mock loopback Tron mainnet node (genesis block ID + tip = 10).
    const TRON_GENESIS: &str = "00000000000000001ebf88508a03865c71d452e25f4d51194196a1d22b6653dc";
    let tron_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tron_url = format!("http://{}", tron_listener.local_addr().unwrap());
    let tron_app = Router::new()
        .route(
            "/wallet/getblockbynum",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "blockID": TRON_GENESIS,
                    "block_header": { "raw_data": { "number": 0, "timestamp": 1_700_000_000_000_i64 } }
                }))
            }),
        )
        .route(
            "/wallet/getblock",
            axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
                if body.get("id_or_num").and_then(Value::as_str) == Some("0") {
                    axum::Json(json!({
                        "blockID": TRON_GENESIS,
                        "block_header": { "raw_data": { "number": 0, "timestamp": 1_700_000_000_000_i64 } }
                    }))
                } else {
                    axum::Json(json!({
                        "blockID": "000000000000000a",
                        "block_header": { "raw_data": { "number": 10, "timestamp": 1_700_000_000_000_i64 } }
                    }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(tron_listener, tron_app).await });

    let build_app = async |multitenant: Option<&str>| {
        let (db, dir) = fresh().await;
        let policy = if multitenant.is_some() {
            rpc::Policy::Public
        } else {
            rpc::Policy::Any
        };
        let chains = crate::usecase::Chains::default()
            .with_multitenant(multitenant.is_some())
            .with_policy(policy)
            .with::<chain_ethereum::Info, chain_ethereum::Factory>()
            .over::<chain_tron::Info, chain_tron::Factory>(|url, endpoint, policy| {
                Ok(Arc::new(chain_tron::Rest::with_policy(
                    url, endpoint, policy,
                )?))
            });
        let queue = crate::usecase::tasks::queue(db.clone());
        let containers = Arc::new(crate::usecase::Containers::new(
            db.clone(),
            queue.clone(),
            chains,
            Default::default(),
        ));
        let state = Arc::new(AppState {
            containers,
            db: db.clone(),
            queue,
            logs: crate::usecase::logs::feed(),
            candles: Default::default(),
            multitenant: multitenant.map(str::to_owned),
            root_exists: Default::default(),
            stream: Default::default(),
        });
        let router = api::router(state.clone());
        person(&db, "root@example.com", "com.hashinbox").await;
        let tok = session(&router, "root@example.com").await;
        (router, state, tok, dir)
    };

    // Part A: Self-hosted (`Policy::Any`) accepts local 127.0.0.1 EVM & Tron nodes.
    let (sh_router, _sh_state, sh_tok, _sh_dir) = build_app(None).await;
    for (path, url) in [
        ("/api/networks/ethereum/mainnet/endpoints/test", &evm_url),
        (
            "/api/org/networks/ethereum/mainnet/endpoints/test",
            &evm_url,
        ),
        ("/api/networks/tron/mainnet/endpoints/test", &tron_url),
    ] {
        let (status, body) = call(
            &sh_router,
            (Method::POST, path),
            None,
            Some(&sh_tok),
            Some(json!({ "url": url })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "self-hosted {path}: {body}");
    }

    // Part B: Multitenant (`Policy::Public`) blocks every SSRF vector across all 4 routes.
    let (mt_router, mt_state, mt_tok, _mt_dir) = build_app(Some("hashinbox.example")).await;
    let acme = insert_org(&mt_state.db, "acme").await;
    org_user(&mt_state.db, &acme, "acme@example.com", OWNER).await;
    let acme_tok = session(&mt_router, "acme@example.com").await;

    let trap_url = format!("http://127.0.0.1:{trap_port}/");
    let blocked_urls = [
        trap_url.as_str(),
        "http://169.254.169.254/",
        "http://10.0.0.1:8545/",
        "http://[::1]:8545/",
        "http://[::ffff:169.254.169.254]/",
        "http://2130706433/",
        "http://localhost:8545/",
        "http://server:3000/",
    ];
    for (chain, net) in [("ethereum", "mainnet"), ("tron", "mainnet")] {
        let base = format!("/api/org/networks/{chain}/{net}/endpoints");
        for bad in blocked_urls {
            for (method, uri, body) in [
                (Method::POST, format!("{base}/test"), json!({ "url": bad })),
                (Method::POST, base.clone(), json!({ "endpoints": [bad] })),
                (Method::PUT, base.clone(), json!({ "endpoints": [bad] })),
                (
                    Method::POST,
                    "/api/org/networks/endpoints".to_owned(),
                    json!({ "nodes": [{ "chain": chain, "network": net, "endpoint": bad }] }),
                ),
            ] {
                let (status, resp) = call(
                    &mt_router,
                    (method, &uri),
                    Some("acme"),
                    Some(&acme_tok),
                    Some(body),
                )
                .await;
                assert_eq!(
                    status,
                    StatusCode::BAD_REQUEST,
                    "{chain} {uri} {bad}: {resp}"
                );
                assert_eq!(resp["kind"], "invalid_argument", "{resp}");
                assert!(
                    !resp.to_string().contains("169.254.169.254"),
                    "must not echo blocked IP: {resp}"
                );
            }
        }
        // Platform route under `--multitenant` also enforces `Policy::Public`.
        let (status, resp) = call(
            &mt_router,
            (
                Method::POST,
                &format!("/api/networks/{chain}/{net}/endpoints/test"),
            ),
            None,
            Some(&mt_tok),
            Some(json!({ "url": trap_url })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "platform {chain}: {resp}");
    }
    assert_eq!(trap_hits.load(Ordering::Relaxed), 0, "0 TCP hits to trap");
    let custom_rows = dsql::with_conn(&mt_state.db, async |c| {
        crate::models::endpoint::db::find_all_of_org(c, &acme).await
    })
    .await
    .expect("read");
    assert!(custom_rows.is_empty(), "nothing persisted on SSRF refusal");

    // Part C: `Transport::load` under `Policy::Public` skips a stored private URL.
    let eth = base::Network::new(base::Chain::new("ethereum"), "mainnet");
    let stored_eth = dsql::with_conn(&mt_state.db, async |c| {
        crate::models::network::db::get(c, &eth).await
    })
    .await
    .expect("eth");
    let config = base::NetworkConfig::from(&stored_eth);
    let private_ep = crate::models::Endpoints::from(vec![crate::models::Endpoint {
        id: 999,
        url: rpc::Endpoint::new("http://127.0.0.1:8545/"),
        position: 0,
        stats: crate::models::EndpointStats {
            endpoint_id: 999,
            calls: 0,
            failed_calls: 0,
            updated_at: 0,
        },
        disabled: None,
    }]);
    let transport = crate::usecase::Transport::new::<chain_ethereum::Info>(
        &config,
        mt_state.db.clone(),
        crate::usecase::http,
        rpc::Policy::Public,
    );
    assert!(transport.load(&private_ep, &[]).is_err());
    assert!(
        transport.has_no_node(),
        "private stored row skipped on load"
    );

    // Part D (Q3): `Guard` + `Transport::walk` disables a stored node on
    // `InvalidConfiguration` (e.g., DNS rebind) and fails over to node #2.
    struct BlockedClient;
    #[async_trait::async_trait]
    impl rpc::Client for BlockedClient {
        async fn request(&self, _: rpc::Request) -> Result<rpc::RawJson, rpc::Error> {
            Err(rpc::Error::InvalidConfiguration(
                "JSON-RPC endpoint address is not allowed".into(),
            ))
        }
        async fn batch(&self, _: rpc::Batch) -> Result<Vec<rpc::Answer>, rpc::Error> {
            Err(rpc::Error::InvalidConfiguration(
                "JSON-RPC endpoint address is not allowed".into(),
            ))
        }
    }
    struct HealthyClient;
    #[async_trait::async_trait]
    impl rpc::Client for HealthyClient {
        async fn request(&self, _: rpc::Request) -> Result<rpc::RawJson, rpc::Error> {
            Ok(rpc::RawJson::new(b"7".to_vec()).unwrap())
        }
        async fn batch(&self, _: rpc::Batch) -> Result<Vec<rpc::Answer>, rpc::Error> {
            Ok(vec![Ok(rpc::RawJson::new(b"7".to_vec()).unwrap())])
        }
    }
    fn open_rebind_then_healthy(
        url: &rpc::Url,
        _endpoint: rpc::Endpoint,
        _policy: rpc::Policy,
    ) -> Result<Arc<dyn rpc::Client>, rpc::Error> {
        if url.node.host_str() == Some("rebind.invalid") {
            Ok(Arc::new(BlockedClient))
        } else {
            Ok(Arc::new(HealthyClient))
        }
    }

    let (_, db2, _dir2) = seeded().await;
    let regtest = network();
    let stored_reg = dsql::with_conn(&db2, async |c| {
        let nodes = crate::models::RpcEndpoints::new(vec![
            rpc::Endpoint::new("http://rebind.invalid/"),
            rpc::Endpoint::new("http://healthy.invalid/"),
        ]);
        crate::models::endpoint::db::upsert(c, None, &regtest, &nodes).await?;
        crate::models::network::db::get(c, &regtest).await
    })
    .await
    .expect("stored");
    let mut reg_cfg = base::NetworkConfig::from(&stored_reg);
    reg_cfg.chain_id = Some(base::testing::Unasked::CHAIN_ID.to_owned());
    let transport = crate::usecase::Transport::new_server::<base::testing::Unasked>(
        &reg_cfg,
        db2.clone(),
        open_rebind_then_healthy,
        rpc::Policy::Public,
    );
    transport
        .load(&stored_reg.endpoints, &[])
        .expect("both loaded");
    let answer = rpc::Client::request(&transport, rpc::Request::new("m", json!([])))
        .await
        .expect("failed over to healthy node");
    assert_eq!(answer.deserialize::<u64>().unwrap(), 7);
    let reloaded = dsql::with_conn(&db2, async |c| {
        crate::models::network::db::get(c, &regtest).await
    })
    .await
    .expect("reloaded");
    assert_eq!(
        reloaded.endpoints[0]
            .disabled
            .as_ref()
            .map(|d| d.kind.as_str()),
        Some("invalid_configuration"),
        "rebound node auto-disabled in DB"
    );
    assert!(reloaded.endpoints[1].disabled.is_none());
}

/// Deleting or disabling an organization's last custom RPC node must not emit
/// `network.unserved` while server fallback nodes serve the network (H3), and
/// manual enable/disable logs carry the `network` context (`chain`/`network`
/// columns in `log`, L3).
#[tokio::test(flavor = "multi_thread")]
async fn org_custom_node_lifecycle_emits_no_network_unserved_and_manual_state_logs_network() {
    let evm_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let evm_url = format!("http://{}/", evm_listener.local_addr().unwrap());
    let evm_app = Router::new().route(
        "/",
        axum::routing::post(|axum::Json(call): axum::Json<Value>| async move {
            let result = if call["method"] == "eth_chainId" {
                "0x1"
            } else {
                "0x10"
            };
            axum::Json(json!({"jsonrpc": "2.0", "id": call["id"], "result": result}))
        }),
    );
    tokio::spawn(async move { axum::serve(evm_listener, evm_app).await });

    let (db, _dir) = fresh().await;
    let org = OrgId::default_org();
    let chains =
        crate::usecase::Chains::default().with::<chain_ethereum::Info, chain_ethereum::Factory>();
    let queue = crate::usecase::tasks::queue(db.clone());
    let containers = crate::usecase::Containers::new(db.clone(), queue, chains, Default::default());
    // Boot server container first so its initial `network.served` logs happen
    // outside the assertion window.
    containers.server().await.expect("server container");
    let eth = base::Network::new(base::Chain::new("ethereum"), "mainnet");

    let feed = crate::usecase::logs::feed();
    let mut heard = feed.subscribe();
    let dispatch = super::routes::subscriber(&db, feed);

    async {
        let span = tracing::info_span!("request", org = %org);
        async {
            // Prime server transport and add one org custom node.
            let added = crate::usecase::networks::add_endpoints(
                &containers,
                Some(&org),
                &eth,
                vec![rpc::Endpoint::new(evm_url)],
            )
            .await
            .expect("add custom node");
            let id = added.endpoints[0].id;

            // Manual disable then enable must carry chain/network on logs.
            crate::usecase::networks::set_endpoint_state(
                &containers,
                Some(&org),
                &eth,
                id,
                false,
                Some("maintenance".to_owned()),
            )
            .await
            .expect("disable custom node");
            crate::usecase::networks::set_endpoint_state(
                &containers,
                Some(&org),
                &eth,
                id,
                true,
                Some("back".to_owned()),
            )
            .await
            .expect("enable custom node");

            // Removing the last custom node falls back cleanly to server nodes.
            let after =
                crate::usecase::networks::remove_endpoint(&containers, Some(&org), &eth, id)
                    .await
                    .expect("remove last custom node");
            assert!(after.endpoints.is_empty());

            // Overview still reports `served == true` via server fallback.
            let overview = crate::usecase::networks::overview_org(&containers, &org)
                .await
                .expect("overview_org");
            let eth_row = overview
                .iter()
                .find(|row| row.network.key() == eth)
                .expect("ethereum/mainnet row");
            assert!(eth_row.served, "server fallback still serves the network");
        }
        .instrument(span)
        .await;
    }
    .with_subscriber(dispatch)
    .await;

    let mut logs = Vec::new();
    while let Ok(log) = heard.try_recv() {
        logs.push(log);
    }
    assert!(
        !logs
            .iter()
            .any(|log| log.target == crate::events::NETWORK_UNSERVED
                || log.target == crate::events::NETWORK_SERVED),
        "org custom node changes must not emit network.(un)served: {logs:?}"
    );
    let disabled = logs
        .iter()
        .find(|log| log.target == crate::events::ENDPOINT_DISABLED)
        .expect("endpoint.disabled log");
    assert_eq!(disabled.chain.as_deref(), Some("ethereum"));
    assert_eq!(disabled.network.as_deref(), Some("mainnet"));
    assert_eq!(disabled.org_id.as_ref(), Some(&org));
    let enabled = logs
        .iter()
        .find(|log| log.target == crate::events::ENDPOINT_ENABLED)
        .expect("endpoint.enabled log");
    assert_eq!(enabled.chain.as_deref(), Some("ethereum"));
    assert_eq!(enabled.network.as_deref(), Some("mainnet"));
    assert_eq!(enabled.org_id.as_ref(), Some(&org));
}

/// `ServerStores::settle` must only settle organizations whose next position
/// is strictly below the chain's read line `below` (H1): on Solana (`line =
/// tip - read_depth`, `confirmed = tip - 32`), settling a lagging or newly
/// added org must never pull in another org actively indexing (or unstarted)
/// at or above `line`.
#[tokio::test]
async fn settle_respects_read_line_and_never_pulls_in_healthy_org() {
    let (_, db, _directory) = seeded().await;
    let acme = insert_org(&db, "acme").await;
    let beta = insert_org(&db, "beta").await;
    let gamma = insert_org(&db, "gamma").await;
    let regtest = network();
    let shared = super::storage::address(&regtest, "shared");
    let asset = base::Asset::native(regtest.clone());
    let index_id = crate::models::wallet_index::WalletIndexId::of(&shared, &asset).unwrap();

    let acme_stores =
        super::support::db::TestStores::new(db.clone(), acme.clone(), Default::default());
    let beta_stores =
        super::support::db::TestStores::new(db.clone(), beta.clone(), Default::default());
    let gamma_stores =
        super::support::db::TestStores::new(db.clone(), gamma.clone(), Default::default());

    // Simulated Solana window: tip = 1000, line = 850, confirmed = 968.
    // - acme: unstarted at birthday 0 (< line 850) -> MUST settle at 968.
    // - beta: actively indexing at indexed_at = 900 (next 901 >= line 850) -> MUST stay untouched.
    // - gamma: unstarted at birthday 900 (>= line 850) -> MUST stay untouched.
    super::storage::watch(&acme_stores, &shared, 0).await;
    super::storage::watch(&beta_stores, &shared, 850).await;
    super::storage::watch(&gamma_stores, &shared, 900).await;
    let mut conn = db.conn().await.expect("conn");
    conn.batch_execute(
        "UPDATE wallet_index SET indexed_at = 900 \
         WHERE org_id = 'beta' AND id = 'bitcoin.regtest.shared.native';",
    )
    .await
    .expect("advance beta");

    let server = crate::usecase::sdk::ServerStores::new(db.clone(), Default::default());
    let target = base::WalletIndex {
        address: shared,
        asset,
        requested_from: 0,
        birthday: 0,
        progress: base::Progress::default(),
    };
    let holding = base::Holding {
        position: 968,
        amount: base::Decimal::from(100_u64),
    };
    let settled = base::WalletIndexStore::settle(&server, &target, 850, &holding)
        .await
        .expect("settle");
    assert!(settled);

    let acme_row = crate::models::wallet_index::db::get_at_tip(&mut conn, &acme, &index_id)
        .await
        .expect("acme row");
    let beta_row = crate::models::wallet_index::db::get_at_tip(&mut conn, &beta, &index_id)
        .await
        .expect("beta row");
    let gamma_row = crate::models::wallet_index::db::get_at_tip(&mut conn, &gamma, &index_id)
        .await
        .expect("gamma row");

    assert_eq!(acme_row.indexed_at, Some(968));
    assert_eq!(
        acme_row
            .balance_pending
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("100")
    );
    assert_eq!(
        beta_row.indexed_at,
        Some(900),
        "beta must not be dragged into settle"
    );
    assert_eq!(
        beta_row
            .balance_pending
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("0"),
        "beta must get no adjustment leg"
    );
    assert_eq!(
        gamma_row.indexed_at, None,
        "gamma unstarted above line must not settle"
    );
    assert_eq!(gamma_row.birthday, 900);
    assert_eq!(
        gamma_row.balance_pending, None,
        "gamma must get no adjustment leg"
    );
}

/// `log::db::delete_beyond_per_job` must partition by `(job_id, org_id)` (H3):
/// high-volume server logs (`org_id = NULL`) on the shared `index` job must
/// never evict a tenant's `index.leg` / `index.settle.*` entries.
#[tokio::test]
async fn prune_per_job_logs_keeps_each_org_independent_on_shared_index_job() {
    let (_, db, _directory) = seeded().await;
    let acme = insert_org(&db, "acme").await;
    let beta = insert_org(&db, "beta").await;
    let mut conn = db.conn().await.expect("conn");

    conn.batch_execute(
        "INSERT INTO q (id, org_id, topic, kind, status, run_at, attempts, input, created_at, updated_at) \
         VALUES (777, NULL, 'index:bitcoin:regtest', 'index', 0, 0, 0, '{}', 0, 0);",
    )
    .await
    .expect("seed index job");

    let mut batch = Vec::new();
    // Old tenant accounting entries (lowest ids) followed by 10 noisy server entries.
    for (at, org, target) in [
        (1, Some(acme.as_str()), "index.leg"),
        (2, Some(beta.as_str()), "index.settle.adjusted"),
    ] {
        let mut fields = BTreeMap::from([("job_id".to_owned(), "777".to_owned())]);
        if let Some(org) = org {
            fields.insert("org".to_owned(), org.to_owned());
        }
        let mut entry = Log::new(at, tracing::Level::INFO, target.to_owned(), None, fields);
        entry.id = at;
        batch.push(entry);
    }
    for i in 3..=12 {
        let fields = BTreeMap::from([("job_id".to_owned(), "777".to_owned())]);
        let mut entry = Log::new(
            i,
            tracing::Level::INFO,
            "index.block.unmatched".to_owned(),
            None,
            fields,
        );
        entry.id = i;
        batch.push(entry);
    }
    log::db::insert_all(&mut conn, batch)
        .await
        .expect("insert logs");

    let deleted = log::db::delete_beyond_per_job(&mut conn, 3)
        .await
        .expect("prune");
    assert_eq!(deleted, 7, "only server group (10 -> 3) should be trimmed");

    let acme_logs = log::db::find_page(
        &mut conn,
        &LogFilter::of(Rows::Of(acme)),
        dsql::Page {
            after: None,
            limit: 20,
        },
    )
    .await
    .expect("acme logs");
    assert_eq!(acme_logs.len(), 1);
    assert_eq!(acme_logs[0].target, "index.leg");

    let beta_logs = log::db::find_page(
        &mut conn,
        &LogFilter::of(Rows::Of(beta)),
        dsql::Page {
            after: None,
            limit: 20,
        },
    )
    .await
    .expect("beta logs");
    assert_eq!(beta_logs.len(), 1);
    assert_eq!(beta_logs[0].target, "index.settle.adjusted");

    let server_logs = log::db::find_page(
        &mut conn,
        &LogFilter::of(Rows::Server),
        dsql::Page {
            after: None,
            limit: 20,
        },
    )
    .await
    .expect("server logs");
    assert_eq!(server_logs.len(), 3);
}

/// `move_start_all` must skip `Paused` indexes across organizations (M3).
#[tokio::test]
async fn move_start_all_skips_paused_org_indexes() {
    let (_, db, _directory) = seeded().await;
    let acme = insert_org(&db, "acme").await;
    let beta = insert_org(&db, "beta").await;
    let regtest = network();
    let shared = super::storage::address(&regtest, "shared");
    let asset = base::Asset::native(regtest.clone());
    let index_id = crate::models::wallet_index::WalletIndexId::of(&shared, &asset).unwrap();

    let acme_stores =
        super::support::db::TestStores::new(db.clone(), acme.clone(), Default::default());
    let beta_stores =
        super::support::db::TestStores::new(db.clone(), beta.clone(), Default::default());
    super::storage::watch(&acme_stores, &shared, 10).await;
    super::storage::watch(&beta_stores, &shared, 10).await;

    let mut conn = db.conn().await.expect("conn");
    crate::models::wallet_index::db::pause(&mut conn, &beta, &index_id)
        .await
        .expect("pause beta");

    let target = base::WalletIndex {
        address: shared,
        asset,
        requested_from: 10,
        birthday: 10,
        progress: base::Progress::default(),
    };
    crate::models::wallet_index::db::move_start_all(&mut conn, &target, 50)
        .await
        .expect("move_start_all");

    let acme_row = crate::models::wallet_index::db::get_at_tip(&mut conn, &acme, &index_id)
        .await
        .expect("acme row");
    let beta_row = crate::models::wallet_index::db::get_at_tip(&mut conn, &beta, &index_id)
        .await
        .expect("beta row");
    assert_eq!(acme_row.birthday, 50, "active indexing org moves forward");
    assert_eq!(beta_row.birthday, 10, "paused org must not be moved");
}
