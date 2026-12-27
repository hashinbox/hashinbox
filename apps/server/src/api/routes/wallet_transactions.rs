//! A send from a wallet (`POST /api/org/wallets/{id}/transactions`, one payment,
//! a queued job).

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa_axum::routes;

use crate::models::Session;

use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{organization::OrgId, wallet::WalletId},
    usecase::wallets::{self, Transfer},
};
use error::Error;

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(send));
    });
}

/// The wallet a send is from.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, IntoParams)]
#[into_params(parameter_in = Path)]
struct WalletPath {
    /// `{chain}.{network}.{address}`.
    id: String,
}

/// The default asset.
fn native() -> String {
    "native".to_owned()
}

/// `POST /api/org/wallets/{id}/transactions` body: one payment from the path's
/// wallet in one asset.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, utoipa::ToSchema)]
#[schema(as = Send)]
#[serde(deny_unknown_fields)]
struct SendRequest {
    /// An asset id of the wallet's network; default `native`.
    #[serde(default = "native")]
    asset: String,
    /// Recipient address text, as the wallet's chain writes it.
    destination: String,
    /// Exact positive decimal in display units.
    amount: String,
    /// How fast it should land; each chain prices it its own way. Default
    /// `normal`.
    #[serde(default)]
    fee: Fee,
}

/// How fast a payment should land: `low`, `normal` and `high` pay the
/// network's rate now with its tip × 0.5, 1 or 2 (Ethereum's priority fee,
/// Bitcoin's rate above the mempool minimum, Solana's priority price); the
/// base part (Ethereum's base fee, Bitcoin's mempool minimum) is the
/// network's, so `low` is never below what nodes accept.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = FeeLevel)]
enum Fee {
    Low,
    #[default]
    Normal,
    High,
}

impl From<Fee> for base::FeeLevel {
    fn from(fee: Fee) -> Self {
        match fee {
            Fee::Low => Self::Low,
            Fee::Normal => Self::Normal,
            Fee::High => Self::High,
        }
    }
}

/// An enqueued send.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, utoipa::ToSchema)]
#[schema(as = SendAccepted)]
struct SendResponse {
    /// The send job; `GET /api/org/jobs/{id}` reports it.
    job: String,
}

#[scope::utoipa(
    post,
    path = "/api/org/wallets/{id}/transactions",
    operation_id = "wallet_payment_send",
    summary = "Enqueue a payment from a wallet",
    description = "Enqueues one send job of `asset` from the keyed wallet: one payment, signed \
        as one transaction and broadcast. Several payments are several requests; a wallet's \
        sends run one at a time, in order, and each fails on its own. A 202 response means \
        queued, not submitted: `GET /api/org/jobs/{id}` reports the outcome. Indexing records the \
        transaction once it is mined, for the assets the wallet is watched in. A watch-only \
        wallet answers 422, as does a wallet whose index of `asset` (and, for a token, of \
        `native`, which pays the fee) is missing: there is no balance to check. A paused \
        index still sends, and its transaction is recorded once mined.",
    params(WalletPath),
    request_body = SendRequest,
    responses(
        (status = 202, description = "Send queued", body = SendResponse),
        (status = 400, description = "Malformed body, wallet ID, amount, or destination",
            body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network or asset is not configured", body = Error),
        (status = 422, description = "A watch-only or unknown wallet, or a sender index \
            missing", body = Error),
        (status = 503, description = "The queue or store is unavailable", body = Error)
    ),
    tag = "transactions"
)]
async fn send(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<WalletPath>,
    request: Result<Json<SendRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<SendResponse>), Error> {
    scope::require!(
        session,
        "com.hashinbox.org.wallets[{id}].transactions",
        id = path.id
    );
    let Json(request) = request?;
    let id = WalletId::parse(&path.id)?;
    let transfer = Transfer {
        destination: request.destination,
        amount: request.amount,
        fee: request.fee.into(),
    };
    let (container, queue) = (&*state.containers.get(&org).await?, &state.queue);
    let job = dsql::with_conn(&state.db, async |c| {
        wallets::send(container, c, queue, &org, &id, &request.asset, transfer).await
    })
    .await?;
    let job = job.to_string();
    Ok((StatusCode::ACCEPTED, Json(SendResponse { job })))
}
