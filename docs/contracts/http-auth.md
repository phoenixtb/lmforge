# HTTP authorization contract

Who may call which route of the daemon, and how refusals look. Reasons:
[ADR-011](../architecture/ADR-011-api-authorization-tiers.md) and
[ADR-014](../architecture/ADR-014-scoped-api-keys.md). Conformance tests: `tests/access_control.rs`,
`every_registered_route_has_the_documented_tier`, `decision_matrix`, `decision_matrix_with_an_admin_key`,
`a_request_through_a_proxy_is_not_trusted_by_its_address`.

`api_key` or `admin_key` is sent as `Authorization: Bearer <key>`. Without an `admin_key`, `api_key` is also the admin
key.

## Tiers

| Tier | Routes | Without a key | With `api_key` | With `admin_key` |
|---|---|---|---|---|
| Public | `/health`, `/metrics`, `/ui/*` | everyone | everyone | everyone |
| Inference | `/v1/*`, `/api/*`, `GET /lf/{status,status/stream,model/list,hardware,engines,sysinfo,catalog,metrics,config}` | clients in `trusted_networks` | everyone | everyone |
| Management | `POST /lf/config`, `POST /lf/model/{pull,switch,unload}`, `DELETE /lf/model/delete/{name}`, `POST /lf/storage/apply`, `POST /lf/migration/{cancel,retry}`, `POST /lf/errors/dismiss`, `GET /lf/logs/{list,tail,stream}`, unknown routes | clients in `trusted_networks` and `management_networks` | as without a key | everyone |
| Loopback | `POST /lf/shutdown` | loopback clients in `trusted_networks` | as without a key | loopback clients |

Defaults: `trusted_networks` is loopback plus the private ranges; `management_networks` is loopback.

**Requests through a proxy.** The client's address is unknown when a request has a header `Forwarded`, `Via`, `X-Real-IP`
or one that starts with `X-Forwarded-`, whatever it contains. An unknown address is not loopback and in no network, except
`0.0.0.0/0`. A proxy that adds none of these headers is not recognised; its own address counts.

**https.** The rules are the same on the plain port and on the port of `[tls]`
([ADR-016](../architecture/ADR-016-built-in-https.md)).

`unsafe_disable_auth = true` turns off every check in this document.

## Web pages and host names

Not applied to the public tier.

- A request with an `Origin` header is refused unless the origin is the desktop app, a page served by this daemon, or
  listed in `cors_allowed_origins`. This applies with a key too. `Origin: null` is refused.
- A request without a valid key is refused when its `Host` is not an IP address, this machine's name, a single-label
  name, a name ending in `.localhost`, `.local` or `.internal`, or listed in `allowed_hosts`.

## Refusals

```json
{ "error": { "message": "…", "type": "unauthorized", "code": "management_key_required" } }
```

| Status | `code` | Meaning |
|---|---|---|
| 401 | `missing_or_invalid_api_key` | client outside `trusted_networks`, or behind a proxy; no valid key |
| 401 | `management_key_required` | client may run models but not manage the daemon without the key |
| 403 | `admin_key_required` | the API key was sent, and this needs the admin key |
| 403 | `loopback_only` | only the daemon's own machine may do this, and not through a proxy |
| 403 | `origin_not_allowed` | web page of an unknown origin |
| 403 | `host_not_allowed` | unknown host name and no valid key |
| 403 | `auth_settings_read_only` | `POST /lf/config` would change a file-only setting, named in `param` |

401 responses carry `WWW-Authenticate: Bearer`.

## `/lf/config`

- `GET` returns `api_key: null` and `admin_key: null` always. `api_key_set` and `admin_key_set` tell whether the daemon
  has them.
- `POST` replaces the configuration. For `api_key`, `admin_key`, `trusted_networks`, `management_networks`,
  `unsafe_disable_auth`, `bind_address`, `cors_allowed_origins`, `allowed_hosts`, `tls` and `data_dir`, an absent or null field
  means unchanged, and a different value is refused with `auth_settings_read_only`. Sending back what `GET`
  returned is always valid.
