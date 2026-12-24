//! Standalone vasya-server binary: env-configured wrapper around the library.
//!
//! Environment:
//!   VASYA_BIND           listen address          (default 127.0.0.1:8787)
//!   VASYA_DATA_DIR       state directory         (default ./vasya-data)
//!   TELEGRAM_API_ID      Telegram api_id         (required for logins)
//!   TELEGRAM_API_HASH    Telegram api_hash       (required for logins)
//!   SESSION_MASTER_KEY   64-hex session key      (required; KMS/secret-manager injected)
//!   AUTH_MODE            "jwt" | "embedded"      (default jwt)
//!   JWT_SECRET           HS256 secret            (required in jwt mode; share with backend/)
//!   VASYA_LOCAL_TOKEN    bearer token            (embedded mode; generated+printed if unset)
//!   VASYA_LINKEDIN_URL   linkedin-automation     (optional, e.g. http://127.0.0.1:8794; embedded mode only)
//!   VASYA_LINKEDIN_TOKEN its bearer token        (LINKEDIN_AUTOMATION_TOKEN of the service, 24+ characters)
//!   VASYA_X_URL, VASYA_X_TOKEN                   the same for x-automation, e.g. http://127.0.0.1:8797
//!   VASYA_INSTAGRAM_URL, VASYA_INSTAGRAM_TOKEN   the same for instagram-automation, e.g. http://127.0.0.1:8799
//!   VASYA_PINTEREST_URL, VASYA_PINTEREST_TOKEN   the same for pinterest-automation, e.g. http://127.0.0.1:8800
//!   VASYA_TIKTOK_URL, VASYA_TIKTOK_TOKEN         the same for tiktok-automation, e.g. http://127.0.0.1:8801
//!   VASYA_THREADS_URL, VASYA_THREADS_TOKEN       the same for threads-automation, e.g. http://127.0.0.1:8798
//!   VASYA_FACEBOOK_URL, VASYA_FACEBOOK_TOKEN     the same for facebook-automation, e.g. http://127.0.0.1:8802
//!   VASYA_YOUTUBE_URL, VASYA_YOUTUBE_TOKEN       the same for youtube-automation, e.g. http://127.0.0.1:8803
//!   VASYA_GOOGLE_CLIENT_ID      "Sign in with Google" for Gmail: OAuth client of type Desktop app
//!   VASYA_GOOGLE_CLIENT_SECRET  its secret       (optional, both or none; embedded mode only)
//!   VASYA_CORS_ORIGIN    allowed browser origin  (optional, e.g. https://vasya.marketmaker.cc)

use std::sync::Arc;

use anyhow::{bail, Context, Result};
use vasya_core::telegram::master_key::EnvKeyProvider;
use vasya_core::TelegramClientManager;
use vasya_server::{build_context, build_router, start_existing_sessions, AuthMode, ServerOptions};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,vasya_server=debug".into()),
        )
        .init();

    let bind = std::env::var("VASYA_BIND").unwrap_or_else(|_| "127.0.0.1:8787".into());
    let data_dir = std::path::PathBuf::from(
        std::env::var("VASYA_DATA_DIR").unwrap_or_else(|_| "./vasya-data".into()),
    );

    let api_id: i32 = std::env::var("TELEGRAM_API_ID")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let api_hash = std::env::var("TELEGRAM_API_HASH").unwrap_or_default();
    if api_id == 0 || api_hash.is_empty() {
        tracing::warn!("TELEGRAM_API_ID / TELEGRAM_API_HASH not set — logins fall back to nothing until an admin sets the global default (PUT /api/v1/admin/telegram/credentials) or each user sets their own (PUT /api/v1/telegram/credentials)");
    }

    let auth = match std::env::var("AUTH_MODE").as_deref() {
        Ok("embedded") => match std::env::var("VASYA_LOCAL_TOKEN") {
            Ok(token) if !token.is_empty() => AuthMode::EmbeddedLocal { token },
            _ => {
                let mode = AuthMode::embedded_with_random_token();
                tracing::info!("Generated ephemeral local API token; configure VASYA_LOCAL_TOKEN for external clients");
                mode
            }
        },
        _ => {
            let secret =
                std::env::var("JWT_SECRET").context("JWT_SECRET is required in jwt auth mode")?;
            if secret.len() < 32 {
                bail!("JWT_SECRET must be at least 32 characters");
            }
            AuthMode::Jwt { secret }
        }
    };

    let sessions_dir = data_dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).context("failed to create sessions dir")?;

    // Fail fast when the master key is missing/malformed: better at boot
    // than on the first login.
    let key_provider = Arc::new(EnvKeyProvider::default_var());
    {
        use vasya_core::telegram::master_key::MasterKeyProvider;
        key_provider
            .get_or_create()
            .context("SESSION_MASTER_KEY check failed")?;
    }

    let manager = Arc::new(TelegramClientManager::with_key_provider(
        sessions_dir,
        api_id,
        api_hash,
        key_provider,
    ));

    let mut options = ServerOptions::new(auth, data_dir);
    options.graphql_playground =
        std::env::var("VASYA_GRAPHQL_PLAYGROUND").is_ok_and(|v| v == "1" || v == "true");

    // Admins (may set the global Telegram credentials). Embedded mode already
    // defaults to the local owner; in JWT mode admins come ONLY from
    // VASYA_ADMIN_USERS (never settable via the API, so users can't escalate).
    if matches!(options.auth, AuthMode::Jwt { .. }) {
        let admins: Vec<String> = std::env::var("VASYA_ADMIN_USERS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if admins.is_empty() {
            tracing::warn!("VASYA_ADMIN_USERS not set — no user can change the global Telegram credentials over the API; set it to a comma-separated list of admin user ids");
        } else {
            tracing::info!(
                count = admins.len(),
                "Admin users loaded from VASYA_ADMIN_USERS"
            );
        }
        options.admins = vasya_server::auth::AdminPolicy::jwt(admins);
    }

    // Optional personal WhatsApp accounts through the separate sidecar program.
    // Both variables must be set; the token must be at least 24 characters.
    if let (Ok(url), Ok(token)) = (
        std::env::var("VASYA_WA_PERSONAL_URL"),
        std::env::var("VASYA_WA_PERSONAL_TOKEN"),
    ) {
        if token.len() >= 24 {
            options.whatsapp_personal = Some((
                std::sync::Arc::new(vasya_channel_whatsapp::HttpBridge::new(&url, &token)),
                token,
            ));
            tracing::warn!("Personal WhatsApp sidecar enabled: linked personal accounts break WhatsApp's terms and can be banned");
        } else {
            tracing::error!("VASYA_WA_PERSONAL_TOKEN must be at least 24 characters; personal WhatsApp stays off");
        }
    }

    // Optional accounts of LinkedIn, X and the like through their separate automation services.
    for network in vasya_channel_automation::NETWORKS {
        let (url_name, token_name) = (network.setting("URL"), network.setting("TOKEN"));
        let (Ok(url), Ok(token)) = (std::env::var(&url_name), std::env::var(&token_name)) else {
            continue;
        };
        let title = network.title;
        if token.len() < 24 {
            tracing::error!("{token_name} must be at least 24 characters; {title} stays off");
            continue;
        }
        match vasya_channel_automation::service::HttpService::new(network, &url, &token) {
            Ok(service) => {
                options.automation.push(service);
                tracing::warn!("{title} enabled: automation breaks its terms and an account can be restricted");
            }
            Err(e) => tracing::error!("{url_name}: {e}; {title} stays off"),
        }
    }

    options.google = vasya_channel_email::GoogleOAuth::from_env().map(Arc::new);

    let ctx = build_context(manager, options)?;

    let loaded = start_existing_sessions(&ctx).await?;
    tracing::info!(count = loaded.len(), "Sessions loaded from disk");
    if let Some(w) = &ctx.whatsapp {
        w.start_personal_sessions().await;
    }
    // Open the gateway of every stored Discord bot, so unanswered messages are tracked
    // without a client being open.
    if let Some(d) = &ctx.discord {
        d.start_all();
    }

    for provider in &ctx.automation {
        provider.start();
    }

    let mut app = build_router(ctx.clone());
    if let Ok(origin) = std::env::var("VASYA_CORS_ORIGIN") {
        let origin = origin
            .parse::<axum::http::HeaderValue>()
            .context("VASYA_CORS_ORIGIN is not a valid origin")?;
        app = app.layer(vasya_server::cors_layer(origin));
    }

    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .with_context(|| format!("failed to bind {bind}"))?;
    tracing::info!(%bind, version = env!("CARGO_PKG_VERSION"), "vasya-server listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // Flush the throttled tail of every open session before exit.
    ctx.manager.flush_all_sessions().await;
    tracing::info!("Sessions flushed, bye");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
