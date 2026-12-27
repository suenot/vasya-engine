use super::*;
use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    Json, Router,
};
use serde_json::{json, Value};

const TOKEN: &str = "test-token-of-24-letters";

#[derive(Default)]
struct Fake {
    seen: Mutex<Vec<(String, Value)>>,
}

fn message(id: &str, outgoing: bool, text: &str) -> Value {
    json!({ "id": id, "sender": { "id": "p1", "handle": "ada", "name": "Ada" }, "outgoing": outgoing,
            "text": text, "subject": null, "created_at": null, "edited": false, "deleted": false, "attachments": [] })
}

async fn answer(
    State(fake): State<Arc<Fake>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    if headers.get("authorization").and_then(|v| v.to_str().ok())
        != Some(&format!("Bearer {TOKEN}"))
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "code": "UNAUTHORIZED", "message": "no" } })),
        );
    }
    let call = format!("{method} {uri}");
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if !call.contains("/events") {
        fake.seen.lock().unwrap().push((call.clone(), body.clone()));
    }
    let failed = |status: StatusCode, code: &str, text: &str| {
        (
            status,
            Json(json!({ "error": { "code": code, "message": text } })),
        )
    };
    match call.as_str() {
        "GET /accounts" => (
            StatusCode::OK,
            Json(json!({ "accounts": [
            { "account": "linkedin-1", "name": "Me", "handle": "me", "status": "ready", "error": null },
            { "account": "linkedin-2", "name": "", "handle": "", "status": "signing_in", "error": null }] })),
        ),
        "POST /accounts" => (
            StatusCode::ACCEPTED,
            Json(json!({ "account": "linkedin-3", "status": "signing_in" })),
        ),
        "POST /accounts/linkedin-1/login" => failed(
            StatusCode::CONFLICT,
            "LOGIN_RUNNING",
            "A sign-in window is already open.",
        ),
        "DELETE /accounts/linkedin-1" => (StatusCode::OK, Json(json!({ "status": "ok" }))),
        "GET /accounts/linkedin-1/conversations?limit=100" => (
            StatusCode::OK,
            Json(json!({ "conversations": [
            { "id": "2-a==", "title": "Ada", "group": false, "participants": [{ "id": "p1", "handle": "ada", "name": "Ada" }],
              "unread": 2, "can_reply": true, "folder": "inbox", "updated_at": null, "last_message": message("1700000000123.2-m", false, "Hi") },
            { "id": "2-b", "title": "Team", "group": true, "participants": [], "unread": 0, "last_message": null }] })),
        ),
        c if c.starts_with("GET /accounts/linkedin-1/conversations/2-a==/messages") => {
            let mut file = message("1700000000123.2-m", false, "Body");
            file["subject"] = json!("Offer");
            file["attachments"] = json!([{ "kind": "forwarded", "name": null }, { "kind": "file", "name": "cv.pdf" }]);
            let mut post = message("1600000000000.2-l", true, "");
            post["attachments"] = json!([{ "kind": "shared", "name": null }]);
            (StatusCode::OK, Json(json!({ "messages": [file, post] })))
        }
        "POST /accounts/linkedin-1/conversations/2-a==/messages" => match body["text"].as_str() {
            Some("lost") => (
                StatusCode::BAD_GATEWAY,
                Json(
                    json!({ "status": "uncertain", "message": null, "error": { "code": "X", "message": "x" } }),
                ),
            ),
            Some("many") => failed(
                StatusCode::TOO_MANY_REQUESTS,
                "DAILY_BUDGET",
                "The daily limit is used up.",
            ),
            _ => (
                StatusCode::OK,
                Json(
                    json!({ "status": "sent", "message": { "id": "1700000001000.2-n", "created_at": null }, "error": null }),
                ),
            ),
        },
        "GET /events?after=&wait=25" => (
            StatusCode::OK,
            Json(json!({ "events": [], "cursor": "r-0", "reset": true })),
        ),
        "GET /events?after=r-0&wait=25" => (
            StatusCode::OK,
            Json(json!({ "events": [
            { "account": "linkedin-1", "conversation": "2-a==", "message": message("1700000002000.2-o", false, "New") }], "cursor": "r-1", "reset": false })),
        ),
        "GET /publishing" => (
            StatusCode::OK,
            Json(json!({ "publishing": { "kinds": [], "daily_posts": 5 } })),
        ),
        "POST /accounts/linkedin-1/posts" => (
            StatusCode::ACCEPTED,
            Json(json!({ "request_id": "r-1", "status": "preparing" })),
        ),
        // Taken, but the answer says nothing about the post.
        "POST /accounts/linkedin-3/posts" => (StatusCode::ACCEPTED, Json(Value::Null)),
        "GET /accounts/linkedin-3/posts/r-1" => (StatusCode::OK, Json(Value::Null)),
        "GET /accounts/linkedin-3/posts?limit=3" => (StatusCode::OK, Json(Value::Null)),
        "POST /accounts/linkedin-2/posts" => failed(
            StatusCode::CONFLICT,
            "ACCOUNT_NOT_READY",
            "This account is not connected now.",
        ),
        "GET /accounts/linkedin-1/posts?limit=3" => (
            StatusCode::OK,
            Json(json!({ "posts": [{ "request_id": "r-1", "status": "uncertain" }] })),
        ),
        "GET /accounts/linkedin-1/posts/r-1" => (
            StatusCode::OK,
            Json(
                json!({ "request_id": "r-1", "status": "published", "url": "https://example.com/1" }),
            ),
        ),
        c if c.contains("/events") => std::future::pending().await,
        _ => failed(
            StatusCode::NOT_FOUND,
            "CONVERSATION_NOT_FOUND",
            "No such conversation.",
        ),
    }
}

fn linkedin() -> &'static Network {
    network("linkedin").unwrap()
}

async fn setup(token: &str) -> (AutomationProvider, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    let app = Router::new().fallback(answer).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (
        AutomationProvider::new(HttpService::new(linkedin(), &base, token).unwrap()),
        fake,
    )
}

fn me() -> Caller {
    Caller::new("local")
}
fn page(limit: usize, offset: Option<&str>) -> Page {
    Page {
        limit,
        offset_id: offset.map(String::from),
    }
}
fn text(t: &str) -> Outgoing {
    Outgoing::Text { text: t.into() }
}

#[test]
fn a_network_id_fits_a_path_a_variable_and_an_event_name() {
    for (i, n) in NETWORKS.iter().enumerate() {
        assert!(
            !n.id.is_empty() && n.id.bytes().all(|b| b.is_ascii_lowercase()),
            "{}",
            n.id
        );
        assert!(
            NETWORKS[..i].iter().all(|other| other.id != n.id),
            "{}",
            n.id
        );
    }
    assert_eq!(network("x").unwrap().setting("URL"), "VASYA_X_URL");
    assert_eq!(linkedin().setting("TOKEN"), "VASYA_LINKEDIN_TOKEN");
    assert_eq!(
        network("facebook").unwrap().program(),
        "facebook-automation"
    );
    assert!(network("telegram").is_none());
}

#[tokio::test]
async fn a_provider_speaks_for_its_own_network() {
    let (p, _) = setup(TOKEN).await;
    assert_eq!(p.id().0, "linkedin");
    let x = network("x").unwrap();
    let p = AutomationProvider::new(HttpService::new(x, "http://127.0.0.1:9", TOKEN).unwrap());
    assert_eq!(p.id().0, "x");
    assert!(
        matches!(p.accounts().await, Err(ProviderError::Upstream(m)) if m == "x-automation is not running")
    );
}

#[test]
fn only_a_loopback_address_is_accepted() {
    for good in [
        "http://127.0.0.1:8793",
        "http://localhost:8793/",
        "http://[::1]:8793",
    ] {
        assert!(HttpService::new(linkedin(), good, TOKEN).is_ok(), "{good}");
    }
    for bad in [
        "http://10.0.0.2:8793",
        "https://example.com",
        "http://127.0.0.1.example.com",
        "nonsense",
    ] {
        assert!(HttpService::new(linkedin(), bad, TOKEN).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn accounts_sign_in_and_remove() {
    let (p, _) = setup(TOKEN).await;
    let accounts = p.accounts().await.unwrap();
    assert_eq!(accounts[0].account_id, "linkedin-1");
    assert_eq!(
        serde_json::to_value(&accounts[1]).unwrap()["account_id"],
        "linkedin-2"
    );
    // The second one never finished signing in.
    assert_eq!(
        p.list_accounts(&me()).await.unwrap(),
        [AccountId("linkedin-1".into())]
    );
    assert_eq!(p.sign_in(None).await.unwrap(), "linkedin-3");
    assert!(
        matches!(p.sign_in(Some("linkedin-1")).await, Err(ProviderError::InvalidInput(m)) if m.contains("already open"))
    );
    p.remove("linkedin-1").await.unwrap();
    assert!(matches!(
        p.remove("..").await,
        Err(ProviderError::InvalidInput(_))
    ));
}

#[test]
fn only_a_network_of_public_replies_says_so() {
    let public: Vec<_> = NETWORKS
        .iter()
        .filter(|n| {
            AutomationProvider::new(HttpService::new(n, "http://127.0.0.1:9", TOKEN).unwrap())
                .capabilities()
                .contains(Capabilities::PUBLIC)
        })
        .map(|n| n.id)
        .collect();
    assert_eq!(public, ["youtube"]);
}

#[test]
fn a_message_has_the_time_the_network_tells() {
    let at = |id: &str, created_at: Value| {
        let mut m = message(id, false, "Hi");
        m["created_at"] = created_at;
        to_message(serde_json::from_value(m).unwrap(), "c").timestamp
    };
    assert_eq!(at("0.Ug", json!("2023-11-14T22:13:20Z")), 1_700_000_000);
    assert_eq!(
        at("0.Ug", json!("2023-11-14T22:13:20.500000+00:00")),
        1_700_000_000
    );
    assert_eq!(at("1700000000123.2-m", Value::Null), 1_700_000_000);
    assert_eq!(at("1700000000123.2-m", json!("soon")), 1_700_000_000);
    assert_eq!(at("0.Ug", Value::Null), 0);
}

#[tokio::test]
async fn chats_carry_their_last_message() {
    let (p, _) = setup(TOKEN).await;
    let acct = AccountId("linkedin-1".into());
    let chats = p.list_chats(&me(), &acct, page(500, None)).await.unwrap();
    assert_eq!(
        (
            chats[0].title.as_str(),
            chats[0].username.as_deref(),
            chats[0].unread
        ),
        ("Ada", Some("ada"), Some(2))
    );
    let last = chats[0].last_message.as_ref().unwrap();
    assert_eq!(
        (last.text.as_deref(), last.timestamp),
        (Some("Hi"), 1_700_000_000)
    );
    assert!(chats[1].username.is_none() && chats[1].last_message.is_none());
    assert!(p
        .list_chats(&me(), &acct, page(50, Some("2-b")))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn history_reads_a_page_and_passes_the_offset() {
    let (p, fake) = setup(TOKEN).await;
    let (acct, chat) = (AccountId("linkedin-1".into()), ChatId("2-a==".into()));
    let list = p
        .history(&me(), &acct, &chat, page(20, Some("1.2-x")))
        .await
        .unwrap();
    assert_eq!(list[0].text.as_deref(), Some("Offer\n\nBody"));
    let media = list[0].media.as_ref().unwrap();
    assert_eq!(
        (media.kind.as_str(), media.name.as_deref()),
        ("document", Some("cv.pdf"))
    );
    assert!(list[1].outgoing && list[1].text.is_none());
    assert_eq!(list[1].media.as_ref().unwrap().kind, "other");
    assert!(fake.seen.lock().unwrap()[0]
        .0
        .ends_with("/messages?limit=20&before=1.2-x"));
    let missing = p
        .history(&me(), &acct, &ChatId("2-z/../x".into()), page(20, None))
        .await;
    assert!(matches!(missing, Err(ProviderError::NotFound(_))));
}

#[tokio::test]
async fn a_message_is_sent_once_and_an_unconfirmed_one_says_so() {
    let (p, fake) = setup(TOKEN).await;
    let (acct, chat) = (AccountId("linkedin-1".into()), ChatId("2-a==".into()));
    assert!(p.send(&me(), &acct, &chat, text("  ")).await.is_err());
    let sent = p.send(&me(), &acct, &chat, text("Hello")).await.unwrap();
    assert_eq!(
        (sent.id.0.as_str(), sent.text.as_deref(), sent.outgoing),
        ("1700000001000.2-n", Some("Hello"), true)
    );
    let lost = p.send(&me(), &acct, &chat, text("lost")).await.unwrap_err();
    assert!(
        lost.to_string().contains("LinkedIn did not confirm")
            && lost.to_string().contains("may have been sent"),
        "{lost}"
    );
    assert!(
        matches!(p.send(&me(), &acct, &chat, text("many")).await, Err(ProviderError::InvalidInput(m)) if m.contains("daily limit"))
    );
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_ne!(seen[0].1["request_id"], seen[1].1["request_id"]);
}

#[tokio::test]
async fn new_messages_reach_the_notifier() {
    let (p, _) = setup(TOKEN).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    p.set_notifier(Arc::new(move |e| tx.send(e).unwrap()));
    p.start();
    p.start();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (event.account_id.0.as_str(), event.kind.as_str()),
        ("linkedin-1", "new-message")
    );
    assert_eq!(event.payload["text"], "New");
    assert_eq!(event.payload["chat_id"], "2-a==");
    p.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_wrong_token_and_a_stopped_service_are_server_errors() {
    let (p, _) = setup("another-token-of-24-chars").await;
    assert!(matches!(p.accounts().await, Err(ProviderError::Upstream(m)) if m.contains("token")));
    let p =
        AutomationProvider::new(HttpService::new(linkedin(), "http://127.0.0.1:9", TOKEN).unwrap());
    assert!(
        matches!(p.accounts().await, Err(ProviderError::Upstream(m)) if m.contains("not running"))
    );
}

#[tokio::test]
async fn a_post_is_handed_over_and_its_state_read_back() {
    let (p, _) = setup(TOKEN).await;
    assert_eq!(p.publishing().await.unwrap()["daily_posts"], 5);
    let form = "multipart/form-data; boundary=b";
    let post = p.publish("linkedin-1", form, "x".into()).await.unwrap();
    assert_eq!(post["status"], "preparing");
    assert_eq!(
        p.posts("linkedin-1", 3).await.unwrap()[0]["status"],
        "uncertain"
    );
    let post = p.post("linkedin-1", "r-1").await.unwrap();
    assert_eq!(post["url"], "https://example.com/1");

    let refused = p.publish("linkedin-2", form, "x".into()).await;
    assert!(matches!(refused, Err(ProviderError::InvalidInput(m)) if m.contains("not connected")));
    let cut_off = p.publish("linkedin-3", form, "x".into()).await;
    assert!(matches!(cut_off, Err(ProviderError::Upstream(m)) if m.contains("Look at the state")));
    let empty = p.post("linkedin-3", "r-1").await;
    assert!(matches!(empty, Err(ProviderError::Upstream(_))));
    let empty = p.posts("linkedin-3", 3).await;
    assert!(matches!(empty, Err(ProviderError::Upstream(_))));
    let unknown = p.post("linkedin-1", "r-2").await;
    assert!(matches!(unknown, Err(ProviderError::NotFound(_))));
}

#[tokio::test]
async fn a_service_without_posts_publishes_nothing() {
    let app = Router::new().route("/accounts", axum::routing::get(|| async { "" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let p = AutomationProvider::new(HttpService::new(linkedin(), &base, TOKEN).unwrap());
    assert!(p.publishing().await.unwrap().is_null());
}
