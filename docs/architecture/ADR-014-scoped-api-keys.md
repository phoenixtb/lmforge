# ADR-014: One key for running models, one for managing the daemon

- **Status:** Accepted (2026-12-27)
- **Builds on:** [ADR-011](./ADR-011-api-authorization-tiers.md), [ADR-012](./ADR-012-ui-remote-connections.md)
- **Contract:** [http-auth.md](../contracts/http-auth.md)

## Context

The daemon had one key, and it opened every tier of ADR-011. An app that needs a key to run models could therefore also
change settings, delete models and read logs, which quote prompts.

Most apps need no key: on a trusted network they may run models without one, and may not manage. Apps need a key when
`trusted_networks` is closed (`[]`), or when they come from a range it does not contain, such as a tailnet
(100.64.0.0/10). In those setups nothing separated an app from an administrator.

## Decision

1. **An optional second key, `admin_key`.** Without it nothing changes: `api_key` opens everything. With it, `api_key`
   opens the inference tier only, and `admin_key` opens every tier.
2. **On the management and loopback tiers the API key counts as no key.** A client that may manage without a key, by
   default this machine, still may when it sends the API key. On a closed daemon no client may, so the API key is refused
   there from this machine too.
3. **That refusal is its own code, 403 `admin_key_required`.** The key is valid, so 401 would send a client looking for a
   typing mistake. Only the holder of the API key can see it.
4. **`config.toml` is created and saved readable by its owner only** on Linux and macOS, because it can hold both keys.

Alternatives considered:

- **Named keys with scopes, managed over the API.** Needs a key store, rotation and a UI. Two roles are what the tiers
  already distinguish. Rejected until someone needs to revoke one app without the others.
- **A key that only reads.** The API key already reads all state; no use for a third role. Rejected.
- **Refuse the API key on management even where no key is needed.** An app could simply leave the key out, so this would
  protect nothing and break apps on the daemon's own machine. Rejected.

## Consequences

- Setting `admin_key` takes management rights away from everything that uses `api_key`, at the next start.
- A daemon older than this decision ignores `admin_key`, and `api_key` manages it again. Change `api_key` before going
  back to v0.3.0 or earlier.
- Two equal keys separate nothing. The daemon starts and logs a warning.
- Programs on the daemon's own machine still manage it without a key, unless `management_networks` or `trusted_networks`
  is closed.

Code: `Keys` and `AuthPolicy::check` in `src/server/auth.rs`, `owner_only` in `src/config/global.rs`,
`ui/src/lib/http.ts` and `ui/src/lib/components/KeyDialog.svelte`.
