# Changelog

## [Unreleased]

## [0.29.0] - 2026-12-27

### Added
- **Posts.** `POST /api/v1/{network}/accounts/{acc}/posts?public=true` publishes a text, photos or a video through the network's automation service: X (x-automation 0.3.0), Instagram and TikTok (their services from 0.4.0). `GET /api/v1/{network}/publishing` tells what a network takes, `GET …/posts` and `GET …/posts/{request_id}` tell how a post went and its address. The form is passed on as it comes, so a large video is not held in memory. Nothing is published without `public=true`, the same `request_id` is never published twice, and agent keys cannot publish: only a human session can. Checked against stand-in services; no real post has been made through the server yet. vasya-server 0.18.0.

## [0.28.0] - 2026-12-24

### Added
- **Facebook messages.** New provider `facebook`, a client of the separate [facebook-automation](https://github.com/suenot/facebook-automation) service (1.2.0 or newer), which works in a signed-in browser on your computer. Messenger chats, encrypted ones included, groups, history, sending text and live messages (`facebook:new-message`) use the generic provider routes; `/api/v1/facebook/accounts` lists accounts, opens the sign-in window and removes an account (human session only). Opening a chat marks it as read on Facebook. Off until `VASYA_FACEBOOK_URL` and `VASYA_FACEBOOK_TOKEN` are set, and only with `AUTH_MODE=embedded`. Automation breaks Facebook's terms and an account can be restricted. The service has read a real Messenger inbox; sending was checked only against an invented one. vasya-server 0.17.0.

## [0.27.0] - 2026-12-24

### Added
- **YouTube comments.** New provider `youtube`, a client of the separate [youtube-automation](https://github.com/suenot/youtube-automation) service (0.3.0 or newer), which works in a signed-in browser on your computer. A comment under your video with its replies is one chat; history, sending a reply and live updates (`youtube:new-message`) use the generic provider routes; `/api/v1/youtube/accounts` lists channels, opens the sign-in window and removes a channel (human session only). Off until `VASYA_YOUTUBE_URL` and `VASYA_YOUTUBE_TOKEN` are set, and only with `AUTH_MODE=embedded`. Automation breaks YouTube's terms and an account can be restricted. The service has read a real channel; sending was checked only against an invented page. vasya-server 0.16.0.
- **Capability `public`.** A provider with it publishes what is sent for everyone to read. `POST …/messages` of such a provider answers 400 and sends nothing unless the body has `"public": true`, so a client or an agent that does not know about it cannot publish by mistake. Only `youtube` has it.

### Changed
- A message of a social network has the time its service tells (`created_at`); the time in the id is used when there is none. LinkedIn, X, Instagram, Pinterest, TikTok and Threads put the same time in both.

## [0.26.0] - 2026-12-24

### Added
- **Threads direct messages.** New provider `threads`, a client of the separate [threads-automation](https://github.com/suenot/threads-automation) service (1.1.0 or newer), which works in a signed-in browser on your computer. Chats, groups, history, sending text and live messages (`threads:new-message`) use the generic provider routes; `/api/v1/threads/accounts` lists accounts, opens the sign-in window and removes an account (human session only). Off until `VASYA_THREADS_URL` and `VASYA_THREADS_TOKEN` are set, and only with `AUTH_MODE=embedded`. Automation breaks the terms of Threads and an account can be restricted. The service has read a real Threads inbox; sending was checked only against an invented one. vasya-server 0.15.0.

## [0.25.0] - 2026-12-24

### Added
- **TikTok direct messages.** New provider `tiktok`, a client of the separate [tiktok-automation](https://github.com/suenot/tiktok-automation) service (0.3.0 or newer), which works in a signed-in browser on your computer. Chats, groups, message requests, history, sending text and live messages (`tiktok:new-message`) use the generic provider routes; `/api/v1/tiktok/accounts` lists accounts, opens the sign-in window and removes an account (human session only). Off until `VASYA_TIKTOK_URL` and `VASYA_TIKTOK_TOKEN` are set, and only with `AUTH_MODE=embedded`. Automation breaks TikTok's terms and an account can be restricted. Checked against a stand-in service, not yet with real TikTok conversations. vasya-server 0.14.0.

## [0.24.0] - 2026-12-24

### Added
- **Pinterest direct messages.** New provider `pinterest`, a client of the separate [pinterest-automation](https://github.com/suenot/pinterest-automation) service (0.4.0 or newer), which works in a signed-in browser on your computer. Chats, history, sending text and live messages (`pinterest:new-message`) use the generic provider routes; `/api/v1/pinterest/accounts` lists accounts, opens the sign-in window and removes an account (human session only). Off until `VASYA_PINTEREST_URL` and `VASYA_PINTEREST_TOKEN` are set, and only with `AUTH_MODE=embedded`. Automation breaks Pinterest's terms and an account can be restricted. Checked against a stand-in service, not yet with real Pinterest conversations. vasya-server 0.13.0.

## [0.23.0] - 2026-12-24

### Added
- **Instagram direct messages.** New provider `instagram`, a client of the separate [instagram-automation](https://github.com/suenot/instagram-automation) service (0.3.0 or newer), which works in a signed-in browser on your computer. Chats, history, sending text and live messages (`instagram:new-message`) use the generic provider routes; `/api/v1/instagram/accounts` lists accounts, opens the sign-in window and removes an account (human session only). Off until `VASYA_INSTAGRAM_URL` and `VASYA_INSTAGRAM_TOKEN` are set, and only with `AUTH_MODE=embedded`. Reading leaves a conversation unread on Instagram. Automation breaks Instagram's terms and an account can be restricted. Checked against a stand-in service, not yet with a live Instagram inbox. vasya-server 0.12.0.

## [0.22.1] - 2026-12-24

### Fixed
- A forwarded message from LinkedIn or X was announced as a document. It now carries what was forwarded with it, or no attachment when it is text only.
- Attachments that are neither a picture, a video, a sound nor a file (a shared post, a meeting) have the new media kind `other` instead of `document`. vasya-server 0.11.1.

## [0.22.0] - 2026-12-24

### Added
- **X direct messages.** New provider `x`, a client of the separate [x-automation](https://github.com/suenot/x-automation) service (0.2.0 or newer), which works in a signed-in browser on your computer. Chats, history, sending text and live messages (`x:new-message`) use the generic provider routes; `/api/v1/x/accounts` lists accounts, opens the sign-in window and removes an account (human session only). Off until `VASYA_X_URL` and `VASYA_X_TOKEN` are set, and only with `AUTH_MODE=embedded`. Reading a conversation marks it as read on X. Automation breaks X's terms and an account can be restricted. Checked against a stand-in service, not yet with a live X inbox. vasya-server 0.11.0.

### Changed
- **One crate serves every network that has an automation package.** `vasya-channel-linkedin` is now `vasya-channel-automation`; a network is one row in its table. The LinkedIn paths, events and variables stay as they were.
- For code that uses vasya-server as a library: the cargo feature `linkedin` is now `automation`, and `ServerOptions::linkedin` is the list `ServerOptions::automation`.
- The account routes of a network that is not configured answer 501 and name the missing variables.

## [0.21.0] - 2026-12-23

### Added
- **The app's left rail is kept on the server.** `GET` and `PUT /api/v1/ui/rail` hold the order of accounts and agent pages and their folders, one rail per user, so groups made in one browser are there in every other one. Open apps hear about a save through the event `rail:changed`. Human sessions only; an app that does not call it works as before.
- **`GET /api/v1/accounts` says who a connected Telegram account is**: `userId`, `firstName`, `lastName`, `username`, and `phone` also after a restart. A browser that did not take part in the sign-in can now show the account. The same fields are in GraphQL `accounts`. The first listing after a start asks Telegram and can take up to 5 seconds. vasya-server 0.10.0.

## [0.20.0] - 2026-12-23

### Added
- **Mail accounts from macOS Mail.** An account already set up in Mail is added without a password: Mail keeps the sign-in, and Vasya reads and sends through Mail itself. `GET /api/v1/email/mail-app/accounts` lists the accounts, `POST` with `{id}` adds one. macOS asks once to allow it. Only with `AUTH_MODE=embedded` on that Mac. A letter goes out up to about a minute after Mail accepts it; an account without an outgoing server in Mail gets an error instead of a letter stuck in Drafts.
- **"Sign in with Google" for Gmail.** `POST /api/v1/email/google/sign-in` returns the Google page to open; Google then sends the browser back to `127.0.0.1` and the account appears, with no app password. Needs your own OAuth client in `VASYA_GOOGLE_CLIENT_ID` and `VASYA_GOOGLE_CLIENT_SECRET` (steps in the README) and `AUTH_MODE=embedded`. Checked against a stand-in for Google, not yet with a live account.
- `GET /api/v1/email/options` says which of the two work on this server, and accounts carry `via` (`password`, `google`, `mail_app`). vasya-server 0.9.0.

### Changed
- A mail server that fails while reading or sending answers 502 with the reason, not "Internal server error".
- For code that uses `vasya-channel-email`: `MailConfig` has the new field `auth` (stored accounts load as before), and `ConfigStore::list` returns `AccountInfo`.

## [0.19.0] - 2026-12-22

### Added
- **LinkedIn messages.** New provider `linkedin` (crate `vasya-channel-linkedin`), a client of the separate [linkedin-automation](https://github.com/suenot/linkedin-automation) service, which works in a signed-in browser on your computer. Chats, history, sending text and live messages (`linkedin:new-message`) use the generic provider routes; `/api/v1/linkedin/accounts` lists accounts, opens the sign-in window and removes an account (human session only). Off until `VASYA_LINKEDIN_URL` and `VASYA_LINKEDIN_TOKEN` are set, and only with `AUTH_MODE=embedded`. Automation breaks LinkedIn's terms and an account can be restricted. Checked against a stand-in service, not yet with a live LinkedIn account. vasya-server 0.8.0.
- **Chats can carry `unread` and `last_message`** in `GET /providers/{id}/accounts/{acc}/chats` when the provider's list has them (LinkedIn for now), so a client needs no history request per chat.

### Changed
- An error of a program behind a provider can reach the client as 502 with its text (`ProviderError::Upstream`), not only as "Internal server error". Code that matches `ProviderError` exhaustively needs the new variant.

## [0.18.2] - 2026-12-22

### Fixed
- **Live private messages say who wrote them.** Telegram pushes a plain private message without its sender, so the live event `telegram:new-message` and the cached message had an empty `fromUserId` and `senderName`, while the same message read from Telegram had both. In a private chat an incoming message now takes them from the stored chat. vasya-server 0.7.2.

## [0.18.1] - 2026-12-22

### Fixed
- **Plain private messages show up at once.** Telegram pushes a private message without buttons or media in a compact form that holds only the other user's id, and grammers-session 0.8 filed it under a basic group with that id. The live event `telegram:new-message` carried a wrong `chatId`, vasya-server did not store the message, and `GET /accounts/{acc}/chats/{chat_id}/messages` kept serving the cached page without it until a restart, while the chat list already named it as the last message. The patched `grammers-session` now keeps the private chat, for incoming messages and for your own from another device. Clients that build the engine themselves need this tag in `[patch.crates-io]` too. vasya-server 0.7.1.

## [0.18.0] - 2026-12-22

### Added
- **A bot's buttons are visible.** Messages (`GET /accounts/{acc}/chats/{chat_id}/messages`, topics, search) and the live events `telegram:new-message` and `telegram:message-edited` now carry `buttons`: rows of `{text, kind, url?}`, where `kind` is `callback` (press it), `text` (a reply keyboard: send its text), `url`, `web_app`, `copy` or `other`. The field is left out when a message has none; older clients ignore it. Pages cached before this version show no buttons until the message is fetched again or edited.
- **A bot's button can be pressed.** `POST /accounts/{acc}/chats/{chat_id}/messages/{message_id}/press` with `{text}` or `{row, column}` (from 0) presses an inline button as a tap in Telegram does and returns the bot's answer `{answered, message?, alert, url?}`. The message is read from Telegram at that moment, not from the cache, because bots replace their buttons; a button that is gone answers 404, two buttons with the same text or a button that is not pressable answer 400. `answered: false` means the bot got the press but did not confirm it in time: look at the chat and do not press again. Agent keys need `messages:send`; the call counts against the account's mutation limit. vasya-server 0.7.0, vasya-core 0.4.0.

## [0.17.1] - 2026-12-21

### Fixed
- **Chat pictures of channels and groups load.** `GET /accounts/{acc}/chats/{chatId}/photo` answered 404 for many channels and groups that have a picture: it looked the picture up in the profile photo list, which for a channel or group means searching its history for photo-change messages, often long gone. The route now downloads the picture the chat shows now (160 px), straight from the peer the server already holds, with no lookup before the download, and falls back to the profile photo list only when that download fails. A chat whose peer carries no picture answers 404 at once, without a request to Telegram (about half of a typical list). A failed download no longer leaves a partial file that would be served as the picture. Cached pictures stay as they are.
- **Chat pictures no longer trip FLOOD_WAIT.** For a chat missing from the server's peer cache the route walked every dialog of the account, so a chat list asking for the pictures of its rows (three at a time, an account with 1600 chats) ran several full listings at once and Telegram answered with FLOOD_WAIT, which also held up messaging. The route now serves only chats the server has listed and answers others with 429 and `Retry-After: 5`; the listing the app starts on opening an account fills the cache within seconds. CORS now exposes `Retry-After`, so the web page can wait as long as a 429 asks. vasya-server 0.6.1.

## [0.17.0] - 2026-12-20

### Added
- **Discord bot accounts.** New provider `discord` (crate `vasya-channel-discord`, built on the maintained `twilight` libraries, no hand-written client). Add a bot by its token at `POST /api/v1/discord/accounts` (human session only; the token is checked against Discord and stored encrypted per user, never returned). Server text channels are chats (`<server> · #<channel>`), DMs to the bot appear as they arrive, history and send use the generic `/providers/discord/...` routes, and live messages come on `/events` as `discord:new-message`. One gateway connection per bot runs from server start, so tracking works with no client open. The bot needs **Message Content Intent** switched on in the developer portal; the account shows `gateway: "closed 4014"` when it is off.
- **A list of messages that wait for an answer.** `GET /api/v1/providers/discord/accounts/{acc}/inbox` returns, newest first, DMs to the bot, mentions, replies to its messages and unanswered questions in channels chosen with `PUT /api/v1/discord/accounts/{acc}/watch`, until the bot writes in that channel. Agent keys can read it with `messages:read`; they publish through the generic send route with `messages:send` and still cannot add, list or remove bot accounts. The list lives in memory and starts empty after a restart.
- Cargo feature `discord` (on by default). vasya-server 0.6.0, vasya-channel-discord 0.17.0.

## [0.16.0] - 2026-12-19

### Added
- **The chat list returns the number of a WhatsApp chat keyed by a hidden id, also when the contact has a name.** Since 0.14.7 the sidecar reports the number behind each `<digits>@lid` chat, but the server only used it as the title while the chat had no name, so a contact with a saved or push name lost it: the app could not show the number or match the chat by phone. The server now keeps the last reported number on the chat whatever its title and returns it as `phone` ("+<digits>") in `GET /providers/{id}/accounts/{acc}/chats`. Titles work as before. The field is left out when unknown; older clients ignore it. The numbers fill in on the next sidecar start (it pushes every pair it knows) or with the chat's next message. vasya-server 0.5.0, vasya-channel 0.3.0 (`Chat.phone`).

## [0.15.1] - 2026-12-19

### Fixed
- **A client that starts syncing after an account was logged out gets the whole chat list again.** The change feed reset any cursor below the seq of a member account's purge, so a fresh read (cursor 0) that still had older rows to page through was told to start over on its second page, forever: the app never got past the first 500 chats, and chats beyond them (found by name in search) did not open or show in the list. The purge seq of each account is now part of the cursor epoch, so a cursor issued before the purge still resets (its epoch differs) and a read that began after it pages on. Clients with a cursor from before the upgrade reset once. vasya-server 0.4.1.

## [0.15.0] - 2026-12-19

### Added
- **The pairing state names the linked number.** `GET /whatsapp/accounts/{acc}/pairing` now returns `phone` ("+<digits>") while a personal account is connected, so an app can show a `https://wa.me/<number>` QR code that opens a WhatsApp chat with the owner (VasyaApp "My QR code"). The sidecar reads the number from the live session on each state request; no extra WhatsApp traffic. Older sidecars leave the field out. vasya-server 0.4.0, vasya-whatsapp-personal 0.7.0.

## [0.14.7] - 2026-12-18

### Fixed
- **WhatsApp chats keyed by a hidden id show the phone number.** WhatsApp often keeps a direct chat under the contact's LID (`<digits>@lid`) instead of the phone number, even when we started the chat by sending to that number, so the app could only show "Contact …1234". The sidecar now tells the server the number behind each such chat: right after a send to a number, on the first live message of a LID chat (the message states the other side's number, else the library's local LID-to-phone store knows it), from the pairs a history sync carries, when a contact changes number, and once per start for every pair in the local store. The server makes "+<digits>" the chat title only while the chat has no name (empty, a raw id or an earlier number); contact and push names are never replaced, and a name that arrives later wins. No extra WhatsApp requests. New ingest field `phones` (chat id to "+<digits>", with `rename`; at most 5000 per push), ignored by older sidecars. vasya-server 0.3.6, vasya-whatsapp-personal 0.6.4.

## [0.14.6] - 2026-12-18

### Added
- **Delete messages in personal WhatsApp chats.** `POST /whatsapp/accounts/{acc}/chats/{chat}/messages/delete` with `{"messageIds": [...]}` (up to 100) removes your own messages for everyone in the chat. A message from someone else cannot be revoked by us, so it is only dropped from the history kept here; the phone still has it. If one revoke fails, the ones that went through stay deleted and the call reports the error. Before, the app answered "'delete_messages' is not available for WhatsApp accounts yet". vasya-server 0.3.5, vasya-whatsapp-personal 0.6.3 (new `/sessions/{owner}/{account}/revoke`).

## [0.14.5] - 2026-12-18

### Fixed
- **Files and pictures reach WhatsApp groups again.** whatsapp-rust 0.8.0 fails group sends with `400 bad-request` since 2026-12-07: WhatsApp now refuses the per-member identity lookup the library makes before encrypting for a group (upstream #2233, #2256, #2257). The fix is on whatsapp-rust main but not released yet (upstream #2387), so the sidecar pins all whatsapp-rust crates to main at `f793a89` through `[patch.crates-io]` until 0.8.1 ships. vasya-whatsapp-personal 0.6.2.
- **Sending to a number that is not on WhatsApp says so plainly** (404 with the number) instead of a generic send error. vasya-whatsapp-personal 0.6.1.

## [0.14.4] - 2026-12-17

### Fixed
- **The server no longer aborts when the Telegram connection drops.** grammers-mtsender 0.8.1 converts a read error into an `InvocationError` through two `From` impls that call each other, so the first network timeout with a request in flight overflowed the stack and killed the process (`fatal runtime error: stack overflow, aborting`, seen twice on 2026-12-16/17 right after `IO failed: Operation timed out (os error 60)`). The engine now ships a fixed copy in `vendor/grammers-mtsender` that maps each error variant directly, with a regression test. Apps that embed the engine must add `grammers-mtsender` to their `[patch.crates-io]` next to `grammers-session` (see the README). vasya-server 0.3.4.

## [0.14.3] - 2026-12-17

### Fixed
- **Marking a supergroup as read works again.** Supergroups are channels on the wire, but grammers lists them as groups, so the read request went out as `messages.readHistory` and Telegram answered `PEER_ID_INVALID` (502 to the client). The request type now follows the input peer, so supergroups and channels both use `channels.readHistory`.
- **No warning for accounts without a Telegram client.** The chat store asked the Telegram client to list chats for WhatsApp, email and signed-out accounts too and logged "chat refresh failed" on every client connect. That case is now a debug line. vasya-server 0.3.3.

## [0.14.2] - 2026-12-17

### Fixed
- **A malformed account id is no longer claimed.** Any account route claimed a free id on first use, even one no session could have (for example an id with quotes or spaces from a broken client URL). The claimed id then showed up in the account list, took part in sync, and could not be logged out (500 `Invalid account ID`). Such ids now get 400 `not an account id`, and ids claimed by older builds are dropped from `accounts.json` at start. Account ids are at most 128 ASCII letters, digits, `-` and `_`. vasya-server 0.3.2.

## [0.14.1] - 2026-12-17

### Fixed
- **A client that only follows the change feed now gets the chat list on a fresh cache.** On a first start, after the cache was rebuilt, or for an account added later, the store stayed empty until something called the REST chat list, so `sync` and `changes` returned nothing. Both now ask for a dialog listing of every requested account the store has never listed; the chats reach the reader as the next pages (about 5 s for 1611 chats on the reference machine). vasya-server 0.3.1.

## [0.14.0] - 2026-12-17

### Added
- **Chats and messages survive a restart.** vasya-server 0.3.0 keeps Telegram chats and the recently read message pages in `data_dir/store.db` (new crate `vasya-store`, SQLite). After a restart the chat list comes from it at once instead of a full dialog listing (4.2 s for 1611 chats on the reference machine), and an opened chat is read from it instead of from Telegram; the listing still runs in the background and corrects the cache. Live updates (new, edited and deleted messages, read marks from other devices) are written there as they arrive.
- **Delta sync over GraphQL.** `query sync(since, epoch)` returns what changed after a cursor and `subscription changes(since, epoch)` streams it, chat and message rows in their REST shape. A client keeps one number and never reloads a full list after a reconnect; `resetRequired` tells it when its cursor is no longer valid. Scopes `chats:read` + `messages:read` (+ `events:read` for the subscription). See the vasya-server README.
- Chat rows carry `lastMessageDate` (unix seconds), `lastMessageId` and `pinned` (1-based pin order), so a client can sort the list itself.
- The cache stays right under concurrent writes: a dialog listing or message page fetched from Telegram never undoes a live update that landed while it was in flight, a deleted message is remembered even when its page was never cached, the newest page also removes rows above it, a reply to an older message no longer moves the chat preview, an edit or a deletion of the last message updates the preview, and a partial read no longer zeroes the unread counter.
- Live events are published after they are stored, so a client that reacts to an event by calling `sync` already sees it. An event or a sent message that cannot be stored drops the cached pages of its chat, so the next read goes to Telegram instead of serving a page that misses it, and a page fetched before that is not stored. A dialog listing the store could not keep is retried.
- A sync cursor is tied to the account set it was issued for; a cursor reused with other accounts gets `resetRequired`. A cleared or re-listed chat tells old cursors to drop its messages. A cursor without its epoch, or one issued before an account was logged out, is reset too. After a reset, `sync(since: 0)` is the baseline for chats and messages alike.
- New event `telegram:read-inbox` (`accountId`, `chatId`, `maxId`, `stillUnreadCount`) when a chat is read on another device. Link previews in message events carry `webpage_url`, `webpage_site_name`, `webpage_title`, `webpage_description`.

### Security
- Message texts are now stored on the server's disk. Rows are encrypted with ChaCha20-Poly1305 under a key derived from the session master key; ids, dates and the change order are stored in clear.
- Logout deletes the account's rows in one transaction, and a listing or page fetched before the logout cannot write them back. Rows of an account nobody owns are deleted at start-up, and an account id freed by logout is cleared again before anyone claims it, so a new holder of the id never sees the previous one's cache.
- `sync` and `changes` respect the Telegram provider switch, and a running `changes` subscription ends (queued pages included) once Telegram is disabled, the reader no longer owns one of its accounts, or the agent key it connected with is revoked or expires.

## [0.13.4] - 2026-12-17
### Fixed
- **No CORS warnings in Firefox.** With `VASYA_CORS_ORIGIN` set, vasya-server 0.2.4 answers a preflight with the request headers it was asked about instead of `Access-Control-Allow-Headers: *`. Browsers do not let `*` cover `Authorization`, so Firefox warned on every API call of the web client and said it would block them soon. A test checks the preflight.

## [0.13.3] - 2026-12-16

### Added
- **The server says its version.** `GET /api/v1/health` (no auth) answers `{"status": "ok", "service": "vasya-server", "version": "0.2.3"}`, and the startup line "vasya-server listening" carries the version, so a client screen or a log line maps to a release. The web app shows it in Settings.

## [0.13.2] - 2026-12-16

### Fixed
- **Placeholder account ids are no longer claimed.** A request to `/accounts/None/...` made `None` a permanent account of the caller, so `GET /accounts` listed it and clients sent calls to it. vasya-server 0.2.2 answers 400 for `None`, `null`, `undefined` and `NaN` (any case) and drops such entries from the account store when it starts.
- Tab and folder records in REST bodies may omit `account_id`: the server takes it from the path. Before, such a body got 422.

## [0.13.1] - 2026-12-16

### Fixed
- **Voice notes to WhatsApp arrive as voice notes.** Sidecar 0.6.1 reads the length and a 64-bar waveform from the Ogg Opus file and sends it push-to-talk with that length; before, the length was missing and the phone showed an empty player. A file that is not Ogg Opus goes as plain audio instead of a broken voice note.
- **Switching accounts no longer stalls for minutes.** Repeated full Telegram dialog listings (one per switch, plus lookups of unknown chat ids) ran into FLOOD_WAIT. vasya-server 0.2.1 lists an account's dialogs once at a time (concurrent requests share one listing), replays a listing made in the last 60 s instead of fetching again, and paces the replay so the event bus drops no chats. A chat id Telegram does not know is remembered for 10 minutes instead of listing every dialog on each lookup.

## [0.13.0] - 2026-12-16

### Added
- **Unread counters for WhatsApp personal chats**, kept by the engine: live incoming messages add one; reading the chat here (`POST /api/v1/whatsapp/accounts/{acc}/chats/{chat}/read`), reading or marking it unread on the phone (sidecar 0.6.0 follows the phone's read marks), or answering clears it. `GET /api/v1/whatsapp/accounts/{acc}/unread` lists the non-zero counters. Messages that arrived before this version are not counted, and no read receipt is sent to WhatsApp when a chat is opened here.

## [0.12.1] - 2026-12-16

### Changed
- `whatsapp:new-message` is now sent for your own messages too (written on the phone or here), with an `outgoing` flag, so the chat list can move the chat up and show "You: ...".

### Fixed
- Sidecar 0.5.1: the chat with yourself is named "+number (You)" instead of a raw id; a message it cannot show is logged instead of vanishing silently.

## [0.12.0] - 2026-12-16

### Added
- **Edit your own WhatsApp messages** from a linked personal number: `PUT /api/v1/whatsapp/accounts/{acc}/chats/{chat}/messages/{msg}` with `{"text"}` (sidecar 0.5.0, `POST /sessions/{owner}/{account}/edit`). Only your own text messages, within the 15 minutes WhatsApp allows; the stored copy is updated too.

## [0.11.3] - 2026-12-16

### Fixed
- A text message to WhatsApp no longer fails with "Internal server error" when WhatsApp answers `400 bad-request` or the link is down: the sidecar waits for the session and repeats a rejected send once (a rejected message was never delivered, so no duplicates). Failures are now logged with the recipient.

## [0.11.2] - 2026-12-16

### Fixed

- Sending a file no longer fails with "client is not connected" when the WhatsApp link drops and reconnects (keepalive timeout, 503): the sidecar (0.4.2) waits for the session, retries the upload up to 3 times and repeats a send that never left. This is also the likely source of the half-minute delay before a photo went out.

## [0.11.1] - 2026-12-16

### Changed

- The sidecar logs how long uploading and sending a file took (sidecar 0.4.1), to find out why a photo can take half a minute to go out.

## [0.11.0] - 2026-12-16

### Added

- **Sending files from a linked WhatsApp number.** `POST /api/v1/whatsapp/accounts/{acc}/chats/{chat}/media` takes the raw file as the body and `x-file-name`, `x-mime-type`, `x-caption` as headers (the same contract as Telegram's media route). The sidecar uploads it to WhatsApp as a photo, video, voice note, audio file or document by its mime type (up to 40 MB) and keeps its own copy, so the sent file shows in the conversation like a received one. Sidecar 0.4.0.

## [0.10.2] - 2026-12-16

### Added

- **The linked number's own picture** at `GET /api/v1/whatsapp/accounts/{acc}/avatar/me` (the app shows it in the account circle).
- **Authors of old group messages in two-person groups.** Messages stored before 0.10.0 have only a push name. When a group has exactly two members, the sidecar tells the server who the other one is, and the stored names learn that id, so their pictures show.

## [0.10.1] - 2026-12-16

### Fixed

- Messages with no text and no file no longer show as "[media]". Edits, deletions, reactions and the parent of a photo album are not shown at all; contacts, locations, polls and events show as "[contact]", "[location]", "[poll]", "[event]"; anything else shows as "[unsupported message]" and its kind goes to the sidecar log (sidecar 0.3.1).

## [0.10.0] - 2026-12-16

### Added

- **WhatsApp profile pictures** for chats and for the people in groups. The sidecar fetches the small picture of a contact or group from WhatsApp (one request at a time, kept on its disk for a day; "no picture" is remembered for three hours) and the server hands it out at `GET /api/v1/whatsapp/accounts/{acc}/avatar/{jid}` (human session only; only JIDs the account already knows, a chat or a group sender, reach the sidecar).
- **The author's id on group messages.** Group messages from a live link carry the sender's push name as `sender`; they now also carry `sender_id` (the JID), so the app can look the person up. Earlier messages of the same author in the chat learn the id when the next one arrives.

### Changed

- Sidecar 0.3.0. `vasya_channel::Message` has an optional `sender_id` (absent for Telegram and email).

## [0.9.0] - 2026-12-16

### Added

- **WhatsApp attachments.** Photos, videos, voice notes, audio, documents and stickers of a linked personal number are now downloaded by the sidecar (up to 40 MB each, kept on the sidecar's own disk) and shown on the message (`media`: kind, mime, name, size). The app fetches the bytes from `GET /api/v1/whatsapp/accounts/{acc}/messages/{msg}/media` (human session only; only ids the account really has an attachment for are passed to the sidecar). Captions become the message text. Only attachments that arrive from now on, or in the history sync of a fresh link, can be downloaded.
- **Group names.** WhatsApp sends few group subjects with the history, so groups showed up as raw ids. The sidecar now asks for the group list when it connects and after each history sync, and renames the chats the server already has (a title-only push: `rename`; it never creates an empty chat).

### Changed

- Sidecar 0.2.0. `vasya_channel::Message` has an optional `media` field (absent for Telegram and email).

## [0.8.2] - 2026-12-15

### Fixed

- The personal WhatsApp sidecar now stores the chats and recent messages that the phone sends right after linking (history sync). It used to drop them, so a freshly linked number showed one empty-looking chat with a raw id as its title. Up to 50 newest messages per chat are kept, with chat names and group senders when the phone provides them. History arrives only when a number is linked, so an account linked before this version must be removed and linked again to get it.

## [0.8.1] - 2026-12-15

### Changed

- The personal WhatsApp sidecar now registers as a Firefox browser on Mac OS in the phone's Linked devices list. It used to show the library default ("rust", unknown device). It is only a label: the client is still unofficial and the number can still be banned. The label is set at the first pairing, so an already linked account must be removed and linked again to show it.

## [0.8.0] - 2026-12-14

### Added

- Telegram message actions over REST: reply (`replyToMessageId` on the send route), edit own message (`PUT /accounts/{acc}/chats/{chat}/messages/{id}`), delete 1 to 100 messages (`POST .../messages/delete`, returns `{deleted}`), pin and unpin (`POST|DELETE .../messages/{id}/pin`).
- Two agent scopes: `messages:edit` (edit, pin, unpin) and `messages:delete`. Existing keys do not get them; re-issue a key that needs them.

## [0.7.2] - 2026-12-14

### Fixed

- New WhatsApp messages never reached `GET /events` (SSE): events were matched only against the Telegram account list, so every non-Telegram event was dropped. Provider events are now checked against the provider's own accounts for the caller, and the agent account allowlist still applies.

### Added

- Every SSE event for an account now carries a `provider` field (`"telegram"` is added to the existing Telegram events, `"whatsapp"` comes from the provider), so clients can route by messenger. GraphQL subscriptions stay Telegram-only.

## [0.7.1] - 2026-12-14

### Fixed

- Agent keys can now list providers and their accounts (`GET /providers`, `GET /providers/{id}/accounts`, scope `accounts:read`); before, both answered "No agent scope covers this endpoint".
- A key restricted to specific accounts was not restricted on the generic provider routes (`/providers/{id}/accounts/{acc}/...`), so it could read and send through other accounts of the same owner. The account allowlist now applies there too, and the account list shows only allowlisted accounts.

## [0.7.0] - 2026-12-14

### Added

- Several saved translation providers per user ("profiles"): OpenAI-compatible (OpenRouter, OpenAI, local servers) and Anthropic's native Messages API, each with its own model and write-only key. Switch the active one, or pick one per request with `profileId`. `GET /translation/presets` lists ready setups for OpenRouter, Anthropic and OpenAI; the user brings their own key.
- Routes `POST /translation/profiles`, `PUT|DELETE /translation/profiles/{id}`, `POST /translation/profiles/{id}/activate`. All stay human-session only: agent keys cannot read or use translation.

### Changed

- `GET/PUT /translation/settings` still work and now act on the active profile; the response adds `kind`, `active` and `profiles`. A settings file written by an older version is migrated to a "default" profile on first read, with its key kept.

## [0.6.0] - 2026-12-14

### Added

- Personal WhatsApp accounts (opt-in, tier 3), through a separate program, `sidecars/whatsapp-personal`. It links a number as a Web device with an unofficial library; that breaks WhatsApp's terms and the number can be banned, so it never runs inside vasya-server. The server accepts `{"kind":"personal","accept_tos_risk":true}` only when `VASYA_WA_PERSONAL_URL` and `VASYA_WA_PERSONAL_TOKEN` (24+ characters) are set and refuses otherwise.
- `GET /api/v1/whatsapp/accounts/{acc}/pairing` returns the pairing state and the QR text to scan; messages the sidecar receives are pushed to `/api/v1/whatsapp/personal/ingest/{owner}/{acc}` (shared bearer token, constant-time compare) and show up in the generic chat routes and on the event bus.
- Sending from a personal account goes through the same generic `POST .../messages` route.

### Changed

- Linked personal sessions are restarted when the server boots. Only messages received while connected are stored (no history sync). The sidecar's key files are SQLite, mode 0600 and not encrypted.

## [0.5.0] - 2026-12-14

### Added

- WhatsApp provider (`vasya-channel-whatsapp`), registered as `whatsapp`. Two account kinds:
  - **import**: load chats from WhatsApp's "Export chat" text files (iOS and Android layouts, 24-hour and AM/PM clocks, many locales, multi-line messages). Day/month order is detected from the file and can be forced; re-importing the same or a newer export adds only the missing messages.
  - **cloud**: one official Cloud API number. Incoming messages arrive on a public, HMAC-signed webhook (`/api/v1/whatsapp/webhook/{owner}/{account}`, Meta's verify-token handshake included); replies go through the Graph API. Free-form text is refused outside WhatsApp's 24-hour window with an explanation.
- REST: `GET/POST /api/v1/whatsapp/accounts`, `DELETE .../{acc}`, `POST .../{acc}/import`. Chats and messages use the generic `/api/v1/providers/whatsapp/accounts/{acc}/...` routes. Account management is human-session only; agent keys are refused.
- New messages on a cloud number publish a `whatsapp:new-message` event on the SSE and GraphQL bus.
- Accounts, tokens, app secrets and chat history are stored encrypted per user (ChaCha20-Poly1305 under the profile master key, owner and account bound as associated data).

### Changed

- `vasya-channel` 0.2.0: `Message` gains `sender` and `outgoing` (both default when missing), filled by Telegram, email and WhatsApp. Existing JSON clients keep working.

## [0.4.0] - 2026-11-21

### Added

- Telegram QR login in the shared engine and REST API, including token renewal and two-step verification.
