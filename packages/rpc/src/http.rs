use std::{
    borrow::Cow,
    fmt,
    num::{NonZeroU32, NonZeroU64},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use error::{bail, ensure};
use http::{
    HeaderMap, HeaderName, HeaderValue,
    header::{ACCEPT, CONTENT_TYPE},
};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, value::RawValue};

use crate::{Answer, Batch, Call, Client, Endpoint, Error, Failure, Policy, RawJson, Request, Url};

/// Maximum upfront buffer allocation from an untrusted `Content-Length` header.
const MAX_PREALLOC_BYTES: usize = 64 * 1024;

/// What [`Http`] reads from a node's URL: by default 15 s (max 60 s), 10 MiB
/// requests (max 10 MiB), 64 MiB responses (max 64 MiB) and no headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpParams {
    /// `rpc.timeout_ms`: how long one execution may take.
    pub timeout_ms: u64,
    /// `rpc.max_request_bytes`: the largest request body this node accepts.
    pub max_request_bytes: u32,
    /// `rpc.max_response_bytes`: the largest response body it may return.
    pub max_response_bytes: u32,
    /// `header.<Name>`: static headers every call carries. Names ignore
    /// case, so naming one twice in any case is refused, as is a name or
    /// value HTTP does not allow.
    pub headers: HeaderMap,
}

impl HttpParams {
    /// Upper bound on `rpc.timeout_ms` (60 s): prevents untrusted endpoint
    /// URLs from pinning request or worker handlers indefinitely.
    pub const MAX_TIMEOUT_MS: u64 = 60_000;
    /// Upper bound on `rpc.max_request_bytes` (10 MiB).
    pub const MAX_REQUEST_BYTES: u32 = 10 * 1024 * 1024;
    /// Upper bound on `rpc.max_response_bytes` (64 MiB): prevents untrusted
    /// endpoints from requesting multi-gigabyte response buffers (OOM).
    pub const MAX_RESPONSE_BYTES: u32 = 64 * 1024 * 1024;
}

impl Default for HttpParams {
    fn default() -> Self {
        Self {
            timeout_ms: 15_000,
            max_request_bytes: Self::MAX_REQUEST_BYTES,
            max_response_bytes: Self::MAX_RESPONSE_BYTES,
            headers: HeaderMap::new(),
        }
    }
}

impl TryFrom<&Url> for HttpParams {
    type Error = Error;

    fn try_from(url: &Url) -> Result<Self, Error> {
        let rpc = url.params.namespace("rpc");
        let default = Self::default();
        let mut headers = HeaderMap::new();
        for (name, value) in url.params.namespace("header").iter() {
            let name = HeaderName::try_from(name).map_err(|_| {
                Error::InvalidConfiguration("JSON-RPC endpoint header is invalid".into())
            })?;
            let value = HeaderValue::try_from(value).map_err(|_| {
                Error::InvalidConfiguration("JSON-RPC endpoint header is invalid".into())
            })?;
            ensure!(
                headers.insert(name, value).is_none(),
                Error::InvalidConfiguration("JSON-RPC endpoint names a header twice".into())
            );
        }
        let timeout_ms = rpc
            .get_int::<NonZeroU64>("timeout_ms")?
            .map_or(default.timeout_ms, NonZeroU64::get);
        ensure!(
            timeout_ms <= Self::MAX_TIMEOUT_MS,
            Error::InvalidConfiguration(format!(
                "rpc.timeout_ms must be at most {}",
                Self::MAX_TIMEOUT_MS
            ))
        );
        let max_request_bytes = rpc
            .get_int::<NonZeroU32>("max_request_bytes")?
            .map_or(default.max_request_bytes, NonZeroU32::get);
        ensure!(
            max_request_bytes <= Self::MAX_REQUEST_BYTES,
            Error::InvalidConfiguration(format!(
                "rpc.max_request_bytes must be at most {}",
                Self::MAX_REQUEST_BYTES
            ))
        );
        let max_response_bytes = rpc
            .get_int::<NonZeroU32>("max_response_bytes")?
            .map_or(default.max_response_bytes, NonZeroU32::get);
        ensure!(
            max_response_bytes <= Self::MAX_RESPONSE_BYTES,
            Error::InvalidConfiguration(format!(
                "rpc.max_response_bytes must be at most {}",
                Self::MAX_RESPONSE_BYTES
            ))
        );
        Ok(Self {
            timeout_ms,
            max_request_bytes,
            max_response_bytes,
            headers,
        })
    }
}

/// JSON-RPC over HTTP to one node: one execution per call, the node's
/// answers mapped to results, error objects and [`Error`] kinds. Nothing
/// else: [`crate::node`] stacks splitting, logging and counting on it. Cheap
/// to clone; clones share the connection pool.
///
/// `Debug` shows its URL.
#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
    url: url::Url,
    timeout: Duration,
    max_request_bytes: usize,
    max_response_bytes: usize,
    next_id: Arc<AtomicU64>,
    endpoint: Endpoint,
}

impl fmt::Debug for Http {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Http")
            .field("url", &self.endpoint.url)
            .finish()
    }
}

impl Http {
    /// The client of `endpoint`, parsed as `url`, under its [`HttpParams`] and
    /// [`Policy::Any`]; does no I/O. Userinfo becomes HTTP Basic authorization.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidConfiguration`] when a parameter is invalid or the HTTP
    /// client cannot be built.
    pub fn new(url: &Url, endpoint: Endpoint) -> Result<Self, Error> {
        Self::with_policy(url, endpoint, Policy::Any)
    }

    /// The client of `endpoint`, parsed as `url`, enforcing `policy`; does no
    /// I/O. Userinfo becomes HTTP Basic authorization.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidConfiguration`] when a parameter is invalid, `url` is
    /// disallowed by `policy`, or the HTTP client cannot be built.
    pub fn with_policy(url: &Url, endpoint: Endpoint, policy: Policy) -> Result<Self, Error> {
        let params = HttpParams::try_from(url)?;
        let timeout = Duration::from_millis(params.timeout_ms);
        let headers = default_headers(&params.headers);
        let client = policy.client(url, headers, timeout)?;
        Ok(Self::from_parts(client, url, params, endpoint))
    }

    /// [`Self::with_policy`] with a custom DNS resolver for deterministic
    /// SSRF and DNS-rebinding tests.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidConfiguration`] when a parameter is invalid, `url` is
    /// disallowed by `policy`, or the HTTP client cannot be built.
    #[cfg(feature = "testing")]
    pub fn with_resolver(
        url: &Url,
        endpoint: Endpoint,
        policy: Policy,
        resolver: Arc<dyn reqwest::dns::Resolve>,
    ) -> Result<Self, Error> {
        let params = HttpParams::try_from(url)?;
        let timeout = Duration::from_millis(params.timeout_ms);
        let headers = default_headers(&params.headers);
        let client = policy.client_with_resolver(url, headers, timeout, resolver)?;
        Ok(Self::from_parts(client, url, params, endpoint))
    }

    fn from_parts(
        client: reqwest::Client,
        url: &Url,
        params: HttpParams,
        endpoint: Endpoint,
    ) -> Self {
        let timeout = Duration::from_millis(params.timeout_ms);
        let size = |bytes: u32| usize::try_from(bytes).unwrap_or(usize::MAX);
        Self {
            client,
            url: url.node.clone(),
            timeout,
            max_request_bytes: size(params.max_request_bytes),
            max_response_bytes: size(params.max_response_bytes),
            next_id: Arc::new(AtomicU64::new(0)),
            endpoint,
        }
    }

    async fn execute(&self, request: Request) -> Result<RawJson, Error> {
        let limit = request.timeout();
        let call = request.into_call();
        validate_params(&call.params)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = serde_json::to_vec(&RpcRequest {
            jsonrpc: "2.0",
            id,
            method: &call.method,
            params: &call.params,
        })
        .map_err(|_| Error::InvalidRequest("JSON-RPC parameters could not be serialized".into()))?;
        let bytes = self.post(body, limit).await?;
        decode_single(&bytes, id)
    }

    /// `batch` as one JSON-RPC batch. Every call is serialized before the
    /// first byte leaves, so an invalid parameter fails without contacting
    /// the node.
    async fn execute_batch(&self, batch: Batch) -> Result<Vec<Answer>, Error> {
        let limit = batch.timeout();
        let calls = batch.into_calls();
        for call in &calls {
            validate_params(&call.params)?;
        }
        let count = calls.len();
        let start = self.next_id.fetch_add(count as u64, Ordering::Relaxed);
        let items: Vec<RpcRequest<'_>> = calls
            .iter()
            .enumerate()
            .map(|(offset, call)| RpcRequest {
                jsonrpc: "2.0",
                id: start.wrapping_add(offset as u64),
                method: &call.method,
                params: &call.params,
            })
            .collect();
        let body = serde_json::to_vec(&items).map_err(|_| {
            Error::InvalidRequest("JSON-RPC parameters could not be serialized".into())
        })?;
        let bytes = self.post(body, Some(limit)).await?;
        decode_batch(&bytes, start, &calls)
    }

    async fn post(&self, body: Vec<u8>, limit: Option<Duration>) -> Result<Vec<u8>, Error> {
        ensure!(
            body.len() <= self.max_request_bytes,
            Error::InvalidRequest("JSON-RPC request exceeded its configured limit".into())
        );
        let timeout = limit.map_or(self.timeout, |t| t.min(self.timeout));
        let mut response = self
            .client
            .post(self.url.clone())
            .timeout(timeout)
            .body(body)
            .send()
            .await
            .map_err(failed)?;
        let status = response.status();
        ensure!(
            status.is_success(),
            Error::HttpStatus(
                status.as_u16(),
                "JSON-RPC endpoint rejected the request".into(),
            )
        );
        if let Some(length) = response.content_length() {
            ensure!(
                length <= self.max_response_bytes as u64,
                Error::TooLarge("JSON-RPC response exceeded its configured limit".into())
            );
        }
        let capacity = response
            .content_length()
            .and_then(|length| usize::try_from(length).ok())
            .map_or(0, |length| {
                length.min(self.max_response_bytes).min(MAX_PREALLOC_BYTES)
            });
        let mut bytes = Vec::with_capacity(capacity);
        while let Some(chunk) = response.chunk().await.map_err(failed)? {
            ensure!(
                bytes.len().saturating_add(chunk.len()) <= self.max_response_bytes,
                Error::TooLarge("JSON-RPC response exceeded its configured limit".into())
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

#[async_trait::async_trait]
impl Client for Http {
    async fn request(&self, request: Request) -> Result<RawJson, Error> {
        self.execute(request).await
    }

    async fn batch(&self, batch: Batch) -> Result<Vec<Answer>, Error> {
        self.execute_batch(batch).await
    }

    fn endpoint(&self) -> Option<&Endpoint> {
        Some(&self.endpoint)
    }
}

fn default_headers(extra: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    for (name, value) in extra {
        headers.insert(name, value.clone());
    }
    headers
}

fn validate_params(value: &Value) -> Result<(), Error> {
    ensure!(
        matches!(value, Value::Array(_) | Value::Object(_)),
        Error::InvalidRequest("JSON-RPC parameters must be an array or object".into())
    );
    Ok(())
}

#[derive(Serialize)]
struct RpcRequest<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: &'a Value,
}

#[derive(Deserialize)]
struct RpcResponse<'a> {
    jsonrpc: Cow<'a, str>,
    #[serde(default)]
    id: ResponseId,
    #[serde(default, borrow, deserialize_with = "present_raw")]
    result: Option<&'a RawValue>,
    #[serde(default, borrow)]
    error: Option<RpcErrorObject<'a>>,
}

#[derive(Deserialize)]
struct RpcErrorObject<'a> {
    code: i64,
    message: Cow<'a, str>,
    #[serde(default, borrow, deserialize_with = "present_raw")]
    data: Option<&'a RawValue>,
}

/// Distinguishes a present `"result": null` (`Some(RawValue("null"))`) from an
/// absent `"result"` field (`None`).
fn present_raw<'de, D>(deserializer: D) -> Result<Option<&'de RawValue>, D::Error>
where
    D: Deserializer<'de>,
{
    <&'de RawValue>::deserialize(deserializer).map(Some)
}

#[derive(Default, PartialEq, Eq)]
enum ResponseId {
    #[default]
    Missing,
    Null,
    Number(u64),
}

impl<'de> Deserialize<'de> for ResponseId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = ResponseId;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a non-negative integer or null JSON-RPC id")
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(ResponseId::Number(value))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ResponseId::Null)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

fn decode_single(bytes: &[u8], expected_id: u64) -> Result<RawJson, Error> {
    let response: RpcResponse<'_> = serde_json::from_slice(bytes).map_err(|_| {
        Error::InvalidResponse("JSON-RPC endpoint returned an invalid response".into())
    })?;
    ensure!(
        response.jsonrpc == "2.0",
        Error::InvalidResponse("JSON-RPC endpoint returned an invalid response".into())
    );
    match (response.result, response.error) {
        (Some(result), None) => {
            ensure!(
                response.id == ResponseId::Number(expected_id),
                Error::InvalidResponse("JSON-RPC endpoint returned an invalid response".into())
            );
            Ok(RawJson(result.get().as_bytes().to_vec()))
        }
        (None, Some(error)) => {
            ensure!(
                response.id == ResponseId::Number(expected_id) || response.id == ResponseId::Null,
                Error::InvalidResponse("JSON-RPC endpoint returned an invalid response".into())
            );
            Err(Error::Remote(Failure {
                code: error.code,
                message: error.message.into_owned(),
                data: error
                    .data
                    .map(|data| RawJson(data.get().as_bytes().to_vec())),
            }))
        }
        _ => Err(Error::InvalidResponse(
            "JSON-RPC endpoint returned an invalid response".into(),
        )),
    }
}

fn decode_batch(bytes: &[u8], start_id: u64, calls: &[Call]) -> Result<Vec<Answer>, Error> {
    let responses: Vec<RpcResponse<'_>> = serde_json::from_slice(bytes).map_err(|_| {
        Error::InvalidResponse("JSON-RPC endpoint returned an invalid response".into())
    })?;
    ensure!(
        responses.len() == calls.len(),
        Error::InvalidResponse(format!(
            "a batch of {} calls was answered {} times",
            calls.len(),
            responses.len()
        ))
    );
    let mut ordered: Vec<Option<Answer>> = vec![None; calls.len()];
    for response in responses {
        ensure!(
            response.jsonrpc == "2.0",
            Error::InvalidResponse("JSON-RPC endpoint returned an invalid response".into())
        );
        let ResponseId::Number(id) = response.id else {
            bail!(Error::InvalidResponse(
                "JSON-RPC endpoint returned an invalid response".into()
            ));
        };
        let offset = usize::try_from(id.wrapping_sub(start_id)).unwrap_or(usize::MAX);
        let Some(slot) = ordered.get_mut(offset) else {
            bail!(Error::InvalidResponse(
                "JSON-RPC endpoint returned an invalid response".into()
            ));
        };
        ensure!(
            slot.is_none(),
            Error::InvalidResponse("JSON-RPC endpoint returned an invalid response".into())
        );
        let answer = match (response.result, response.error) {
            (Some(result), None) => Ok(RawJson(result.get().as_bytes().to_vec())),
            (None, Some(error)) => Err(Failure {
                code: error.code,
                message: error.message.into_owned(),
                data: error
                    .data
                    .map(|data| RawJson(data.get().as_bytes().to_vec())),
            }),
            _ => bail!(Error::InvalidResponse(
                "JSON-RPC endpoint returned an invalid response".into()
            )),
        };
        *slot = Some(answer);
    }
    let mut results = Vec::with_capacity(calls.len());
    for entry in ordered {
        results.push(entry.ok_or_else(|| {
            Error::InvalidResponse("JSON-RPC answer left a call unanswered".into())
        })?);
    }
    // One rate-limited answer fails the batch, so a retry repeats it whole.
    let limited = results
        .iter()
        .filter_map(|entry| entry.as_ref().err())
        .find(|failure| failure.is_rate_limited());
    if let Some(failure) = limited {
        bail!(failure.clone());
    }
    Ok(results)
}

/// Maps a `reqwest` transport error to [`Error`] without embedding the URL.
///
/// Mid-stream TCP resets and abrupt closes are surfaced by `reqwest` as
/// `Kind::Decode`; mapping all non-timeout transport failures to
/// [`Error::Unreachable`] preserves retryable disconnect semantics.
#[allow(
    clippy::needless_pass_by_value,
    reason = "used directly in Result::map_err"
)]
fn failed(error: reqwest::Error) -> Error {
    if Policy::is_blocked_error(&error) {
        Error::InvalidConfiguration("JSON-RPC endpoint address is not allowed".into())
    } else if error.is_timeout() {
        Error::Timeout("JSON-RPC request timed out".into())
    } else {
        Error::Unreachable("JSON-RPC transport is unavailable".into())
    }
}
