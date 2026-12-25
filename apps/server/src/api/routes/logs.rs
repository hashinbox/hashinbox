//! The kept log entries (the `log` table), a page at a time (`/v1/logs`),
//! and each new one, live (`/v1/logs/stream`), both read by the same
//! filters: network, job, wallet, transaction, trigger, market, level,
//! event and time; and every event's message template (`/v1/logs/messages`).
//! A request reads its organization's entries; the default organization's
//! also the server's own (`Visibility::for_request`).

use dsql::{Page, Paged as _};
use std::{collections::BTreeMap, convert::Infallible, sync::Arc};

use axum::{
    Json,
    extract::{Query, State, rejection::QueryRejection},
    http::header,
    response::{
        IntoResponse,
        sse::{Event, Sse},
    },
};
use futures_util::Stream;
use httpio::sse::{Codec, Cursor};
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa_axum::{router::OpenApiRouter, routes};

use error::Error;

use crate::models::Session;

use crate::api::IndexParams;
use crate::{
    api::AppState,
    events,
    models::{Log, LogFilter, Visibility, log, organization::OrgId},
    usecase::logs::{self, Heard},
};

pub(super) fn routes() -> OpenApiRouter<Arc<AppState>> {
    OpenApiRouter::new()
        .routes(routes!(list))
        .routes(routes!(stream))
        .routes(routes!(list_targets))
        .routes(routes!(list_messages))
}

/// A page of log entries.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = LogList)]
struct ListResponse {
    /// The entries, newest first; oldest first with `after`.
    logs: Vec<Log>,
    /// Pass as `cursor` for the next page; null on the last page. Always
    /// present.
    #[schema(required)]
    next_cursor: Option<String>,
}

impl ListResponse {
    /// `logs`, a page of at most `limit`.
    fn new(logs: Vec<Log>, limit: i64) -> Self {
        Self {
            next_cursor: logs.cursor(limit),
            logs,
        }
    }
}

/// Which entries a log list or the stream reads; each unset reads all.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct LogQuery {
    /// Only entries of this network, `chain/name` (`bitcoin/regtest`).
    network: Option<String>,
    /// Only entries of this job.
    job_id: Option<i64>,
    /// Only entries of this wallet, its id (`{chain}.{network}.{address}`).
    wallet_id: Option<String>,
    /// Only entries of this transaction, its id (`{chain}.{network}.{txid}`).
    transaction_id: Option<String>,
    /// Only entries of this trigger, its id.
    trigger_id: Option<String>,
    /// Only entries of this market, its name (`binance`).
    market: Option<String>,
    /// Only entries at this level or more severe: `error`, `warn`, `info`,
    /// `debug` or `trace`.
    level: Option<String>,
    /// With `level`: only entries at exactly that level.
    only: Option<bool>,
    /// Only entries of these events, comma-separated (`rpc.http,index.leg`).
    target: Option<String>,
    /// Only entries from before this Unix ms.
    before: Option<i64>,
    /// Only entries from this Unix ms on; a page then lists oldest first.
    after: Option<i64>,
}

impl LogQuery {
    /// As a filter of what a request of `org` reads; a 400 for a level that
    /// is none, or a network that is not `chain/name`.
    fn filter(self, org: OrgId) -> Result<LogFilter, Error> {
        let level = self
            .level
            .map(|level| level.parse())
            .transpose()
            .map_err(|_| {
                Error::invalid_argument("log level is not error, warn, info, debug or trace")
                    .field("level", "not error, warn, info, debug or trace")
            })?;
        let network = match self.network {
            None => None,
            Some(label) => {
                let (chain, name) = label.split_once('/').ok_or_else(|| {
                    Error::invalid_argument("network is not chain/name")
                        .field("network", "not chain/name")
                })?;
                Some(base::Network::new(base::Chain::new(chain), name.to_owned()))
            }
        };
        let targets = self.target.iter().flat_map(|targets| targets.split(','));
        Ok(LogFilter {
            network,
            job_id: self.job_id,
            wallet_id: self.wallet_id,
            transaction_id: self.transaction_id,
            trigger_id: self.trigger_id,
            market: self.market,
            level,
            only: self.only.unwrap_or(false),
            targets: targets.map(str::to_owned).collect(),
            before: self.before,
            after: self.after,
            ..LogFilter::of(Visibility::for_request(org))
        })
    }
}

/// The page `index` asks for.
fn page(index: Result<Query<IndexParams>, QueryRejection>) -> Result<Page<i64>, Error> {
    let Query(index) = index?;
    index.page("logs")
}

#[scope::utoipa(
    get,
    path = "/v1/logs",
    operation_id = "logs_list",
    summary = "List the kept log entries",
    description = "The kept entries the filters read, newest first, a page at a time: its \
        level, event (`target`), own message (null: its template's, \
        `/v1/logs/messages`) and fields, and its network, job, wallet, \
        transaction, trigger and market when it has them. With `after`, oldest first from that \
        moment, so a reader can page forward from a time. Debug and trace entries are kept \
        24 hours, the rest 30 days; at most the newest 10 000 of a job, and of a network's \
        (or no network's) entries outside a job.",
    params(LogQuery, IndexParams),
    responses(
        (status = 200, description = "The entries", body = ListResponse),
        (status = 400, description = "Malformed query, level, network, cursor, or limit", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "logs"
)]
async fn list(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    query: Result<Query<LogQuery>, QueryRejection>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.logs:read");
    let Query(query) = query?;
    let (filter, page) = (query.filter(org)?, page(index)?);
    let limit = page.limit;
    let logs = dsql::with_conn(&state.db, async |c| {
        log::db::find_page(c, &filter, page).await
    })
    .await?;
    Ok(Json(ListResponse::new(logs, limit)))
}

/// The events log entries are kept of.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = LogTargets)]
struct TargetsResponse {
    /// Each event (`target`) once, in order: what a log list's `target`
    /// filter takes.
    targets: Vec<String>,
}

#[scope::utoipa(
    get,
    path = "/v1/logs/targets",
    operation_id = "log_targets_list",
    summary = "List the logged events",
    description = "Every event (`target`) a kept entry has, each once, in order: the values \
        the `target` filter of the log lists and the stream takes.",
    responses(
        (status = 200, description = "The events", body = TargetsResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "logs"
)]
async fn list_targets(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
) -> Result<Json<TargetsResponse>, Error> {
    scope::require!(session, "com.hashinbox.logs:read");
    let visibility = Visibility::for_request(org);
    let targets = dsql::with_conn(&state.db, async |c| {
        log::db::find_targets(c, &visibility).await
    })
    .await?;
    Ok(Json(TargetsResponse { targets }))
}

/// Every event's message template.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = LogMessages)]
struct MessagesResponse {
    /// Each event (`target`) and its template: lower case text with
    /// `{key}` placeholders, each filled from the entry's field `key`; a
    /// placeholder of a field the entry lacks stays as it is. An entry's
    /// own `message` takes the place of its template.
    messages: BTreeMap<String, String>,
}

#[scope::utoipa(
    get,
    path = "/v1/logs/messages",
    operation_id = "log_messages_list",
    summary = "List the log message templates",
    description = "Every event's (`target`) message template, by which a log entry with no \
        `message` of its own reads: each `{key}` filled from its field `key`. An event \
        without a template reads as its code and its fields. They change only with the \
        server, so the answer may be cached.",
    responses(
        (status = 200, description = "The templates", body = MessagesResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error)
    ),
    tag = "logs"
)]
async fn list_messages(session: Session) -> Result<impl IntoResponse, Error> {
    scope::require!(session, "com.hashinbox.logs:read");
    let messages = MessagesResponse {
        messages: events::MESSAGES.clone(),
    };
    Ok((
        [(header::CACHE_CONTROL, "private, max-age=3600")],
        Json(messages),
    ))
}

#[scope::utoipa(
    get,
    path = "/v1/logs/stream",
    operation_id = "logs_stream",
    summary = "Stream new log entries",
    description = "`text/event-stream` of every entry kept from now on that the filters \
        read (those of the list): one event per entry, its `data` a `LogEntry`, its `id` the \
        entry's. A reader too slow for the feed gets `event: missed` with \
        `{\"missed\": n}`, then the entries after. Comments keep the connection alive. \
        After the stream window (15 s) the answer ends with `event: close`: ask again with \
        the last `id` as `cursor` and every entry since is sent first, none twice.",
    params(LogQuery, ("cursor" = Option<String>, Query,
        description = "The last event `id` read: every entry after it first, then the new\n\
            ones; absent, the new ones alone.")),
    responses(
        (status = 200, description = "The entries, as they are kept",
            content_type = "text/event-stream", body = String),
        (status = 400, description = "Malformed query, level, network, or cursor", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error)
    ),
    tag = "logs"
)]
async fn stream(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    query: Result<Query<LogQuery>, QueryRejection>,
    Cursor(cursor): Cursor,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, Error> {
    scope::require!(session, "com.hashinbox.logs:read");
    let Query(query) = query?;
    let filter = query.filter(org)?;
    let after = cursor.as_deref().map(str::parse).transpose().map_err(|_| {
        Error::invalid_argument("logs cursor is invalid").field("cursor", "invalid")
    })?;
    let conn = state.db.conn().await?;
    let heard = logs::listen(conn, &state.logs, filter, after);
    Ok(state.stream.respond(heard))
}

/// An entry is a plain event, its id the cursor; a lag is `missed`.
impl Codec for Heard {
    fn name(&self) -> Option<&'static str> {
        matches!(self, Heard::Missed { .. }).then_some("missed")
    }

    fn cursor(&self) -> Option<String> {
        let Heard::Entry(log) = self else {
            return None;
        };
        Some(log.id.to_string())
    }
}
