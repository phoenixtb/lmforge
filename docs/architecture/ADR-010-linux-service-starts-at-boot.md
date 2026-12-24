# ADR-010: The Linux user service starts at boot (systemd linger)

- **Status:** Accepted (2026-12-23)
- **Follows:** headless-Linux deployment feedback (v0.2.0)

## Context

On Linux, `lmforge service install` registers a systemd **user** unit (`~/.config/systemd/user/lmforge.service`,
`WantedBy=default.target`). A user's service manager (`user@<uid>.service`) runs only while that user has a login
session, unless logind's *linger* flag is set for the user. Without linger, a headless server comes back from a
reboot with no API until someone logs in. The installer still promised "starts automatically on login", which is
the wrong promise for a daemon whose main deployment is now headless.

Linger is set with `loginctl enable-linger`, which polkit gates with `org.freedesktop.login1.set-self-linger`.
Whether a user may set it for itself without admin authentication depends on the distribution's policy and the
kind of session: Ubuntu 26.04 allows it over SSH, stricter policies refuse. The install has to handle both.

Alternatives considered:

- **A system unit (root, `/etc/systemd/system`).** Starts at boot without linger, but needs root at install, runs
  outside the user's home and data dir conventions, and splits the service code path between desktop and server.
  Rejected.
- **Only document linger.** Leaves the default broken for the primary headless use. Rejected.

## Decision

1. Every Linux `service install` tries to turn linger on for the installing user, so the service starts at boot.
   On a desktop this changes "starts at login" to "starts at boot"; that is intended for a daemon.
2. It never uses `sudo` and never prompts: `loginctl enable-linger --no-ask-password <uid>`, so `curl | bash`
   cannot hang on a polkit dialog. When polkit refuses, the install still succeeds and prints exactly
   `sudo loginctl enable-linger <user>` with one line on why.
3. The linger state is read from `loginctl show-user <uid> -p Linger --value`, falling back to logind's record in
   `/var/lib/systemd/linger/<user>` when the user has no session. Unreadable (no logind: containers, non-systemd
   hosts) is reported as unknown, not as off.
4. `service status` and `lmforge doctor` show the linger state; the installer's closing message says "starts at
   boot" only when linger is actually on.
5. Uninstall leaves linger on: it is a per-user flag that other user services may depend on. Uninstall prints the
   `loginctl disable-linger` command instead.

Code: `src/cli/linger.rs` (decisions, messages, `loginctl` calls), `src/cli/service.rs` (`install_systemd`,
`service_status`, `uninstall_systemd`), `src/cli/doctor.rs` (`print_service`), `scripts/install-core.sh`,
`scripts/uninstall-core.sh`.

## Consequences

- Headless Linux hosts serve the API after reboot once linger is on. Where polkit refuses, that takes one admin
  command, printed by the installer.
- Desktop Linux users get the daemon at boot rather than at login.
- No behaviour change on macOS (launchd agent) or Windows (HKCU Run key); both still start at login.
- Non-systemd Linux is unchanged and reported as "unknown".
