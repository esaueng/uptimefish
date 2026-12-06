# Notification webhooks

UptimeWorker posts UTF-8 JSON with `Content-Type: application/json` and a
`UptimeWorker/` user agent. The dispatcher attempts delivery once and treats any
2xx status as successful. Redirect responses fail delivery. Set a signing secret
to authenticate requests. Use HTTPS to protect the event and credentials in transit.

## Payload version 1

Every payload has integer `version` equal to `1`, string `event`, and an object
`links`. The links object may contain `dashboard` and `status_page` HTTP(S) URLs.
Absent links are omitted. Consumers should allow additional fields and handle
unrecognized version and event values explicitly.

| `event` | Additional fields |
| --- | --- |
| `monitor_down` | `monitor`, `started_at`, `failure` |
| `monitor_recovered` | `monitor`, `started_at`, `resolved_at`, `outage_duration_ms` |
| `test` | None |

`monitor` is an object with `id` (unsigned integer), `name` (string), and
`target` (caller-supplied display string). `started_at` and `resolved_at` are
signed Unix timestamps in milliseconds. `outage_duration_ms` is the elapsed
time in whole milliseconds. It is zero if the resolution time is earlier than
the start or the difference cannot be represented by the timestamp type.

`failure` has a stable string `kind` and a human-readable string `description`.
It includes integer `code` only for `kind: "status"`, where it is the HTTP
status returned by the checked target. The initial kinds are `timeout`, `dns`,
`connect`, `tls`, `protocol`, `blocked_address`, `redirect`, `status`,
`body_too_large`, `keyword`, `invalid_json`, `json_missing`, `json_mismatch`,
`dns_mismatch`, `tls_expiring_soon`, `heartbeat_overdue`, and `unknown`. Treat `description` as display text.

```json
{
  "version": 1,
  "event": "monitor_down",
  "monitor": {"id": 42, "name": "Shop", "target": "https://shop.example.com/"},
  "started_at": 1700000000000,
  "failure": {"kind": "status", "description": "The target returned HTTP 503.", "code": 503},
  "links": {"dashboard": "https://uptime.example.com/monitors/42"}
}
```

## Verify a signature

Signed requests include `X-UptimeWorker-Timestamp` (decimal Unix seconds at
dispatch) and `X-UptimeWorker-Signature` (`sha256=` followed by 64 lowercase hex
characters). The key is the signing secret's UTF-8 bytes. The signed bytes are
the timestamp header as sent, a single ASCII period, then the original request
body bytes. Parse the JSON after verifying the signature so changes in JSON
formatting cannot affect verification.

Require exactly one of each signature header, check that the timestamp is within
your accepted clock skew (for example, 5 minutes), and compare the binary tags
in constant time. To reject repeats inside that window, remember previously
accepted signatures for the duration of the window.

```python
import hmac
import re
import time

def authentic(timestamp: str, signature: str, body: bytes, secret: str) -> bool:
    if not re.fullmatch(r"[0-9]{1,20}", timestamp):
        return False
    if abs(int(time.time()) - int(timestamp)) > 300:
        return False
    if not re.fullmatch(r"sha256=[0-9a-f]{64}", signature):
        return False
    signed = timestamp.encode("ascii") + b"." + body
    expected = hmac.digest(secret.encode("utf-8"), signed, "sha256")
    return hmac.compare_digest(expected, bytes.fromhex(signature[7:]))
```
