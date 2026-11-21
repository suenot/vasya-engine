//! Telegram authentication types
//!
//! Types used across authentication commands and client management.

use serde::{Deserialize, Serialize};

/// User information after successful authentication
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserInfo {
    pub id: i64,
    pub first_name: String,
    pub last_name: Option<String>,
    pub username: Option<String>,
    pub phone: String,
}

/// Authentication token for multi-step auth process
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthToken {
    pub token_data: String,
    pub phone: String,
}

/// Short-lived Telegram login link to render as a QR code.
#[derive(Clone, Serialize, Deserialize)]
pub struct QrLoginCode {
    pub url: String,
    pub expires_at: i32,
}

impl std::fmt::Debug for QrLoginCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("QrLoginCode")
            .field("url", &"[redacted]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub enum QrLoginStatus {
    Pending(QrLoginCode),
    Authorized,
    PasswordRequired,
}
