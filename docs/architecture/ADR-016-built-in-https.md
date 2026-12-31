# ADR-016: https without a proxy, with a certificate compared once

- **Status:** Accepted (2026-12-31)
- **Builds on:** [ADR-011](./ADR-011-api-authorization-tiers.md), [ADR-012](./ADR-012-ui-remote-connections.md)

## Context

The daemon spoke only `http`. On a network that is not the user's alone, everyone on the path could read the key and the
chats. The documented ways out were a tunnel or a reverse proxy, and both are a second system to install and maintain. Most
engines on another machine are at home or in an office, have no public name, and so cannot get a certificate that clients
already trust.

## Decision

1. **A second port, `[tls]`, off by default** (11443). Plain `http` stays on `bind_address`, which can stay at `127.0.0.1`: local
   programs, the health check and `lmforge` commands work as before, and the network gets `https` only.
2. **LMForge makes a certificate unless the user names one.** Key and certificate are in `<data_dir>/tls`, the key readable by
   its owner only. The certificate does not expire. Replacing it is a decision (`lmforge tls --renew`), not an event that breaks
   clients one day.
3. **The desktop app trusts such a certificate by its fingerprint.** It shows the SHA-256 fingerprint, the user compares it with
   `lmforge tls` on the engine's machine, and from then on the app accepts for this engine that certificate and no other. The name
   and the address in it do not matter, so a new IP address changes nothing. The proof that the server has the key is
   still checked in every handshake. A certificate that the operating system trusts needs no comparison.
4. **The key is never sent before the certificate is accepted.** The fingerprint is read in a handshake that the app ends.
5. **The rules of ADR-011 apply unchanged.** `https` says nothing about who the client is. The daemon warns, or refuses to start
   with `LMFORGE_REFUSE_UNSAFE_BIND`, when the port is open to others and there is neither a key nor a trusted network.
6. **HTTP/1.1 only**, as on the plain port.

Alternatives considered:

- **`https` instead of `http` on the same port.** Breaks every local client, or needs guessing the protocol from the first byte.
  Rejected.
- **Trust on first use without asking.** The app would accept whoever answers first, which is the moment an attacker needs.
  Rejected.
- **A certificate authority made by LMForge**, installed on each client. It works in browsers too, but whoever takes its key can
  impersonate every site to those clients. Rejected.
- **Let's Encrypt built in.** Needs a public name and an open port 80 or a DNS provider. Those who have that can use a proxy, or
  `cert_file` and `key_file`. Rejected.
- **On by default.** Opens a port that nobody asked for. Rejected.

## Consequences

- Browsers warn about a certificate that LMForge made, and other clients need the file or the user's own certificate.
- A changed certificate stops the app from connecting until the user compares again. That is the purpose.
- A renewed file of the user's own is read at the next start.
