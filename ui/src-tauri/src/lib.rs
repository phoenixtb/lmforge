mod certificate;
mod connection_commands;
mod connections;
mod discovery;
mod engine_client;
mod keys;
mod probe;
mod tray;

use std::sync::Arc;
use std::time::Duration;

use connections::{Connection, Connections, LOCAL_ENGINE};
use engine_client::{EngineClient, PageRequest, ResponseHead, Target};
use keys::{Keys, SystemStore};
use tauri::ipc::Channel;
use tauri::webview::PageLoadEvent;
use tauri::{Emitter, Manager, State};

type Engine<'a> = State<'a, Arc<EngineClient>>;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_os::init())
        .plugin(tauri_plugin_dialog::init())
        // Window close button → hide to tray. "Stop Engine" in tray menu is the
        // only way to stop the daemon. Closing the window never kills the service.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        // A reload leaves the old page's log and chat streams without a reader.
        .on_page_load(|webview, page| {
            if page.event() == PageLoadEvent::Started {
                webview.state::<Arc<EngineClient>>().cancel_all();
            }
        })
        .setup(move |app| {
            // ── macOS: use Regular policy so the app owns the menu bar when focused.
            // Accessory would prevent the menu bar from updating, leaving the previous
            // app's menu visible. We still hide to tray on close (on_window_event above).
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Regular);

            let app_handle = app.handle().clone();

            // ── System tray ──────────────────────────────────────────────────
            // Gracefully degrade when tray is unavailable.
            #[cfg(not(target_os = "android"))]
            {
                if let Err(e) = tray::setup_tray(&app_handle) {
                    eprintln!("⚠ Tray unavailable: {}. Running in window-only mode.", e);
                }
                // Window is shown by visible:true in tauri.conf.json.
                // The on_window_event close handler hides it to tray instead of quitting.
            }

            // The daemon is NOT started here — it must be running independently
            // (via `lmforge start`, `lmforge service`, or the user's shell).
            tauri::async_runtime::spawn(watch_status(app_handle));

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            engine_request,
            cancel_request,
            connection_commands::connections,
            connection_commands::save_connection,
            connection_commands::remove_connection,
            connection_commands::use_connection,
            connection_commands::test_connection,
            connection_commands::save_key,
            discovery::find_engines,
            start_engine,
            restart_engine,
            get_service_status,
        ])
        .build(tauri::generate_context!())
        .expect("error while starting LMForge");
    // Before `run`, which opens the window: the page asks for the connections at once.
    connect(&app).expect("error while starting LMForge");
    app.run(|_, _| {});
}

/// Set up the connection the app was closed with.
fn connect(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let connections = Connections::load(app.path().app_config_dir()?.join("connections.json"));
    let service = app.config().identifier.clone();
    let keys = Arc::new(Keys::new(SystemStore { service }));
    let Connection {
        address,
        certificate,
        ..
    } = connections.active();
    let engine = EngineClient::new(Target::new(&address, certificate.as_deref(), None)?);
    app.manage(connections);
    app.manage(Arc::clone(&keys));
    app.manage(Arc::new(engine));
    // The store may ask the user to unlock it; the window does not wait for that.
    let handle = app.handle().clone();
    std::thread::spawn(move || {
        if let Some(key) = keys.get(&address) {
            handle.state::<Arc<EngineClient>>().set_key(&address, &key);
            let _ = handle.emit("lf:key", ());
        }
    });
    Ok(())
}

/// Tauri command: send a request of the page to the engine (`ui/src/lib/desktop.ts`).
#[tauri::command]
async fn engine_request(
    engine: Engine<'_>,
    request: PageRequest,
    chunks: Channel,
) -> Result<ResponseHead, String> {
    engine.start(request, chunks).await
}

/// Tauri command: cancel the request whose channel has this id.
#[tauri::command]
fn cancel_request(engine: Engine<'_>, id: u32) {
    engine.cancel(id);
}

/// What one look at the engine found.
#[derive(Debug, PartialEq)]
enum Seen {
    Unreachable,
    /// It runs, but does not tell this app its status without the right key.
    Refused,
    /// It runs, but its status did not arrive this time.
    NoStatus,
    Status(serde_json::Value),
}

/// During a large model pull the daemon saturates the link and the CPU, and a
/// shorter timeout makes it look unreachable now and then.
const POLL_TIMEOUT: Duration = Duration::from_secs(8);

async fn look(engine: &EngineClient) -> Seen {
    if !engine.is_healthy(POLL_TIMEOUT).await {
        return Seen::Unreachable;
    }
    let status = engine.own_request(reqwest::Method::GET, "/lf/status", POLL_TIMEOUT);
    match status.await {
        Ok(res) if matches!(res.status().as_u16(), 401 | 403) => Seen::Refused,
        Ok(res) if res.status().is_success() => {
            res.json().await.map_or(Seen::NoStatus, Seen::Status)
        }
        _ => Seen::NoStatus,
    }
}

/// Look at the engine every 2 s and show the result in the tray and the page
/// (events "lf:health" and "lf:status").
///
///  1. The page needs a moment to mount and register its `listen()` handlers;
///     an event sent before that is lost.
///  2. "lf:health" is sent every time, not only on a change, for a page that
///     registers late.
///  3. The engine counts as offline only after several failures in a row. One
///     timeout must not wipe the download progress the page shows.
async fn watch_status(app: tauri::AppHandle) {
    const OFFLINE_THRESHOLD: u32 = 3;
    let engine = Arc::clone(&app.state::<Arc<EngineClient>>());
    let mut failures: u32 = 0;
    tokio::time::sleep(Duration::from_millis(800)).await;

    loop {
        let connection = app.state::<Connections>().active();
        // Dropped halfway when the user switches: it was about the other engine.
        let seen = tokio::select! {
            seen = look(&engine) => seen,
            _ = engine.switched.notified() => {
                failures = 0;
                continue;
            }
        };
        if seen == Seen::Unreachable {
            failures = failures.saturating_add(1);
        } else {
            failures = 0;
            let _ = app.emit("lf:health", serde_json::json!({ "online": true }));
        }
        if let Seen::Status(status) = &seen {
            let _ = app.emit("lf:status", status);
        }
        if failures >= OFFLINE_THRESHOLD {
            let _ = app.emit("lf:health", serde_json::json!({ "online": false }));
            let _ = app.emit("lf:status", stopped_status());
        }
        if failures == 0 || failures >= OFFLINE_THRESHOLD {
            tray::show(&app, &connection, &seen);
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = engine.switched.notified() => failures = 0,
        }
    }
}

fn stopped_status() -> serde_json::Value {
    serde_json::json!({
        "overall_status": "stopped",
        "engine_id": "—",
        "engine_version": "—",
        "running_models": {},
        "metrics": {
            "requests_total": 0,
            "ttft_avg_ms": 0.0,
            "uptime_secs": 0,
            "restart_count": 0
        },
        "last_errors": {},
        "active_pull": null
    })
}

/// Starting and stopping works through the `lmforge` program on this computer. An
/// address of this computer is not enough: a tunnel to another machine has one too.
fn local_only(engine: &EngineClient) -> Result<(), String> {
    if engine.address() == LOCAL_ENGINE {
        return Ok(());
    }
    Err("The app can start and stop only the engine on this computer.".into())
}

/// Build a `lmforge` command that never flashes a console window on Windows.
/// The UI is a GUI-subsystem app; spawning a console-subsystem exe without
/// CREATE_NO_WINDOW makes Windows allocate a visible console for it.
fn lmforge_command(bin: &str) -> tokio::process::Command {
    #[allow(unused_mut)]
    let mut cmd = tokio::process::Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    #[cfg(not(windows))]
    cmd.env("PATH", search_path()); // `lmforge start` finds oMLX there
    cmd
}

/// `PATH` plus the folders of install-core.sh and Homebrew.
/// An app opened from the Dock or a desktop menu does not get the `PATH` of the user's shell.
#[cfg(not(windows))]
fn search_path() -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    with_install_folders(&path, home.as_deref())
}

/// The user's own entries stay first, so a `lmforge` they put in `PATH` wins.
#[cfg(not(windows))]
fn with_install_folders(
    path: &std::ffi::OsStr,
    home: Option<&std::path::Path>,
) -> std::ffi::OsString {
    let mut folders: Vec<_> = std::env::split_paths(path)
        .filter(|folder| !folder.as_os_str().is_empty())
        .collect();
    let installed = home.map(|home| home.join(".local/bin"));
    let shared = ["/opt/homebrew/bin", "/usr/local/bin"].map(std::path::PathBuf::from);
    for folder in installed.into_iter().chain(shared) {
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    std::env::join_paths(folders).unwrap_or_else(|_| path.to_owned())
}

/// The binary that the background service starts, as `lmforge service install` wrote it.
#[cfg(not(windows))]
fn binary_of_service() -> Option<std::path::PathBuf> {
    let home = std::path::PathBuf::from(std::env::var_os("HOME")?);
    let unit = std::fs::read_to_string(home.join(".config/systemd/user/lmforge.service"));
    let plist = std::fs::read_to_string(home.join("Library/LaunchAgents/com.lmforge.daemon.plist"));
    let unit = unit.ok().and_then(|unit| binary_in_unit(&unit));
    let plist = plist.ok().and_then(|plist| binary_in_plist(&plist));
    unit.or(plist).map(Into::into)
}

#[cfg(not(windows))]
fn binary_in_unit(unit: &str) -> Option<String> {
    let command = unit
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart="))?;
    Some(command.strip_suffix(" start --foreground")?.to_string())
}

#[cfg(not(windows))]
fn binary_in_plist(plist: &str) -> Option<String> {
    let arguments = plist.split_once("<key>ProgramArguments</key>")?.1;
    let first = arguments
        .split_once("<string>")?
        .1
        .split_once("</string>")?
        .0;
    let unescaped = first.replace("&lt;", "<").replace("&gt;", ">");
    Some(unescaped.replace("&amp;", "&"))
}

/// Poll the daemon `/health` endpoint until reachability equals `want_up`. Any
/// answer counts: a daemon whose engine still starts, or failed, says 503.
///
/// Lets callers wait for the daemon to come UP after a start, or go DOWN after a
/// stop. Returns `true` once the desired state is observed, `false` on timeout.
async fn wait_for_daemon(engine: &EngineClient, want_up: bool, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let answer = engine.own_request(reqwest::Method::GET, "/health", Duration::from_secs(2));
        if answer.await.is_ok() == want_up {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Spawn `lmforge <args>` fully detached, WITHOUT capturing stdout/stderr.
///
/// CRITICAL on Windows: `lmforge start` / `service restart` spawn a long-lived
/// *detached* daemon. If the UI launches them through a captured pipe
/// (`.output()`), that daemon inherits the pipe's write handle and holds it open
/// for its whole lifetime — so the parent's pipe read never sees EOF and
/// `.output().await` blocks forever (the command logic already finished, but the
/// handle is still held by the daemon that outlives it). Spawning with null
/// stdio creates no pipe to leak; callers detect success by polling `/health`
/// (see `wait_for_daemon`) rather than reading stdout.
#[cfg(windows)]
fn spawn_lmforge_detached(bin: &str, args: &[&str]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    std::process::Command::new(bin)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed to spawn `lmforge {}`: {e}", args.join(" ")))
}

/// Tauri command: start the LMForge engine (called from the "Engine offline" screen).
/// Uses `lmforge start` which is idempotent — safe to call even if already running.
#[tauri::command]
async fn start_engine(engine: Engine<'_>) -> Result<String, String> {
    local_only(&engine)?;
    let lmforge_bin = find_lmforge_binary();

    // Windows: spawn detached + poll /health. Never capture stdout — the detached
    // daemon would inherit the pipe and hang `.output().await` forever.
    #[cfg(windows)]
    {
        spawn_lmforge_detached(&lmforge_bin, &["start"])?;
        return if wait_for_daemon(&engine, true, Duration::from_secs(60)).await {
            Ok("LMForge daemon started.".to_string())
        } else {
            Err(
                "Daemon did not become reachable within 60s. Check %USERPROFILE%\\.lmforge\\logs."
                    .to_string(),
            )
        };
    }

    #[cfg(not(windows))]
    {
        let output = lmforge_command(&lmforge_bin)
            .arg("start")
            .output()
            .await
            .map_err(|e| format!("Failed to spawn lmforge: {e}"))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if output.status.success() || stdout.contains("already running") {
            Ok(stdout)
        } else {
            Err(format!("{stdout}{stderr}"))
        }
    }
}

/// Tauri command: restart the LMForge daemon (run-mode aware).
///
/// If a service unit is installed, delegates to `lmforge service restart` to
/// keep the daemon under the service manager. Otherwise falls back to
/// `lmforge stop` + `lmforge start` (foreground mode).
#[tauri::command]
async fn restart_engine(engine: Engine<'_>) -> Result<String, String> {
    local_only(&engine)?;
    let lmforge_bin = find_lmforge_binary();

    // Windows: explicit stop → wait DOWN → start → wait UP, all via detached
    // spawns and /health polling. Capturing stdout (`.output()`) would deadlock
    // because the restarted daemon inherits the pipe handle (see
    // spawn_lmforge_detached). This is deterministic and independent of whether
    // the autostart Run key is registered.
    #[cfg(windows)]
    {
        spawn_lmforge_detached(&lmforge_bin, &["stop"])?;
        // Confirm the old daemon released the port before starting a new one.
        wait_for_daemon(&engine, false, Duration::from_secs(15)).await;
        spawn_lmforge_detached(&lmforge_bin, &["start"])?;
        return if wait_for_daemon(&engine, true, Duration::from_secs(60)).await {
            Ok("LMForge daemon restarted.".to_string())
        } else {
            Err("Daemon did not become reachable within 60s after restart. Check %USERPROFILE%\\.lmforge\\logs.".to_string())
        };
    }

    #[cfg(not(windows))]
    {
        let args: &[&str] = if is_service_installed(&lmforge_bin).await {
            &["service", "restart"]
        } else {
            // Foreground mode: graceful stop + start.
            let _ = lmforge_command(&lmforge_bin).arg("stop").output().await;
            tokio::time::sleep(Duration::from_millis(1200)).await;
            &["start"]
        };
        let output = lmforge_command(&lmforge_bin)
            .args(args)
            .output()
            .await
            .map_err(|e| format!("Failed to spawn lmforge: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if !output.status.success() && !stdout.contains("already running") {
            return Err(format!("{stdout}{stderr}"));
        }
        // The command returns before the new daemon listens.
        if wait_for_daemon(&engine, true, Duration::from_secs(60)).await {
            Ok(stdout)
        } else {
            Err(
                "Daemon did not become reachable within 60s after restart. Check ~/.lmforge/logs."
                    .to_string(),
            )
        }
    }
}

/// Tauri command: query the service installation and running state.
/// Returns `{ installed: bool, running: bool, output: string }`.
#[tauri::command]
async fn get_service_status() -> serde_json::Value {
    let lmforge_bin = find_lmforge_binary();
    match lmforge_command(&lmforge_bin)
        .args(["service", "status"])
        .output()
        .await
    {
        Ok(o) => {
            let out = String::from_utf8_lossy(&o.stdout).to_string();
            // macOS/Linux print "installed ✓"; Windows prints
            // "registered (HKCU Run key) ✓" — match the parenthetical so we don't
            // miss the ✓ that sits after it (and never match "not registered").
            let installed = out.contains("installed ✓") || out.contains("(HKCU Run key)");
            // Windows has no separate "running" line for autostart; treat the
            // daemon API reachability line as the running signal.
            let running = out.contains("running ✓")
                || out.contains("active (running) ✓")
                || out.contains("reachable at http");
            serde_json::json!({ "installed": installed, "running": running, "output": out })
        }
        Err(e) => {
            serde_json::json!({ "installed": false, "running": false, "error": e.to_string() })
        }
    }
}

/// Check if a LMForge service unit is installed on this host.
/// Only consulted on non-Windows: on Windows restart always drives stop/start
/// detached regardless of the autostart Run key.
#[cfg(not(windows))]
async fn is_service_installed(lmforge_bin: &str) -> bool {
    match lmforge_command(lmforge_bin)
        .args(["service", "status"])
        .output()
        .await
    {
        Ok(o) => {
            let out = String::from_utf8_lossy(&o.stdout);
            // macOS/Linux print "installed ✓"; Windows prints
            // "registered (HKCU Run key) ✓".
            out.contains("installed ✓") || out.contains("(HKCU Run key)")
        }
        Err(_) => false,
    }
}

/// Find the `lmforge` binary. Checks:
/// 1. Next to the current executable (production install)
/// 2. Bundled `bin/` sibling (NSIS UI installer layout)
/// 3. `%LOCALAPPDATA%\lmforge\bin` (install-core.ps1 default)
/// 4. PATH, and on macOS and Linux the folders in `search_path`
fn find_lmforge_binary() -> String {
    use std::path::PathBuf;

    let bin_name = if cfg!(windows) {
        "lmforge.exe"
    } else {
        "lmforge"
    };

    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Ok(exe) = std::env::current_exe() {
        candidates.push(exe.with_file_name(bin_name));
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("bin").join(bin_name));
        }
    }

    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local)
                .join("lmforge")
                .join("bin")
                .join(bin_name),
        );
    }

    #[cfg(not(windows))]
    candidates.extend(std::env::split_paths(&search_path()).map(|folder| folder.join(bin_name)));
    // Installed with LMFORGE_INSTALL_DIR: only the service knows the folder.
    #[cfg(not(windows))]
    candidates.extend(binary_of_service());

    for path in candidates {
        if path.is_file() {
            return path.to_string_lossy().to_string();
        }
    }

    bin_name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_client::tests::{answer, engine, response, target};

    #[cfg(not(windows))]
    #[test]
    fn the_service_names_the_binary_it_starts() {
        let unit = "[Service]\nExecStart=/opt/my tools/lmforge start --foreground\n";
        assert_eq!(binary_in_unit(unit).unwrap(), "/opt/my tools/lmforge");
        assert_eq!(binary_in_unit("[Service]\n"), None);

        let plist = "<key>Label</key><string>com.lmforge.daemon</string>\n\
            <key>ProgramArguments</key>\n<array>\n<string>/opt/a&amp;b/lmforge</string>\n\
            <string>start</string></array>";
        assert_eq!(binary_in_plist(plist).unwrap(), "/opt/a&b/lmforge");
        assert_eq!(binary_in_plist("<plist/>"), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn the_install_folders_follow_the_path_of_the_user() {
        let home = std::path::Path::new("/home/u");
        let path = |path: &str, home| with_install_folders(path.as_ref(), home);
        assert_eq!(
            path("/usr/bin:/bin", Some(home)),
            "/usr/bin:/bin:/home/u/.local/bin:/opt/homebrew/bin:/usr/local/bin"
        );
        assert_eq!(
            path("/usr/local/bin:/home/u/.local/bin:/mine", Some(home)),
            "/usr/local/bin:/home/u/.local/bin:/mine:/opt/homebrew/bin"
        );
        // An empty entry would mean the current folder.
        assert_eq!(path("", None), "/opt/homebrew/bin:/usr/local/bin");
    }

    /// What the app sees of an engine that is healthy and answers `/lf/status` like this.
    async fn seen_with(status: &str, body: &str) -> Seen {
        let (listener, client) = engine().await;
        let (seen, ()) = tokio::join!(look(&client), async {
            answer(&listener, &response("200 OK", "{}")).await;
            let request = answer(&listener, &response(status, body)).await;
            assert!(request.starts_with("GET /lf/status "));
        });
        seen
    }

    #[tokio::test]
    async fn a_refusal_or_failure_is_not_taken_for_a_status() {
        let error = r#"{"error":{"code":"missing_or_invalid_api_key"}}"#;
        assert_eq!(seen_with("401 Unauthorized", error).await, Seen::Refused);
        assert_eq!(seen_with("500 Oops", error).await, Seen::NoStatus);
        assert_eq!(seen_with("200 OK", "not json").await, Seen::NoStatus);
        assert_eq!(
            seen_with("200 OK", r#"{"overall_status":"ready"}"#).await,
            Seen::Status(serde_json::json!({ "overall_status": "ready" }))
        );
    }

    #[tokio::test]
    async fn an_engine_that_is_not_healthy_counts_as_unreachable() {
        let (listener, client) = engine().await;
        let loading = response("503 Service Unavailable", "{}");
        let (seen, _) = tokio::join!(look(&client), answer(&listener, &loading));
        assert_eq!(seen, Seen::Unreachable);
    }

    #[tokio::test]
    async fn waits_until_a_restarted_daemon_answers() {
        let (listener, client) = engine().await;
        let address = listener.local_addr().unwrap();
        drop(listener); // the restart command is back, the daemon does not listen yet
        let up = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let listener = tokio::net::TcpListener::bind(address).await.unwrap();
            answer(&listener, &response("503 Service Unavailable", "{}")).await;
        };
        let wait = wait_for_daemon(&client, true, Duration::from_secs(30));
        assert!(tokio::join!(wait, up).0);
        assert!(!wait_for_daemon(&client, true, Duration::ZERO).await);
    }

    #[tokio::test]
    async fn only_the_engine_on_this_computer_is_started_and_stopped() {
        let (_, tunnel) = engine().await; // another port of this computer
        assert!(local_only(&tunnel).is_err());
        tunnel.connect(target(LOCAL_ENGINE));
        assert!(local_only(&tunnel).is_ok());
    }
}
