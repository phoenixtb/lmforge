# ADR-017: Finding engines on the network

- **Status:** Accepted (2026-12-31)
- **Builds on:** [ADR-016](./ADR-016-built-in-https.md)

## Context

To add an engine in the desktop app, the user had to know its IP address, which many networks change now and then. The usual answer
is DNS-SD over multicast DNS: a service announces itself, and programs ask the network for its type. But everybody on the network
can announce anything, under any name.

## Decision

1. **The daemon announces `_lmforge._tcp` with the machine's name and the port, if `[tls]` is enabled** and its port is open to
   others. `announce = false` turns it off. The version is the only other thing it tells, and `/health` tells it too.
2. **Only `https` is announced, and the app lists nothing else.** Whoever announces a false engine gets as far as the comparison of the
   fingerprint, before the app has sent a key. With plain `http` nothing would tell the false engine from the real one, and
   the user would type the key for it.
3. **The app searches when the user asks for it**, for three seconds, in the form for a new engine. No search runs in the background:
   on Windows and macOS the first one can bring up a question of the firewall or about the local network, which should follow a click.
4. **A result fills in the form and nothing else.** The certificate is compared and the key entered as for an address typed by hand.

Alternatives considered:

- **Announce the fingerprint, and skip the comparison.** The announcement is as easy to forge as the engine. Rejected.
- **Scan the subnet for port 11443.** Slow, and looks like an attack to network monitoring. Rejected.
- **The services of the operating systems** (Bonjour, Avahi) instead of a library. Three interfaces, and Avahi is not on every
  Linux server. Rejected.

## Consequences

- Multicast stays within one network segment. Engines in another subnet, behind a tunnel or in a container are added by address.
- An engine on plain `http` is not found. The app says so when a search finds nothing.
