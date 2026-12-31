use anyhow::{Context, Result, bail};
use std::path::PathBuf;

use crate::config::LmForgeConfig;

/// Generate and install the LMForge system service.
/// - macOS  → launchd user agent   (~/Library/LaunchAgents/)
/// - Linux  → systemd user unit    (~/.config/systemd/user/)
/// - Windows → HKCU Run key         (runs at logon, never needs elevation)
///
/// Storage dirs (`data_dir` / `models_dir`) are intentionally NOT injected as
/// env vars into the unit. The bootstrap `config.toml` (`~/.lmforge/config.toml`)
/// holds those settings and is read on every startup. Baking stale env into the
/// unit would shadow any UI-driven change because env outranks the config field.
///
/// The service manager starts the daemon again after a crash, but not after it
/// was told to stop (exit code 0): `lmforge stop` and `/lf/shutdown` must last.
pub fn install(config: &LmForgeConfig) -> Result<()> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lmforge"));
    let exe_path = exe.to_string_lossy().to_string();
    let data_dir = config.data_dir();

    #[cfg(target_os = "macos")]
    install_launchd(&exe_path, &data_dir)?;

    #[cfg(target_os = "linux")]
    install_systemd(&exe_path, &data_dir)?;

    #[cfg(windows)]
    install_run_key(&exe_path, &data_dir, &config.local_url())?;

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = &data_dir;
        bail!("Service installation is not supported on this platform.");
    }

    Ok(())
}

/// True when a LMForge system service unit is installed on this host.
/// Used for run-mode detection to pick the right restart strategy.
pub fn is_service_installed() -> bool {
    #[cfg(target_os = "macos")]
    {
        return launchd_plist_path().map(|p| p.exists()).unwrap_or(false);
    }
    #[cfg(target_os = "linux")]
    {
        return systemd_unit_path().map(|p| p.exists()).unwrap_or(false);
    }
    #[cfg(windows)]
    {
        return run_key_registered();
    }
    #[allow(unreachable_code)]
    false
}

/// Whether the service runs the daemon of this configuration. It is always
/// started without options, so it has the default config file.
#[cfg(unix)]
pub fn service_runs(config: &LmForgeConfig) -> bool {
    let default = home_dir().map(|home| home.join(".lmforge").join("config.toml"));
    is_service_installed()
        && config.data_dir_override().is_none()
        && default.is_ok_and(|default| config.config_path() == default)
}

/// Stop then start the service via the native service manager, so that the new
/// daemon runs under it as well.
pub fn service_restart(config: &LmForgeConfig) -> Result<()> {
    // Best-effort stop (daemon may already be stopped).
    service_stop().ok();
    std::thread::sleep(std::time::Duration::from_secs(2));
    service_start(config)
}

pub fn uninstall() -> Result<()> {
    #[cfg(target_os = "macos")]
    uninstall_launchd()?;

    #[cfg(target_os = "linux")]
    uninstall_systemd()?;

    #[cfg(windows)]
    uninstall_run_key()?;

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    bail!("Service uninstallation is not supported on this platform.");

    Ok(())
}

fn home_dir() -> Result<PathBuf> {
    dirs::home_dir().context("Could not find home directory")
}

/// Minimal XML entity escaping for launchd plist string values.
#[cfg(target_os = "macos")]
#[allow(dead_code)] // exercised by unit tests; reserved for future plist value escaping
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// --- macOS Launchd ---

#[cfg(target_os = "macos")]
static LAUNCHD_LABEL: &str = "com.lmforge.daemon";

#[cfg(target_os = "macos")]
fn launchd_plist_path() -> Result<PathBuf> {
    Ok(home_dir()?
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", LAUNCHD_LABEL)))
}

#[cfg(target_os = "macos")]
fn install_launchd(exe_path: &str, data_dir: &std::path::Path) -> Result<()> {
    let plist_path = launchd_plist_path()?;

    if let Some(parent) = plist_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Cannot create LaunchAgents dir: {}", parent.display()))?;
    }

    let log_dir = data_dir.join("logs");
    std::fs::create_dir_all(&log_dir)
        .with_context(|| format!("Cannot create logs dir: {}", log_dir.display()))?;

    // EnvironmentVariables: PATH only. Storage dirs are read from the
    // bootstrap config.toml (~/.lmforge/config.toml) on every daemon start
    // so UI-driven changes take effect without reinstalling the service unit.
    let env_xml = String::from(
        "        <key>PATH</key>\n        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>\n",
    );

    let plist_content = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>start</string>
        <string>--foreground</string>
    </array>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{log}/daemon.out.log</string>
    <key>StandardErrorPath</key>
    <string>{log}/daemon.err.log</string>
    <key>EnvironmentVariables</key>
    <dict>
{env}    </dict>
</dict>
</plist>"#,
        label = LAUNCHD_LABEL,
        exe = exe_path,
        log = log_dir.to_string_lossy(),
        env = env_xml,
    );

    std::fs::write(&plist_path, plist_content)
        .with_context(|| format!("Cannot write launchd plist: {}", plist_path.display()))?;

    println!("⚙ Loading macOS Launch Agent...");
    let _ = std::process::Command::new("launchctl")
        .args(["unload", plist_path.to_str().unwrap()])
        .output();

    let output = std::process::Command::new("launchctl")
        .args(["load", plist_path.to_str().unwrap()])
        .output()
        .context("Failed to run launchctl load")?;

    if !output.status.success() {
        bail!(
            "Failed to load launchd agent: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    println!("✓ LMForge service installed and started.");
    println!("  It will now start automatically on login.");
    Ok(())
}

#[cfg(target_os = "macos")]
fn uninstall_launchd() -> Result<()> {
    let plist_path = launchd_plist_path()?;
    if plist_path.exists() {
        println!("⚙ Unloading macOS Launch Agent...");
        std::process::Command::new("launchctl")
            .args(["unload", plist_path.to_str().unwrap()])
            .output()?;
        std::fs::remove_file(&plist_path)?;
    }
    println!("✓ LMForge service uninstalled.");
    Ok(())
}

// --- Linux Systemd (User) ---

#[cfg(target_os = "linux")]
static SYSTEMD_SERVICE: &str = "lmforge.service";

#[cfg(target_os = "linux")]
fn systemd_unit_path() -> Result<PathBuf> {
    Ok(home_dir()?
        .join(".config")
        .join("systemd")
        .join("user")
        .join(SYSTEMD_SERVICE))
}

#[cfg(target_os = "linux")]
fn install_systemd(exe_path: &str, data_dir: &std::path::Path) -> Result<()> {
    let unit_path = systemd_unit_path()?;

    if let Some(parent) = unit_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let log_dir = data_dir.join("logs");
    std::fs::create_dir_all(&log_dir)?;

    // PATH only. Storage dirs are read from the bootstrap config.toml on startup;
    // not baked into the unit so UI-driven changes take effect without reinstall.
    let env_lines = String::from("Environment=\"PATH=/usr/local/bin:/usr/bin:/bin\"\n");

    let service_content = format!(
        r#"[Unit]
Description=LMForge LLM Orchestrator
After=network.target

[Service]
Type=simple
ExecStart={exe} start --foreground
Restart=on-failure
RestartSec=3
{env}StandardOutput=append:{log}/daemon.out.log
StandardError=append:{log}/daemon.err.log

[Install]
WantedBy=default.target
"#,
        exe = exe_path,
        env = env_lines,
        log = log_dir.to_string_lossy(),
    );

    std::fs::write(&unit_path, service_content)?;

    println!("⚙ Reloading systemd user daemon...");
    systemctl_user(&["daemon-reload"])?;

    println!("⚙ Enabling and starting lmforge service...");
    systemctl_user(&["enable", "--now", SYSTEMD_SERVICE])?;

    println!("✓ LMForge service installed and started.");
    // Start at boot needs linger (ADR-010): try it, never with sudo.
    let (uid, user) = super::linger::current_user();
    let outcome = super::linger::linger_outcome(super::linger::linger_state(uid, &user), || {
        super::linger::try_enable(uid, &user)
    });
    for line in super::linger::install_message(outcome, &user) {
        println!("  {line}");
    }
    println!("  To view logs: journalctl --user -u lmforge.service -f");
    Ok(())
}

#[cfg(target_os = "linux")]
fn uninstall_systemd() -> Result<()> {
    let unit_path = systemd_unit_path()?;
    if unit_path.exists() {
        println!("⚙ Stopping and disabling systemd service...");
        std::process::Command::new("systemctl")
            .args(["--user", "disable", "--now", SYSTEMD_SERVICE])
            .output()?;
        std::fs::remove_file(&unit_path)?;
        std::process::Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .output()?;
    }
    println!("✓ LMForge service uninstalled.");
    // Linger is per user and other user services may rely on it (ADR-010).
    let (uid, user) = super::linger::current_user();
    if super::linger::linger_state(uid, &user) == Some(true) {
        println!(
            "  systemd linger stays on for {user}; to turn it off: loginctl disable-linger {user}"
        );
    }
    Ok(())
}

// --- Windows HKCU Run key ---
//
// Autostart is a value under HKCU\...\CurrentVersion\Run. Writing HKCU never
// requires elevation, unlike schtasks /SC ONLOGON which fails with "Access is
// denied" for non-elevated users on many hosts. The Run key launches a hidden
// VBS shim via wscript (a GUI host — no console flash at logon); the shim runs
// `lmforge start`, which daemonizes into a detached no-window child.

#[cfg(windows)]
static WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
static WINDOWS_RUN_VALUE: &str = "LMForge";

/// Scheduled task name used by installs ≤ v0.1.5. Only referenced for cleanup.
#[cfg(windows)]
static WINDOWS_LEGACY_TASK_NAME: &str = "LMForge Daemon";

#[cfg(windows)]
static WINDOWS_TASK_LAUNCHER: &str = "daemon-task.vbs";

#[cfg(windows)]
fn wait_for_daemon(url: &str, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if daemon_answers(url) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    false
}

/// Force-terminate every running `lmforge.exe` EXCEPT the current process.
///
/// `taskkill /IM lmforge.exe` matches by image name, so an unfiltered call would
/// also kill the process executing it — `lmforge service restart`/`stop`/
/// `uninstall` are themselves lmforge.exe. On restart that self-kill happens in
/// the stop step, so `service_start()` never runs and the daemon stays down; on
/// uninstall the Run key removal never runs. The `PID ne <self>` filter excludes
/// the invoker so the rest of the command can complete.
#[cfg(windows)]
fn taskkill_other_lmforge() {
    let exclude_self = format!("PID ne {}", std::process::id());
    crate::util::subprocess::hidden("taskkill")
        .args(["/F", "/IM", "lmforge.exe", "/FI", exclude_self.as_str()])
        .output()
        .ok();
}

/// Spawn `lmforge start` detached (daemon mode). Used when the scheduled task
/// has not brought /health up yet during install.
#[cfg(windows)]
fn spawn_lmforge_start(exe_path: &str) -> Result<()> {
    crate::util::subprocess::spawn_detached(std::process::Command::new(exe_path).arg("start"))
        .context("Failed to spawn lmforge start")?;
    Ok(())
}

/// True when the LMForge value exists under the HKCU Run key.
#[cfg(windows)]
fn run_key_registered() -> bool {
    crate::util::subprocess::hidden("reg")
        .args(["query", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Best-effort removal of the scheduled task left behind by installs ≤ v0.1.5.
/// Deleting a per-user task can hit "Access is denied" on some hosts — that is
/// fine; the task is harmless once the Run key takes over, but we try anyway.
#[cfg(windows)]
fn remove_legacy_scheduled_task() {
    let _ = crate::util::subprocess::hidden("schtasks")
        .args(["/End", "/TN", WINDOWS_LEGACY_TASK_NAME])
        .output();
    let _ = crate::util::subprocess::hidden("schtasks")
        .args(["/Delete", "/TN", WINDOWS_LEGACY_TASK_NAME, "/F"])
        .output();
}

/// Register autostart under HKCU\...\Run. No elevation needed, ever.
#[cfg(windows)]
fn install_run_key(exe_path: &str, data_dir: &std::path::Path, url: &str) -> Result<()> {
    let log_dir = data_dir.join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let log_out_path = log_dir.join("daemon.out.log");

    // The launcher lives in the FIXED bootstrap dir (~/.lmforge), not the
    // user-relocatable data_dir — autostart must keep working after the user
    // moves storage to another volume.
    let bootstrap_dir = home_dir()?.join(".lmforge");
    std::fs::create_dir_all(&bootstrap_dir)?;

    // Storage dirs are intentionally NOT baked into the launcher/env.
    // The bootstrap config.toml (~/.lmforge/config.toml) holds those settings
    // and is read by the daemon on every startup.
    //
    // Hidden VBS launcher: the Run key must not point at a console exe —
    // logon would flash a console window. wscript is a GUI host;
    // WshShell.Run style 0 keeps `lmforge start` invisible, and `lmforge start`
    // (daemon mode) spawns a detached no-window child.
    for stale_dir in [&bootstrap_dir, &data_dir.to_path_buf()] {
        let _ = std::fs::remove_file(stale_dir.join("daemon-task.cmd"));
    }
    if data_dir != bootstrap_dir {
        let _ = std::fs::remove_file(data_dir.join(WINDOWS_TASK_LAUNCHER));
    }

    let launcher_path = bootstrap_dir.join(WINDOWS_TASK_LAUNCHER);
    let vbs_content = format!(
        "CreateObject(\"Wscript.Shell\").Run \"\"\"{exe}\"\" start\", 0, False\r\n",
        exe = exe_path
    );
    std::fs::write(&launcher_path, vbs_content).with_context(|| {
        format!(
            "Cannot write autostart launcher: {}",
            launcher_path.display()
        )
    })?;

    let run_cmd = format!("wscript.exe //B \"{}\"", launcher_path.display());
    let out = crate::util::subprocess::hidden("reg")
        .args([
            "add",
            WINDOWS_RUN_KEY,
            "/v",
            WINDOWS_RUN_VALUE,
            "/t",
            "REG_SZ",
            "/d",
            &run_cmd,
            "/f",
        ])
        .output()
        .context("Failed to run reg.exe")?;
    if !out.status.success() {
        bail!(
            "Failed to write autostart Run key:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Installs ≤ v0.1.5 used a scheduled task; drop it so the daemon does not
    // get started twice at logon.
    remove_legacy_scheduled_task();

    println!("✓ LMForge autostart registered (HKCU Run key).");
    println!("  It will now start automatically at logon.");
    println!("  Logs: {}", log_out_path.display());

    // The Run key only fires at logon — bring the daemon up now.
    if !daemon_answers(url) {
        spawn_lmforge_start(exe_path)?;
        if wait_for_daemon(url, std::time::Duration::from_secs(60)) {
            println!("✓ LMForge daemon is reachable at {url}");
        } else {
            println!(
                "⚠ Daemon still not reachable. Check {} or run `lmforge start --foreground`.",
                log_out_path.display()
            );
        }
    }

    Ok(())
}

#[cfg(windows)]
fn uninstall_run_key() -> Result<()> {
    // Stop first (ignore error if not running). Must exclude the current
    // process, otherwise this `lmforge service uninstall` invocation kills
    // itself before the Run key removal below ever runs.
    taskkill_other_lmforge();

    let _ = crate::util::subprocess::hidden("reg")
        .args(["delete", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE, "/f"])
        .output();

    remove_legacy_scheduled_task();

    if let Ok(data_dir) = home_dir().map(|h| h.join(".lmforge")) {
        for name in [WINDOWS_TASK_LAUNCHER, "daemon-task.cmd"] {
            let launcher = data_dir.join(name);
            if launcher.exists() {
                let _ = std::fs::remove_file(launcher);
            }
        }
    }

    println!("✓ LMForge autostart removed.");
    Ok(())
}

/// True when an LMForge daemon answers there, whatever its state. Another program
/// on the port does not count.
fn daemon_answers(url: &str) -> bool {
    use std::io::{Read, Write};
    use std::net::ToSocketAddrs;
    let limit = std::time::Duration::from_secs(1);
    let host = url.trim_start_matches("http://");
    let ask = || -> std::io::Result<String> {
        let address = host.to_socket_addrs()?.next();
        let address = address.ok_or(std::io::ErrorKind::AddrNotAvailable)?;
        let mut stream = std::net::TcpStream::connect_timeout(&address, limit)?;
        stream.set_read_timeout(Some(limit))?;
        stream.set_write_timeout(Some(limit))?;
        // In one piece: a server may answer and close after the first packet.
        let request = format!("GET /health HTTP/1.0\r\nHost: {host}\r\n\r\n");
        stream.write_all(request.as_bytes())?;
        let mut answer = String::new();
        stream.take(4096).read_to_string(&mut answer)?;
        Ok(answer)
    };
    ask().is_ok_and(|answer| answer.contains("min_ui_version"))
}

/// Run `systemctl --user`, a second time when the first one fails: after a glibc
/// or systemd update systemd starts itself again and drops its connections.
#[cfg(target_os = "linux")]
fn systemctl_user(args: &[&str]) -> Result<()> {
    let run = || {
        std::process::Command::new("systemctl")
            .arg("--user")
            .args(args)
            .output()
            .context("Failed to run systemctl")
    };
    let mut out = run()?;
    if !out.status.success() {
        std::thread::sleep(std::time::Duration::from_secs(1));
        out = run()?;
    }
    if !out.status.success() {
        bail!(
            "systemctl --user {} failed (no user session bus?):\n{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

// ── Service control (start / stop / status) ───────────────────────────────────

pub fn service_start(config: &LmForgeConfig) -> Result<()> {
    #[cfg(not(windows))]
    let _ = config; // the service manager knows; Windows has none and asks the daemon

    #[cfg(target_os = "macos")]
    {
        let plist_path = launchd_plist_path()?;
        if !plist_path.exists() {
            bail!("Service not installed. Run `lmforge service install` first.");
        }
        let out = std::process::Command::new("launchctl")
            .args(["start", LAUNCHD_LABEL])
            .output()?;
        if out.status.success() {
            println!("✓ LMForge service started.");
        } else {
            bail!("{}", String::from_utf8_lossy(&out.stderr));
        }
    }

    #[cfg(target_os = "linux")]
    {
        let unit_path = systemd_unit_path()?;
        if !unit_path.exists() {
            bail!("Service not installed. Run `lmforge service install` first.");
        }
        let out = std::process::Command::new("systemctl")
            .args(["--user", "start", SYSTEMD_SERVICE])
            .output()?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr));
        }
        println!("✓ LMForge service started.");
    }

    #[cfg(windows)]
    {
        let url = config.local_url();
        if daemon_answers(&url) {
            println!("✓ LMForge daemon already running.");
        } else {
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("lmforge"));
            spawn_lmforge_start(&exe.to_string_lossy())?;
            if wait_for_daemon(&url, std::time::Duration::from_secs(60)) {
                println!("✓ LMForge daemon started.");
            } else {
                bail!("Daemon did not become reachable within 60s.");
            }
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    bail!("Service control is not supported on this platform.");

    Ok(())
}

pub fn service_stop() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("launchctl")
            .args(["stop", LAUNCHD_LABEL])
            .output()?;
        println!("✓ LMForge service stopped.");
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("systemctl")
            .args(["--user", "stop", SYSTEMD_SERVICE])
            .status()?;
        println!("✓ LMForge service stopped.");
    }

    #[cfg(windows)]
    {
        // End any running lmforge.exe processes (Run key stays registered).
        taskkill_other_lmforge();
        println!("✓ LMForge process terminated.");
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    bail!("Service control is not supported on this platform.");

    Ok(())
}

pub fn service_status(config: &LmForgeConfig) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let installed = launchd_plist_path().map(|p| p.exists()).unwrap_or(false);
        println!(
            "  Service file : {}",
            if installed {
                "installed ✓"
            } else {
                "not installed"
            }
        );
        if installed {
            let out = std::process::Command::new("launchctl")
                .args(["list", LAUNCHD_LABEL])
                .output()?;
            let info = String::from_utf8_lossy(&out.stdout);
            let running = info.contains("\"PID\"") && !info.contains("\"PID\" = 0;");
            println!(
                "  launchd      : {}",
                if running {
                    "running ✓"
                } else {
                    "not running"
                }
            );
        }
    }

    #[cfg(target_os = "linux")]
    {
        let installed = systemd_unit_path().map(|p| p.exists()).unwrap_or(false);
        println!(
            "  Service file : {}",
            if installed {
                "installed ✓"
            } else {
                "not installed"
            }
        );
        if installed {
            let out = std::process::Command::new("systemctl")
                .args(["--user", "is-active", SYSTEMD_SERVICE])
                .output()?;
            let active = String::from_utf8_lossy(&out.stdout).trim() == "active";
            println!(
                "  systemd      : {}",
                if active {
                    "active (running) ✓"
                } else {
                    "inactive"
                }
            );
            let (uid, user) = super::linger::current_user();
            println!(
                "  Linger       : {}",
                super::linger::status_value(super::linger::linger_state(uid, &user), &user)
            );
        }
    }

    #[cfg(windows)]
    {
        let installed = run_key_registered();
        println!(
            "  Autostart    : {}",
            if installed {
                "registered (HKCU Run key) ✓"
            } else {
                "not registered"
            }
        );
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    println!("  Service management is not available on this platform.");

    println!();
    let url = config.local_url();
    // The app looks for "reachable at http", so the other line must not have it.
    if daemon_answers(&url) {
        println!("  Daemon API   : reachable at {url} ✓");
    } else {
        println!("  Daemon API   : not reachable ({url})");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that gives every request the same body.
    fn serve(body: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 1024]);
            let _ = write!(stream, "HTTP/1.0 200 OK\r\n\r\n{body}");
        });
        url
    }

    #[test]
    fn only_an_lmforge_daemon_counts_as_an_answer() {
        assert!(daemon_answers(&serve(r#"{"min_ui_version":"0.3.0"}"#)));
        assert!(!daemon_answers(&serve("<h1>another program</h1>")));

        let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", nobody.local_addr().unwrap());
        drop(nobody);
        assert!(!daemon_answers(&url));
    }

    // ── is_service_installed: logic-level tests ────────────────────────────────

    /// On macOS, `is_service_installed` checks whether the launchd plist file
    /// exists. We can probe this at the unit-test level by verifying the
    /// function returns a bool without panicking and that the return value is
    /// consistent with the filesystem (plist path exists ↔ returns true).
    #[test]
    #[cfg(target_os = "macos")]
    fn service_installed_matches_plist_existence() {
        let installed = is_service_installed();
        let plist_exists = launchd_plist_path().map(|p| p.exists()).unwrap_or(false);
        assert_eq!(
            installed, plist_exists,
            "is_service_installed() must agree with plist-file existence"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn service_installed_matches_unit_file_existence() {
        let installed = is_service_installed();
        let unit_exists = systemd_unit_path().map(|p| p.exists()).unwrap_or(false);
        assert_eq!(
            installed, unit_exists,
            "is_service_installed() must agree with unit-file existence"
        );
    }

    /// `service_restart` is defined as stop + (2-second sleep) + start.
    /// We can only smoke-test that calling it does not panic; actual
    /// service-manager interaction is exercised in integration tests.
    /// This test verifies the logic compiles and the function signature is correct.
    #[test]
    fn service_restart_fn_is_callable() {
        // We do NOT call it here to avoid actually stopping a running service
        // in CI. We just verify the symbol resolves at compile time.
        let _fn_ptr: fn(&LmForgeConfig) -> Result<()> = service_restart;
    }

    // ── xml_escape helper (macOS launchd only) ─────────────────────────────────

    #[test]
    #[cfg(target_os = "macos")]
    fn xml_escape_leaves_clean_strings() {
        assert_eq!(xml_escape("hello world"), "hello world");
        assert_eq!(xml_escape("/usr/local/bin"), "/usr/local/bin");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn xml_escape_replaces_special_chars() {
        assert_eq!(xml_escape("a&b"), "a&amp;b");
        assert_eq!(xml_escape("<tag>"), "&lt;tag&gt;");
        assert_eq!(xml_escape("a>b"), "a&gt;b");
        // Single/double quotes are not escaped (paths don't contain them).
        assert_eq!(
            xml_escape("/usr/local/bin/lmforge"),
            "/usr/local/bin/lmforge"
        );
    }
}
