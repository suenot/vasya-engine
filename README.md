# vasya-engine

The single source of truth for the Vasya messenger engine, shared by every client:

- `crates/vasya-channel`: provider-neutral `ChannelProvider` trait, `Capabilities`, normalized chat/message types and the `ProviderRegistry` (enable/disable at runtime, sessions kept).
- `crates/vasya-channel-email`: IMAP + SMTP provider.
- `crates/vasya-channel-whatsapp`: WhatsApp provider (chat export import, Cloud API, personal accounts through the `sidecars/whatsapp-personal` program).
- `crates/vasya-channel-discord`: Discord bot provider on the `twilight` libraries: server channels as chats, history, send, live messages, and a list of messages that wait for an answer.
- `crates/vasya-core`: Tauri-free Telegram engine (grammers): sessions, updates, media, STT, translation.
- `crates/vasya-server`: REST / GraphQL / SSE API over the core (library and standalone binary). Hosts the Telegram `ChannelProvider` adapter and `/api/v1/providers` (list, accounts, admin-only enable/disable, saved in `providers.json`).
- `vendor/grammers-session`: patched grammers-session (channel-id range; plain private messages stay in the private chat).

Used by [vasyaapp](https://github.com/suenot/vasyaapp) (Tauri + web) and
[vasyaapp-native](https://github.com/suenot/vasyaapp-native) (GPUI, Iced) as a git
dependency pinned to a tag. Fix a bug here once and every client gets it.

## Use it

```toml
[dependencies]
vasya-core = { git = "https://github.com/suenot/vasya-engine", tag = "v0.18.2" }

[patch.crates-io]
grammers-session = { git = "https://github.com/suenot/vasya-engine", tag = "v0.18.2" }
grammers-mtsender = { git = "https://github.com/suenot/vasya-engine", tag = "v0.18.2" }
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

## Check

```sh
cargo test --workspace
```

Provider design: `docs/provider-modules.md` and `docs/discord.md` in the vasya-workspace repo.
