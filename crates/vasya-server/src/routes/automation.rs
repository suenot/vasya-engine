//! Accounts of the networks served by automation packages (human session only, see policy.rs):
//! `/linkedin/accounts`, `/x/accounts` and so on. Reading and sending goes through the generic
//! `/providers/{network}/...` routes. The accounts and their sessions live in the network's own
//! service; the owner signs in in a browser window it opens.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use vasya_channel_automation::{AccountInfo, AutomationProvider, Network, NETWORKS};

use crate::context::ServerContext;
use crate::error::ApiError;
use crate::providers::{ensure_enabled, provider_error};

type Net = Extension<&'static Network>;

/// The same routes for every known network.
pub fn routes() -> Router<Arc<ServerContext>> {
    NETWORKS.iter().fold(Router::new(), |router, network| {
        let accounts = Router::new()
            .route("/accounts", get(list_accounts).post(add_account))
            .route("/accounts/{acc}", delete(delete_account))
            .route("/accounts/{acc}/login", post(sign_in))
            .layer(Extension(network));
        router.nest(&format!("/{}", network.id), accounts)
    })
}

fn provider<'a>(ctx: &'a ServerContext, network: &Network) -> Result<&'a AutomationProvider, ApiError> {
    ctx.automation
        .iter()
        .find(|p| p.network() == network)
        .ok_or_else(|| {
            ApiError::NotImplemented(format!(
                "{} is not set up: {} and {} are missing",
                network.title,
                network.setting("URL"),
                network.setting("TOKEN")
            ))
        })
        .and_then(|p| ensure_enabled(ctx, network.id).map(|_| p.as_ref()))
}

async fn list_accounts(
    State(ctx): State<Arc<ServerContext>>,
    Extension(network): Net,
) -> Result<Json<Vec<AccountInfo>>, ApiError> {
    provider(&ctx, network)?
        .accounts()
        .await
        .map(Json)
        .map_err(provider_error)
}

async fn open_window(
    ctx: &ServerContext,
    network: &Network,
    account: Option<&str>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let account = provider(ctx, network)?
        .sign_in(account)
        .await
        .map_err(provider_error)?;
    Ok(Json(
        serde_json::json!({ "account_id": account, "status": "signing_in" }),
    ))
}

async fn add_account(
    State(ctx): State<Arc<ServerContext>>,
    Extension(network): Net,
) -> Result<Json<serde_json::Value>, ApiError> {
    open_window(&ctx, network, None).await
}

async fn sign_in(
    State(ctx): State<Arc<ServerContext>>,
    Extension(network): Net,
    Path(acc): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    open_window(&ctx, network, Some(&acc)).await
}

async fn delete_account(
    State(ctx): State<Arc<ServerContext>>,
    Extension(network): Net,
    Path(acc): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    provider(&ctx, network)?
        .remove(&acc)
        .await
        .map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}
