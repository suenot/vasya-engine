//! Email account management (human session only, see policy.rs). Reading and
//! sending mail goes through the generic `/providers/email/...` routes.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap};
use axum::response::{Html, IntoResponse};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use vasya_channel_email::{AccountInfo, MailAuth, MailConfig, SignInState};

use crate::auth::UserId;
use crate::context::ServerContext;
use crate::error::ApiError;
use crate::providers::{ensure_enabled, provider_error};

const ID: &str = "email";

#[derive(Deserialize)]
pub struct AddAccount {
    pub email: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for AddAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddAccount")
            .field("email", &self.email)
            .finish_non_exhaustive()
    }
}

fn provider(ctx: &ServerContext) -> Result<&Arc<vasya_channel_email::EmailProvider>, ApiError> {
    ensure_enabled(ctx, ID)?;
    ctx.email
        .as_ref()
        .ok_or_else(|| ApiError::NotImplemented("email provider is not available".into()))
}

pub async fn add_account(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Json(req): Json<AddAccount>,
) -> Result<Json<AccountInfo>, ApiError> {
    let config = MailConfig {
        email: req.email.trim().to_lowercase(),
        imap_host: req.imap_host.trim().to_string(),
        imap_port: req.imap_port,
        smtp_host: req.smtp_host.trim().to_string(),
        smtp_port: req.smtp_port,
        username: req.username,
        password: req.password,
        auth: MailAuth::Password,
    };
    provider(&ctx)?
        .add(&user.0, config)
        .await
        .map(Json)
        .map_err(provider_error)
}

pub async fn list_accounts(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
) -> Result<Json<Vec<AccountInfo>>, ApiError> {
    provider(&ctx)?
        .accounts(&user.0)
        .map(Json)
        .map_err(provider_error)
}

pub async fn delete_account(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(acc): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    provider(&ctx)?
        .remove(&user.0, &acc)
        .map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Ways to add an account besides a password that work on this server.
#[derive(Serialize)]
pub struct Options {
    pub mail_app: bool,
    pub google: bool,
}

pub async fn options(State(ctx): State<Arc<ServerContext>>) -> Result<Json<Options>, ApiError> {
    let email = provider(&ctx)?;
    Ok(Json(Options {
        mail_app: email.has_mail_app(),
        google: email.has_google(),
    }))
}

#[derive(Serialize)]
pub struct MailAppAccount {
    pub id: String,
    pub name: String,
    pub email: String,
    /// Already added to Vasya, in any way.
    pub connected: bool,
}

/// Accounts of macOS Mail on the computer of the server. The first call makes macOS ask the
/// owner to allow it, and waits for the answer.
pub async fn mail_app_accounts(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
) -> Result<Json<Vec<MailAppAccount>>, ApiError> {
    let email = provider(&ctx)?;
    let found = email.mail_app_accounts().await.map_err(provider_error)?;
    let known = email.accounts(&user.0).map_err(provider_error)?;
    Ok(Json(
        found
            .into_iter()
            .map(|a| MailAppAccount {
                connected: known.iter().any(|k| k.email == a.email),
                id: a.id,
                name: a.name,
                email: a.email,
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
pub struct AddMailApp {
    pub id: String,
}

pub async fn add_mail_app(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Json(req): Json<AddMailApp>,
) -> Result<Json<AccountInfo>, ApiError> {
    provider(&ctx)?
        .add_mail_app(&user.0, &req.id)
        .await
        .map(Json)
        .map_err(provider_error)
}

/// The loopback address Google sends the browser back to: the port this request came to.
fn google_redirect(headers: &HeaderMap) -> Result<String, ApiError> {
    headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.rsplit_once(':'))
        .filter(|(host, _)| ["127.0.0.1", "localhost", "[::1]"].contains(host))
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .map(|port| format!("http://127.0.0.1:{port}/api/v1/email/google/callback"))
        .ok_or_else(|| {
            ApiError::BadRequest(
                "Sign in with Google works only on the computer where Vasya runs".into(),
            )
        })
}

pub async fn google_start(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let email = provider(&ctx)?;
    let redirect = google_redirect(&headers)?;
    let (id, url) = email
        .google_start(&user.0, &redirect)
        .map_err(provider_error)?;
    Ok(Json(serde_json::json!({ "id": id, "url": url })))
}

pub async fn google_state(
    State(ctx): State<Arc<ServerContext>>,
    Extension(user): Extension<UserId>,
    Path(id): Path<String>,
) -> Result<Json<SignInState>, ApiError> {
    provider(&ctx)?
        .google_state(&user.0, &id)
        .map(Json)
        .map_err(provider_error)
}

#[derive(Deserialize)]
pub struct GoogleAnswer {
    #[serde(default)]
    state: String,
    code: Option<String>,
    error: Option<String>,
}

/// Google sends the owner's browser here, without a bearer token. The random one-time `state`
/// ties it to the sign-in that a signed-in user started.
pub async fn google_callback(
    State(ctx): State<Arc<ServerContext>>,
    Query(q): Query<GoogleAnswer>,
) -> Result<impl IntoResponse, ApiError> {
    let answer = match (&q.code, &q.error) {
        (Some(code), None) => Ok(code.as_str()),
        (_, error) => Err(error.as_deref().unwrap_or_default()),
    };
    let result = provider(&ctx)?.google_finish(&q.state, answer).await;
    let (title, text) = match result {
        Ok(SignInState::Done { email, .. }) => (
            "Gmail is connected",
            format!("{email} is in Vasya now. You can close this page."),
        ),
        Ok(SignInState::Failed { error }) => ("Gmail is not connected", error),
        _ => (
            "This sign-in is over",
            "Go back to Vasya and start again.".to_string(),
        ),
    };
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let page = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width\"><title>{title}</title>\
         <style>:root{{color-scheme:light dark}}body{{font:16px/1.5 system-ui;max-width:28rem;\
         margin:20vh auto;padding:0 1.5rem}}h1{{font-size:1.4rem}}</style>\
         <h1>{title}</h1><p>{escaped}</p></html>"
    );
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            // The address of this page has the one-time code in it.
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
            ),
        ],
        Html(page),
    ))
}
