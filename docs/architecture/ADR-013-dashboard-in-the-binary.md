# ADR-013: The dashboard is part of the binary

- **Status:** Accepted (2026-12-27)
- **Builds on:** [ADR-012](./ADR-012-ui-remote-connections.md)

## Context

The daemon served `/ui` from a folder, which only the container image and source checkouts had. Installs from GitHub
answered 404. A headless server needs a browser dashboard most, and it was the one without it.

## Decision

1. **Release binaries contain the dashboard**, compiled in by `rust-embed` behind the cargo feature `dashboard`. The
   feature is off by default, so `cargo build` does not need Node. With the feature on and no bundle for `/ui`, `build.rs`
   stops the build.
2. **Which copy is served:** the folder in `LMFORGE_UI_DIR`, else the one in the binary, else, only in builds without the
   feature, `ui/build-web` of the checkout. A release binary therefore never looks for the checkout it was built in.
3. **An empty `LMFORGE_UI_DIR` turns `/ui` off.** Leaving the variable out cannot mean that any more.
4. **One bundle for all platforms**, built once per workflow run and shared by the platform builds. The page's security
   policy lists the hash of its inline script, and separate builds could differ, for example in line endings.
5. **Files with a hash in their name are kept by the browser for good; everything else is checked by `ETag` each time**, so
   an upgraded daemon shows its own dashboard. A missing file under `_app/` is a 404. Answering it with a page, as for
   other unknown paths, would hide a broken bundle.

Alternatives considered:

- **A separate download.** All four core install scripts would change, the dashboard could differ in version from its daemon,
  and uninstalling would have one more thing to remove.
- **`include_dir`, or a table written by `build.rs`.** Both leave content types and hashes to our own code.

## Consequences

- Binaries grow by about 0.8 MB, and `/ui` always matches the daemon.
- Building a release binary needs Node.
- Everyone who can reach the port can load the page, as with the container before. It contains no data; what it does goes
  through the rules of [ADR-011](./ADR-011-api-authorization-tiers.md).
- A change to the dashboard reaches users with a new daemon only.
