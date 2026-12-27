//! The reqwest client and its middleware against a loopback server: the
//! bytes it sends (path, query, body, bearer), how answers map to errors,
//! the 401 rules of the session middleware, login, two-factor retries,
//! renewal, and server-sent events.
#![cfg(feature = "reqwest")]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use hashinbox_client::client::http::BoxFuture;
use hashinbox_client::client::{Client, Http, RawEvent, Response};
use hashinbox_client::middleware::{header, renew, session as session_auth, token, totp};
use hashinbox_client::models::{CreateSessionRequest, CreateWalletRequest, Kind};
use hashinbox_client::operations::*;
use hashinbox_client::{
    Answer, ApiError, Error, HttpClient, Issue, Middleware, Retry, Secret, Sent, Session,
    SessionStore, reason,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// One request as the server read it.
#[derive(Clone, Debug)]
struct Seen {
    line: String,
    head: String,
    body: String,
}

impl Seen {
    /// Its header `name`'s value, lowercased.
    fn header(&self, name: &str) -> Option<&str> {
        let prefix = format!("{name}: ");
        let line = self.head.lines().find(|line| line.starts_with(&prefix))?;
        Some(&line[prefix.len()..])
    }

    fn bearer(&self) -> Option<&str> {
        self.header("authorization")?.strip_prefix("bearer ")
    }

    fn totp(&self) -> Option<&str> {
        self.header("x-totp")
    }
}

/// An answer: status, head lines (`content-type: …\r\n`), body.
type Reply = (u16, String, String);

type Log = Arc<Mutex<Vec<Seen>>>;

/// The head of a `kind` answer.
fn head(kind: &str) -> String {
    format!("content-type: {kind}\r\n")
}

/// A server on `127.0.0.1:0` answering the `n`th request it sees with
/// `reply(n, seen)`. Returns its URL and what it saw.
async fn server(reply: impl Fn(usize, &Seen) -> Reply + Send + Sync + 'static) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let log = Log::default();
    let reply = Arc::new(reply);
    let shared = log.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (log, reply) = (shared.clone(), reply.clone());
            tokio::spawn(async move {
                while let Some(request) = read(&mut stream).await {
                    let n = {
                        let mut log = log.lock().unwrap();
                        log.push(request.clone());
                        log.len() - 1
                    };
                    let (status, head, body) = reply(n, &request);
                    let head = format!(
                        "HTTP/1.1 {status} X\r\n{head}content-length: {}\r\n\r\n",
                        body.len()
                    );
                    let wrote = stream.write_all(format!("{head}{body}").as_bytes()).await;
                    if wrote.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, log)
}

async fn read(stream: &mut TcpStream) -> Option<Seen> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let end = loop {
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        let n = stream.read(&mut buffer).await.ok().filter(|n| *n > 0)?;
        bytes.extend_from_slice(&buffer[..n]);
    };
    let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |n| n.trim().parse().unwrap());
    let mut body = bytes[end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut buffer).await.ok().filter(|n| *n > 0)?;
        body.extend_from_slice(&buffer[..n]);
    }
    let raw = String::from_utf8_lossy(&bytes[..end]).into_owned();
    Some(Seen {
        line: raw.lines().next().unwrap().to_owned(),
        head,
        body: String::from_utf8(body).unwrap(),
    })
}

fn ok(body: Value) -> Reply {
    (200, head("application/json"), body.to_string())
}

fn empty() -> Reply {
    (204, head("application/json"), String::new())
}

fn error(status: u16, kind: &str, reason: Option<&str>) -> Reply {
    let body = json!({"kind": kind, "message": "no", "reason": reason, "details": {"metadata": {"scope": "s"}}});
    (status, head("application/json"), body.to_string())
}

fn unauthenticated(reason: &str) -> Reply {
    error(401, "unauthenticated", Some(reason))
}

fn secret() -> Secret {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../_golden/session.json");
    let all: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    Secret::parse(all["id"].as_str().unwrap(), all["secret"].as_str().unwrap()).unwrap()
}

fn session(scope: &str) -> Session {
    secret().issue(Issue::new().scope(scope).unwrap()).unwrap()
}

fn wallet() -> Value {
    json!({"address": "0xabc", "chain": "ethereum", "external_id": null, "id": "ethereum.mainnet.0xabc",
           "indexes": {}, "keyed": true, "network": "mainnet", "tags": []})
}

/// A client of `url` with the session middleware over `store`.
fn sessions(url: String, store: &Arc<SessionStore>) -> HttpClient {
    HttpClient::new(url)
        .with(totp(store.clone()))
        .with(session_auth(store.clone()))
        .with(renew(store.clone()))
}

/// A store answering each code asked with the next of `codes`, recording
/// the reasons it was asked for.
fn asking(user: Session, codes: &[Option<&str>]) -> (Arc<SessionStore>, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let codes: VecDeque<Option<String>> = codes.iter().map(|c| c.map(str::to_owned)).collect();
    let codes = Mutex::new(codes);
    let record = asked.clone();
    let store = SessionStore::new(Some(user)).on_totp(move |_, error| {
        record.lock().unwrap().push(error.reason.clone().unwrap());
        let code = codes.lock().unwrap().pop_front().flatten();
        Box::pin(async move { code })
    });
    (Arc::new(store), asked)
}

fn get(id: &str) -> WalletGetRequest {
    WalletGetRequest { id: id.into() }
}

fn login() -> SessionCreateRequest {
    let body = CreateSessionRequest {
        email: Some("a@b".into()),
        password: Some("pw".into()),
        passphrase: None,
        scopes: None,
        ttl: None,
    };
    SessionCreateRequest { body }
}

/// The user a login answers.
fn user() -> serde_json::Value {
    json!({
        "id": "u", "email": "u@example.com", "name": "U", "login": true, "recovery": false,
        "scopes": {}, "created_at": 0,
    })
}

#[tokio::test]
async fn it_sends_the_path_query_body_and_bearer() {
    let (url, log) = server(|n, _| match n {
        0 | 1 => ok(wallet()),
        _ => empty(),
    })
    .await;
    let held = session("com.hashinbox");
    let client = HttpClient::new(format!("{url}/")).with(token(held.token.clone()));
    wallet_get(&client, get("a/b c")).await.unwrap();
    let body = CreateWalletRequest {
        address: None,
        chain: "ethereum".into(),
        external_id: Some("c-1".into()),
        network: "mainnet".into(),
        secret: None,
    };
    let created = wallets_create(&client, WalletsCreateRequest { body })
        .await
        .unwrap();
    assert_eq!(created.id, "ethereum.mainnet.0xabc");
    let all = Some(true);
    session_delete(&client, SessionDeleteRequest { all })
        .await
        .unwrap();
    let seen = log.lock().unwrap().clone();
    assert_eq!(seen[0].line, "GET /api/org/wallets/a%2Fb%20c HTTP/1.1");
    assert_eq!(seen[0].header("accept"), Some("application/json"));
    assert_eq!(seen[1].line, "POST /api/org/wallets HTTP/1.1");
    assert_eq!(seen[1].header("content-type"), Some("application/json"));
    let sent: Value = serde_json::from_str(&seen[1].body).unwrap();
    assert_eq!(
        sent,
        json!({"chain": "ethereum", "network": "mainnet", "external_id": "c-1"})
    );
    assert_eq!(seen[2].line, "DELETE /api/session?all=true HTTP/1.1");
    let token = held.token.to_lowercase();
    assert!(seen.iter().all(|seen| seen.bearer() == Some(&token)));
}

#[tokio::test]
async fn answers_map_to_errors() {
    let (url, _) = server(|n, _| match n {
        0 => error(403, "permission_denied", Some("missing_scope")),
        _ => (503, head("text/plain"), "down".into()),
    })
    .await;
    let client = HttpClient::new(url);
    let Err(Error::Api(error)) = assets_list(&client, AssetsListRequest).await else {
        panic!("not an API error");
    };
    assert_eq!(
        (error.status, error.kind, error.message.as_str()),
        (403, Kind::PermissionDenied, "no")
    );
    assert_eq!(error.reason.as_deref(), Some(reason::MISSING_SCOPE));
    assert_eq!(error.details.metadata.unwrap()["scope"], "s");
    let Err(Error::Api(error)) = health_get(&client, HealthGetRequest).await else {
        panic!("not an API error");
    };
    assert_eq!(
        (error.status, error.kind, error.message.as_str()),
        (
            503,
            Kind::Unavailable,
            "could not parse the response (HTTP 503)"
        )
    );
    assert_eq!(error.details.metadata.unwrap()["response"], "down");
}

#[tokio::test]
async fn any_401_for_the_session_sent_drops_it() {
    let (url, log) = server(|n, _| match n {
        0 => error(404, "not_found", None),
        1 => unauthenticated(reason::WRONG_CREDENTIALS),
        _ => unauthenticated(reason::SESSION_EXPIRED),
    })
    .await;
    let user = session("com.hashinbox");
    let changes = Arc::new(Mutex::new(Vec::new()));
    let record = changes.clone();
    let store = SessionStore::new(Some(user.clone()))
        .on_session(move |session| record.lock().unwrap().push(session.cloned()));
    let store = Arc::new(store);
    let client = sessions(url, &store);
    let missing = wallet_get(&client, get("x")).await.unwrap_err();
    assert!(matches!(
        missing,
        Error::Api(ApiError {
            status: 404,
            kind: Kind::NotFound,
            ..
        })
    ));
    assert_eq!(store.session(), Some(user));
    let refused = wallet_get(&client, get("x")).await.unwrap_err();
    assert_eq!(refused.reason(), Some(reason::WRONG_CREDENTIALS));
    assert_eq!(store.session(), None);
    let refused = wallet_get(&client, get("x")).await.unwrap_err();
    assert_eq!(refused.reason(), Some(reason::SESSION_EXPIRED));
    assert_eq!(log.lock().unwrap()[2].bearer(), None);
    assert_eq!(*changes.lock().unwrap(), [None]);
}

#[tokio::test]
async fn any_other_401_for_the_session_logs_out_unasked() {
    let (url, _) = server(|_, _| unauthenticated(reason::SESSION_EXPIRED)).await;
    let store = SessionStore::new(Some(session("com.hashinbox"))).on_totp(|_, _| panic!("asked"));
    let store = Arc::new(store);
    let refused = wallet_get(&sessions(url, &store), get("x")).await;
    assert_eq!(refused.unwrap_err().reason(), Some(reason::SESSION_EXPIRED));
    assert_eq!(store.session(), None);
}

#[tokio::test]
async fn login_sends_no_bearer_its_401_keeps_the_session_the_caller_keeps_the_new_one() {
    let issued = session("com.hashinbox.org.wallets");
    let body = json!({"token": issued.token, "expires_at": 0, "user": user()});
    let (url, log) = server(move |n, _| match n {
        0 => unauthenticated(reason::TOTP_REQUIRED),
        1 => (201, head("application/json"), body.to_string()),
        _ => empty(),
    })
    .await;
    let user = session("com.hashinbox");
    let store = Arc::new(SessionStore::new(Some(user.clone())));
    let client = sessions(url, &store);
    let refused = session_create(&client, login()).await.unwrap_err();
    assert_eq!(refused.reason(), Some(reason::TOTP_REQUIRED));
    assert_eq!(store.session(), Some(user));
    let answer = session_create(&client, login()).await.unwrap();
    store.set_session(Some(Session::parse(answer.token).unwrap()));
    let all = Some(true);
    session_delete(&client, SessionDeleteRequest { all })
        .await
        .unwrap();
    let seen = log.lock().unwrap().clone();
    assert_eq!((seen[0].bearer(), seen[1].bearer()), (None, None));
    assert_eq!(seen[1].line, "POST /api/session HTTP/1.1");
    let sent: Value = serde_json::from_str(&seen[1].body).unwrap();
    assert_eq!(sent, json!({"email": "a@b", "password": "pw"}));
    assert_eq!(seen[2].line, "DELETE /api/session?all=true HTTP/1.1");
    let token = issued.token.to_lowercase();
    assert_eq!(seen[2].bearer(), Some(token.as_str()));
}

#[tokio::test]
async fn an_answers_x_session_becomes_the_stores_session() {
    let renewed = session("com.hashinbox.org.wallets").token;
    let line = format!("{}: {renewed}\r\n", header::SESSION);
    let (url, log) = server(move |n, _| match n {
        0 => (200, head("application/json") + &line, wallet().to_string()),
        _ => ok(wallet()),
    })
    .await;
    let changes = Arc::new(Mutex::new(Vec::new()));
    let record = changes.clone();
    let store = SessionStore::new(Some(session("com.hashinbox"))).on_session(move |session| {
        record
            .lock()
            .unwrap()
            .push(session.map(|s| s.token.clone()))
    });
    let store = Arc::new(store);
    let client = sessions(url, &store);
    wallet_get(&client, get("x")).await.unwrap();
    assert_eq!(store.session().map(|s| s.token), Some(renewed.clone()));
    assert_eq!(*changes.lock().unwrap(), [Some(renewed.clone())]);
    wallet_get(&client, get("x")).await.unwrap();
    let token = renewed.to_lowercase();
    assert_eq!(log.lock().unwrap()[1].bearer(), Some(token.as_str()));
}

#[tokio::test]
async fn totp_required_asks_the_store_and_retries_with_x_totp_a_wrong_code_asks_again() {
    let (url, log) = server(|n, _| match n {
        0 => unauthenticated(reason::TOTP_REQUIRED),
        1 => unauthenticated(reason::WRONG_CREDENTIALS),
        _ => empty(),
    })
    .await;
    let user = session("com.hashinbox");
    let (store, asked) = asking(user.clone(), &[Some("111111"), Some("222222")]);
    two_factor_stop(&sessions(url, &store), TwoFactorStopRequest)
        .await
        .unwrap();
    assert_eq!(
        *asked.lock().unwrap(),
        ["totp_required", "wrong_credentials"]
    );
    let token = user.token.to_lowercase();
    let seen = log.lock().unwrap().clone();
    let sent: Vec<_> = seen
        .iter()
        .map(|seen| (seen.bearer(), seen.totp()))
        .collect();
    let bearer = Some(token.as_str());
    assert_eq!(
        sent,
        [
            (bearer, None),
            (bearer, Some("111111")),
            (bearer, Some("222222"))
        ]
    );
    assert_eq!(store.session(), Some(user));
}

#[tokio::test]
async fn a_cancelled_code_returns_the_401_and_keeps_the_session() {
    let (url, log) = server(|n, _| match n {
        0 => unauthenticated(reason::TOTP_REQUIRED),
        _ => unauthenticated(reason::WRONG_CREDENTIALS),
    })
    .await;
    let user = session("com.hashinbox");
    let (store, _) = asking(user.clone(), &[Some("111111"), None]);
    let refused = two_factor_stop(&sessions(url, &store), TwoFactorStopRequest)
        .await
        .unwrap_err();
    assert!(matches!(refused, Error::Api(ApiError { status: 401, .. })));
    assert_eq!(refused.reason(), Some(reason::WRONG_CREDENTIALS));
    assert_eq!(log.lock().unwrap().len(), 2);
    assert_eq!(store.session(), Some(user));
}

#[tokio::test]
async fn a_logins_totp_required_asks_too_its_wrong_password_just_fails() {
    let issued = session("com.hashinbox").token;
    let body = json!({"token": issued, "expires_at": 0, "user": user()});
    let (url, log) = server(move |n, _| match n {
        0 => unauthenticated(reason::TOTP_REQUIRED),
        1 => ok(body.clone()),
        _ => unauthenticated(reason::WRONG_CREDENTIALS),
    })
    .await;
    let (store, asked) = asking(session("com.hashinbox"), &[Some("123456")]);
    store.set_session(None);
    let client = sessions(url, &store);
    let answer = session_create(&client, login()).await.unwrap();
    assert_eq!(answer.token, issued);
    let seen = log.lock().unwrap().clone();
    let sent: Vec<_> = seen
        .iter()
        .map(|seen| (seen.bearer(), seen.totp()))
        .collect();
    assert_eq!(sent, [(None, None), (None, Some("123456"))]);
    assert_eq!(seen[0].body, seen[1].body);
    let refused = session_create(&client, login()).await.unwrap_err();
    assert_eq!(refused.reason(), Some(reason::WRONG_CREDENTIALS));
    assert_eq!(asked.lock().unwrap().len(), 1);
}

/// Retries once, marked `x-again`; its answer is dropped.
struct Again;

impl Middleware for Again {
    fn after<'a>(
        &'a self,
        sent: &'a mut Sent,
        answer: Answer,
        retry: Retry<'a>,
    ) -> BoxFuture<'a, Result<Answer, ApiError>> {
        Box::pin(async move {
            if sent.headers.contains_key("x-again") {
                return Ok(answer);
            }
            sent.headers.insert("x-again", "1".parse().unwrap());
            retry.send(sent.clone()).await?;
            Ok(answer)
        })
    }
}

/// Reads each answer's `n` slowly, then records it.
struct Slow(Arc<Mutex<Vec<u64>>>);

impl Middleware for Slow {
    fn after<'a>(
        &'a self,
        _: &'a mut Sent,
        mut answer: Answer,
        _: Retry<'a>,
    ) -> BoxFuture<'a, Result<Answer, ApiError>> {
        Box::pin(async move {
            let read: Value = serde_json::from_str(answer.text().await?).unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
            self.0.lock().unwrap().push(read["n"].as_u64().unwrap());
            Ok(answer)
        })
    }
}

#[tokio::test]
async fn a_call_resolves_only_after_every_hook_of_every_attempt() {
    let (url, log) = server(|n, _| ok(json!({"n": n + 1}))).await;
    let done = Arc::new(Mutex::new(Vec::new()));
    let client = HttpClient::new(url).with(Again).with(Slow(done.clone()));
    let answer = client.send(Http::of(&VersionGetRequest)).await.unwrap();
    assert_eq!(
        answer,
        Response {
            status: 200,
            body: json!({"n": 1}).to_string()
        }
    );
    assert_eq!(log.lock().unwrap().len(), 2);
    assert_eq!(*done.lock().unwrap(), [2, 1], "the retry's hooks first");
}

#[tokio::test]
async fn a_timeout_and_a_network_error_each_their_kind() {
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", silent.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = silent.accept().await {
            held.push(stream);
        }
    });
    let client = HttpClient::new(url).timeout(Duration::from_millis(20));
    let late = ApiError::from(version_get(&client, VersionGetRequest).await.unwrap_err());
    assert_eq!((late.status, late.kind), (0, Kind::DeadlineExceeded));

    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let offline = version_get(&HttpClient::new(url), VersionGetRequest).await;
    let offline = ApiError::from(offline.unwrap_err());
    assert_eq!((offline.status, offline.kind), (0, Kind::Unavailable));
    assert!(
        offline
            .cause
            .unwrap()
            .downcast_ref::<reqwest::Error>()
            .is_some()
    );
}

#[tokio::test]
async fn a_stream_yields_its_events() {
    let text =
        "event: missed\ndata: {\"missed\":2}\n\n: alive\n\ndata: a\r\ndata: b\r\nid: 7\r\n\r\n";
    let (url, log) = server(move |_, _| (200, head("text/event-stream"), text.to_owned())).await;
    let client = streaming(url);
    let request = LogsStreamRequest {
        level: Some("info".into()),
        ..Default::default()
    };
    let events: Vec<RawEvent> = client
        .stream(&request)
        .await
        .unwrap()
        .map(Result::unwrap)
        .collect()
        .await;
    let event = |event: &str, data: &str, id: Option<&str>| RawEvent {
        event: event.into(),
        data: data.into(),
        id: id.map(Into::into),
    };
    assert_eq!(
        events,
        [
            event("missed", "{\"missed\":2}", None),
            event("message", "a\nb", Some("7"))
        ]
    );
    let seen = log.lock().unwrap().clone();
    assert_eq!(seen[0].line, "GET /api/org/logs/stream?level=info HTTP/1.1");
    assert!(seen[0].head.contains("accept: text/event-stream"));
}

/// A client of `url` that may read logs.
fn streaming(url: String) -> HttpClient {
    HttpClient::new(url).with(token(session("com.hashinbox").token))
}

/// The query `seen` sent, if any.
fn query(seen: &Seen) -> Option<&str> {
    let target = seen.line.split(' ').nth(1)?;
    target.split_once('?').map(|(_, query)| query)
}

/// A window of `data` events, id each, ended by `close`.
fn window(events: &[(&str, &str)]) -> Reply {
    let mut text: String = events
        .iter()
        .map(|(id, data)| format!("data: {data}\nid: {id}\n\n"))
        .collect();
    text.push_str("event: close\ndata: {}\nretry: 0\n\n");
    (200, head("text/event-stream"), text)
}

#[tokio::test]
async fn a_stream_reads_on_across_windows_from_the_last_id() {
    let (url, log) = server(|n, _| match n {
        0 => window(&[("1", "a"), ("2", "b")]),
        _ => (
            200,
            head("text/event-stream"),
            "data: c\nid: 3\n\n".to_owned(),
        ),
    })
    .await;
    let client = streaming(url);
    let request = LogsStreamRequest {
        level: Some("info".into()),
        cursor: Some("0".into()),
        ..Default::default()
    };
    let mut events = client.stream(&request).await.unwrap();
    let mut read = Vec::new();
    while let Some(event) = events.next().await {
        read.push(event.unwrap().data);
    }
    assert_eq!(read, ["a", "b", "c"], "each once, in order; no close");
    assert_eq!(events.cursor(), Some("3"));
    let seen = log.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "ended without close: done");
    assert_eq!(query(&seen[0]), Some("level=info&cursor=0"));
    assert_eq!(query(&seen[1]), Some("level=info&cursor=2"), "overridden");
}

#[tokio::test]
async fn a_stopped_stream_reconnects_no_more() {
    let (url, log) = server(|n, _| window(&[(&n.to_string(), "x")])).await;
    let client = streaming(url);
    let mut events = client.stream(&LogsStreamRequest::default()).await.unwrap();
    for _ in 0..3 {
        events.next().await.unwrap().unwrap();
    }
    assert_eq!(events.cursor(), Some("2"));
    events.stop();
    assert!(events.next().await.is_none());
    let opened = log.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(log.lock().unwrap().len(), opened, "none opened after stop");
}

#[tokio::test]
async fn a_stream_backs_off_after_an_error_and_ends_on_a_refusal() {
    let (url, log) = server(|n, _| match n {
        0 => window(&[("1", "a")]),
        1 | 2 => error(503, "unavailable", None),
        3 => window(&[("2", "b")]),
        _ => error(401, "unauthenticated", Some("session_expired")),
    })
    .await;
    let client = streaming(url);
    let events = client.stream(&LogsStreamRequest::default()).await.unwrap();
    let mut events = events.backoff(Duration::from_millis(20), Duration::from_millis(30));
    let started = std::time::Instant::now();
    assert_eq!(events.next().await.unwrap().unwrap().data, "a");
    assert_eq!(events.next().await.unwrap().unwrap().data, "b");
    assert!(
        started.elapsed() >= Duration::from_millis(50),
        "20 then 30 ms"
    );
    let refused = events.next().await.unwrap().unwrap_err();
    assert!(
        matches!(refused, Error::Api(ApiError { status: 401, .. })),
        "{refused}"
    );
    assert!(events.next().await.is_none());
    let seen = log.lock().unwrap().clone();
    assert_eq!(seen.len(), 5);
    let resumed: Vec<_> = seen.iter().map(query).collect();
    let cursor = Some("cursor=1");
    assert_eq!(resumed, [None, cursor, cursor, cursor, Some("cursor=2")]);
}

#[test]
fn api_error_wrap_keeps_an_api_error_and_wraps_anything_else() {
    let answer = || {
        ApiError::from(Response {
            status: 401,
            body: json!({"kind": "unauthenticated", "message": "no", "reason": "totp_required"})
                .to_string(),
        })
    };
    let kept = ApiError::wrap(answer(), Kind::Unknown);
    assert_eq!(
        (kept.status, kept.kind, kept.reason.as_deref()),
        (401, Kind::Unauthenticated, Some(reason::TOTP_REQUIRED))
    );
    let kept = ApiError::from(Error::<std::io::Error>::Api(answer()));
    assert_eq!(kept.reason.as_deref(), Some(reason::TOTP_REQUIRED));
    assert!(kept.cause.is_none());

    let down = ApiError::wrap(std::io::Error::other("down"), Kind::Unknown);
    assert_eq!(
        (down.status, down.kind, down.reason, down.message.as_str()),
        (0, Kind::Unknown, None, "down")
    );
    assert!(
        down.cause
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .is_some()
    );
    let odd = ApiError::wrap("odd", Kind::Unknown);
    assert_eq!(
        (odd.status, odd.kind, odd.message.as_str()),
        (0, Kind::Unknown, "odd")
    );

    let failed = ApiError::from(Error::Transport(std::io::Error::other("down")));
    assert_eq!(
        (failed.kind, failed.message.as_str()),
        (Kind::Unavailable, "down")
    );
    let transported = ApiError::from(Error::<ApiError>::Transport(answer()));
    assert_eq!(transported.status, 401, "an ApiError as it is");
    let garbled = serde_json::from_str::<u8>("x").unwrap_err();
    let garbled = ApiError::from(Error::<std::io::Error>::Decode(garbled));
    assert_eq!((garbled.status, garbled.kind), (0, Kind::Unknown));
    assert!(
        garbled
            .cause
            .unwrap()
            .downcast_ref::<serde_json::Error>()
            .is_some()
    );

    let made = ApiError {
        message: "made".into(),
        ..ApiError::default()
    };
    assert_eq!(
        (made.status, made.kind, made.reason, made.details.metadata),
        (0, Kind::Unavailable, None, None)
    );
}
