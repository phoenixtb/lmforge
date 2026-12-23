//! systemd "linger" for the Linux user service (ADR-010).
//!
//! The LMForge unit is a systemd *user* unit. Without linger, a user's service
//! manager starts only when that user logs in, so a headless server has no API
//! after a reboot until someone opens an SSH session. With linger, logind
//! starts the user manager at boot. `service install` turns linger on when it
//! is allowed to, never with sudo: polkit usually lets a local desktop user do
//! it but asks for admin over SSH, and the install must never hang on a prompt
//! (`curl | bash`). When refused, it prints the one command to run.
//!
//! Decisions and messages are pure functions; the `loginctl` calls are thin
//! Linux-only shells around them.

/// Result of trying to make the service start at boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LingerOutcome {
    /// Linger was already on.
    AlreadyOn,
    /// Linger was off and this install turned it on.
    EnabledNow,
    /// Linger is off and turning it on needs admin rights.
    Refused,
    /// Linger state could not be read (no `loginctl`, no logind: containers,
    /// non-systemd hosts).
    Unavailable,
}

/// Linger state from `loginctl show-user <user> -p Linger [--value]` output.
pub fn parse_linger(stdout: &str) -> Option<bool> {
    let value = stdout.trim();
    match value.strip_prefix("Linger=").unwrap_or(value) {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Decide the outcome from the current state, calling `try_enable` only when
/// linger is known to be off. `try_enable` reports whether linger is on
/// afterwards.
pub fn linger_outcome(before: Option<bool>, try_enable: impl FnOnce() -> bool) -> LingerOutcome {
    match before {
        Some(true) => LingerOutcome::AlreadyOn,
        None => LingerOutcome::Unavailable,
        Some(false) if try_enable() => LingerOutcome::EnabledNow,
        Some(false) => LingerOutcome::Refused,
    }
}

/// The command that turns linger on for `user`.
pub fn enable_command(user: &str) -> String {
    format!("sudo loginctl enable-linger {user}")
}

/// Lines `service install` prints after the unit is enabled.
pub fn install_message(outcome: LingerOutcome, user: &str) -> Vec<String> {
    match outcome {
        LingerOutcome::AlreadyOn => {
            vec![format!(
                "It starts at boot (systemd linger is on for {user})."
            )]
        }
        LingerOutcome::EnabledNow => vec![format!(
            "It starts at boot: enabled systemd linger for {user}, so no login is needed."
        )],
        LingerOutcome::Refused => vec![
            format!(
                "It starts when {user} logs in. To start it at boot, without a login, run once:"
            ),
            format!("  {}", enable_command(user)),
        ],
        LingerOutcome::Unavailable => vec![format!(
            "It starts when {user} logs in (loginctl unavailable, so start at boot was not set up)."
        )],
    }
}

/// Value of the `Linger` line in `service status` and `lmforge doctor`.
pub fn status_value(state: Option<bool>, user: &str) -> String {
    match state {
        Some(true) => "yes (starts at boot)".to_string(),
        Some(false) => format!("no (starts at login; fix: {})", enable_command(user)),
        None => "unknown (loginctl unavailable)".to_string(),
    }
}

/// The user running this process: numeric uid (what `loginctl` is given) and
/// login name (what the printed command shows).
#[cfg(target_os = "linux")]
pub fn current_user() -> (u32, String) {
    let uid = nix::unistd::getuid();
    let name = nix::unistd::User::from_uid(uid)
        .ok()
        .flatten()
        .map(|u| u.name)
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| uid.to_string());
    (uid.as_raw(), name)
}

/// Current linger state for `uid`.
///
/// `loginctl show-user` fails for a user with no session (for example a
/// command run through `sudo -u`); logind's own record, one file per lingering
/// user under `/var/lib/systemd/linger`, answers then.
#[cfg(target_os = "linux")]
pub fn linger_state(uid: u32, user: &str) -> Option<bool> {
    let shown = std::process::Command::new("loginctl")
        .args(["show-user", &uid.to_string(), "-p", "Linger", "--value"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_linger(&String::from_utf8_lossy(&o.stdout)));
    shown.or_else(|| {
        let records = std::path::Path::new("/var/lib/systemd/linger");
        records.is_dir().then(|| records.join(user).exists())
    })
}

/// Turn linger on without prompting (`--no-ask-password`), reporting whether
/// it is on afterwards.
#[cfg(target_os = "linux")]
pub fn try_enable(uid: u32, user: &str) -> bool {
    let enabled = std::process::Command::new("loginctl")
        .args(["enable-linger", "--no-ask-password", &uid.to_string()])
        .stdin(std::process::Stdio::null())
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    enabled && linger_state(uid, user) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linger_value_output() {
        assert_eq!(parse_linger("yes\n"), Some(true));
        assert_eq!(parse_linger("no\n"), Some(false));
        assert_eq!(parse_linger("Linger=yes\n"), Some(true));
        assert_eq!(parse_linger("Linger=no"), Some(false));
        assert_eq!(parse_linger(""), None);
        assert_eq!(
            parse_linger("Failed to get user: User ID 1001 is not logged in"),
            None
        );
    }

    #[test]
    fn linger_outcome_does_not_try_to_enable_when_already_on_or_unknown() {
        let never = || -> bool { panic!("must not try to enable") };
        assert_eq!(linger_outcome(Some(true), never), LingerOutcome::AlreadyOn);
        assert_eq!(linger_outcome(None, never), LingerOutcome::Unavailable);
    }

    #[test]
    fn linger_outcome_reports_whether_enabling_worked() {
        assert_eq!(
            linger_outcome(Some(false), || true),
            LingerOutcome::EnabledNow
        );
        assert_eq!(
            linger_outcome(Some(false), || false),
            LingerOutcome::Refused
        );
    }

    #[test]
    fn refused_message_gives_the_exact_command() {
        assert_eq!(
            install_message(LingerOutcome::Refused, "alice"),
            vec![
                "It starts when alice logs in. To start it at boot, without a login, run once:"
                    .to_string(),
                "  sudo loginctl enable-linger alice".to_string(),
            ]
        );
    }

    #[test]
    fn install_message_says_boot_only_when_linger_is_on() {
        for outcome in [LingerOutcome::AlreadyOn, LingerOutcome::EnabledNow] {
            let msg = install_message(outcome, "alice").join(" ");
            assert!(msg.contains("starts at boot"), "{msg}");
        }
        for outcome in [LingerOutcome::Refused, LingerOutcome::Unavailable] {
            let msg = install_message(outcome, "alice").join(" ");
            assert!(msg.starts_with("It starts when alice logs in"), "{msg}");
        }
    }

    #[test]
    fn status_value_covers_on_off_and_unknown() {
        assert_eq!(status_value(Some(true), "alice"), "yes (starts at boot)");
        assert_eq!(
            status_value(Some(false), "alice"),
            "no (starts at login; fix: sudo loginctl enable-linger alice)"
        );
        assert_eq!(
            status_value(None, "alice"),
            "unknown (loginctl unavailable)"
        );
    }
}
