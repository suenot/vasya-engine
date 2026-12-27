//! Accounts of the networks served by automation packages (human session only, see policy.rs):
//! `/linkedin/accounts`, `/x/accounts` and so on. Reading and sending goes through the generic
//! `/providers/{network}/...` routes. The accounts and their sessions live in the network's own
//! service; the owner signs in in a browser window it opens.
//!
//! Posts are published here too, for the same reason: an agent key cannot reach these routes, so
//! only a person publishes.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use vasya_channel_automation::{
    AccountInfo, AutomationProvider, Body as Upload, Network, NETWORKS,
};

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
            .route("/publishing", get(publishing))
            .route("/accounts/{acc}/posts", get(list_posts).post(publish))
            .route("/accounts/{acc}/posts/{request}", get(get_post))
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

async fn publishing(
    State(ctx): State<Arc<ServerContext>>,
    Extension(network): Net,
) -> Result<Json<serde_json::Value>, ApiError> {
    let found = provider(&ctx, network)?
        .publishing()
        .await
        .map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "publishing": found })))
}

#[derive(serde::Deserialize)]
struct PublishQuery {
    #[serde(default)]
    public: bool,
}

/// The form goes to the service as it comes: a video is never held in memory, and the service
/// checks its type and size.
async fn publish(
    State(ctx): State<Arc<ServerContext>>,
    Extension(network): Net,
    Path(acc): Path<String>,
    Query(query): Query<PublishQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let provider = provider(&ctx, network)?;
    if !query.public {
        return Err(ApiError::BadRequest(format!(
            "A post on {} is published for other people to see; add ?public=true to confirm",
            network.title
        )));
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|v| {
            let media_type = v.split(';').next().unwrap_or_default().trim();
            media_type.eq_ignore_ascii_case("multipart/form-data")
        })
        .ok_or_else(|| ApiError::BadRequest("Send the post as multipart/form-data".into()))?;
    let body = Upload::wrap_stream(body.into_data_stream());
    let post = provider
        .publish(&acc, content_type, body)
        .await
        .map_err(provider_error)?;
    Ok((StatusCode::ACCEPTED, Json(post)))
}

#[derive(serde::Deserialize)]
struct PostsQuery {
    limit: Option<usize>,
}

async fn list_posts(
    State(ctx): State<Arc<ServerContext>>,
    Extension(network): Net,
    Path(acc): Path<String>,
    Query(query): Query<PostsQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let posts = provider(&ctx, network)?
        .posts(&acc, query.limit.unwrap_or(20).clamp(1, 100))
        .await
        .map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "posts": posts })))
}

async fn get_post(
    State(ctx): State<Arc<ServerContext>>,
    Extension(network): Net,
    Path((acc, request)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    provider(&ctx, network)?
        .post(&acc, &request)
        .await
        .map(Json)
        .map_err(provider_error)
}
