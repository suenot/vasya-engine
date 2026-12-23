//! Mailboxes that are set up in macOS Mail.app, read and sent through Mail itself.
//!
//! Vasya gets no password or token: Mail keeps the sign-in, Vasya asks Mail over Apple events
//! (`mail_app.js`). macOS asks the owner once to allow it (Automation). Full Disk Access is not
//! needed, and Mail's own database is not touched.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{Envelope, MailAuth, MailBackend, MailConfig, RawMail};

const SCRIPT: &str = include_str!("mail_app.js");
/// Long enough for the owner to answer the macOS permission question.
const TIMEOUT: Duration = Duration::from_secs(120);
/// Largest message prefix taken from Mail (characters).
const MAX_BODY: usize = 512 * 1024;
const SUBJECT: &str = "(no subject)";

/// Runs `script` with `input` on its stdin. Tests replace it.
#[async_trait]
pub trait ScriptRunner: Send + Sync {
    async fn run(&self, script: &str, input: String) -> Result<String, String>;
}

struct Osascript;
#[async_trait]
impl ScriptRunner for Osascript {
    async fn run(&self, script: &str, input: String) -> Result<String, String> {
        use tokio::io::AsyncWriteExt;
        let failed = |_| "Could not start osascript.".to_string();
        let mut child = tokio::process::Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        let mut stdin = child.stdin.take().ok_or("Could not start osascript.")?;
        let output = tokio::time::timeout(TIMEOUT, async move {
            // A script that stopped early closes its stdin: its own error says why.
            let _ = stdin.write_all(input.as_bytes()).await;
            drop(stdin);
            child.wait_with_output().await
        })
        .await
        .map_err(|_| "Mail did not answer in time.".to_string())?
        .map_err(failed)?;
        if !output.status.success() {
            return Err(explain(&String::from_utf8_lossy(&output.stderr)));
        }
        String::from_utf8(output.stdout).map_err(|_| "Mail gave an unreadable answer.".into())
    }
}

/// What an Apple event error means for the owner. The raw text stays out: it can quote mail.
fn explain(stderr: &str) -> String {
    let has = |code: &str| stderr.contains(code);
    if has("-1743") || has("-1744") {
        "macOS does not let Vasya use Mail. Allow it in System Settings > Privacy & Security > Automation."
    } else if has("-1728") || has("-1719") {
        "This account is no longer in Mail."
    } else if has("-1712") {
        "Mail did not answer in time."
    } else if has("-600") || has("-609") {
        "Mail is not running and could not be opened."
    } else {
        "Mail reported an error."
    }
    .into()
}

/// An account of Mail.app that can be added to Vasya.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct MailAppAccount {
    pub id: String,
    pub name: String,
    pub email: String,
}

#[derive(Clone)]
pub struct MailAppBackend {
    runner: Arc<dyn ScriptRunner>,
    /// Mail answers one caller at a time: parallel requests only slow each other down.
    turn: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Deserialize)]
struct Account {
    id: String,
    name: String,
    emails: Vec<String>,
}
#[derive(Deserialize)]
struct Letters {
    own: Vec<String>,
    letters: Vec<Letter>,
}
#[derive(Deserialize)]
struct Letter {
    mailbox: String,
    id: u32,
    date: i64,
    from: String,
    subject: Option<String>,
    to: Vec<String>,
    names: Vec<Option<String>>,
}

impl MailAppBackend {
    pub fn new(runner: Arc<dyn ScriptRunner>) -> Self {
        Self {
            runner,
            turn: Arc::default(),
        }
    }

    /// Mail.app of this computer; `None` anywhere but macOS.
    pub fn system() -> Option<Self> {
        cfg!(target_os = "macos").then(|| Self::new(Arc::new(Osascript)))
    }

    async fn ask<T: serde::de::DeserializeOwned>(&self, request: Value) -> Result<T, String> {
        let _turn = self.turn.lock().await;
        let answer = self.runner.run(SCRIPT, request.to_string()).await?;
        serde_json::from_str(answer.trim()).map_err(|_| "Mail gave an unreadable answer.".into())
    }

    /// Enabled accounts of Mail that have an address.
    pub async fn accounts(&self) -> Result<Vec<MailAppAccount>, String> {
        let all: Vec<Account> = self.ask(json!({ "op": "accounts" })).await?;
        Ok(all
            .into_iter()
            .filter_map(|a| {
                let email = a.emails.into_iter().next()?.trim().to_lowercase();
                Some(MailAppAccount {
                    id: a.id,
                    name: a.name,
                    email,
                })
            })
            .collect())
    }
}

fn account(c: &MailConfig) -> Result<&str, String> {
    match &c.auth {
        MailAuth::MailApp { account } => Ok(account),
        _ => Err("not a Mail.app account".into()),
    }
}

/// `"Name" <a@b.c>`, `Name <a@b.c>` or `a@b.c`: Mail gives senders already decoded.
fn sender(text: &str) -> (String, Option<String>) {
    let text = text.trim();
    let Some((name, address)) = text
        .strip_suffix('>')
        .and_then(|rest| rest.rsplit_once('<'))
    else {
        return (text.to_string(), None);
    };
    let name = name.trim();
    let name = name
        .strip_prefix('"')
        .and_then(|n| n.strip_suffix('"'))
        .unwrap_or(name)
        .replace("\\\"", "\"");
    (
        address.trim().to_string(),
        Some(name).filter(|n| !n.is_empty()),
    )
}

#[async_trait]
impl MailBackend for MailAppBackend {
    async fn verify(&self, c: &MailConfig) -> Result<(), String> {
        let id = account(c)?;
        match self.accounts().await?.iter().any(|a| a.id == id) {
            true => Ok(()),
            false => Err("This account is no longer in Mail.".into()),
        }
    }

    async fn envelopes(&self, c: &MailConfig, limit: usize) -> Result<Vec<Envelope>, String> {
        let answer: Letters = self
            .ask(json!({ "op": "envelopes", "account": account(c)?, "limit": limit }))
            .await?;
        // An account can have several addresses (iCloud aliases): all of them are the owner.
        let own = |address: String| {
            if answer.own.iter().any(|o| o.eq_ignore_ascii_case(&address)) {
                c.email.clone()
            } else {
                address
            }
        };
        Ok(answer
            .letters
            .into_iter()
            .map(|l| {
                let (from, from_name) = sender(&l.from);
                Envelope {
                    mailbox: l.mailbox,
                    uid: l.id,
                    date: l.date,
                    from: own(from),
                    from_name,
                    to: l.to.into_iter().map(&own).collect(),
                    to_names: l.names,
                    subject: l.subject,
                }
            })
            .collect())
    }

    async fn fetch(&self, c: &MailConfig, mailbox: &str, uid: u32) -> Result<RawMail, String> {
        self.fetch_many(c, &[(mailbox.to_string(), uid)])
            .await?
            .pop()
            .flatten()
            .ok_or_else(|| "message not found".into())
    }

    async fn fetch_many(
        &self,
        c: &MailConfig,
        letters: &[(String, u32)],
    ) -> Result<Vec<Option<RawMail>>, String> {
        if letters.is_empty() {
            return Ok(vec![]);
        }
        let wanted: Vec<Value> = letters
            .iter()
            .map(|(mailbox, id)| json!({ "mailbox": mailbox, "id": id }))
            .collect();
        let sources: Vec<Option<String>> = self
            .ask(json!({
                "op": "sources", "account": account(c)?, "max": MAX_BODY, "letters": wanted,
            }))
            .await?;
        if sources.len() != letters.len() {
            return Err("Mail gave an unreadable answer.".into());
        }
        Ok(sources
            .into_iter()
            .map(|s| {
                s.map(|s| RawMail {
                    bytes: s.into_bytes(),
                })
            })
            .collect())
    }

    async fn send(&self, c: &MailConfig, to: &str, text: &str) -> Result<(), String> {
        let answer: String = self
            .ask(json!({
                "op": "send", "account": account(c)?, "from": c.email, "to": to,
                "subject": SUBJECT, "text": text,
            }))
            .await?;
        match answer.as_str() {
            "sent" => Ok(()),
            "no_server" => Err("Mail has no outgoing server for this account. Choose one in Mail > Settings > Accounts > Server Settings.".into()),
            _ => Err("Mail did not send the message.".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Answers like `mail_app.js` and keeps the requests.
    #[derive(Default)]
    struct Fake(Mutex<Vec<Value>>);
    #[async_trait]
    impl ScriptRunner for Fake {
        async fn run(&self, _: &str, input: String) -> Result<String, String> {
            let request: Value = serde_json::from_str(&input).unwrap();
            let answer = match request["op"].as_str().unwrap() {
                "accounts" => json!([
                    { "id": "A1", "name": "Home", "emails": ["Me@Example.com", "alias@example.com"] },
                    { "id": "A2", "name": "No address", "emails": [] },
                ]),
                "envelopes" => json!({ "own": ["me@example.com", "alias@example.com"], "letters": [
                    { "mailbox": "INBOX", "id": 7, "date": 200, "from": "\"Doe, \\\"J\\\"\" <friend@example.com>",
                      "subject": "Hi", "to": [], "names": [] },
                    { "mailbox": "Sent", "id": 9, "date": 100, "from": "Me <alias@example.com>",
                      "subject": null, "to": ["friend@example.com"], "names": [null] },
                ]}),
                "sources" => json!([
                    "Content-Type: text/plain; charset=utf-8\r\n\r\nпривет",
                    null
                ]),
                "send" if request["to"] == "friend@example.com" => json!("sent"),
                "send" => json!("no_server"),
                other => panic!("unknown operation {other}"),
            };
            self.0.lock().unwrap().push(request);
            Ok(answer.to_string())
        }
    }
    fn config() -> MailConfig {
        MailConfig::mail_app("me@example.com", "A1")
    }

    #[tokio::test]
    async fn lists_accounts_with_an_address() {
        let mail = MailAppBackend::new(Arc::new(Fake::default()));
        let accounts = mail.accounts().await.unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].email, "me@example.com");
        mail.verify(&config()).await.unwrap();
        assert!(mail
            .verify(&MailConfig::mail_app("me@example.com", "gone"))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn aliases_are_the_owner_and_names_are_clean() {
        let mail = MailAppBackend::new(Arc::new(Fake::default()));
        let letters = mail.envelopes(&config(), 5).await.unwrap();
        assert_eq!(letters[0].from, "friend@example.com");
        assert_eq!(letters[0].from_name.as_deref(), Some("Doe, \"J\""));
        assert_eq!(letters[1].from, "me@example.com");
        assert_eq!(letters[1].to, ["friend@example.com"]);
    }

    #[tokio::test]
    async fn a_letter_moved_meanwhile_is_none() {
        let mail = MailAppBackend::new(Arc::new(Fake::default()));
        let wanted = [("INBOX".to_string(), 7), ("INBOX".to_string(), 8)];
        let got = mail.fetch_many(&config(), &wanted).await.unwrap();
        let text = crate::extract_text(&got[0].as_ref().unwrap().bytes).unwrap();
        assert_eq!(text, "привет");
        assert!(got[1].is_none());
    }

    #[tokio::test]
    async fn sends_from_the_account_address() {
        let fake = Arc::new(Fake::default());
        let mail = MailAppBackend::new(fake.clone());
        mail.send(&config(), "friend@example.com", "hi")
            .await
            .unwrap();
        let error = mail
            .send(&config(), "other@example.com", "hi")
            .await
            .unwrap_err();
        assert!(error.contains("outgoing server"));
        let requests = fake.0.lock().unwrap();
        assert_eq!(requests[0]["from"], "me@example.com");
        assert_eq!(requests[0]["text"], "hi");
    }

    #[test]
    fn errors_name_the_fix_and_never_quote_the_script_output() {
        let denied = "execution error: Error: Not authorized to send Apple events to Mail. (-1743)";
        assert!(explain(denied).contains("Automation"));
        assert_eq!(explain("secret letter text"), "Mail reported an error.");
    }
}
