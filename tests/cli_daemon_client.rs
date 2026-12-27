//! Commands that talk to the daemon, run as the user runs them, against a
//! stand-in for a daemon that trusts no network (`trusted_networks = []`).

use std::process::{Command, Output};

use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const REFUSAL: &str = "Unauthorized: a valid Bearer token was not supplied.";

struct Setup {
    /// Stops when it is dropped.
    _daemon: MockServer,
    dir: tempfile::TempDir,
}

impl Setup {
    /// `keys` go into the config file of the commands. The daemon knows `admin`.
    async fn new(keys: &str) -> Self {
        let daemon = MockServer::start().await;
        let authorized = |verb, route| {
            Mock::given(method(verb))
                .and(path(route))
                .and(header("authorization", "Bearer admin"))
        };
        let status = json!({ "overall_status": "ready", "running_models": [] });
        let ok = ResponseTemplate::new(200);
        for mock in [
            authorized("GET", "/lf/status").respond_with(ok.clone().set_body_json(status)),
            authorized("POST", "/lf/model/unload").respond_with(ok.clone()),
            authorized("POST", "/lf/shutdown").respond_with(ok),
            Mock::given(wiremock::matchers::any())
                .respond_with(
                    ResponseTemplate::new(401)
                        .set_body_json(json!({ "error": { "message": REFUSAL } })),
                )
                .with_priority(10),
        ] {
            mock.mount(&daemon).await;
        }
        let dir = tempfile::tempdir().unwrap();
        let config = format!("port = {}\n{keys}\n", daemon.address().port());
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        Self {
            _daemon: daemon,
            dir,
        }
    }

    async fn lmforge(&self, args: &'static [&'static str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lmforge"));
        command
            .args(args)
            .env("LMFORGE_CONFIG", self.dir.path().join("config.toml"))
            .env("LMFORGE_DATA_DIR", self.dir.path())
            .env_remove("LMFORGE_API_KEY")
            .env_remove("LMFORGE_ADMIN_KEY")
            // A proxy for the internet must not see requests to this machine.
            .env("http_proxy", "http://127.0.0.1:1");
        tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap()
    }
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr)
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_work_with_a_daemon_that_wants_the_key() {
    let setup = Setup::new("api_key = 'api'\nadmin_key = 'admin'").await;
    let status = text(&setup.lmforge(&["status"]).await);
    assert!(status.contains("\"overall_status\": \"ready\""), "{status}");
    let unload = setup.lmforge(&["models", "unload"]).await;
    assert!(unload.status.success(), "{}", text(&unload));
    let stop = text(&setup.lmforge(&["stop"]).await);
    assert!(stop.contains("shutting down gracefully"), "{stop}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_command_says_why_and_not_that_nothing_runs() {
    let setup = Setup::new("api_key = 'another'").await;
    let status = text(&setup.lmforge(&["status"]).await);
    assert!(status.contains("is running on port"), "{status}");
    assert!(status.contains(REFUSAL), "{status}");
    let unload = setup.lmforge(&["models", "unload"]).await;
    assert!(!unload.status.success());
    assert!(text(&unload).contains(REFUSAL), "{}", text(&unload));
}

#[tokio::test(flavor = "multi_thread")]
async fn status_tells_no_daemon_from_one_that_does_not_answer() {
    let setup = Setup::new("").await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = format!("port = {port}");
    std::fs::write(setup.dir.path().join("config.toml"), config).unwrap();

    // Connections are accepted by the system, and nobody reads them.
    let silent = text(&setup.lmforge(&["status"]).await);
    assert!(silent.contains("did not answer in time"), "{silent}");
    drop(listener);
    let absent = text(&setup.lmforge(&["status"]).await);
    let expected = format!("not running on port {port}");
    assert!(absent.contains(&expected), "{absent}");
}
