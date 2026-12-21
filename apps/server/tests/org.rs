//! Organizations: `organization` schema checks, domain lookup, `OrgMiddleware`
//! host matching (RFC 9112 authority-first order), and infrastructure route
//! exemption (`/health`, `/openapi.json`); settings and the recovery
//! passphrase kept per organization.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Body,
    http::{Method, Request, StatusCode, header::AUTHORIZATION},
    routing::get,
};
use crypto::mnemonic::Mnemonic;
use dsql::prelude::SimpleAsyncConnection as _;
use http_body_util::BodyExt as _;
use httpio::middleware::Middleware as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::support::{
    ROOT_EMAIL, ROOT_PASSWORD,
    db::{fresh, seeded},
    scripted::{Script, container},
};
use crate::{
    api::{self, AppState, middleware::OrgMiddleware},
    models::{
        Json as DbJson, Organization,
        organization::{self, CATCH_ALL, OrgId},
        setting,
    },
};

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
/// bearer and `body`: its status and JSON body.
async fn call(
    router: &Router,
    (method, uri): (Method, &str),
    host: Option<&str>,
    token: Option<&str>,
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
    let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    send(router, request.body(body).expect("a request")).await
}

/// Writes organization `org`'s `instance` setting as `name`, through the
/// model.
async fn name_org(db: &crate::db::Db, org: &OrgId, name: &str) {
    let written = setting::writable("instance", json!(name)).expect("a setting");
    dsql::with_conn(db, async |c| setting::write(c, org, &written, 1).await)
        .await
        .expect("written");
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
