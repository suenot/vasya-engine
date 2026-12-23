//! "Sign in with Google" for Gmail: the OAuth flow for installed apps (PKCE, the answer comes to
//! a loopback address) and access tokens for IMAP and SMTP (XOAUTH2). Vasya never sees the
//! Google password; the account keeps a refresh token.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;
use sha2::{Digest, Sha256};

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// The only scope Gmail accepts for IMAP and SMTP.
const MAIL_SCOPE: &str = "https://mail.google.com/";
const TIMEOUT: Duration = Duration::from_secs(20);
/// How long the owner has to finish in the browser.
const SIGN_IN_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_PENDING: usize = 16;
/// A token this close to its end is replaced before use.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

pub struct GoogleOAuth {
    client_id: String,
    client_secret: String,
    token_url: String,
    http: reqwest::Client,
    sign_ins: Mutex<HashMap<String, SignIn>>,
    /// Access tokens by refresh token.
    access: Mutex<HashMap<String, (String, Instant)>>,
}

struct SignIn {
    user: String,
    /// Taken by the first callback, so a code is exchanged once.
    verifier: Option<String>,
    redirect: String,
    started: Instant,
    state: SignInState,
}

/// Where a sign-in is, as the app sees it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SignInState {
    Waiting,
    Done { account_id: String, email: String },
    Failed { error: String },
}

/// What a finished browser step belongs to.
pub(crate) struct Callback {
    pub user: String,
    verifier: String,
    redirect: String,
}

pub(crate) struct Grant {
    pub email: String,
    pub refresh_token: String,
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: String,
    expires_in: u64,
    refresh_token: Option<String>,
    id_token: Option<String>,
    scope: Option<String>,
}
#[derive(Deserialize)]
struct TokenError {
    error: String,
}
#[derive(Deserialize)]
struct Identity {
    email: String,
}

fn random() -> String {
    let part = || uuid::Uuid::new_v4().simple().to_string();
    part() + &part()
}

impl GoogleOAuth {
    /// `client_id` and `client_secret` of an OAuth client of type "Desktop app".
    pub fn new(client_id: &str, client_secret: &str) -> Result<Self, String> {
        Self::with_token_url(client_id, client_secret, TOKEN_URL)
    }

    /// Another token endpoint (tests).
    pub fn with_token_url(
        client_id: &str,
        client_secret: &str,
        token_url: &str,
    ) -> Result<Self, String> {
        if client_id.trim().is_empty() || client_secret.trim().is_empty() {
            return Err("the Google client id and secret must not be empty".into());
        }
        Ok(Self {
            client_id: client_id.trim().into(),
            client_secret: client_secret.trim().into(),
            token_url: token_url.into(),
            http: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| "could not set up HTTPS".to_string())?,
            sign_ins: Mutex::default(),
            access: Mutex::default(),
        })
    }

    /// The client from `VASYA_GOOGLE_CLIENT_ID` and `VASYA_GOOGLE_CLIENT_SECRET`, if both are set.
    pub fn from_env() -> Option<Self> {
        let var = |name| std::env::var(name).ok();
        Self::new(
            &var("VASYA_GOOGLE_CLIENT_ID")?,
            &var("VASYA_GOOGLE_CLIENT_SECRET")?,
        )
        .ok()
    }

    /// Begin a sign-in: its id and the Google page to open. Google sends the browser to `redirect`.
    pub fn start(&self, user: &str, redirect: &str) -> Result<(String, String), String> {
        let (id, verifier) = (random(), random());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let scope = format!("openid email {MAIL_SCOPE}");
        let url = reqwest::Url::parse_with_params(
            AUTH_URL,
            [
                ("client_id", self.client_id.as_str()),
                ("redirect_uri", redirect),
                ("response_type", "code"),
                ("scope", scope.as_str()),
                ("state", id.as_str()),
                ("code_challenge", challenge.as_str()),
                ("code_challenge_method", "S256"),
                ("access_type", "offline"),
                // Without "consent" Google gives a refresh token only the first time.
                ("prompt", "select_account consent"),
            ],
        )
        .map_err(|_| "could not build the Google address".to_string())?;
        let mut all = self.sign_ins.lock().unwrap();
        all.retain(|_, s| s.started.elapsed() < SIGN_IN_TTL);
        if all.len() >= MAX_PENDING {
            return Err("too many unfinished Google sign-ins, try again in 10 minutes".into());
        }
        all.insert(
            id.clone(),
            SignIn {
                user: user.into(),
                verifier: Some(verifier),
                redirect: redirect.into(),
                started: Instant::now(),
                state: SignInState::Waiting,
            },
        );
        Ok((id, url.into()))
    }

    /// The state of the user's own sign-in; `None` when unknown or too old.
    pub fn state(&self, user: &str, id: &str) -> Option<SignInState> {
        let all = self.sign_ins.lock().unwrap();
        all.get(id)
            .filter(|s| s.user == user && s.started.elapsed() < SIGN_IN_TTL)
            .map(|s| s.state.clone())
    }

    /// The browser came back with this `state`. Works once for each sign-in.
    pub(crate) fn claim(&self, id: &str) -> Option<Callback> {
        let mut all = self.sign_ins.lock().unwrap();
        let sign_in = all
            .get_mut(id)
            .filter(|s| s.started.elapsed() < SIGN_IN_TTL)?;
        Some(Callback {
            verifier: sign_in.verifier.take()?,
            user: sign_in.user.clone(),
            redirect: sign_in.redirect.clone(),
        })
    }

    pub(crate) fn settle(&self, id: &str, state: SignInState) {
        if let Some(sign_in) = self.sign_ins.lock().unwrap().get_mut(id) {
            sign_in.state = state;
        }
    }

    async fn token(&self, form: &[(&str, &str)]) -> Result<TokenAnswer, String> {
        let answer = self
            .http
            .post(&self.token_url)
            .form(form)
            .send()
            .await
            .map_err(|_| "Google did not answer.".to_string())?;
        if answer.status().is_success() {
            return answer
                .json()
                .await
                .map_err(|_| "Google gave an unreadable answer.".into());
        }
        let status = answer.status();
        let error = answer.json::<TokenError>().await.map(|e| e.error);
        Err(match error.as_deref() {
            Ok("invalid_grant") => {
                "Google ended this sign-in. Sign in with Google again.".to_string()
            }
            Ok("invalid_client" | "unauthorized_client") => {
                "Google does not accept the OAuth client of this server.".to_string()
            }
            _ => format!("Google answered with an error ({status})."),
        })
    }

    pub(crate) async fn exchange(&self, code: &str, callback: &Callback) -> Result<Grant, String> {
        let answer = self
            .token(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", &self.client_id),
                ("client_secret", &self.client_secret),
                ("redirect_uri", &callback.redirect),
                ("code_verifier", &callback.verifier),
            ])
            .await?;
        // The owner can untick mail access on the consent page.
        let scopes = answer.scope.as_deref().unwrap_or_default();
        if !scopes.split_whitespace().any(|s| s == MAIL_SCOPE) {
            return Err(
                "You did not give Vasya access to Gmail. Sign in again and tick the Gmail box."
                    .into(),
            );
        }
        // The id token comes straight from Google over TLS, so its signature needs no check.
        let email = answer
            .id_token
            .as_deref()
            .and_then(|t| t.split('.').nth(1))
            .and_then(|p| URL_SAFE_NO_PAD.decode(p.trim_end_matches('=')).ok())
            .and_then(|p| serde_json::from_slice::<Identity>(&p).ok())
            .map(|i| i.email.to_lowercase())
            .ok_or("Google did not say which address this is.")?;
        let refresh_token = answer
            .refresh_token
            .ok_or("Google gave no lasting access. Sign in again.")?;
        self.remember(&refresh_token, answer.access_token, answer.expires_in);
        Ok(Grant {
            email,
            refresh_token,
        })
    }

    fn remember(&self, refresh_token: &str, access_token: String, seconds: u64) {
        let until = Instant::now() + Duration::from_secs(seconds);
        let mut access = self.access.lock().unwrap();
        access.retain(|_, (_, until)| *until > Instant::now());
        access.insert(refresh_token.into(), (access_token, until));
    }

    /// A working access token of the account.
    pub(crate) async fn access_token(&self, refresh_token: &str) -> Result<String, String> {
        if let Some((token, until)) = self.access.lock().unwrap().get(refresh_token) {
            if *until > Instant::now() + EXPIRY_MARGIN {
                return Ok(token.clone());
            }
        }
        let answer = self
            .token(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", &self.client_id),
                ("client_secret", &self.client_secret),
            ])
            .await?;
        self.remember(
            refresh_token,
            answer.access_token.clone(),
            answer.expires_in,
        );
        Ok(answer.access_token)
    }
}
