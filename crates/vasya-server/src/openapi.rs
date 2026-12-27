//! Machine-readable API contract served at /openapi.json (plan §4.4:
//! agents read the schema themselves).
//!
//! Hand-built for this phase: the surface is still moving and a static
//! document keeps the dependency set lean; switching to utoipa derive once
//! the surface stabilizes is a drop-in change (same route).

use axum::Json;

fn op(summary: &str, tag: &str) -> serde_json::Value {
    serde_json::json!({ "summary": summary, "tags": [tag], "responses": { "200": { "description": "OK" } } })
}

/// An action that goes on after the answer: 202 and not 200.
fn accepted_op(summary: &str, tag: &str) -> serde_json::Value {
    serde_json::json!({ "summary": summary, "tags": [tag], "responses": { "202": { "description": "Accepted" } } })
}

/// Audio-only 1:1 endpoints that a headless server cannot serve: real-time
/// mute/volume drive the desktop VoIP sidecar. Documented 501 (signaling and
/// state are available via the other /calls/* routes).
fn audio_stub_op(summary: &str) -> serde_json::Value {
    serde_json::json!({
        "summary": format!("{summary} (501: call audio is client-side only)"),
        "tags": ["calls"],
        "responses": { "501": { "description": "Audio capture/playback runs on the client (VoIP sidecar), not the server" } }
    })
}

pub async fn openapi_json() -> Json<serde_json::Value> {
    #[allow(unused_mut)]
    let mut paths = serde_json::json!({
        "/api/v1/providers": { "get": op("List providers, enabled state, and capabilities", "providers") },
        "/api/v1/providers/{id}/accounts": { "get": op("List the caller's accounts on an enabled provider", "providers") },
        "/api/v1/providers/{id}/accounts/{acc}/chats": { "get": op("List chats for a provider account; limit and offset are optional", "providers") },
        "/api/v1/providers/{id}/accounts/{acc}/chats/{chat}/messages": { "get": op("Read chat history", "providers"), "post": op("Send a text message: {text, public?}. A provider with the capability `public` publishes it for everyone to read and answers 400 unless `public` is true", "providers") },
        "/api/v1/discord/accounts": {
            "get": op("List the caller's Discord bot accounts; never includes the token (human session only)", "discord"),
            "post": op("Add a Discord bot account by bot token: verified against Discord, stored encrypted per user, gateway opened (human session only)", "discord") },
        "/api/v1/discord/accounts/{acc}": { "delete": op("Remove the caller's Discord bot account (human session only)", "discord") },
        "/api/v1/discord/accounts/{acc}/watch": { "put": op("Set the channels where an unanswered question counts as needing a reply: {\"channels\": [channel ids]} (human session only)", "discord") },
        "/api/v1/providers/discord/accounts/{acc}/inbox": { "get": op("Messages that still wait for an answer from the bot (DM, mention, reply to the bot, unanswered question in a watched channel), newest first; limit is optional", "discord") },
        "/api/v1/email/accounts": {
            "get": op("List the caller's email accounts; never includes the password (human session only)", "email"),
            "post": op("Add an email account: verifies IMAP and SMTP over TLS, stores the config encrypted per user (human session only)", "email") },
        "/api/v1/email/accounts/{acc}": { "delete": op("Remove the caller's email account (human session only)", "email") },
        "/api/v1/email/options": { "get": op("Ways to add an email account besides a password that work on this server: {mail_app, google} (human session only)", "email") },
        "/api/v1/email/mail-app/accounts": {
            "get": op("List the accounts of macOS Mail on the computer of the server; macOS asks its owner to allow it the first time (embedded mode, human session only)", "email"),
            "post": op("Add an account of macOS Mail by its id: {id}. Mail keeps the sign-in, Vasya stores no password (embedded mode, human session only)", "email") },
        "/api/v1/email/google/sign-in": { "post": op("Begin 'Sign in with Google' for Gmail: returns {id, url}, open the url in a browser on the computer of the server (embedded mode, human session only)", "email") },
        "/api/v1/email/google/sign-in/{id}": { "get": op("State of a Google sign-in: waiting, done (with account_id and email) or failed (with error) (human session only)", "email") },
        "/api/v1/email/google/callback": { "get": op("Google sends the browser here after the sign-in (public, one-time state)", "email") },
        "/api/v1/whatsapp/accounts": {
            "get": op("List the caller's WhatsApp accounts (import or cloud); never includes secrets (human session only)", "whatsapp"),
            "post": op("Add a WhatsApp account: kind import (chats from export files) or cloud (official Cloud API number, token verified, stored encrypted) (human session only)", "whatsapp") },
        "/api/v1/whatsapp/accounts/{acc}": { "delete": op("Remove the caller's WhatsApp account and its stored chats (human session only)", "whatsapp") },
        "/api/v1/whatsapp/accounts/{acc}/import": { "post": op("Merge a WhatsApp 'Export chat' text file into the account; re-importing adds only missing messages (human session only)", "whatsapp") },
        "/api/v1/whatsapp/accounts/{acc}/pairing": { "get": op("Pairing state and QR text of a personal WhatsApp account (human session only)", "whatsapp") },
        "/api/v1/whatsapp/personal/ingest/{owner}/{acc}": { "post": op("Personal-account sidecar pushes a received message (shared bearer token, not a user session)", "whatsapp") },
        "/api/v1/whatsapp/webhook/{owner}/{acc}": {
            "get": op("Cloud API subscription handshake (public, verify token)", "whatsapp"),
            "post": op("Cloud API incoming messages (public, X-Hub-Signature-256)", "whatsapp") },
        "/api/v1/providers/{id}/enable": { "post": op("Enable a registered provider (admin, human session only)", "providers") },
        "/api/v1/providers/{id}/disable": { "post": op("Disable a provider for the whole server; sessions are kept (admin, human session only)", "providers") },
        "/api/v1/health": { "get": { "summary": "Health check and server version (no auth): {status, service, version}", "tags": ["meta"],
            "security": [], "responses": { "200": { "description": "OK: {\"status\": \"ok\", \"service\": \"vasya-server\", \"version\": \"<semver>\"}" } } } },
        "/api/v1/events": { "get": op("SSE stream of realtime events (telegram:new-message, chat-loaded, …); ?account= filters to one account", "realtime") },

        "/api/v1/agent-keys": {
            "get": op("List the caller's agent API keys (human sessions only)", "agent-keys"),
            "post": { "summary": "Create a scoped agent API key; the secret is returned once (human sessions only)",
                "tags": ["agent-keys"],
                "requestBody": { "content": { "application/json": { "schema": { "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "scopes": { "type": "array", "items": { "type": "string" },
                            "description": "see GET /agent-keys/scopes" },
                        "accountIds": { "type": "array", "items": { "type": "string" }, "nullable": true,
                            "description": "optional per-account allowlist; omitted/empty = all of the owner's accounts" },
                        "ttlSecs": { "type": "integer", "nullable": true } },
                    "required": ["name", "scopes"] } } } },
                "responses": { "200": { "description": "{id, name, scopes, accountIds, createdAt, expiresAt, secret}" } } }
        },
        "/api/v1/agent-keys/scopes": { "get": op("Valid scopes for agent keys, each with a one-line description ({scope, description})", "agent-keys") },
        "/api/v1/agent-keys/{key_id}": { "delete": op("Revoke an agent key", "agent-keys") },
        "/api/v1/audit": { "get": op("Recent audit entries for mutating calls (?limit=, human sessions only)", "agent-keys") },

        "/api/v1/telegram/credentials": {
            "get": op("The caller's effective Telegram credentials status {configured, source: user|global|none, apiId?, apiHashMasked?, isAdmin}", "telegram-auth"),
            "put": { "summary": "Set the CALLER's own api_id/api_hash (opt-in; logins then use them, else fall back to the global default). Human sessions only.", "tags": ["telegram-auth"],
                "requestBody": { "content": { "application/json": { "schema": { "type": "object",
                    "properties": { "apiId": { "type": "integer" }, "apiHash": { "type": "string" } },
                    "required": ["apiId", "apiHash"] } } } },
                "responses": { "200": { "description": "Effective credentials status" } } },
            "delete": op("Clear the caller's own credentials (fall back to the global default). Human sessions only.", "telegram-auth")
        },
        "/api/v1/admin/telegram/credentials": {
            "put": { "summary": "Set the server-global default api_id/api_hash. ADMIN + human only (agent keys are rejected).", "tags": ["telegram-auth"],
                "requestBody": { "content": { "application/json": { "schema": { "type": "object",
                    "properties": { "apiId": { "type": "integer" }, "apiHash": { "type": "string" } },
                    "required": ["apiId", "apiHash"] } } } },
                "responses": { "200": { "description": "Effective credentials status" }, "403": { "description": "Not an admin" } } }
        },
        "/api/v1/telegram/login/code": { "post": { "summary": "Request a Telegram login code (starts a new account login)",
            "tags": ["telegram-auth"],
            "requestBody": { "content": { "application/json": { "schema": { "type": "object",
                "properties": { "phone": { "type": "string" } }, "required": ["phone"] } } } },
            "responses": { "200": { "description": "accountId + phone; next call /telegram/login/verify" } } } },
        "/api/v1/telegram/login/qr": { "post": {
            "summary": "Start Telegram QR login; show URL as QR and poll until authorized or 2FA required",
            "tags": ["telegram-auth"],
            "responses": { "200": { "description": "{accountId, url, expiresAt}; URL is a short-lived tg://login credential" } } } },
        "/api/v1/telegram/login/qr/poll": { "post": {
            "summary": "Check QR login; a pending response may contain a refreshed URL",
            "tags": ["telegram-auth"],
            "requestBody": { "content": { "application/json": { "schema": { "type": "object",
                "properties": { "accountId": { "type": "string" } }, "required": ["accountId"] } } } },
            "responses": { "200": { "description": "{status: pending, url, expiresAt}, {status: password_required}, or {status: authorized, user}" } } } },
        "/api/v1/telegram/login/qr/password": { "post": {
            "summary": "Complete QR login with Telegram 2FA password",
            "tags": ["telegram-auth"],
            "requestBody": { "content": { "application/json": { "schema": { "type": "object",
                "properties": { "accountId": { "type": "string" }, "password": { "type": "string" } },
                "required": ["accountId", "password"] } } } },
            "responses": { "200": { "description": "{status: authorized, user}" }, "400": { "description": "Incorrect 2FA password" } } } },
        "/api/v1/telegram/login/qr/cancel": { "post": {
            "summary": "Cancel a pending QR login and remove its session",
            "tags": ["telegram-auth"],
            "requestBody": { "content": { "application/json": { "schema": { "type": "object",
                "properties": { "accountId": { "type": "string" } }, "required": ["accountId"] } } } },
            "responses": { "204": { "description": "QR login cancelled" } } } },
        "/api/v1/telegram/login/verify": { "post": { "summary": "Verify the login code",
            "tags": ["telegram-auth"],
            "requestBody": { "content": { "application/json": { "schema": { "type": "object",
                "properties": { "accountId": { "type": "string" }, "code": { "type": "string" } },
                "required": ["accountId", "code"] } } } },
            "responses": { "200": { "description": "{status: authorized, user} or {status: password_required}" } } } },
        "/api/v1/telegram/login/password": { "post": { "summary": "Complete login with the 2FA password",
            "tags": ["telegram-auth"],
            "requestBody": { "content": { "application/json": { "schema": { "type": "object",
                "properties": { "accountId": { "type": "string" }, "password": { "type": "string" } },
                "required": ["accountId", "password"] } } } },
            "responses": { "200": { "description": "{status: authorized, user}" } } } },

        "/api/v1/accounts": { "get": op("List the caller's telegram accounts [{accountId, connected, phone, userId?, firstName?, lastName?, username?}]; who the account is comes only while it is connected", "accounts") },
        "/api/v1/accounts/{acc}": { "delete": op("Logout: disconnect, delete the session and release ownership", "accounts") },
        "/api/v1/accounts/{acc}/avatar": { "get": op("Own profile photo (image bytes)", "accounts") },

        "/api/v1/accounts/{acc}/chats": { "get": op("List chats; ?source=live forces a fresh dialog iteration (default serves the cache)", "chats") },
        "/api/v1/accounts/{acc}/chats/load": { "post": op("Start progressive chat loading; emits chat-loaded / chats-loading-complete events (202)", "chats") },
        "/api/v1/accounts/{acc}/chats/{chat_id}": { "delete": op("Delete history and leave the chat", "chats") },
        "/api/v1/accounts/{acc}/groups": { "post": op("Create a basic group {title, userIds}", "chats") },
        "/api/v1/accounts/{acc}/channels": { "post": op("Create a channel or megagroup {title, about, isMegagroup}", "chats") },
        "/api/v1/accounts/{acc}/contacts": { "get": op("User-type chats (contacts)", "chats") },
        "/api/v1/accounts/{acc}/chats/{chat_id}/photo": { "get": op("Chat profile photo (image bytes, disk-cached)", "chats") },
        "/api/v1/accounts/{acc}/chats/{chat_id}/photos": { "get": op("All profile photos: downloads to cache, returns URLs", "chats") },
        "/api/v1/accounts/{acc}/chats/{chat_id}/photos/{index}": { "get": op("One cached profile photo (image bytes)", "chats") },

        "/api/v1/accounts/{acc}/chats/{chat_id}/messages": {
            "get": op("Messages; query: offset_id, limit (default 50), topic_id for forum topics", "messages"),
            "post": op("Send a text message {text, topicId?}", "messages")
        },
        "/api/v1/accounts/{acc}/chats/{chat_id}/media": { "post": {
            "summary": "Send media: raw file bytes in the body; metadata in x-file-name (percent-encoded), x-mime-type, x-caption (percent-encoded) headers",
            "tags": ["messages"],
            "requestBody": { "content": { "application/octet-stream": { "schema": { "type": "string", "format": "binary" } } } },
            "responses": { "200": { "description": "The sent message" } } } },
        "/api/v1/accounts/{acc}/messages/forward": { "post": op("Forward messages {fromChatId, toChatId, messageIds}", "messages") },
        "/api/v1/accounts/{acc}/chats/{chat_id}/read": { "post": op("Mark messages read up to {maxId}", "messages") },
        "/api/v1/accounts/{acc}/chats/{chat_id}/messages/{message_id}/media": { "get": op("Download message media (file bytes)", "messages") },

        "/api/v1/accounts/{acc}/chats/{chat_id}/messages/search": { "get": op("Search within a chat; query: q, limit", "search") },
        "/api/v1/accounts/{acc}/search": { "get": op("Global search for users/groups/channels; query: q, limit", "search") },
        "/api/v1/accounts/{acc}/messages/search": { "get": op("Search messages across all chats; query: q, limit", "search") },

        "/api/v1/accounts/{acc}/chats/{chat_id}/topics": { "get": op("Forum topics of a supergroup", "topics") },

        "/api/v1/accounts/{acc}/folders": {
            "get": op("List UI folders", "folders"),
            "post": op("Create or update a folder", "folders")
        },
        "/api/v1/accounts/{acc}/folders/{folder_id}": { "delete": op("Delete a folder", "folders") },
        "/api/v1/accounts/{acc}/tabs": {
            "get": op("List UI tabs", "folders"),
            "put": op("Replace UI tabs", "folders")
        },

        "/api/v1/accounts/{acc}/calls/request": { "post": op("Request a 1:1 call {userId, isVideo?} — signaling only (DH + phone.requestCall)", "calls") },
        "/api/v1/accounts/{acc}/calls/accept": { "post": op("Accept an incoming 1:1 call {callId}", "calls") },
        "/api/v1/accounts/{acc}/calls/confirm": { "post": op("Confirm a 1:1 call after DH exchange {callId, gB}", "calls") },
        "/api/v1/accounts/{acc}/calls/discard": { "post": op("Discard a 1:1 call {callId, reason?} (204)", "calls") },
        "/api/v1/accounts/{acc}/calls/volume": { "post": audio_stub_op("Set 1:1 call volume") },
        "/api/v1/accounts/{acc}/calls/mute": { "post": audio_stub_op("Toggle 1:1 call mute") },
        "/api/v1/accounts/{acc}/group-calls": { "post": op("Create a group call {chatId, title?}", "calls") },
        "/api/v1/accounts/{acc}/group-calls/join": { "post": op("Join a group call {callId, accessHash, chatId, muted?}", "calls") },
        "/api/v1/accounts/{acc}/group-calls/leave": { "post": op("Leave a group call {callId} (204)", "calls") },
        "/api/v1/accounts/{acc}/group-calls/participants": { "get": op("List group call participants; query: callId, accessHash", "calls") },
        "/api/v1/accounts/{acc}/group-calls/mute": { "post": op("Mute/unmute self in a group call {callId, muted} (204)", "calls") },
        "/api/v1/accounts/{acc}/chats/{chat_id}/messages/{message_id}": { "put": { "summary": "Edit own message {text} (204; scope messages:edit)", "tags": ["messages"],
            "requestBody": { "required": true, "content": { "application/json": { "schema": { "type": "object", "required": ["text"], "properties": { "text": { "type": "string" } } } } } },
            "responses": { "204": { "description": "Edited" } } } },
        "/api/v1/accounts/{acc}/chats/{chat_id}/messages/delete": { "post": { "summary": "Delete 1-100 messages {messageIds} for everyone where allowed (scope messages:delete); returns {deleted}", "tags": ["messages"],
            "requestBody": { "required": true, "content": { "application/json": { "schema": { "type": "object", "required": ["messageIds"], "properties": { "messageIds": { "type": "array", "items": { "type": "integer" } } } } } } },
            "responses": { "200": { "description": "{deleted}" } } } },
        "/api/v1/accounts/{acc}/chats/{chat_id}/messages/{message_id}/pin": {
            "post": op("Pin a message (204; scope messages:edit)", "messages"),
            "delete": op("Unpin a message (204; scope messages:edit)", "messages")
        },
        "/api/v1/accounts/{acc}/chats/{chat_id}/messages/{message_id}/press": { "post": { "summary": "Press an inline button of a bot's message, by {text} or by {row, column} from 0 (scope messages:send). Returns {answered, message?, alert, url?}; answered is false when the bot got the press but did not confirm it in time", "tags": ["messages"],
            "requestBody": { "required": true, "content": { "application/json": { "schema": { "type": "object", "properties": { "text": { "type": "string" }, "row": { "type": "integer", "minimum": 0 }, "column": { "type": "integer", "minimum": 0 } } } } } },
            "responses": { "200": { "description": "{answered, message?, alert, url?}" }, "404": { "description": "No such message or button" } } } },
        "/api/v1/ui/rail": {
            "get": op("Human session only. The caller's left rail {revision, layout[], pageHints}: the order of accounts and agent pages and their folders. Revision 0: nothing saved yet", "ui"),
            "put": op("Human session only. Save the rail {layout: [{kind: account, id} | {kind: folder, id, name, color, open, accounts[]}], pageHints}; returns it with the new revision. The caller's open apps get the SSE event rail:changed {revision}", "ui")
        },
        "/api/v1/translation/settings": {
            "get": op("Human session only. Translation settings {base_url, model, api_key_set}; credentials are never returned", "translation"),
            "put": { "summary": "Human session only. Save encrypted per-user provider settings. Omit api_key to preserve; empty string clears",
                "tags": ["translation"],
                "requestBody": { "required": true, "content": { "application/json": { "schema": {
                    "type": "object", "required": ["base_url", "model"], "properties": {
                        "base_url": { "type": "string", "description": "HTTPS API base URL, e.g. https://provider.example/v1; HTTP allowed only for loopback" },
                        "model": { "type": "string" }, "api_key": { "type": "string", "writeOnly": true }
                    } } } } },
                "responses": { "200": { "description": "{base_url, model, api_key_set}" } } }
        },
        "/api/v1/translation/presets": { "get": op("Human session only. Ready-made provider setups (OpenRouter, Anthropic, OpenAI); the key is always the user's own", "translation") },
        "/api/v1/translation/profiles": { "post": { "summary": "Human session only. Save a provider profile {name, kind: openai|anthropic, base_url, model, api_key?}; the first one becomes active; returns the settings with every profile (keys never returned)",
            "tags": ["translation"], "responses": { "200": { "description": "{base_url, model, api_key_set, kind, active, profiles[]}" } } } },
        "/api/v1/translation/profiles/{id}": {
            "put": op("Human session only. Change a profile; omit api_key to keep it, empty string clears", "translation"),
            "delete": op("Human session only. Delete a profile; the active one falls back to the first remaining", "translation")
        },
        "/api/v1/translation/profiles/{id}/activate": { "post": op("Human session only. Make a profile the active one", "translation") },
        "/api/v1/translation/translate": { "post": {
            "summary": "Human session only. Translate using the configured provider. Input up to 32 KiB; failures never return original text as a translation",
            "tags": ["translation"],
            "requestBody": { "required": true, "content": { "application/json": { "schema": {
                "type": "object", "required": ["text", "targetLanguage"], "properties": {
                    "text": { "type": "string" }, "targetLanguage": { "type": "string" },
                    "profileId": { "type": "string", "description": "Saved profile id; omit for the active one" }
                } } } } },
            "responses": { "200": { "description": "{text}" }, "400": { "description": "Invalid input, unavailable settings, or provider failure" } }
        } },
        "/api/v1/stt/settings": {
            "get": op("STT settings for the caller; the Deepgram key is never returned (masked preview only)", "stt"),
            "put": { "summary": "Update STT settings {provider?, deepgramApiKey?, whisperModel?, language?} — key is write-only; empty string clears it",
                "tags": ["stt"],
                "requestBody": { "content": { "application/json": { "schema": { "type": "object",
                    "properties": {
                        "provider": { "type": "string", "enum": ["deepgram", "local_whisper"] },
                        "deepgramApiKey": { "type": "string", "description": "write-only; empty string clears" },
                        "whisperModel": { "type": "string" },
                        "language": { "type": "string" } } } } } },
                "responses": { "200": { "description": "Updated settings (key masked)" } } }
        },
        "/api/v1/stt/transcribe": { "post": {
            "summary": "Transcribe audio (cloud Deepgram). Either raw audio bytes in the body (optional x-language header), or application/json {accountId, chatId, messageId, language?} to fetch and transcribe a Telegram voice message",
            "tags": ["stt"],
            "requestBody": { "content": {
                "application/octet-stream": { "schema": { "type": "string", "format": "binary" } },
                "application/json": { "schema": { "type": "object",
                    "properties": {
                        "accountId": { "type": "string" },
                        "chatId": { "type": "integer" },
                        "messageId": { "type": "integer" },
                        "language": { "type": "string" } },
                    "required": ["accountId", "chatId", "messageId"] } } } },
            "responses": { "200": { "description": "{text, language?}" } } } },
        "/api/v1/stt/models/download": { "post": op("Download a Whisper model (desktop-only; returns a structured 'unavailable on server' response)", "stt") },
        "/api/v1/stt/models": { "get": op("Whisper model status (local Whisper is desktop-only on the server)", "stt") },
        "/api/v1/storage-mode": {
            "get": op("Get the server's storage mode (always fixed server-side; {mode, configurable:false, reason})", "meta"),
            "put": op("Set storage mode — rejected with 400: the server's storage is fixed; the local/remote toggle is desktop-only", "meta")
        },
    });

    #[cfg(feature = "automation")]
    for network in vasya_channel_automation::NETWORKS {
        let (id, title, program) = (network.id, network.title, network.program());
        paths[format!("/api/v1/{id}/accounts")] = serde_json::json!({
            "get": op(&format!("List the {title} accounts of the {program} service with their status: signing_in, starting, ready, signed_out or error (human session only)"), id),
            "post": op(&format!("Open a {title} sign-in window on the computer where the service runs, for a new account; answers at once with its id (human session only)"), id) });
        paths[format!("/api/v1/{id}/accounts/{{acc}}")] = serde_json::json!({
            "delete": op(&format!("Remove the {title} account and its saved session (human session only)"), id) });
        paths[format!("/api/v1/{id}/accounts/{{acc}}/login")] = serde_json::json!({
            "post": op("Open the sign-in window again for a signed-out account (human session only)", id) });
        paths[format!("/api/v1/{id}/publishing")] = serde_json::json!({
            "get": op(&format!("What can be published on {title}: {{publishing: {{kinds, max_text, audiences, ai_label, daily_posts}} | null}} (human session only)"), id) });
        paths[format!("/api/v1/{id}/accounts/{{acc}}/posts")] = serde_json::json!({
            "get": op(&format!("Posts published on {title} through this service, newest first, with their states (human session only)"), id),
            "post": accepted_op("Publish a post; needs ?public=true. multipart/form-data: first the part 'post' with JSON {request_id, text, audience, ai_generated}, then the files as parts named 'media'. Answers 202 at once; the same request_id is never published twice (human session only)", id) });
        paths[format!("/api/v1/{id}/accounts/{{acc}}/posts/{{request_id}}")] = serde_json::json!({
            "get": op("State of one post: preparing, submitting, published, failed or uncertain, with its url or error (human session only)", id) });
    }

    Json(serde_json::json!({
        "openapi": "3.0.3",
        "info": {
            "title": "vasya-api",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Telegram session host. REST parity with the desktop command surface; realtime via SSE (/events) and GraphQL subscriptions (/graphql/ws). All endpoints except /health, /openapi.json and /graphql/sdl require `Authorization: Bearer <token>` — a user JWT (standalone), the local token (embedded), or a scoped agent key (`vk_...`). Mutating routes accept an `Idempotency-Key` header: repeated requests with the same key replay the first response (marked with `Idempotency-Replayed: true`). Mutations are rate-limited per account (and stricter per agent key); 429 responses carry Retry-After."
        },
        "components": {
            "securitySchemes": {
                "bearerAuth": { "type": "http", "scheme": "bearer" }
            }
        },
        "security": [ { "bearerAuth": [] } ],
        "paths": paths
    }))
}
