//! `/api/org/jobs`: the job queue as the request's organization reads it — its
//! payments, and for the default organization the server's own jobs too —
//! where each job is, why it failed, what it was given and what its worker
//! has done so far.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::IntoParams;
use utoipa_axum::routes;

use error::{Error, ResultExt as _};

use crate::models::{Rows, Session, organization::OrgId};

use crate::api::{IndexParams, OrgParams};
use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{task, task_job},
};
use dsql::Paged as _;

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list));
        r.routes(routes!(read));
    });
    r.group([session], |r| {
        r.routes(routes!(list_all));
        r.routes(routes!(read_any));
    });
}

/// Which jobs a list reads.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct ListQuery {
    /// Only jobs of this chain; with `network`.
    chain: Option<String>,
    /// Only jobs of this network of `chain`.
    network: Option<String>,
    /// Only this kind (`index`, `triggers`, `broadcast`, `prune`).
    kind: Option<String>,
    /// Only jobs in this state; absent, every state but `idle`.
    state: Option<JobState>,
}

impl ListQuery {
    /// Checks it, reading nothing: `chain` and `network` go together.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        match (&self.chain, &self.network) {
            (Some(_), None) => Err(Error::invalid_argument("chain and network go together")
                .field("network", "required with chain")),
            (None, Some(_)) => Err(Error::invalid_argument("chain and network go together")
                .field("chain", "required with network")),
            _ => Ok(()),
        }
    }

    /// The network it filters by, if any.
    fn network(&self) -> Option<base::Network> {
        let (chain, network) = (self.chain.as_ref()?, self.network.clone()?);
        Some(base::Network::new(base::Chain::new(chain), network))
    }
}

/// Where a job is.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum JobState {
    /// Waiting for its turn.
    Pending,
    /// Executing.
    Running,
    /// Done; for a broadcast, its transaction is mined in a final block.
    Succeeded,
    /// Failed for good; `reason` says why.
    Failed,
    /// Finished without running; `reason` names the job it gave way to.
    Skipped,
    /// Succeeded, and had nothing to do; listed only when asked for.
    Idle,
}

impl From<tasks::Status> for JobState {
    fn from(status: tasks::Status) -> Self {
        match status {
            tasks::Status::Pending => Self::Pending,
            tasks::Status::Running => Self::Running,
            tasks::Status::Done => Self::Succeeded,
            tasks::Status::Failed => Self::Failed,
            tasks::Status::Skipped => Self::Skipped,
            tasks::Status::Idle => Self::Idle,
        }
    }
}

impl From<JobState> for tasks::Status {
    fn from(state: JobState) -> Self {
        match state {
            JobState::Pending => Self::Pending,
            JobState::Running => Self::Running,
            JobState::Succeeded => Self::Done,
            JobState::Failed => Self::Failed,
            JobState::Skipped => Self::Skipped,
            JobState::Idle => Self::Idle,
        }
    }
}

/// One job of the queue.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, utoipa::ToSchema)]
struct Job {
    /// The job id.
    id: String,
    /// The job kind: its worker (`index`, `triggers`, `broadcast`, `prune`).
    kind: String,
    /// What it locks: jobs whose topics conflict run one at a time, in line order.
    topic: String,
    /// Where it is.
    state: JobState,
    /// Not started before this, Unix ms: the next run of a pending job.
    run_at: u64,
    /// When it was queued, Unix ms.
    created_at: i64,
    /// When it was last written, Unix ms: started, retried or finished.
    updated_at: i64,
    /// Not started after this, Unix ms; always present.
    #[schema(required)]
    deadline: Option<u64>,
    /// Executions started since it was last fresh.
    attempts: u32,
    /// Why it failed, or why its last attempt is being retried; always
    /// present.
    #[schema(required)]
    reason: Option<String>,
    /// What it was given; null for a kind given nothing (`prune`).
    #[schema(value_type = Option<Object>, required)]
    input: Value,
    /// What its worker has done so far; always present.
    #[schema(value_type = Option<Object>, required)]
    progress: Option<Value>,
    /// A broadcast's transaction (txid), once recorded; always present,
    /// null before and for other kinds.
    #[schema(required)]
    txid: Option<String>,
    /// Whether it was sent: a node accepted it, or may hold it (false for other kinds).
    accepted: bool,
}

impl From<task_job::Job> for Job {
    fn from(kept: task_job::Job) -> Self {
        let job = kept.job;
        Self {
            id: job.id.to_string(),
            kind: job.kind,
            topic: job.topic.to_string(),
            state: job.status.into(),
            run_at: job.run_at,
            created_at: kept.created_at,
            updated_at: kept.updated_at,
            deadline: job.deadline,
            attempts: job.attempts,
            reason: job.reason,
            input: job.input,
            progress: job.state,
            txid: kept.txid,
            accepted: kept.accepted,
        }
    }
}

/// `GET /api/org/jobs`: a page of jobs.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = JobList)]
struct ListResponse {
    /// The jobs last written, latest first.
    jobs: Vec<Job>,
    /// Pass as `cursor` for the next page; null on the last page. Always
    /// present.
    #[schema(required)]
    next_cursor: Option<String>,
}

#[scope::utoipa(
    get,
    path = "/api/org/jobs",
    operation_id = "jobs_list",
    summary = "List queued jobs",
    params(ListQuery, IndexParams),
    responses(
        (status = 200, description = "The latest jobs", body = ListResponse),
        (status = 400, description = "Malformed query, cursor, or limit, or a chain without its network", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The queue is unavailable", body = Error)
    ),
    tag = "jobs"
)]
async fn list(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    query: Result<Query<ListQuery>, QueryRejection>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.jobs:read");
    page(&state, &Rows::Of(org), query, index).await
}

#[scope::utoipa(
    get,
    path = "/api/jobs",
    operation_id = "all_jobs_list",
    summary = "List every organization's queued jobs",
    description = "As `GET /api/org/jobs`, of every organization and the server's own, of one \
        organization (`org`), or the server's own alone (`org=none`).",
    params(OrgParams, ListQuery, IndexParams),
    responses(
        (status = 200, description = "The latest jobs", body = ListResponse),
        (status = 400, description = "Malformed query, cursor, or limit, or a chain without its network", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The queue is unavailable", body = Error)
    ),
    tag = "jobs"
)]
async fn list_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    org: Result<Query<OrgParams>, QueryRejection>,
    query: Result<Query<ListQuery>, QueryRejection>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.jobs:read");
    let Query(org) = org?;
    page(&state, &org.rows()?, query, index).await
}

/// The page of `rows`' jobs that `query` and `index` ask for.
async fn page(
    state: &AppState,
    rows: &Rows,
    query: Result<Query<ListQuery>, QueryRejection>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<ListResponse>, Error> {
    let Query(query) = query?;
    query.validate()?;
    let Query(index) = index?;
    let page = index.page("jobs")?;
    let limit = page.limit;
    let network = query.network();
    let filter = task::Filter {
        rows,
        network: network.as_ref(),
        kind: query.kind.as_deref(),
        status: query.state.map(|state| task::status(state.into())),
    };
    let rows = dsql::with_conn(&state.db, async |c| {
        task::db::find_page(c, &filter, page).await
    })
    .await?;
    let jobs = rows
        .into_iter()
        .map(task_job::Job::try_from)
        .collect::<Result<Vec<_>, Error>>()?;
    let next_cursor = jobs.cursor(limit);
    let jobs = jobs.into_iter().map(Job::from).collect();
    Ok(Json(ListResponse { jobs, next_cursor }))
}

/// The job read.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, IntoParams)]
#[into_params(parameter_in = Path)]
struct JobPath {
    /// The id a send returned.
    id: String,
}

impl JobPath {
    /// The job's id, parsed: one that does not parse names no job (404).
    pub(crate) fn id(&self) -> Result<i64, Error> {
        self.id
            .parse()
            .map_err(|_| Error::not_found("job does not exist"))
    }
}

#[scope::utoipa(
    get,
    path = "/api/org/jobs/{id}",
    operation_id = "job_get",
    summary = "Read a queued job",
    description = "The job's outcome, what it was given and what its worker has done; for a \
        broadcast, the transaction it recorded and whether it was sent.",
    params(JobPath),
    responses(
        (status = 200, description = "The job", body = Job),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Job is unknown", body = Error),
        (status = 503, description = "The queue is unavailable", body = Error)
    ),
    tag = "jobs"
)]
async fn read(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<JobPath>,
) -> Result<Json<Job>, Error> {
    scope::require!(session, "com.hashinbox.org.jobs:read");
    get(&state, &Rows::Of(org), &path).await
}

#[scope::utoipa(
    get,
    path = "/api/jobs/{id}",
    operation_id = "any_job_get",
    summary = "Read a queued job of any organization",
    description = "As `GET /api/org/jobs/{id}`, whoever's job it is, the server's own too.",
    params(JobPath),
    responses(
        (status = 200, description = "The job", body = Job),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Job is unknown", body = Error),
        (status = 503, description = "The queue is unavailable", body = Error)
    ),
    tag = "jobs"
)]
async fn read_any(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<JobPath>,
) -> Result<Json<Job>, Error> {
    scope::require!(session, "com.hashinbox.jobs:read");
    get(&state, &Rows::All, &path).await
}

/// The job `path` names, among `rows`.
async fn get(state: &AppState, rows: &Rows, path: &JobPath) -> Result<Json<Job>, Error> {
    let id = path.id()?;
    let row = dsql::with_conn(&state.db, async |c| {
        task::db::get_by_id_for(c, rows, id).await.optional()
    })
    .await?
    .ok_or_else(|| Error::not_found("job does not exist"))?;
    Ok(Json(task_job::Job::try_from(row)?.into()))
}
