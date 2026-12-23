//! Realtime event stream over SSE.
//!
//! This is the minimal HTTP face of the in-process event bus (the bus
//! itself is `ServerContext::events`; GraphQL subscriptions in task #5
//! consume the same bus). Events are filtered to accounts the caller
//! owns; `?account=<id>` narrows to one account.

use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::Extension;
use serde::Deserialize;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};

use crate::agent_keys::AgentIdentity;
use crate::auth::{UserId, LOCAL_USER_ID};
use crate::context::ServerContext;
use crate::error::ApiError;
use crate::routes::rail;

#[derive(Deserialize)]
pub struct EventsQuery {
    pub account: Option<String>,
}

pub async fn sse_events(
    State(ctx): State<Arc<ServerContext>>,
    user: Extension<UserId>,
    agent: Option<Extension<AgentIdentity>>,
    Query(filter): Query<EventsQuery>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let user_id = user.0 .0.clone();
    let agent = agent.map(|Extension(a)| a);

    // The path-based allowlist gate in policy.rs only matches /accounts/{acc}/…,
    // so `/events` slips past it; enforce the agent's per-account allowlist here
    // (mirroring GraphQL subscriptions and the STT body handler). Reject an
    // explicit ?account= the key isn't allowed to reach.
    if let (Some(agent), Some(want)) = (&agent, &filter.account) {
        if !agent.allows_account(want) {
            return Err(ApiError::Forbidden("account not in key allowlist".into()));
        }
    }

    let rx = ctx.events.subscribe();
    let host = ctx.clone();

    let stream = BroadcastStream::new(rx)
        .then(move |item| {
            let ctx = host.clone();
            let user_id = user_id.clone();
            let agent = agent.clone();
            let want = filter.account.clone();
            async move {
                let event = match item {
                    Ok(event) => event,
                    // Ask consumers to resynchronize after an event gap. No account data is exposed.
                    Err(_) => {
                        return Some(Ok(SseEvent::default().event("native:resync").data("{}")))
                    }
                };

                // The rail layout belongs to a user, not to an account: that user's
                // own apps hear about it, agent keys and account filters do not.
                if event.name == rail::EVENT {
                    let owner = event.payload.get("userId").and_then(|v| v.as_str());
                    if agent.is_some() || want.is_some() || owner != Some(user_id.as_str()) {
                        return None;
                    }
                    let revision = serde_json::json!({ "revision": event.payload["revision"] });
                    let sse = SseEvent::default()
                        .event(event.name)
                        .json_data(revision)
                        .ok()?;
                    return Some(Ok(sse));
                }

                let account = event
                    .payload
                    .get("accountId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                // Telegram events carry no provider id; other messengers name theirs.
                let provider = event
                    .payload
                    .get("provider")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                // Per-user isolation: only events for accounts the caller owns, and —
                // for agent keys — only accounts within the key's allowlist (an agent
                // with no ?account filter must still not receive excluded accounts).
                // Events without accountId go to the embedded local user only.
                let allowed = match (&account, &provider) {
                    (Some(acc), Some(provider)) => {
                        owns_on_provider(&ctx, &user_id, provider, acc).await
                            && agent.as_ref().map_or(true, |a| a.allows_account(acc))
                    }
                    (Some(acc), None) => {
                        ctx.accounts.is_owner(&user_id, acc)
                            && agent.as_ref().map_or(true, |a| a.allows_account(acc))
                    }
                    (None, _) => user_id == LOCAL_USER_ID,
                };
                if !allowed {
                    return None;
                }

                if let Some(want) = &want {
                    if account.as_deref() != Some(want.as_str()) {
                        return None;
                    }
                }

                let mut payload = event.payload;
                if provider.is_none() && account.is_some() {
                    if let Some(object) = payload.as_object_mut() {
                        object.insert("provider".into(), "telegram".into());
                    }
                }
                let sse = SseEvent::default()
                    .event(event.name)
                    .json_data(payload)
                    .ok()?;
                Some(Ok(sse))
            }
        })
        .filter_map(|item| item);

    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// Whether `user` owns `account` on a non-Telegram provider (asked of the provider itself).
async fn owns_on_provider(ctx: &ServerContext, user: &str, provider: &str, account: &str) -> bool {
    let Ok(provider) = ctx.providers.get(provider) else {
        return false;
    };
    provider
        .list_accounts(&vasya_channel::Caller::new(user))
        .await
        .map(|list| list.iter().any(|a| a.0 == account))
        .unwrap_or(false)
}
