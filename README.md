# vasya-engine

The single source of truth for the Vasya messenger engine, shared by every client:

- `crates/vasya-channel`: provider-neutral `ChannelProvider` trait, `Capabilities`, normalized chat/message types and the `ProviderRegistry` (enable/disable at runtime, sessions kept).
- `crates/vasya-channel-email`: email over IMAP + SMTP with a password or a Google sign-in, or through macOS Mail.
- `crates/vasya-channel-whatsapp`: WhatsApp provider (chat export import, Cloud API, personal accounts through the `sidecars/whatsapp-personal` program).
- `crates/vasya-channel-discord`: Discord bot provider on the `twilight` libraries: server channels as chats, history, send, live messages, and a list of messages that wait for an answer.
- `crates/vasya-channel-automation`: messages of LinkedIn, X, Instagram, Pinterest, TikTok, Threads and Facebook, and comments of YouTube, through [their separate services](#social-networks): chats, history, text, live messages. The services share one HTTP API; a new network is one row in the table `NETWORKS`.
- `crates/vasya-core`: Tauri-free Telegram engine (grammers): sessions, updates, media, STT, translation.
- `crates/vasya-server`: REST / GraphQL / SSE API over the core (library and standalone binary). Hosts the Telegram `ChannelProvider` adapter and `/api/v1/providers` (list, accounts, admin-only enable/disable, saved in `providers.json`).
- `vendor/grammers-session`: patched grammers-session (channel-id range; plain private messages stay in the private chat).

Used by [vasyaapp](https://github.com/suenot/vasyaapp) (Tauri + web) and
[vasyaapp-native](https://github.com/suenot/vasyaapp-native) (GPUI, Iced) as a git
dependency pinned to a tag. Fix a bug here once and every client gets it.

## Use it

```toml
[dependencies]
vasya-core = { git = "https://github.com/suenot/vasya-engine", tag = "v0.22.1" }

[patch.crates-io]
grammers-session = { git = "https://github.com/suenot/vasya-engine", tag = "v0.22.1" }
grammers-mtsender = { git = "https://github.com/suenot/vasya-engine", tag = "v0.22.1" }
```

Both patches are required: the engine ships fixed copies of these two grammers
crates in `vendor/`, and Cargo applies `[patch]` only from the top-level
manifest. Without the `grammers-mtsender` patch a dropped connection with a
request in flight overflows the stack and aborts the process.

## Discord bot

Create a bot in the Discord developer portal, switch on **Message Content Intent** (Bot page; without it Discord closes the gateway with 4014 and the bot sees no text), invite it to your server and add its token:

```sh
POST /api/v1/discord/accounts            {"token": "<bot token>"}     # human session only; verified, stored encrypted
PUT  /api/v1/discord/accounts/{acc}/watch {"channels": ["<channel id>"]}  # where an unanswered "?" counts
GET  /api/v1/providers/discord/accounts/{acc}/inbox                   # what still waits for an answer
GET  /api/v1/providers/discord/accounts/{acc}/chats                   # then the generic history and send routes
```

A message waits for an answer when it is a DM to the bot, mentions it, replies to it, or is a question in a watched channel, and the bot has not written in that channel since. The list is built from the live gateway and starts empty after a restart. Live messages arrive on `/events` as `discord:new-message`. The `discord` cargo feature is on by default.

## Email

An account is added in one of three ways. All of them give the same chats, history and sending through `/api/v1/providers/email/...`, and each account in `GET /api/v1/email/accounts` says how it was added (`via`: `password`, `google` or `mail_app`).

**Password.** `POST /api/v1/email/accounts` with the IMAP and SMTP servers. TLS only. Gmail needs an app password here.

**macOS Mail.** Accounts already set up in Mail are used through Mail itself: Mail keeps the sign-in, Vasya stores only the address and the id of the account.

```
GET  /api/v1/email/options             # {"mail_app": true, "google": false}: what works on this server
GET  /api/v1/email/mail-app/accounts   # accounts set up in Mail
POST /api/v1/email/mail-app/accounts   # {"id": "..."} adds one
```

- Only with `AUTH_MODE=embedded` on the Mac where Mail is set up. The first call makes macOS ask whether Vasya may control Mail; a refusal is changed in System Settings > Privacy & Security > Automation. The question can come back after an update of a build that is not signed.
- Mail has to run; macOS opens it when needed. Reading does not mark letters as read.
- Mail queues a letter and sends it by itself, up to about a minute later. An account without an outgoing server in Mail can read but not send, and says so.

**Google.** "Sign in with Google" for Gmail, without an app password. It needs your own OAuth client:

1. In [Google Cloud Console](https://console.cloud.google.com/) create a project, enable the Gmail API and set up the OAuth consent screen (user type External) with the scope `https://mail.google.com/`.
2. Publish the app ("In production"). While it is in "Testing", Google ends every sign-in after 7 days. An app that Google has not verified shows a warning page and is limited to 100 users.
3. Create an OAuth client of type **Desktop app** and give it to the server:

```
VASYA_GOOGLE_CLIENT_ID=<client id>
VASYA_GOOGLE_CLIENT_SECRET=<client secret>
```

```
POST /api/v1/email/google/sign-in        # {"id", "url"}: open the url in a browser on the same computer
GET  /api/v1/email/google/sign-in/{id}   # {"status": "waiting" | "done" | "failed", ...}
```

Only with `AUTH_MODE=embedded`: Google sends the browser back to `127.0.0.1`. The refresh token is stored encrypted like a password and never returned. Checked against a stand-in for Google, not yet with a live account.

## Social networks

LinkedIn, X, Instagram, Pinterest, TikTok, Threads and Facebook have no messaging API for personal accounts, so the work is done by a separate program for each of them: [linkedin-automation](https://github.com/suenot/linkedin-automation), [x-automation](https://github.com/suenot/x-automation), [instagram-automation](https://github.com/suenot/instagram-automation), [pinterest-automation](https://github.com/suenot/pinterest-automation), [tiktok-automation](https://github.com/suenot/tiktok-automation), [threads-automation](https://github.com/suenot/threads-automation) and [facebook-automation](https://github.com/suenot/facebook-automation). [youtube-automation](https://github.com/suenot/youtube-automation) does the same for the comments under the videos of your YouTube channel. The program keeps a signed-in browser on your computer, and this server is its client. **Automation breaks the terms of these networks and the account can be restricted.** Each network is off until you configure it:

```sh
VASYA_LINKEDIN_URL=http://127.0.0.1:8794   # loopback only
VASYA_LINKEDIN_TOKEN=<LINKEDIN_AUTOMATION_TOKEN of the service, 24+ characters>
VASYA_X_URL=http://127.0.0.1:8797
VASYA_X_TOKEN=<X_AUTOMATION_TOKEN of the service, 24+ characters>
VASYA_INSTAGRAM_URL=http://127.0.0.1:8799
VASYA_INSTAGRAM_TOKEN=<INSTAGRAM_AUTOMATION_TOKEN of the service, 24+ characters>
VASYA_PINTEREST_URL=http://127.0.0.1:8800
VASYA_PINTEREST_TOKEN=<PINTEREST_AUTOMATION_TOKEN of the service, 24+ characters>
VASYA_TIKTOK_URL=http://127.0.0.1:8801
VASYA_TIKTOK_TOKEN=<TIKTOK_AUTOMATION_TOKEN of the service, 24+ characters>
VASYA_THREADS_URL=http://127.0.0.1:8798
VASYA_THREADS_TOKEN=<THREADS_AUTOMATION_TOKEN of the service, 24+ characters>
VASYA_FACEBOOK_URL=http://127.0.0.1:8802
VASYA_FACEBOOK_TOKEN=<FACEBOOK_AUTOMATION_TOKEN of the service, 24+ characters>
VASYA_YOUTUBE_URL=http://127.0.0.1:8803
VASYA_YOUTUBE_TOKEN=<YOUTUBE_AUTOMATION_TOKEN of the service, 24+ characters>
```

The routes are the same for all; `{network}` is `linkedin`, `x`, `instagram`, `pinterest`, `tiktok`, `threads`, `facebook` or `youtube`:

```sh
GET    /api/v1/{network}/accounts              # status: signing_in, starting, ready, signed_out, error
POST   /api/v1/{network}/accounts              # opens a sign-in window on that computer
POST   /api/v1/{network}/accounts/{acc}/login  # signs in again
DELETE /api/v1/{network}/accounts/{acc}
GET    /api/v1/providers/{network}/accounts/{acc}/chats   # then the generic history and send routes
GET    /api/v1/{network}/publishing                       # what can be published: kinds, limits, audiences; null = no posts
POST   /api/v1/{network}/accounts/{acc}/posts?public=true # publishes a post, answers 202 at once
GET    /api/v1/{network}/accounts/{acc}/posts             # posts published here
GET    /api/v1/{network}/accounts/{acc}/posts/{request_id}  # preparing, submitting, published, failed, uncertain
```

A post is `multipart/form-data`: first the part `post` with JSON such as `{"request_id": "post-1", "text": "Hello"}`, then the files as parts named `media`. `audience` (one of the audiences from `/publishing`) and `ai_generated` (true or false) are optional. The same `request_id` is never published twice, so after a lost answer read the state of the post and do not send it under a new id. `uncertain` means that the network did not confirm: look at the profile first. Posts work with X (x-automation 0.3.0), Instagram and TikTok (their services from 0.4.0); the other networks answer null. Without `?public=true` nothing is published, and agent keys cannot publish at all.

- Works only with `AUTH_MODE=embedded`: a service holds one person's accounts and does not know users.
- Account routes are for a human session; agent keys read and send through the generic routes with their scopes.
- The chat list holds at most the 100 newest conversations, each with `unread` and `last_message`.
- Text only. An attachment is shown by kind and name, without its contents.
- Reading leaves a conversation unread on LinkedIn, Instagram, Threads and TikTok; on TikTok, sending a message marks the conversation as read. On X and Facebook, reading a conversation marks it as read there. On Pinterest this is not known yet.
- **On YouTube everything is public.** A comment with its replies is one chat, and a message sent there is a reply that everyone can read. The provider says so with the capability `public`, and the server refuses to send (400) unless the body has `"public": true`, so that a program cannot publish by mistake.
- YouTube tells the time of a comment only roughly ("2 months ago"), so times there are approximate; the order is exact. There are no unread counts.
- A message to Instagram, Pinterest or Threads has at most 1000 characters, to TikTok at most 6000, to Facebook at most 8000, a reply on YouTube at most 10000. It is typed key by key, so a long one takes up to a minute to go out.
- X and Facebook encrypt messages and ask for a chat PIN. The PIN is entered in the sign-in window, never through this API. Facebook can also be used without it; older encrypted messages then have no text here.
- A new message from Facebook is announced from the chat list, so that the chat stays unread: the text is there, a picture or a file is only named as an attachment until the chat is opened.
- When the network does not confirm a message, sending answers 502 and says that it may have been sent. It is never repeated: check the conversation first.
- Live messages arrive on `/events` as `{network}:new-message`, for example `linkedin:new-message`.
- Checked against stand-in services, not yet with a live inbox of any of these networks.

## The app's left rail

The order of accounts and agent pages in the app's left rail, and the folders they are grouped into, are kept per user on the server, so every browser and device shows the same rail. Human sessions only.

```sh
GET /api/v1/ui/rail   # {"revision": 3, "layout": [...], "pageHints": {...}}; revision 0: nothing saved yet
PUT /api/v1/ui/rail   # {"layout": [...], "pageHints": {...}}: the whole rail, the last save wins
```

A layout entry is `{"kind": "account", "id"}` or `{"kind": "folder", "id", "name", "color", "open", "accounts": []}`. After a save the user's open apps get the event `rail:changed` with the new `revision` on `/events`. The file is `ui-state/<user>/rail.json` in the data directory.

## Check

```sh
cargo test --workspace
```

Provider design: `docs/provider-modules.md` and `docs/discord.md` in the vasya-workspace repo.
