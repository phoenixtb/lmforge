use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::util::fetch;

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
    dest_dir: &Path,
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

    let client = fetch::client()?;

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

/// What to tell the user when Hugging Face refuses a file.
fn explain_refusal(error: anyhow::Error, url: &str) -> anyhow::Error {
    let Some(refused) = error.downcast_ref::<fetch::Refused>() else {
        return error;
    };
    if refused.status != reqwest::StatusCode::UNAUTHORIZED {
        return error;
    }
    let repo = url.split("/resolve/").next().unwrap_or(url);
    let repo = repo.trim_start_matches("https://huggingface.co/");
    // 401 stands for a repo that does not exist ("Invalid username or password.")
    // and for a gated one ("Access to model ... is restricted").
    if refused.body.contains("Invalid username") || refused.body.contains("password") {
        anyhow::anyhow!(
            "Model '{repo}' not found on HuggingFace. \
             The repository does not exist or the model ID is misspelled."
        )
    } else {
        anyhow::anyhow!(
            "Model '{repo}' is gated on HuggingFace and requires access approval. \
             Visit https://huggingface.co/{repo} to request access, \
             then set HF_TOKEN=your_hf_token in your environment."
        )
    }
}

/// Where a file is until it is complete and checked. Under its own name it would
/// pass for a model.
fn part_of(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(PART_SUFFIX);
    name.into()
}

/// The end of the names of unfinished files.
pub const PART_SUFFIX: &str = ".part";

/// Which file to work on: `dest` when it is complete, else its part.
///
/// Up to v0.3.3 unfinished files had the name of the complete one. Such a
/// beginning becomes the part. A longer file is another version: it stays until
/// the new one is there.
async fn file_to_fill(fetch: &fetch::Fetch<'_>, dest: &Path) -> Result<PathBuf> {
    let part = part_of(dest);
    let existing = match dest.metadata() {
        Ok(metadata) if metadata.len() > 0 && !part.exists() => metadata.len(),
        _ => return Ok(part),
    };
    match fetch.remote_size(existing).await? {
        Some(size) if size == existing => return Ok(dest.to_path_buf()),
        Some(size) if size > existing => std::fs::rename(dest, &part)?,
        _ => {}
    }
    Ok(part)
}

/// Download a single file, or the rest of it, and check its content.
async fn download_file(
    client: &reqwest::Client,
    url: &str,
    file_name: &str,
    dest: &Path,
    progress_tx: Option<mpsc::Sender<DownloadProgress>>,
    hf_token: Option<&str>,
) -> Result<u64> {
    let mut last_emit = std::time::Instant::now();
    let on_progress = |downloaded, total| {
        let Some(tx) = &progress_tx else { return };
        if last_emit.elapsed().as_millis() > 100 {
            // A reader that is behind misses a step, and the download does not wait.
            let _ = tx.try_send(DownloadProgress::FileProgress {
                file: file_name.to_string(),
                downloaded,
                total,
            });
            last_emit = std::time::Instant::now();
        }
    };
    let fetch = fetch::Fetch {
        client,
        what: "model",
        url,
        token: hf_token,
        retry: fetch::Retry::default(),
    };
    let explain = |e| explain_refusal(e, url);
    let file = file_to_fill(&fetch, dest).await.map_err(explain)?;
    let downloaded = fetch.to_file(&file, on_progress).await.map_err(explain)?;

    let expected = published_sha256(url, hf_token).await.unwrap_or_else(|e| {
        warn!(file = file_name, error = %e, "No checksum from the server; only the size was checked");
        None
    });
    // The whole file is read again, so that a resumed download is covered too.
    if let Some(expected) = expected {
        let path = file.clone();
        let actual = tokio::task::spawn_blocking(move || fetch::sha256_file(&path)).await??;
        if actual != expected {
            // Damaged weights give nonsense without any error.
            let _ = std::fs::remove_file(&file);
            anyhow::bail!(
                "sha256 mismatch for {file_name}: expected {expected}, got {actual}. \
                 Removed corrupt file. Re-run `lmforge pull` to retry."
            );
        }
        debug!(
            file = file_name,
            "sha256 verified against HuggingFace LFS metadata"
        );
    }
    if file != dest {
        std::fs::rename(&file, dest)
            .with_context(|| format!("Cannot rename the finished {}", file.display()))?;
    }

    Ok(downloaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};
    use sha2::{Digest, Sha256};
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
                let sha256 = format!("{:x}", Sha256::digest(bytes));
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

        fn part(&self) -> std::path::PathBuf {
            part_of(&self.dest())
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
        assert!(!hub.dest().exists() && !hub.part().exists());
    }

    #[tokio::test]
    async fn an_unfinished_file_does_not_have_the_name_of_the_model() {
        let hub = MockServer::start().await; // knows no file: every request gets 404
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("m.gguf");
        std::fs::write(part_of(&dest), &WEIGHTS[..4]).unwrap();
        let (client, url) = (reqwest::Client::new(), hub.uri() + FILE);
        let failed = download_file(&client, &url, "m.gguf", &dest, None, None).await;
        assert!(failed.is_err() && !dest.exists());
        assert_eq!(std::fs::read(part_of(&dest)).unwrap(), &WEIGHTS[..4]);
    }

    #[tokio::test]
    async fn a_complete_file_is_not_downloaded_again_and_another_version_is_replaced() {
        let hub = Hub::start(Some(WEIGHTS), WEIGHTS).await;
        std::fs::write(hub.dest(), WEIGHTS).unwrap();
        hub.pull(FILE).await.unwrap();
        assert!(!hub.part().exists());

        std::fs::write(hub.dest(), b"weights of an older, longer version").unwrap();
        hub.pull(FILE).await.unwrap();
        assert_eq!(std::fs::read(hub.dest()).unwrap(), WEIGHTS);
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
    async fn a_refusal_says_whether_the_repo_is_missing_or_gated() {
        let hub = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        for (repo, body, hint) in [
            ("no/such", "Invalid username or password.", "not found"),
            ("is/gated", "Access to model is restricted", "HF_TOKEN"),
        ] {
            let refusal = ResponseTemplate::new(401).set_body_string(body);
            let file = format!("/{repo}/resolve/main/m.gguf");
            let on_hub = Mock::given(path(file.as_str())).respond_with(refusal);
            on_hub.mount(&hub).await;
            let (client, url) = (reqwest::Client::new(), hub.uri() + &file);
            let dest = dir.path().join("m.gguf");
            let result = download_file(&client, &url, "m.gguf", &dest, None, None).await;
            let error = result.unwrap_err().to_string();
            assert!(error.contains(repo) && error.contains(hint), "{error}");
        }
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
}
