# CatGuard Webhooks

CatGuard on macOS and Windows supports secure, bidirectional HTTP/HTTPS webhooks
so machines and local sensors (such as `CatDeskDetector`) can arm or disarm
protection without exposing unauthenticated control endpoints on the LAN.

## Overview

- **Disabled by default:** Neither macOS nor Windows opens a listening socket
  until you explicitly enable incoming webhooks in Settings.
- **Default port:** `38471` (configurable).
- **Secrets never live in plaintext config:** Shared secrets are stored in
  macOS Keychain (macOS) and Windows Credential Manager (Windows). **Generate a
  unique shared secret per receiver** so requests captured on the LAN cannot be
  replayed from one machine to another.
- **Independent per-source activation:** Each sender supplies a `source` ID
  (for example `focus-brunnr` or `cat-desk-detector`). Sending `"off"` for one
  source only clears that source and never disarms macOS Focus, Manual Arm, or
  another active webhook source.
- **Loop prevention:** Incoming webhooks never trigger outgoing webhooks.
  Outgoing webhooks fire only on local state changes (for example macOS Focus
  Filter transitions, and optionally Manual Arm if enabled).

## Endpoints

| Method | Path | Auth | Purpose |
| --- | --- | --- | --- |
| `POST` | `/v1/guard` | Required | Set a named remote source `"on"` or `"off"` |
| `GET` | `/v1/status` | Required | Inspect current protection state and active remote sources (also used by Settings **Test**) |
| `GET` | `/v1/health` | None | Minimal liveness probe (`{"ok":true}`); never exposes guard state |

Request bodies are capped at **4,096 bytes**. Requests with unsupported
`Transfer-Encoding` (such as `chunked`) are rejected.

## Authentication (HMAC-SHA256)

Every authenticated request (`POST /v1/guard`, `GET /v1/status`) must include:

- `X-CatGuard-Timestamp`: Unix epoch seconds as an ASCII base-10 integer
  (for example `1798142400`). Must be within `±60` seconds of the receiver's
  wall clock.
- `X-CatGuard-Nonce`: Unique per-request token, `16–64` ASCII characters from
  `[A-Za-z0-9._-]` (recommended: 16 random bytes encoded as 32 lowercase hex
  characters). Receivers reject replayed nonces for at least `120` seconds.
- `X-CatGuard-Signature`: `v1=<64 lowercase hex HMAC-SHA256>`

### Canonical signing string

Compute `body_sha256` as the lowercase hex SHA-256 of the exact raw HTTP body
bytes (for an empty body such as `GET /v1/status`, this is
`e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`).

Build the UTF-8 canonical string with single `\n` (LF) separators and no
trailing newline:

```text
{UPPERCASE_METHOD}\n{PATH}\n{TIMESTAMP}\n{NONCE}\n{BODY_SHA256}
```

- `PATH` is the request path without any query string (e.g. `/v1/guard`).
- Compute `HMAC-SHA256(key = utf8(shared_secret), message = utf8(canonical))`
  and format as `v1=<lowercase hex>`.
- Receivers verify the signature in constant time and only record the nonce in
  the replay cache **after** signature verification succeeds.

### Deterministic test vectors

All implementations (macOS Swift, Windows Rust, Python callers) verify against
these exact vectors using secret `test-secret-0123456789abcdef`:

1. **`POST /v1/guard`**
   - Timestamp: `1798142400`
   - Nonce: `0123456789abcdef0123456789abcdef`
   - Raw body: `{"source":"cat-desk-detector","action":"on"}`
   - Body SHA-256: `2341c1dfe45def612f7667d19e9211eeaf2021f9a7d61445ffac3d586ae0f68f`
   - Expected `X-CatGuard-Signature`: `v1=dbcdae772e74b647d08014c0c011b668a36c60a0e76660efabd712cbe03d52ef`

2. **`GET /v1/status`**
   - Timestamp: `1798142400`
   - Nonce: `fedcba9876543210fedcba9876543210`
   - Raw body: *(empty)*
   - Body SHA-256: `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`
   - Expected `X-CatGuard-Signature`: `v1=728cb673c226742de49cd3d6581a2941a766ef126b1495002dc7ea4ff5fe8677`

## JSON Schemas

### `POST /v1/guard` request

```json
{
  "source": "cat-desk-detector",
  "action": "on",
  "overrideBypass": true,
  "forceRearm": false,
  "ttlSeconds": 300
}
```

- `source` (required): `1–64` ASCII characters matching `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`.
- `action` (required): `"on"` or `"off"`.
- `overrideBypass` (optional boolean, default `true`): When `action == "on"`
  transitions `source` from **inactive to active** while CatGuard is currently
  bypassed, `true` immediately cancels the bypass and re-arms protection.
  Refreshes or retries for an **already-active** source never cancel a bypass
  unless `forceRearm` is explicitly `true`. Ignored when `action == "off"`.
- `forceRearm` (optional boolean, default `false`): When `action == "on"` and
  `true`, cancels an active bypass even if `source` was already active.
- `ttlSeconds` (optional integer, default `0`): `0` (or omitted) means no
  automatic expiry. `1..86400` auto-expires this `source` after `ttlSeconds`
  unless refreshed by another `"on"` request. Outgoing CatGuard-to-CatGuard
  webhooks send a 300-second lease (`ttlSeconds: 300`) and refresh every 120
  seconds while active so peers automatically fail open if the sender sleeps or
  crashes.

### `POST /v1/guard` response (`200 OK`)

```json
{
  "ok": true,
  "source": "cat-desk-detector",
  "action": "on",
  "protection": "guarded",
  "activeSources": ["cat-desk-detector"]
}
```

### `GET /v1/status` response (`200 OK`)

```json
{
  "ok": true,
  "platform": "macos",
  "appVersion": "0.3.1",
  "protection": "input_active",
  "focusActive": false,
  "manualArmActive": false,
  "activeSources": []
}
```

`platform` is `"macos"` or `"windows"`. `protection` is one of
`"input_active"`, `"guarded"`, `"bypassed"`, or `"unavailable"`.

### Error response (`4xx` / `503`)

```json
{
  "ok": false,
  "error": "invalid_signature"
}
```

`503 Service Unavailable` (`{"ok":false,"error":"webhook_secret_unavailable"}`)
is returned if the listener cannot read its configured shared secret.

## Bypass & Recovery Semantics

- A circle gesture, rescue phrase, or menu **Bypass** clears Manual Arm and, if
  Focus or any remote webhook source is active, enters **Bypassed** for five
  continuous minutes of physical-input inactivity before re-arming.
- If an inactive source transitions to `"on"` while bypassed with
  `overrideBypass: true` (the default), CatGuard immediately re-arms.
  Subsequent TTL refreshes or duplicate retries for that already-active source
  extend its lease without interrupting your bypass (unless `forceRearm: true`
  is explicitly sent).
- Disabling incoming webhooks or rotating the incoming secret clears active
  remote triggers so senders can never leave the machine stuck.
- The menu/tray also includes **Clear remote triggers** so a crashed sender can
  never leave a machine stuck.
- Pending auto-updates remain deferred while any remote webhook source is
  active, just like Focus and Manual Arm.

## Python example (for `CatDeskDetector` or scripts)

```python
import hashlib
import hmac
import json
import secrets
import time
import urllib.request


def send_catguard_webhook(
    base_url: str,
    secret: str,
    source: str,
    action: str,
    override_bypass: bool = True,
    ttl_seconds: int = 0,
) -> dict:
    path = "/v1/guard"
    payload = {
        "source": source,
        "action": action,
        "overrideBypass": override_bypass,
    }
    if ttl_seconds > 0:
        payload["ttlSeconds"] = ttl_seconds
    body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    ts = str(int(time.time()))
    nonce = secrets.token_hex(16)
    body_hash = hashlib.sha256(body).hexdigest()
    canonical = f"POST\n{path}\n{ts}\n{nonce}\n{body_hash}".encode("utf-8")
    sig = "v1=" + hmac.new(secret.encode("utf-8"), canonical, hashlib.sha256).hexdigest()

    req = urllib.request.Request(
        base_url.rstrip("/") + path,
        data=body,
        method="POST",
        headers={
            "Content-Type": "application/json",
            "X-CatGuard-Timestamp": ts,
            "X-CatGuard-Nonce": nonce,
            "X-CatGuard-Signature": sig,
        },
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        return json.loads(resp.read().decode("utf-8"))
```
