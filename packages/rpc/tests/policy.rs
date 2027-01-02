//! Connect-time SSRF and redirect integration tests for [`rpc::Policy`] and
//! [`rpc::Http`].

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use rpc::{Client as _, Endpoint, Error, Http, Policy, Request};
use serde_json::json;
use tokio::{io::AsyncWriteExt as _, net::TcpListener};

/// Fake DNS resolver returning a predetermined sequence of address lists (last
/// entry repeats) so DNS rebinding and mixed-record answers are deterministic.
struct FakeResolver {
    answers: Vec<Vec<SocketAddr>>,
    calls: AtomicUsize,
}

impl FakeResolver {
    fn fixed(ips: Vec<IpAddr>) -> Arc<Self> {
        Arc::new(Self {
            answers: vec![ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect()],
            calls: AtomicUsize::new(0),
        })
    }

    fn sequence(sequence: Vec<Vec<IpAddr>>) -> Arc<Self> {
        Arc::new(Self {
            answers: sequence
                .into_iter()
                .map(|ips| ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect())
                .collect(),
            calls: AtomicUsize::new(0),
        })
    }
}

impl Resolve for FakeResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        let index = self.calls.fetch_add(1, Ordering::Relaxed);
        let picked = self.answers[index.min(self.answers.len() - 1)].clone();
        Box::pin(async move {
            let iter: Addrs = Box::new(picked.into_iter());
            Ok(iter)
        })
    }
}

async fn trap_listener() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::Relaxed);
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                    )
                    .await;
            }
        }
    });
    (port, hits)
}

#[tokio::test]
async fn redirect_is_not_followed_and_maps_to_http_status() {
    let (target_port, target_hits) = trap_listener().await;
    let redirector = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirector_port = redirector.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut stream, _) = redirector.accept().await.unwrap();
        let reply = format!(
            "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{target_port}/secret\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        stream.write_all(reply.as_bytes()).await.unwrap();
    });

    let endpoint = Endpoint::new(format!("http://127.0.0.1:{redirector_port}/"));
    let http = Http::with_policy(&endpoint.parse().unwrap(), endpoint, Policy::Any).unwrap();
    let err = http
        .request(Request::new("ping", json!([])))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::HttpStatus(302, _)), "{err:?}");
    assert!(!err.is_retryable());
    assert_eq!(target_hits.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn dns_resolving_to_loopback_is_blocked_with_zero_tcp_hits() {
    let (port, hits) = trap_listener().await;
    let resolver = FakeResolver::fixed(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let endpoint = Endpoint::new(format!("http://evil.example:{port}/"));
    let http = Http::with_resolver(
        &endpoint.parse().unwrap(),
        endpoint,
        Policy::Public,
        resolver,
    )
    .unwrap();

    let err = http
        .request(Request::new("ping", json!([])))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidConfiguration(_)), "{err:?}");
    assert!(!err.is_retryable());
    assert!(!err.to_string().contains("127.0.0.1"), "{err}");
    assert_eq!(hits.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn mixed_public_and_imds_dns_answer_fails_closed() {
    let (port, hits) = trap_listener().await;
    let resolver = FakeResolver::fixed(vec![
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
    ]);
    let endpoint = Endpoint::new(format!("http://mixed.example:{port}/"));
    let http = Http::with_resolver(
        &endpoint.parse().unwrap(),
        endpoint,
        Policy::Public,
        resolver,
    )
    .unwrap();

    let err = http
        .request(Request::new("ping", json!([])))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidConfiguration(_)), "{err:?}");
    assert_eq!(hits.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn stateful_dns_rebind_blocks_second_resolution() {
    let (port, hits) = trap_listener().await;
    // First resolution points at an unreachable public documentation-adjacent
    // test address (TEST-NET is blocked, so use 192.0.2.x? No, use 1.1.1.1 with
    // a tiny timeout or check that 2nd resolution hits BlockedAddress!).
    // With `rpc.timeout_ms=10`, the first attempt passes DNS validation (public
    // IP) and times out or fails to connect; the second attempt rebinds to
    // 127.0.0.1 and is blocked before dialing our local listener.
    let resolver = FakeResolver::sequence(vec![
        vec![IpAddr::V4(Ipv4Addr::new(198, 20, 0, 1))],
        vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
    ]);
    let endpoint = Endpoint::new(format!("http://rebind.example:{port}/?rpc.timeout_ms=15"));
    let http = Http::with_resolver(
        &endpoint.parse().unwrap(),
        endpoint,
        Policy::Public,
        resolver.clone(),
    )
    .unwrap();

    let first = http
        .request(Request::new("ping", json!([])))
        .await
        .unwrap_err();
    assert!(
        matches!(first, Error::Timeout(_) | Error::Unreachable(_)),
        "first call must pass PublicResolver: {first:?}"
    );
    let second = http
        .request(Request::new("ping", json!([])))
        .await
        .unwrap_err();
    assert!(
        matches!(second, Error::InvalidConfiguration(_)),
        "rebound call must be blocked: {second:?}"
    );
    assert_eq!(hits.load(Ordering::Relaxed), 0);
}
