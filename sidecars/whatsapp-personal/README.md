# vasya-whatsapp-personal

Optional sidecar that links a **personal** WhatsApp number to vasya-server as a Web device.

> **Warning.** It uses an unofficial client library (whatsapp-rust). That breaks WhatsApp's
> terms of service and **the number can be banned**. Run it on purpose, on a number you can
> afford to lose. vasya-server refuses personal accounts unless this sidecar is configured
> and the request says `accept_tos_risk: true`.

It is a separate program because the library links a different SQLite than the engine's
Telegram session store, and because the risky part should be easy to leave out.

## Run

```sh
export VASYA_WA_PERSONAL_TOKEN="$(openssl rand -hex 24)"   # shared secret, >= 24 characters
cargo run --release                                          # listens on 127.0.0.1:8788

# vasya-server, same token:
export VASYA_WA_PERSONAL_URL=http://127.0.0.1:8788
export VASYA_WA_PERSONAL_TOKEN=...                          # the same value
```

| Variable | Meaning | Default |
| --- | --- | --- |
| `VASYA_WA_PERSONAL_TOKEN` | Shared bearer token (required, 24+ chars) | none |
| `VASYA_WA_PERSONAL_DIR` | Session key files (SQLite, mode 0600, **not encrypted**) | `./wa-personal` |
| `VASYA_WA_PERSONAL_PORT` | Loopback port | `8788` |
| `VASYA_SERVER_URL` | Where received messages are pushed | `http://127.0.0.1:8787` |

## Link a number

1. `POST /api/v1/whatsapp/accounts` with `{"kind":"personal","label":"Me","accept_tos_risk":true}`.
2. `GET /api/v1/whatsapp/accounts/{id}/pairing` returns `{"state":"waiting_qr","qr":"..."}`. Draw `qr` as a QR code.
3. On the phone: WhatsApp > Linked devices > Link a device > scan.
4. The state becomes `connected`. Messages that arrive from now on are stored; there is no history sync.

Removing the account deletes the key files. Also unlink the device on the phone.

## Interface (loopback, bearer token)

`POST /sessions/{owner}/{account}/start`, `GET /sessions/{owner}/{account}`,
`POST /sessions/{owner}/{account}/send`, `DELETE /sessions/{owner}/{account}`.
Received messages go to `POST {VASYA_SERVER_URL}/api/v1/whatsapp/personal/ingest/{owner}/{account}`.
