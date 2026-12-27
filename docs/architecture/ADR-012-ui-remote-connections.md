# ADR-012: How the UI talks to a daemon on another machine

- **Status:** Accepted (2026-12-27) for the browser dashboard; amended 2026-12-28 for the desktop app, which reaches
  daemons on other machines through its Rust side and keeps their keys in the key store of the operating system
- **Builds on:** [ADR-011](./ADR-011-api-authorization-tiers.md), [http-auth.md](../contracts/http-auth.md)

## Context

The daemon serves the dashboard at `/ui`, but the page called `http://localhost:11430`: opened from another machine, it
talked to the viewer's own computer. Since ADR-011, managing a daemon from another machine also needs its key, and the
UI had no way to send one.

Such a page is opened as `http://<address>:11430`. Browsers treat it as insecure, which removes APIs that work on
`localhost` (`crypto.randomUUID`, the clipboard) and makes everything kept by the page a target for injected scripts.

## Decision

1. **The page talks to the daemon that served it**, and to nothing else apart from huggingface.co for model search.
   One module, `ui/src/lib/connection.ts`, knows the address.
2. **The key is kept in the memory of the page only**: not in web storage, a cookie or a URL. A reload asks again.
3. **Only an action of the user opens the key dialog.** Reads that run on load or on a timer raise a banner instead;
   otherwise a poll would reopen a dialog the user has just closed. After a key is entered the refused request is sent
   once more. That is safe for every method, because the daemon refuses before a handler runs.
4. **Live updates use `fetch`, not `EventSource`**, which cannot send an `Authorization` header.
5. **The bundle carries its own content security policy, and the daemon adds the headers a page cannot set for itself.**
   The policy lists the hash of the inline script that starts the page, which changes with every build, so SvelteKit
   writes it. `frame-ancestors`, `nosniff` and `no-referrer` come from the daemon.

Alternatives considered:

- **Keep the key in `localStorage` or `sessionStorage`.** Saves typing after a reload, but any script that ever runs on
  the page can read it, and `localStorage` outlives the visit. Rejected.
- **A session cookie set by the daemon.** Survives reloads and stays out of reach of scripts, but needs login and logout
  routes, session state and protection against cross-site requests, which a header does not. Rejected for now.
- **The key in the query string**, so that `EventSource` can stay. URLs end up in logs and history. Rejected.
- **The whole policy as a header from the daemon.** The daemon would have to parse the bundle to find the script's hash.
  Rejected.

## Amendment: the desktop app (2026-12-28)

6. **Requests of the desktop app go through its Rust side.** The page hands over a path; address and key are added in
   Rust (`ui/src-tauri/src/engine_client.rs`), and the body is streamed back over a Tauri channel. A path cannot name
   another host and redirects are not followed, so the page cannot send the key elsewhere.

Both ways work with a daemon on another machine over plain `http`; this was tried before deciding, on macOS 27 and on
Linux with WebKitGTK 2.50. So this is a choice:

- The app can keep keys in the store of the operating system without the page ever being able to read them. A page that
  makes its own requests needs the key in its memory, and the user would type it at every start.
- One client behaves the same on three systems. Three web views have their own rules for private networks and for
  `http` requests from a page that counts as secure.
- TLS trusts what the operating system trusts, on every system.

It costs a second transport below `request()` (`ui/src/lib/desktop.ts`).

Rejected: Tauri's HTTP plugin. It takes the URL and the headers from the page, so the page would hold the key and could
send it to any address the plugin allows.

7. **The app uses one daemon at a time, out of a list the user keeps.** Switching loads the page again, so nothing of one
   daemon is shown for another. Each request names the daemon its page was loaded for and is refused if that is no
   longer the one in use; a click made just before a switch cannot change the wrong machine.
8. **A connection is known by its address.** The list is `connections.json` in the app's config folder, without keys.
   "This computer" is always in it.
9. **Keys are in the key store of the operating system**, one per address: Keychain, Windows Credential Manager, or a
   Secret Service on Linux. The page can hand a key over and ask whether there is one; no command returns a key. When
   the address of a connection changes, its key is deleted, not carried along: it was meant for the other machine.
10. **Without a key store the key lasts until the app closes**, and the app says so. This is normal on Linux without a
    desktop keyring.
11. **Start, stop, restart and folder pickers are for "This computer" only**, not for every loopback address: a tunnel
    to another machine is a loopback address too.

The key store may ask the user before it gives a key away. The app does not wait for that: it starts without the key and
adds it when it arrives. On macOS this happens after every update, because the Keychain recognises an app by its Apple
developer signature and LMForge has none; it was checked with two builds. "Always Allow" lasts until the next update.

Rejected:

- **An encrypted file for the keys.** Its own key would have to lie next to it.
- **Several daemons side by side.** Every page would have to say whose models, logs and settings it shows, for a need
  nobody has named.

## Consequences

- In a browser the key is typed once per page load, and a password manager does not offer to fill it in. In the desktop
  app it is typed once.
- Over plain `http` the key can be read on the network path. Encrypting it needs a reverse proxy or a tailnet.
- `img-src` allows any address, because the playground shows images the user gives by URL. An injected script could use
  that to send data out; `script-src` is what keeps such a script from running.
- New UI code must work on an insecure page, must send daemon requests through `request()` in `ui/src/lib/http.ts`, and
  must hide what needs the desktop shell when `isDesktop()` is false.
