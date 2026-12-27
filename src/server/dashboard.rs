//! The dashboard at `/ui`: where its bundle comes from and how it is served.
//!
//! Release builds carry the bundle inside the binary (cargo feature
//! `dashboard`), so every install has the dashboard that matches its daemon.
//! See `docs/architecture/ADR-013-dashboard-in-the-binary.md`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use tower_http::services::{ServeDir, ServeFile};
use tracing::{info, warn};

/// Files whose names contain a hash of their content, so they never change.
const IMMUTABLE: &str = "/_app/immutable/";

#[derive(Debug, PartialEq)]
enum Bundle {
    Folder(PathBuf),
    #[cfg(feature = "dashboard")]
    BuiltIn,
}

/// Adds `/ui` to `router`, unless there is no bundle or it is turned off.
pub(super) fn mount(router: Router) -> Router {
    match find_bundle(std::env::var_os("LMFORGE_UI_DIR")) {
        Some(bundle) => {
            info!(?bundle, "Serving the dashboard at /ui");
            serve(router, bundle)
        }
        None => {
            info!("No dashboard: /ui is turned off or this build has no bundle");
            router
        }
    }
}

/// `configured` is `LMFORGE_UI_DIR`: a folder to use instead of the bundle in
/// the binary, or an empty value to turn `/ui` off.
fn find_bundle(configured: Option<OsString>) -> Option<Bundle> {
    if let Some(value) = configured {
        if value.is_empty() {
            return None;
        }
        let dir = PathBuf::from(value);
        if dir.join("index.html").is_file() {
            if !is_built_for_ui(&dir) {
                warn!(
                    ui_dir = %dir.display(),
                    "This dashboard bundle was not built for /ui and will show a blank page; \
                     build it with `npm run build:web`"
                );
            }
            return Some(Bundle::Folder(dir));
        }
        warn!(ui_dir = %dir.display(), "LMFORGE_UI_DIR has no index.html; ignoring it");
    }
    default_bundle()
}

#[cfg(feature = "dashboard")]
fn default_bundle() -> Option<Bundle> {
    Some(Bundle::BuiltIn)
}

/// The bundle of the source checkout, for `cargo run`.
#[cfg(not(feature = "dashboard"))]
fn default_bundle() -> Option<Bundle> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/build-web");
    dir.join("index.html")
        .is_file()
        .then_some(Bundle::Folder(dir))
}

/// Whether the bundle in `dir` loads its files from `/ui`. The desktop app's
/// bundle (`npm run build`) loads them from the root, where the daemon has none.
fn is_built_for_ui(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("index.html")).is_ok_and(|html| html.contains("\"/ui/_app/"))
}

/// Paths that are not files are pages of the dashboard, so they get
/// `index.html`. A missing file under `_app/` is an error: answering it with a
/// page would hide it.
fn serve(router: Router, bundle: Bundle) -> Router {
    let files = match bundle {
        Bundle::Folder(dir) => Router::new()
            .nest_service("/_app", ServeDir::new(dir.join("_app")))
            .fallback_service(ServeDir::new(&dir).fallback(ServeFile::new(dir.join("index.html")))),
        #[cfg(feature = "dashboard")]
        Bundle::BuiltIn => Router::new().fallback_service(axum::routing::get(built_in::serve_file)),
    };
    router.nest_service("/ui", files.layer(axum::middleware::from_fn(add_headers)))
}

/// What the page may load is in a policy that its build writes into
/// `index.html` (`ui/svelte.config.js`); a page cannot forbid its own framing
/// there.
async fn add_headers(request: Request, next: Next) -> Response {
    let immutable = request.uri().path().starts_with(IMMUTABLE);
    let mut response = next.run(request).await;
    let keep = immutable
        && (response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED);
    let caching = if keep {
        "public, max-age=31536000, immutable"
    } else {
        // Ask every time, so an upgraded daemon shows its own dashboard.
        "no-cache"
    };
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CACHE_CONTROL, caching),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

#[cfg(feature = "dashboard")]
mod built_in {
    use std::borrow::Cow;

    use axum::body::{Body, Bytes};
    use axum::http::{HeaderMap, StatusCode, Uri, header};
    use axum::response::{IntoResponse, Response};
    use rust_embed::{EmbeddedFile, RustEmbed};

    /// `build.rs` stops the build when this folder holds no bundle for `/ui`.
    #[derive(RustEmbed)]
    #[folder = "ui/build-web"]
    struct Files;

    pub(super) async fn serve_file(uri: Uri, request: HeaderMap) -> Response {
        let Some(file) = find(uri.path().trim_start_matches('/')) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let etag = etag(&file);
        let unchanged = request
            .get(header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|known| known.contains(&etag));
        if unchanged {
            return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
        }
        let content_type = file.metadata.mimetype().to_owned();
        let body = match file.data {
            Cow::Borrowed(bytes) => Bytes::from_static(bytes),
            Cow::Owned(bytes) => Bytes::from(bytes),
        };
        (
            [(header::ETAG, etag), (header::CONTENT_TYPE, content_type)],
            Body::from(body),
        )
            .into_response()
    }

    fn find(path: &str) -> Option<EmbeddedFile> {
        Files::get(path).or_else(|| {
            let is_page = !path.starts_with("_app/");
            is_page.then(|| Files::get("index.html")).flatten()
        })
    }

    fn etag(file: &EmbeddedFile) -> String {
        let hash = file.metadata.sha256_hash();
        let hex: String = hash[..16].iter().map(|b| format!("{b:02x}")).collect();
        format!("\"{hex}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use tower::ServiceExt;

    const SCRIPT: &str = "/_app/immutable/entry/start.js";

    fn folder_bundle(base: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let html = format!(r#"<html><script>import("{base}{SCRIPT}")</script></html>"#);
        std::fs::write(dir.path().join("index.html"), html).unwrap();
        let script = dir.path().join(&SCRIPT[1..]);
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(script, "export {}").unwrap();
        dir
    }

    async fn fetch(router: &Router, request: axum::http::request::Builder) -> Response {
        let request = request.body(Body::empty()).unwrap();
        router.clone().oneshot(request).await.unwrap()
    }

    async fn text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// What both kinds of bundle must do. `script` is a path in the bundle.
    async fn assert_serves_the_dashboard(bundle: Bundle, script: &str) {
        let router = serve(Router::new(), bundle).route("/health", get(|| async { "ok" }));
        for path in ["/ui", "/ui/", "/ui/index.html", "/ui/models"] {
            let response = fetch(&router, Request::get(path)).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let headers = response.headers();
            assert_eq!(
                headers[header::CONTENT_SECURITY_POLICY],
                "frame-ancestors 'none'",
                "{path}"
            );
            assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
            assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
            assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
            let content_type = headers[header::CONTENT_TYPE].to_str().unwrap();
            assert!(content_type.starts_with("text/html"), "{content_type}");
            assert!(text(response).await.contains("/ui/_app/"), "{path}");
        }

        let response = fetch(&router, Request::get(format!("/ui{script}"))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response.headers()[header::CONTENT_TYPE].to_str().unwrap();
        assert!(content_type.contains("javascript"), "{content_type}");
        let caching = response.headers()[header::CACHE_CONTROL].to_str().unwrap();
        assert!(caching.contains("immutable"), "{caching}");

        let missing = fetch(&router, Request::get("/ui/_app/immutable/gone.js")).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(missing.headers()[header::CACHE_CONTROL], "no-cache");

        let head = fetch(&router, Request::head("/ui/")).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(text(head).await, "");
        let post = fetch(&router, Request::post("/ui/")).await;
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);

        let api = fetch(&router, Request::get("/health")).await;
        assert!(!api.headers().contains_key(header::CONTENT_SECURITY_POLICY));
        assert!(!api.headers().contains_key(header::CACHE_CONTROL));
    }

    #[tokio::test]
    async fn a_folder_serves_the_dashboard() {
        let dir = folder_bundle("/ui");
        assert_serves_the_dashboard(Bundle::Folder(dir.path().into()), SCRIPT).await;
    }

    #[test]
    fn an_empty_setting_turns_the_dashboard_off() {
        assert_eq!(find_bundle(Some(OsString::new())), None);
    }

    #[test]
    fn a_configured_folder_comes_first() {
        let dir = folder_bundle("/ui");
        let bundle = find_bundle(Some(dir.path().into()));
        assert_eq!(bundle, Some(Bundle::Folder(dir.path().into())));
    }

    #[test]
    fn a_configured_folder_without_a_bundle_is_ignored() {
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(find_bundle(Some(empty.path().into())), default_bundle());
    }

    #[test]
    fn a_bundle_built_for_the_root_is_reported() {
        assert!(!is_built_for_ui(folder_bundle("").path()));
        assert!(is_built_for_ui(folder_bundle("/ui").path()));
    }

    #[cfg(feature = "dashboard")]
    mod with_the_built_in_bundle {
        use super::*;

        async fn script(router: &Router) -> String {
            let page = text(fetch(router, Request::get("/ui/")).await).await;
            let start = page.find("/_app/immutable/").expect("the page has scripts");
            let end = page[start..].find('"').unwrap();
            page[start..start + end].to_owned()
        }

        #[tokio::test]
        async fn the_binary_serves_the_dashboard() {
            assert_eq!(find_bundle(None), Some(Bundle::BuiltIn));
            let script = script(&serve(Router::new(), Bundle::BuiltIn)).await;
            assert_serves_the_dashboard(Bundle::BuiltIn, &script).await;
        }

        #[tokio::test]
        async fn an_unchanged_file_is_not_sent_again() {
            let router = serve(Router::new(), Bundle::BuiltIn);
            let first = fetch(&router, Request::get("/ui/")).await;
            let etag = first.headers()[header::ETAG].clone();
            let ask = |known: HeaderValue| {
                fetch(
                    &router,
                    Request::get("/ui/").header(header::IF_NONE_MATCH, known),
                )
            };
            let again = ask(etag.clone()).await;
            assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(again.headers()[header::ETAG], etag);
            assert_eq!(again.headers()[header::CACHE_CONTROL], "no-cache");
            assert_eq!(text(again).await, "");
            let other = ask(HeaderValue::from_static("\"older\"")).await;
            assert_eq!(other.status(), StatusCode::OK);
        }
    }
}
