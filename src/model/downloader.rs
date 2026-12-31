use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

#[derive(Clone, Debug, serde::Serialize)]
pub enum DownloadProgress {
    Started {
        repo: String,
        files: usize,
    },
    FileProgress {
        file: String,
        downloaded: u64,
        total: u64,
    },
    FileCompleted {
        file: String,
    },
    Completed {
        repo: String,
        total_bytes: u64,
    },
    Failed {
        error: String,
    },
}

/// Download all files for a model from HuggingFace, emitting progress via channel
pub async fn download_model(
    hf_repo: &str,
    files: &[String],
    dest_dir: &std::path::Path,
    progress_tx: Option<mpsc::Sender<DownloadProgress>>,
) -> Result<u64> {
    std::fs::create_dir_all(dest_dir)?;

    // Read HuggingFace token from env — supports both common names
    let hf_token = std::env::var("HF_TOKEN")
        .or_else(|_| std::env::var("HUGGING_FACE_HUB_TOKEN"))
        .ok();

    if hf_token.is_some() {
        debug!("HF token found in environment — will authenticate download requests");
    }

    let client = crate::util::net::internet_client(
        reqwest::Client::builder().timeout(std::time::Duration::from_secs(1800)), // 30 min max per file
    )?;

    let mut total_bytes: u64 = 0;

    if let Some(tx) = &progress_tx {
        let _ = tx
            .send(DownloadProgress::Started {
                repo: hf_repo.to_string(),
                files: files.len(),
            })
            .await;
    }

    // If it's a URL (not an HF repo), download directly
    if hf_repo.contains("://") {
        let filename = hf_repo.split('/').next_back().unwrap_or("model");
        let dest = dest_dir.join(filename);
        total_bytes += download_file(
            &client,
            hf_repo,
            filename,
            &dest,
            progress_tx.clone(),
            hf_token.as_deref(),
        )
        .await?;

        if let Some(tx) = &progress_tx {
            let _ = tx
                .send(DownloadProgress::Completed {
                    repo: hf_repo.to_string(),
                    total_bytes,
                })
                .await;
        }
        return Ok(total_bytes);
    }

    // Download each file from HF sequentially
    // `hf_repo` may be `org/name` OR `org/name@revision`. The latter is
    // used by EXL3 repos (turboderp's convention puts each bits-per-weight
    // on its own git branch with `main` holding only README.md).
    let (repo_id, revision) = crate::model::resolver::split_revision(hf_repo);
    let resolve_ref = revision.unwrap_or("main");

    for file in files {
        let url = format!(
            "https://huggingface.co/{}/resolve/{}/{}",
            repo_id, resolve_ref, file
        );

        let dest = dest_dir.join(file);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }

        match download_file(
            &client,
            &url,
            file,
            &dest,
            progress_tx.clone(),
            hf_token.as_deref(),
        )
        .await
        {
            Ok(bytes) => {
                total_bytes += bytes;
                if let Some(tx) = &progress_tx {
                    let _ = tx
                        .send(DownloadProgress::FileCompleted { file: file.clone() })
                        .await;
                }
            }
            Err(e) => {
                if let Some(tx) = &progress_tx {
                    let _ = tx
                        .send(DownloadProgress::Failed {
                            error: e.to_string(),
                        })
                        .await;
                }
                return Err(e).context(format!("Failed to download {}", file));
            }
        }
    }

    info!(
        repo = hf_repo,
        total_mb = total_bytes / (1024 * 1024),
        "Download complete"
    );

    if let Some(tx) = &progress_tx {
        let _ = tx
            .send(DownloadProgress::Completed {
                repo: hf_repo.to_string(),
                total_bytes,
            })
            .await;
    }

    Ok(total_bytes)
}

/// The sha256 that Hugging Face publishes for the file at `url`, if it has one.
///
/// It comes with the redirect to the CDN, not with the file, so a client that
/// follows redirects never sees it. A redirect on the same host (a renamed
/// repo) comes first; further ones are not followed, the token is not theirs.
async fn published_sha256(url: &str, hf_token: Option<&str>) -> Result<Option<String>> {
    let client = crate::util::net::internet_client(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30)),
    )?;
    let mut url = reqwest::Url::parse(url)?;
    for _ in 0..5 {
        let mut request = client.head(url.clone());
        if let Some(token) = hf_token {
            request = request.bearer_auth(token);
        }
        let resp = request.send().await?;
        if let Some(sha256) = parse_hf_lfs_sha256(resp.headers()) {
            return Ok(Some(sha256));
        }
        let location = resp.headers().get(reqwest::header::LOCATION);
        let Some(next) = location
            .filter(|_| resp.status().is_redirection())
            .and_then(|location| url.join(location.to_str().ok()?).ok())
            .filter(|next| next.origin() == url.origin())
        else {
            break;
        };
        url = next;
    }
    Ok(None)
}

/// Extract the LFS sha256 hex digest that HuggingFace exposes via the
/// `X-Linked-Etag` header (for LFS-tracked files). The header value is a
/// 64-char hex sha256 wrapped in quotes, e.g. `"abc...def"`. Non-LFS files
/// (small `.json`, tokenizer text) lack this header and the function
/// returns None — verification is skipped for them.
fn parse_hf_lfs_sha256(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let raw = headers.get("X-Linked-Etag")?.to_str().ok()?;
    let trimmed = raw.trim_matches('"');
    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(trimmed.to_lowercase())
    } else {
        None
    }
}

/// Compute sha256 of a file on disk in 1 MB chunks. Used to verify completed
/// downloads against the LFS sha256 advertised by HuggingFace. Streaming
/// avoids loading the whole file into memory — important for multi-GB
/// safetensors shards.
fn sha256_file(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Verify a finished download is complete against the advertised size.
///
/// `total_size == 0` means the server sent no usable Content-Length (rare for
/// HF's `resolve` endpoint, but possible for chunked transfers) — we cannot
/// verify and must accept what we got. A non-zero mismatch is always a
/// truncated/corrupt download.
fn verify_complete(file_name: &str, downloaded: u64, total_size: u64) -> Result<()> {
    if total_size > 0 && downloaded != total_size {
        anyhow::bail!(
            "incomplete download for {file_name}: got {downloaded} of {total_size} bytes \
             ({:.1}%). Removed the partial file — re-run `lmforge pull` to retry.",
            (downloaded as f64 / total_size as f64) * 100.0
        );
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// Download a single file with progress bar and resume support
async fn download_file(
    client: &reqwest::Client,
    url: &str,
    file_name: &str,
    dest: &std::path::Path,
    progress_tx: Option<mpsc::Sender<DownloadProgress>>,
    hf_token: Option<&str>,
) -> Result<u64> {
    use futures::StreamExt;

    let expected_sha256 = published_sha256(url, hf_token).await.unwrap_or_else(|e| {
        warn!(file = file_name, error = %e, "No checksum from the server; only the size will be checked");
        None
    });

    let mut downloaded: u64 = 0;
    let mut request = client.get(url);

    // Inject HF token if available
    if let Some(token) = hf_token {
        request = request.bearer_auth(token);
    }

    if dest.exists() {
        let existing = std::fs::metadata(dest)?.len();
        if existing > 0 {
            debug!(url, existing_bytes = existing, "Resuming download");
            request = request.header("Range", format!("bytes={}-", existing));
            downloaded = existing;
        }
    }

    let resp = request
        .send()
        .await
        .map_err(|e| crate::util::net::explain_send_error(e, "model", url))?;

    if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        return Ok(0);
    }

    if !resp.status().is_success() && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            // HuggingFace returns 401 in two very different situations:
            // 1. The repo does not exist (body: "Invalid username or password.")
            // 2. The repo is gated and requires access approval (body: "Access to model ... is restricted")
            // Read the body to tell the user which one it is.
            let body = resp.text().await.unwrap_or_default();
            if body.contains("Invalid username") || body.contains("password") {
                anyhow::bail!(
                    "Model '{}' not found on HuggingFace. \
                     The repository does not exist or the model ID is misspelled.",
                    url.split("/resolve/")
                        .next()
                        .unwrap_or(url)
                        .trim_start_matches("https://huggingface.co/")
                );
            } else {
                // Gated model — needs HF token
                anyhow::bail!(
                    "Model '{}' is gated on HuggingFace and requires access approval. \
                     Visit https://huggingface.co/{} to request access, \
                     then set HF_TOKEN=your_hf_token in your environment.",
                    url.split("/resolve/")
                        .next()
                        .unwrap_or(url)
                        .trim_start_matches("https://huggingface.co/"),
                    url.split("/resolve/")
                        .next()
                        .unwrap_or(url)
                        .trim_start_matches("https://huggingface.co/")
                );
            }
        }
        anyhow::bail!("Download failed: HTTP {}", status);
    }

    let total_size = if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        resp.content_length().unwrap_or(0) + downloaded
    } else {
        resp.content_length().unwrap_or(0)
    };

    let is_partial = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dest)?;

    let mut stream = resp.bytes_stream();
    let mut last_emit = std::time::Instant::now();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("Error reading download stream")?;
        std::io::Write::write_all(&mut file, &chunk)?;
        downloaded += chunk.len() as u64;

        // Emit at most every 100ms
        if last_emit.elapsed().as_millis() > 100 {
            if let Some(tx) = &progress_tx {
                let _ = tx
                    .send(DownloadProgress::FileProgress {
                        file: file_name.to_string(),
                        downloaded,
                        total: total_size,
                    })
                    .await;
            }
            last_emit = std::time::Instant::now();
        }
    }

    // Drop the file handle before re-opening it for hashing so the OS flushes.
    drop(file);

    // Guard against truncated downloads. A dropped connection or an early
    // stream close (proxy, flaky network, interrupted run) can leave a short
    // file on disk that later fails to load with a confusing
    // "tensor data is not within the file bounds" error. When the server
    // advertised a Content-Length, require the on-disk byte count to match
    // exactly — this catches truncation even for non-LFS files that carry no
    // sha256 to verify against.
    if let Err(e) = verify_complete(file_name, downloaded, total_size) {
        let _ = std::fs::remove_file(dest);
        return Err(e);
    }

    // The whole file is read again, so that a resumed download is covered too.
    if let Some(expected) = expected_sha256 {
        let path = dest.to_path_buf();
        match tokio::task::spawn_blocking(move || sha256_file(&path)).await? {
            Ok(actual) if actual == expected => {
                debug!(
                    file = file_name,
                    "sha256 verified against HuggingFace LFS metadata"
                );
            }
            Ok(actual) => {
                let context = if is_partial {
                    "resumed download (mirror metadata may be stale)"
                } else {
                    "full download"
                };
                // Mismatch is critical: corrupt weights → silent inference garbage.
                // Delete the file so the next pull re-downloads cleanly, then bail.
                let _ = std::fs::remove_file(dest);
                anyhow::bail!(
                    "sha256 mismatch for {file_name} ({context}): expected {expected}, got {actual}. \
                     Removed corrupt file. Re-run `lmforge pull` to retry."
                );
            }
            Err(e) => {
                warn!(file = file_name, error = %e, "Failed to verify sha256 — keeping file but skipping integrity check");
            }
        }
    }

    Ok(downloaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn parse_hf_lfs_sha256_extracts_64_char_hex() {
        let mut h = HeaderMap::new();
        let s = "a".repeat(64);
        h.insert(
            "X-Linked-Etag",
            HeaderValue::from_str(&format!("\"{s}\"")).unwrap(),
        );
        assert_eq!(parse_hf_lfs_sha256(&h), Some(s));
    }

    #[test]
    fn parse_hf_lfs_sha256_rejects_non_hex() {
        let mut h = HeaderMap::new();
        h.insert(
            "X-Linked-Etag",
            HeaderValue::from_static(
                "\"not-a-real-sha-just-text-padding-to-the-right-length-12345678\"",
            ),
        );
        assert_eq!(parse_hf_lfs_sha256(&h), None);
    }

    #[test]
    fn parse_hf_lfs_sha256_returns_none_when_header_missing() {
        let h = HeaderMap::new();
        assert_eq!(parse_hf_lfs_sha256(&h), None);
    }

    #[test]
    fn sha256_file_matches_known_vector() {
        let dir = std::env::temp_dir().join("lmforge_sha_test");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("hello.bin");
        std::fs::write(&p, b"hello").unwrap();

        let expected = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert_eq!(sha256_file(&p).unwrap(), expected);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Hugging Face and its CDN: the checksum comes with the redirect only.
    struct Hub {
        hub: MockServer,
        cdn: MockServer,
        dir: tempfile::TempDir,
    }

    const FILE: &str = "/org/repo/resolve/main/m.gguf";
    const WEIGHTS: &[u8] = b"good weights";

    impl Hub {
        async fn start(checksum_of: Option<&[u8]>, served: &[u8]) -> Self {
            let (hub, cdn) = (MockServer::start().await, MockServer::start().await);
            let mut redirect =
                ResponseTemplate::new(302).insert_header("Location", format!("{}/blob", cdn.uri()));
            if let Some(bytes) = checksum_of {
                let sha256 = hex_lower(&Sha256::digest(bytes));
                redirect = redirect.insert_header("X-Linked-Etag", format!("\"{sha256}\""));
            }
            let on_hub = Mock::given(path(FILE)).respond_with(redirect);
            on_hub.mount(&hub).await;
            let whole = ResponseTemplate::new(200).set_body_bytes(served);
            let rest = ResponseTemplate::new(206).set_body_bytes(&served[4..]);
            let resumed = Mock::given(method("GET")).and(header("Range", "bytes=4-"));
            resumed.respond_with(rest).mount(&cdn).await;
            let get = Mock::given(method("GET")).respond_with(whole);
            get.with_priority(9).mount(&cdn).await;
            let dir = tempfile::tempdir().unwrap();
            Self { hub, cdn, dir }
        }

        fn dest(&self) -> std::path::PathBuf {
            self.dir.path().join("m.gguf")
        }

        async fn pull(&self, path: &str) -> Result<u64> {
            let (client, url) = (reqwest::Client::new(), self.hub.uri() + path);
            download_file(&client, &url, "m.gguf", &self.dest(), None, Some("token")).await
        }
    }

    #[tokio::test]
    async fn a_damaged_download_of_the_right_size_is_refused_and_removed() {
        let hub = Hub::start(Some(WEIGHTS), b"bad! weights").await;
        let err = hub.pull(FILE).await.unwrap_err().to_string();
        assert!(err.contains("sha256 mismatch"), "got: {err}");
        assert!(!hub.dest().exists());
    }

    #[tokio::test]
    async fn an_intact_download_is_kept() {
        let hub = Hub::start(Some(WEIGHTS), WEIGHTS).await;
        hub.pull(FILE).await.unwrap();
        assert_eq!(std::fs::read(hub.dest()).unwrap(), WEIGHTS);
    }

    #[tokio::test]
    async fn a_resumed_download_is_checked_from_its_first_byte() {
        let hub = Hub::start(Some(WEIGHTS), WEIGHTS).await;
        std::fs::write(hub.dest(), &WEIGHTS[..4]).unwrap();
        hub.pull(FILE).await.unwrap();
        assert_eq!(std::fs::read(hub.dest()).unwrap(), WEIGHTS);

        std::fs::write(hub.dest(), b"bad!").unwrap();
        assert!(hub.pull(FILE).await.is_err());
        assert!(!hub.dest().exists());
    }

    #[tokio::test]
    async fn a_renamed_repo_still_has_a_checksum() {
        let hub = Hub::start(Some(WEIGHTS), b"bad! weights").await;
        let old = "/org/old-name/resolve/main/m.gguf";
        let moved = ResponseTemplate::new(307).insert_header("Location", FILE);
        let on_hub = Mock::given(path(old)).respond_with(moved);
        on_hub.mount(&hub.hub).await;
        assert!(hub.pull(old).await.is_err());
    }

    #[tokio::test]
    async fn a_file_without_a_published_checksum_is_accepted() {
        let hub = Hub::start(None, WEIGHTS).await;
        hub.pull(FILE).await.unwrap();
        assert!(hub.dest().exists());
    }

    #[tokio::test]
    async fn the_token_is_not_sent_to_the_cdn() {
        let hub = Hub::start(Some(WEIGHTS), WEIGHTS).await;
        hub.pull(FILE).await.unwrap();
        let sent = hub.cdn.received_requests().await.unwrap();
        assert!(!sent.is_empty());
        assert!(
            sent.iter()
                .all(|r| !r.headers.contains_key("authorization"))
        );
    }

    #[test]
    fn verify_complete_accepts_exact_match() {
        assert!(verify_complete("m.gguf", 2_500_000, 2_500_000).is_ok());
    }

    #[test]
    fn verify_complete_accepts_unknown_total() {
        // Server sent no Content-Length — cannot verify, must accept.
        assert!(verify_complete("m.gguf", 760_000_000, 0).is_ok());
    }

    #[test]
    fn verify_complete_rejects_truncated() {
        // The real-world case: 760 MB of an expected 2.5 GB file.
        let err = verify_complete("Qwen3.5-4B.gguf", 760_000_000, 2_500_000_000)
            .unwrap_err()
            .to_string();
        assert!(err.contains("incomplete download"), "got: {err}");
        assert!(err.contains("Qwen3.5-4B.gguf"), "got: {err}");
    }

    #[test]
    fn verify_complete_rejects_overrun() {
        // Defensive: more bytes than advertised is also a mismatch.
        assert!(verify_complete("m.gguf", 3_000, 2_000).is_err());
    }

    #[test]
    fn sha256_file_handles_empty_file() {
        let dir = std::env::temp_dir().join("lmforge_sha_empty");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("empty.bin");
        std::fs::write(&p, b"").unwrap();

        assert_eq!(
            sha256_file(&p).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
