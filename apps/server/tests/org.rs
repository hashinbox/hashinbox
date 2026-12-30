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

/// Organization `id` with the scripted network, inserted: no route does it.
async fn insert_org(db: &crate::db::Db, id: &str) -> OrgId {
    let org = Organization {
        id: OrgId::parse(id).expect("an id"),
        name: format!("The {id}"),
        created_at: 1_700_000_000_000,
    };
    let inserted = dsql::with_conn(db, async |c| {
        organization::db::insert(c, &org).await?;
        c.batch_execute(&super::support::db::scripted(id)).await
    });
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
           VALUES ('bitcoin','regtest',0,0)";
    let mut conn = db.conn().await.expect("a connection");
    let rows = super::support::db::rows(org, &format!("{kept}{confirmed}"));
    conn.batch_execute(&rows).await.expect("seeded");
}

/// One trigger round of the scripted network of `org`, run to its end: its
/// job after.
async fn round(state: &Arc<AppState>, org: &str) -> tasks::Job {
    use crate::usecase::workers::{index::Target, trigger::Round};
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

    use crate::{models::leg, usecase::sdk::Stores};

    let (_router, state, _directory) = app().await;
    let db = &state.db;
    let (a, b) = two_orgs(db).await;
    let regtest = network();
    let alice = super::storage::address(&regtest, "alice");
    let stores = |org: &OrgId| Stores::new(db.clone(), org.clone(), Default::default());
    // a's chain pays alice 5 in block 0; b has indexed one block more, which
    // pays it 7.
    let paid = |position: u64, txid: &str, amount: u64| {
        let paid = payment(&regtest, txid, "alice", amount, None);
        block(&regtest, position, 0, vec![paid])
    };
    for (org, blocks) in [
        (&a, vec![paid(0, "t0", 5)]),
        (&b, vec![paid(0, "t0", 5), paid(1, "t1", 7)]),
    ] {
        super::storage::watch(&stores(org), &alice, 0).await;
        let kept = stores(org).insert(&run(&regtest, blocks)).await;
        kept.expect("kept");
    }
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
            let blocks = crate::models::block::db::count(c, &Rows::Of(org.clone())).await?;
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
    assert_eq!((of_a.1, of_a.2, of_a.3), (1, 1, 1), "a's: {of_a:?}");
    assert_eq!((of_b.1, of_b.2, of_b.3), (2, 2, 2), "b's: {of_b:?}");
    assert_ne!(of_a.0, of_b.0, "each its own balance");
    // b's chain reorganizes from block 0: a's rows stay.
    let deleted = dsql::with_conn(db, async |c| {
        dsql::begin(c, async |tx| {
            crate::usecase::blocks::delete_from(tx, &b, &regtest, 0).await
        })
        .await
    });
    deleted.await.expect("deleted");
    assert_eq!(held(&a).await, of_a);
    let left = held(&b).await;
    assert_eq!((left.1, left.2, left.3), (0, 0, 0), "b's: {left:?}");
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
    for (org, own) in [(A, of_a), (B, of_b), ("default", "")] {
        let block = "INSERT INTO block (id, chain, network, position, height, hash) VALUES
          ('bitcoin.regtest.00','bitcoin','regtest',0,0,x'00');";
        let rows = super::support::db::rows(org, &format!("{block}{own}"));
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
        sdk::Stores,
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
        Stores::new(db.clone(), org, Default::default())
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

    let dispatch = super::routes::subscriber(&db, feed);
    let worked = async {
        for (org, payer, txid, paid, held) in [(A, "pa", "ta", 50, 55_u64), (B, "pb", "tb", 70, 70)]
        {
            let (id, stores) = (OrgId::parse(org).expect("an id"), stores(org));
            // The indexer, in its network's span as its job runs it, keeps a
            // block paying the payer, then settles its index: the chain holds
            // 5 more than a's legs say, and what b's say.
            let indexed = async {
                let paid = vec![payment(&regtest, txid, payer, paid, None)];
                let blocks = vec![block(&regtest, 0, 0, vec![]), block(&regtest, 1, 0, paid)];
                let kept = BlockStore::insert(&stores, &run(&regtest, blocks)).await;
                kept.expect("kept");
                super::storage::confirm_in(&db, &id, 1).await;
                let indexes = WalletIndexStore::find_all(&stores, &regtest).await;
                let indexes = indexes.expect("the indexes");
                let index = indexes.iter().find(|index| index.address.value == payer);
                let held = Holding {
                    position: 1,
                    amount: Decimal::from(held),
                };
                let settled = WalletIndexStore::settle(&stores, index.expect("its index"), &held);
                assert!(settled.await.expect("settled"), "{payer}");
            };
            let span = crate::usecase::network_span(&id, &regtest);
            indexed.instrument(span).await;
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
            "index.block.matched",
            "trigger.round.acted",
            "trigger.fired",
            "send.sign.signed",
            "job.run",
        ] {
            assert!(kinds.contains(event), "{org} reads its {event}: {kinds:?}");
        }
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
    let kinds = events(&listed("/api/logs?org=none&limit=500", None, &all).await);
    assert!(!kinds.iter().any(theirs), "{kinds:?}");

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
    for (org, own) in [(A, of_a), (B, of_b), ("default", of_default)] {
        let blocks = format!(
            "INSERT INTO block (id, chain, network, position, height, hash, timestamp) VALUES
              {blocks};"
        );
        let rows = super::support::db::rows(org, &format!("{blocks}{own}"));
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
    assert_eq!(counts(&every), [3, 4, 4, 15, 7, 1, 1, 10, 3, 2], "{every}");
    assert_eq!(runs(&every), 3, "{every}");
    assert_eq!(above("/api/stats?org=b").await, of_b);
    let servers = above("/api/stats?org=none").await;
    assert_eq!(counts(&servers), [0; 10], "{servers}");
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
    assert_eq!(stats, (1, 1, 0, 0));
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
