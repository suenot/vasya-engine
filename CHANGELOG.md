# Changelog

## [Unreleased]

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
