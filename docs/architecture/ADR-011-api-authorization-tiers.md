# ADR-011: Authorization tiers, and which web pages may call the API

- **Status:** Accepted (2026-12-25)
- **Contract:** [http-auth.md](../contracts/http-auth.md)

## Context

The daemon trusted every request from loopback and private networks, for every route, and answered every web page
(`CorsLayer::permissive`). Three consequences:

- Any web page open on a trusted machine could read `GET /lf/config`, including the API key in plain text, and could
  replace the whole configuration, `unsafe_disable_auth` included.
- Any device on the LAN could delete models, change settings and stop the daemon. `/lf/shutdown` was documented as
  loopback-only, but nothing enforced it.
- With DNS rebinding a page's own domain resolves to `127.0.0.1`. The browser then treats the daemon as the page's own
  origin, so CORS does not apply at all.

Consumers rely on calling `/v1/*` from containers and LAN machines without a key, and that must keep working.

## Decision

1. **Every route has a tier**, given where the route is registered (`api_routes` in `src/server/mod.rs`), so a route
   cannot be added without one. A request that matches no route is treated as management.
   - *Inference* (run models, read state) keeps the rule it had: `trusted_networks` or the key.
   - *Management* (settings, models on disk, logs) needs the key, or a client in `management_networks`, which
     defaults to this machine.
   - *Loopback* (`/lf/shutdown`) is limited to this machine, with or without the key.
2. **`Origin` is checked on the server**, not only expressed in CORS headers: CORS stops a page from reading a
   response, not a `text/plain` POST from taking effect. Allowed are the desktop app, pages the daemon serves, and
   `cors_allowed_origins`.
3. **`Host` is checked on every request without a valid key.** A rebound page's GET carries no `Origin`, and browsers
   send `Sec-Fetch-Site` only to trustworthy URLs, so no header marks such a request as coming from a browser.
   Accepted are IP addresses, this machine's name, names that cannot be registered in public DNS (single-label,
   `.localhost`, `.local`, `.internal`) and `allowed_hosts`. A rebinding page does not know the key, so requests
   with it are exempt.
4. **Settings that decide who may call the daemon change only in `config.toml`.** `GET /lf/config` never returns the
   key, and `POST /lf/config` refuses to change these settings, so API access cannot be turned into more access.

Alternatives considered:

- **Require the key for everything outside loopback.** Simplest and strictest, but breaks every keyless consumer.
  Rejected for now; `trusted_networks = []` gives this behaviour.
- **Check `Host` only on requests with browser headers.** Misses the rebinding GET described above. Rejected.
- **A separate admin key.** Useful once remote UIs manage daemons; left to a later decision.

## Consequences

- LAN clients that manage the daemon now need the key. Inference clients are unaffected.
- A daemon in Docker sees requests from its host as coming from the bridge network, so the host needs the key or a
  `management_networks` entry for management.
- A daemon behind a reverse proxy or reached by a public DNS name needs that name in `allowed_hosts`, or the key.
- A reverse proxy on the same machine makes all its clients look like loopback. It has to authenticate them itself.
- An API key does not protect against other users or programs on the same machine; loopback stays trusted by default.

Code: `src/server/auth.rs` (tiers, decision, refusals), `src/server/origin.rs` (`Origin` and `Host`),
`src/server/mod.rs` (`api_routes`, `cors_layer`), `src/server/native.rs` (`config_get`, `keep_file_only_settings`).
