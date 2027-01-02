//! Downloads large files over connections that break.
//!
//! A model takes minutes to hours to arrive, so a dropped connection on the way is
//! normal. The file is then continued where it stopped. Whether its content is
//! right is for the caller to check, over the whole file.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use reqwest::{Client, StatusCode, header};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

/// So long without a byte means the connection is gone. There is no limit on the
/// whole download: that would only refuse large files on slow lines.
const IDLE_LIMIT: Duration = Duration::from_secs(60);

/// A client for downloads.
pub fn client() -> Result<Client> {
    super::net::internet_client(
        Client::builder()
            .user_agent(concat!("lmforge/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(IDLE_LIMIT),
    )
}

/// When to try again.
#[derive(Debug, Clone, Copy)]
pub struct Retry {
    /// Doubles with each try in a row that brought nothing.
    pub first_wait: Duration,
    /// Tries in a row without a byte before giving up.
    pub tries: u32,
    /// The same while nothing has come at all: then it is no broken connection
    /// but no connection, and the user should hear that soon.
    pub tries_at_start: u32,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            first_wait: Duration::from_secs(1),
            tries: 7,
            tries_at_start: 2,
        }
    }
}

const LONGEST_WAIT: Duration = Duration::from_secs(30);

impl Retry {
    fn wait(&self, failures: u32) -> Duration {
        let wait = self.first_wait * 2u32.saturating_pow(failures.saturating_sub(1).min(10));
        // Up to a quarter more, so that several machines do not come back together.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let jitter = now.map_or(0, |now| now.subsec_millis() % 256);
        wait.min(LONGEST_WAIT) * (1024 + jitter) / 1024
    }
}

/// What to download.
pub struct Fetch<'a> {
    pub client: &'a Client,
    /// For messages: "model", "engine".
    pub what: &'a str,
    pub url: &'a str,
    /// Sent to the host of `url` only, not to where it redirects.
    pub token: Option<&'a str>,
    pub retry: Retry,
}

enum Asked {
    Answer(reqwest::Response),
    /// Worth another try.
    Nothing(anyhow::Error),
}

enum Ended {
    /// The whole file is there, with this size.
    Complete(u64),
    /// Worth another try.
    Broken(anyhow::Error),
}

impl Fetch<'_> {
    /// Download to `dest` and return the size of the file. What `dest` already
    /// holds is taken for the beginning of the file. After an error it keeps what
    /// has arrived, so that another call continues there.
    ///
    /// `on_progress` gets the bytes in the file and its whole size (0: unknown).
    pub async fn to_file(&self, dest: &Path, mut on_progress: impl FnMut(u64, u64)) -> Result<u64> {
        let at_start = size_of(dest)?;
        // Not the last size: a server that ignores the range starts again each time.
        let mut furthest = at_start;
        let mut failures = 0;
        loop {
            let existing = size_of(dest)?;
            let cause = match self.attempt(dest, existing, &mut on_progress).await? {
                Ended::Complete(size) => return Ok(size),
                Ended::Broken(cause) => cause,
            };
            let now = size_of(dest)?;
            failures = if now > furthest { 1 } else { failures + 1 };
            furthest = furthest.max(now);
            let tries = match furthest > at_start {
                true => self.retry.tries,
                false => self.retry.tries_at_start,
            };
            if failures >= tries {
                return Err(cause);
            }
            let wait = self.retry.wait(failures);
            debug!(url = self.url, cause = format!("{cause:#}"), "Interrupted");
            warn!(
                bytes = now,
                cause = cause.to_string().lines().next(),
                "Download interrupted — trying again in {} s",
                wait.as_secs_f32().round()
            );
            tokio::time::sleep(wait).await;
        }
    }

    /// The size of the file on the server, if it says so. `existing` bytes are
    /// not asked for again, and the rest is not read.
    pub async fn remote_size(&self, existing: u64) -> Result<Option<u64>> {
        let mut failures = 0;
        loop {
            let cause = match self.ask(existing).await? {
                Asked::Answer(response) => return Ok(size_on_server(&response, existing)),
                Asked::Nothing(cause) => cause,
            };
            failures += 1;
            if failures >= self.retry.tries_at_start {
                return Err(cause);
            }
            tokio::time::sleep(self.retry.wait(failures)).await;
        }
    }

    /// Ask for what follows the first `existing` bytes. An answer is a success or
    /// `RANGE_NOT_SATISFIABLE`; a refusal is an error.
    async fn ask(&self, existing: u64) -> Result<Asked> {
        let mut request = self.client.get(self.url);
        if let Some(token) = self.token {
            request = request.bearer_auth(token);
        }
        if existing > 0 {
            debug!(url = self.url, existing, "Resuming download");
            request = request.header(header::RANGE, format!("bytes={existing}-"));
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(e) => {
                let error = super::net::explain_send_error(e, self.what, self.url);
                return Ok(Asked::Nothing(error));
            }
        };

        let status = response.status();
        if status.is_server_error()
            || matches!(
                status,
                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
            )
        {
            return Ok(Asked::Nothing(anyhow::anyhow!(
                "Download failed: HTTP {status} from {}",
                self.url
            )));
        }
        if !status.is_success() && status != StatusCode::RANGE_NOT_SATISFIABLE {
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow::Error::new(Refused { status, body })
                .context(format!("Download failed: HTTP {status} from {}", self.url)));
        }
        Ok(Asked::Answer(response))
    }

    async fn attempt(
        &self,
        dest: &Path,
        existing: u64,
        on_progress: &mut impl FnMut(u64, u64),
    ) -> Result<Ended> {
        let response = match self.ask(existing).await? {
            Asked::Answer(response) => response,
            Asked::Nothing(cause) => return Ok(Ended::Broken(cause)),
        };
        let total = size_on_server(&response, existing);
        if response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            // Nothing after what is there: the file is complete, or it is another one.
            return match total {
                Some(size) if size != existing => {
                    std::fs::remove_file(dest)?;
                    Ok(Ended::Broken(anyhow::anyhow!(
                        "the file on disk has {existing} bytes, the one on the server {size}"
                    )))
                }
                _ => Ok(Ended::Complete(existing)),
            };
        }

        // A server may ignore the range and send the whole file.
        let resumed = response.status() == StatusCode::PARTIAL_CONTENT;
        let mut size = if resumed { existing } else { 0 };
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(resumed)
            .truncate(!resumed)
            .open(dest)
            .with_context(|| format!("Cannot write {}", dest.display()))?;

        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(e) => {
                    let error = anyhow::Error::new(e).context("The connection broke off");
                    return Ok(Ended::Broken(error));
                }
            };
            std::io::Write::write_all(&mut file, &chunk)
                .with_context(|| format!("Cannot write {}", dest.display()))?;
            size += chunk.len() as u64;
            on_progress(size, total.unwrap_or(0));
        }
        match total {
            Some(total) if size < total => Ok(Ended::Broken(anyhow::anyhow!(
                "The server stopped after {size} of {total} bytes"
            ))),
            Some(total) if size > total => {
                drop(file);
                std::fs::remove_file(dest)?;
                bail!("The server sent {size} bytes for a file of {total}; removed it.")
            }
            _ => {
                debug!(url = self.url, bytes = size, "Download complete");
                Ok(Ended::Complete(size))
            }
        }
    }
}

/// Download an archive for the engines from its first byte, with a bar in the terminal.
pub async fn archive(what: &str, url: &str, dest: &Path) -> Result<()> {
    if dest.exists() {
        std::fs::remove_file(dest).with_context(|| format!("Cannot replace {}", dest.display()))?;
    }
    let bar = indicatif::ProgressBar::new(0);
    bar.set_style(
        indicatif::ProgressStyle::default_bar()
            .template("    [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})")
            .unwrap()
            .progress_chars("█▓░"),
    );
    let fetch = Fetch {
        client: &client()?,
        what,
        url,
        token: None,
        retry: Retry::default(),
    };
    let result = fetch.to_file(dest, |size, total| {
        bar.set_length(total);
        bar.set_position(size);
    });
    result.await?;
    bar.finish_and_clear();
    Ok(())
}

/// The sha256 of a file in lowercase hex, read in pieces.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("Cannot read {}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)
        .with_context(|| format!("Cannot read {}", path.display()))?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// The server answered, and another try would get the same answer.
#[derive(Debug)]
pub struct Refused {
    pub status: StatusCode,
    pub body: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.status)
    }
}

impl std::error::Error for Refused {}

/// 0 when there is no file.
fn size_of(path: &Path) -> Result<u64> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e).with_context(|| format!("Cannot read {}", path.display())),
    }
}

/// The whole size of the file that `response` belongs to, `existing` bytes of
/// which were not asked for.
fn size_on_server(response: &reqwest::Response, existing: u64) -> Option<u64> {
    match response.status() {
        StatusCode::RANGE_NOT_SATISFIABLE => whole_size(response),
        StatusCode::PARTIAL_CONTENT => {
            whole_size(response).or(response.content_length().map(|rest| existing + rest))
        }
        _ => response.content_length(),
    }
}

/// The size after the slash of `Content-Range: bytes 4-11/12`.
fn whole_size(response: &reqwest::Response) -> Option<u64> {
    let range = response.headers().get(header::CONTENT_RANGE)?;
    range.to_str().ok()?.rsplit_once('/')?.1.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const FILE: &str = "0123456789";

    /// Gives one prepared answer per connection, and closes it.
    async fn server(answers: &[String]) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let (answers, asked) = (answers.to_vec(), Arc::new(Mutex::new(Vec::new())));
        let log = asked.clone();
        tokio::spawn(async move {
            for answer in answers {
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let read = connection.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]).to_lowercase();
                let range = request
                    .lines()
                    .find_map(|line| line.strip_prefix("range: "));
                log.lock().unwrap().push(range.unwrap_or("all").to_string());
                connection.write_all(answer.as_bytes()).await.unwrap();
                connection.shutdown().await.unwrap();
            }
        });
        (url, asked)
    }

    /// Announces all of `FILE`, and breaks off after `sent`.
    fn whole(sent: &str) -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{sent}")
    }

    fn rest(from: usize, sent: &str) -> String {
        let left = FILE.len() - from;
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {left}\r\nContent-Range: bytes {from}-9/10\r\n\r\n{sent}"
        )
    }

    fn only(status: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    struct Outcome {
        result: Result<u64>,
        content: String,
        asked: Vec<String>,
        progress: Vec<(u64, u64)>,
    }

    async fn download(existing: &str, answers: &[String]) -> Outcome {
        let (url, asked) = server(answers).await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file");
        if !existing.is_empty() {
            std::fs::write(&dest, existing).unwrap();
        }
        let fetch = Fetch {
            client: &super::super::net::local_client().build().unwrap(),
            what: "model",
            url: &url,
            token: None,
            retry: Retry {
                first_wait: Duration::from_millis(1),
                tries: 3,
                tries_at_start: 2,
            },
        };
        let mut progress = Vec::new();
        let result = fetch.to_file(&dest, |at, of| progress.push((at, of))).await;
        let asked = asked.lock().unwrap().clone();
        Outcome {
            result,
            content: std::fs::read_to_string(&dest).unwrap_or_default(),
            asked,
            progress,
        }
    }

    #[tokio::test]
    async fn a_broken_download_continues_where_it_stopped() {
        let got = download("", &[whole("0123"), rest(4, "45"), rest(6, "6789")]).await;
        assert_eq!(got.result.unwrap(), 10);
        assert_eq!(got.content, FILE);
        assert_eq!(got.asked, ["all", "bytes=4-", "bytes=6-"]);
        assert_eq!(got.progress.last(), Some(&(10, 10)));
        assert!(got.progress.iter().all(|(_, whole)| *whole == 10));
    }

    #[tokio::test]
    async fn a_file_from_an_earlier_run_is_completed() {
        let got = download("0123", &[rest(4, "456789")]).await;
        assert_eq!((got.result.unwrap(), got.content.as_str()), (10, FILE));
    }

    #[tokio::test]
    async fn a_server_that_ignores_the_range_does_not_double_the_beginning() {
        let got = download("0123", &[whole(FILE)]).await;
        assert_eq!((got.result.unwrap(), got.content.as_str()), (10, FILE));
    }

    #[tokio::test]
    async fn a_complete_file_is_kept_and_a_longer_one_replaced() {
        let complete = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */10\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
        let got = download(FILE, std::slice::from_ref(&complete)).await;
        assert_eq!((got.result.unwrap(), got.content.as_str()), (10, FILE));

        let got = download("another, longer file", &[complete, whole(FILE)]).await;
        assert_eq!((got.result.unwrap(), got.content.as_str()), (10, FILE));
        assert_eq!(got.asked, ["bytes=20-", "all"]);
    }

    #[tokio::test]
    async fn a_busy_server_is_asked_again_and_a_refusal_is_final() {
        let got = download("", &[only("503 Service Unavailable"), whole(FILE)]).await;
        assert_eq!(got.content, FILE);

        let got = download("", &[only("404 Not Found"), whole(FILE)]).await;
        let error = got.result.unwrap_err();
        let refused = error.downcast_ref::<Refused>().unwrap();
        assert_eq!(refused.status, StatusCode::NOT_FOUND);
        assert_eq!(got.asked, ["all"]);
    }

    #[tokio::test]
    async fn it_gives_up_after_tries_without_a_byte_and_keeps_what_came() {
        let busy = only("503 Service Unavailable");
        let got = download(
            "",
            &[whole("0123"), busy.clone(), busy.clone(), whole(FILE)],
        )
        .await;
        assert!(got.result.unwrap_err().to_string().contains("503"));
        assert_eq!(got.content, "0123");
        assert_eq!(got.asked.len(), 3);

        let got = download("", &[busy.clone(), busy, whole(FILE)]).await;
        assert!(got.result.is_err());
        assert_eq!(got.asked.len(), 2, "nothing ever came");
    }

    #[tokio::test]
    async fn a_server_that_always_starts_again_is_given_up() {
        // Breaks off at a different place each time, never further than before.
        let answers = [whole("012345"), whole("01"), whole("0123"), whole(FILE)];
        let got = download("", &answers).await;
        assert!(got.result.is_err());
        assert_eq!(got.asked, ["all", "bytes=6-", "bytes=2-"]);
    }

    #[test]
    fn a_checksum_covers_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"hello").unwrap();
        let hello = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert_eq!(sha256_file(&path).unwrap(), hello);
        std::fs::write(&path, b"").unwrap();
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(sha256_file(&path).unwrap(), empty);
    }

    #[test]
    fn waits_grow_up_to_a_limit() {
        let retry = Retry::default();
        let seconds = |failures| retry.wait(failures).as_secs_f32();
        assert!((1.0..1.3).contains(&seconds(1)));
        assert!((4.0..5.1).contains(&seconds(3)));
        assert!((30.0..37.6).contains(&seconds(40)));
    }
}
