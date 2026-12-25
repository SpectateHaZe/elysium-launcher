//! HTTP client and verified, concurrent file downloads.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::{StreamExt, TryStreamExt};
use serde::de::DeserializeOwned;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::error::{Error, IoContext, Result};
use crate::fsutil::hex;
use crate::progress::Progress;

const USER_AGENT: &str = concat!("ElysiumLauncher/", env!("CARGO_PKG_VERSION"));
/// Tries for a quick lookup, where failing soon lets the caller use what it has offline.
const QUICK_TRIES: u32 = 3;
/// How long the connection may be gone before a download gives up. Any data received
/// starts this over.
const PATIENCE: Duration = Duration::from_secs(120);
static PART_SEQ: AtomicU64 = AtomicU64::new(0);

/// A file to download and where to put it.
#[derive(Debug, Clone)]
pub struct DownloadTask {
    pub url: String,
    pub path: PathBuf,
    pub sha1: Option<String>,
    pub size: Option<u64>,
    /// Mark executable after download (Unix only; Java runtime binaries).
    pub executable: bool,
}

impl DownloadTask {
    pub fn new(url: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            url: url.into(),
            path: path.into(),
            sha1: None,
            size: None,
            executable: false,
        }
    }

    pub fn sha1(mut self, sha1: Option<impl Into<String>>) -> Self {
        self.sha1 = sha1.map(Into::into);
        self
    }

    pub fn size(mut self, size: Option<u64>) -> Self {
        self.size = size;
        self
    }
}

/// How thoroughly existing files are checked before deciding to skip them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verify {
    /// Skip a file if it exists with the expected size. Fast; used on normal launches.
    Size,
    /// Re-hash every existing file. Used by "repair".
    Hash,
}

#[derive(Debug, Clone)]
pub struct Http {
    client: reqwest::Client,
    /// Ignores the system's proxy.
    direct: reqwest::Client,
    patient: bool,
}

/// Decides whether to try again after a dropped connection.
struct Retry {
    patient: bool,
    attempt: u32,
    since: Instant,
}

impl Retry {
    fn new(patient: bool) -> Self {
        Self {
            patient,
            attempt: 0,
            since: Instant::now(),
        }
    }

    /// Data arrived, so the connection works again.
    fn reset(&mut self) {
        self.attempt = 0;
        self.since = Instant::now();
    }

    /// Waits before the next try, or hands `e` back when it's time to give up.
    async fn wait(&mut self, e: Error, progress: Option<&Progress>) -> Result<()> {
        self.attempt += 1;
        let give_up = if self.patient {
            self.since.elapsed() >= PATIENCE
        } else {
            self.attempt >= QUICK_TRIES
        };
        if give_up || !e.is_connection() {
            return Err(e);
        }
        tracing::warn!(
            attempt = self.attempt,
            "connection problem, retrying: {}",
            e.detail()
        );
        // A single blip is over before anyone could read a message about it.
        let _note = progress.filter(|_| self.attempt > 1).map(Progress::waiting);
        let until = Instant::now() + backoff(self.attempt);
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            if let Some(p) = progress {
                p.check()?;
            }
            tokio::time::sleep(left.min(Duration::from_millis(200))).await;
        }
        Ok(())
    }
}

/// A file being downloaded, kept between tries so the next one can continue it.
struct Part {
    file: tokio::fs::File,
    path: PathBuf,
    hasher: Sha1,
    written: u64,
    /// Where the redirects led. CurseForge's front server answers 404 when asked for part
    /// of a file, so the rest has to come from the server that sent the first part.
    source: Option<reqwest::Url>,
}

impl Part {
    async fn restart(&mut self) -> Result<()> {
        self.file.flush().await.at(&self.path)?;
        self.file.set_len(0).await.at(&self.path)?;
        self.file.rewind().await.at(&self.path)?;
        self.hasher = Sha1::new();
        self.written = 0;
        self.source = None;
        Ok(())
    }
}

impl Http {
    pub fn new() -> Result<Self> {
        let builder = || {
            reqwest::Client::builder()
                .user_agent(USER_AGENT)
                .connect_timeout(Duration::from_secs(15))
                // A dropped connection often just goes silent; notice that reasonably soon.
                .read_timeout(Duration::from_secs(30))
        };
        Ok(Self {
            client: builder().build()?,
            direct: builder().no_proxy().build()?,
            patient: false,
        })
    }

    /// The same client without the system's proxy, for reaching a friend's PC: proxies
    /// set by VPNs and the like often can't, or answer in its place.
    pub fn direct(&self) -> Self {
        Self {
            client: self.direct.clone(),
            ..self.clone()
        }
    }

    #[cfg(test)]
    pub(crate) fn with_proxy(proxy: &str) -> Self {
        Self {
            client: reqwest::Client::builder()
                .proxy(reqwest::Proxy::all(proxy).unwrap())
                .build()
                .unwrap(),
            ..Self::new().unwrap()
        }
    }

    /// The same client, but lookups also wait out a dropped connection, the way file
    /// downloads always do. For installs, where giving up throws work away.
    pub fn patient(&self) -> Self {
        Self {
            patient: true,
            ..self.clone()
        }
    }

    pub fn is_patient(&self) -> bool {
        self.patient
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub async fn get_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let bytes = self.get_bytes(url).await?;
        serde_json::from_slice(&bytes).map_err(|source| Error::Json {
            context: url.to_owned(),
            source,
        })
    }

    pub async fn get_bytes(&self, url: &str) -> Result<bytes::Bytes> {
        self.request(self.client.get(url)).await
    }

    /// Sends a request that is safe to repeat and parses the JSON reply.
    pub async fn json<T: DeserializeOwned>(&self, req: reqwest::RequestBuilder) -> Result<T> {
        let bytes = self.request(req).await?;
        serde_json::from_slice(&bytes).map_err(|source| Error::Json {
            context: "the server's reply".into(),
            source,
        })
    }

    async fn request(&self, req: reqwest::RequestBuilder) -> Result<bytes::Bytes> {
        let mut retry = Retry::new(self.patient);
        loop {
            let Some(again) = req.try_clone() else {
                return Err(Error::Invalid("this request can't be repeated".into()));
            };
            let result = async { again.send().await?.error_for_status()?.bytes().await }.await;
            match result {
                Ok(b) => return Ok(b),
                Err(e) => retry.wait(e.into(), None).await?,
            }
        }
    }

    /// Downloads one file, verifying its SHA-1 when known. A dropped connection is waited
    /// out and the file continues where it stopped. Returns bytes transferred.
    pub async fn download(&self, task: &DownloadTask, progress: Option<&Progress>) -> Result<u64> {
        if let Some(parent) = task.path.parent() {
            tokio::fs::create_dir_all(parent).await.at(parent)?;
        }
        let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut name = part_path(&task.path)
            .file_name()
            .unwrap_or_default()
            .to_os_string();
        name.push(format!(".{seq}"));
        let path = task.path.with_file_name(name);
        let mut part = Part {
            file: tokio::fs::File::create(&path).await.at(&path)?,
            path: path.clone(),
            hasher: Sha1::new(),
            written: 0,
            source: None,
        };
        let fetched = self.fetch(task, &mut part, progress).await;
        let written = part.written;
        drop(part);
        let result = match fetched {
            Ok(()) => tokio::fs::rename(&path, &task.path).await.at(&task.path),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(e);
        }
        if task.executable {
            set_executable(&task.path)?;
        }
        Ok(written)
    }

    /// Fills `part` with the whole, verified file.
    async fn fetch(
        &self,
        task: &DownloadTask,
        part: &mut Part,
        progress: Option<&Progress>,
    ) -> Result<()> {
        let mut retry = Retry::new(true);
        let mut reported = 0u64;
        let mut mismatches = 0;
        let mut furthest = 0;
        loop {
            if let Err(e) = self.fetch_once(task, part, progress, &mut reported).await {
                if part.written > furthest {
                    furthest = part.written;
                    retry.reset();
                }
                retry.wait(e, progress).await?;
                continue;
            }
            part.file.flush().await.at(&part.path)?;
            let Some(expected) = &task.sha1 else {
                return Ok(());
            };
            let actual = hex(&part.hasher.clone().finalize());
            if expected.eq_ignore_ascii_case(&actual) {
                return Ok(());
            }
            mismatches += 1;
            if mismatches >= QUICK_TRIES {
                return Err(Error::Checksum {
                    url: task.url.clone(),
                    expected: expected.clone(),
                    actual,
                });
            }
            tracing::warn!(url = %task.url, "checksum mismatch, starting the file over");
            part.restart().await?;
            tokio::time::sleep(backoff(mismatches)).await;
        }
    }

    async fn fetch_once(
        &self,
        task: &DownloadTask,
        part: &mut Part,
        progress: Option<&Progress>,
        reported: &mut u64,
    ) -> Result<()> {
        // Without a hash there's no proof that two halves belong to the same file.
        if part.written > 0 && task.sha1.is_none() {
            part.restart().await?;
        }
        let mut req = match &part.source {
            Some(url) => self.client.get(url.clone()),
            None => self.client.get(&task.url),
        };
        if part.written > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={}-", part.written));
        }
        let mut resp = req.send().await?;
        if part.written > 0 {
            use reqwest::StatusCode;
            let status = resp.status();
            let continues = status == StatusCode::PARTIAL_CONTENT
                && resp
                    .headers()
                    .get(reqwest::header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.starts_with(&format!("bytes {}-", part.written)));
            if !continues && !status.is_server_error() && status != StatusCode::TOO_MANY_REQUESTS {
                // This server can't continue the file: get all of it, from the start.
                part.restart().await?;
                if status != StatusCode::OK {
                    resp = self.client.get(&task.url).send().await?;
                }
            }
        }
        let resp = resp.error_for_status()?;
        part.source = Some(resp.url().clone());
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            if let Some(p) = progress {
                p.check()?;
            }
            let chunk = chunk?;
            part.file.write_all(&chunk).await.at(&part.path)?;
            part.hasher.update(&chunk);
            part.written += chunk.len() as u64;
            if let Some(p) = progress
                && part.written > *reported
            {
                p.advance(part.written - *reported);
                *reported = part.written;
            }
        }
        Ok(())
    }

    /// Downloads every task that is missing or invalid, `concurrency` at a time.
    ///
    /// Progress is reported in bytes; the stage total is extended by the size of the
    /// files that actually need downloading.
    pub async fn download_all(
        &self,
        tasks: Vec<DownloadTask>,
        concurrency: usize,
        verify: Verify,
        progress: Arc<Progress>,
    ) -> Result<()> {
        self.download_all_but(tasks, concurrency, verify, progress, |_| false)
            .await
            .map(|_| ())
    }

    /// Like [`download_all`](Self::download_all), but carries on past errors that `skip`
    /// accepts. Returns where the skipped files would have gone.
    pub async fn download_all_but(
        &self,
        tasks: Vec<DownloadTask>,
        concurrency: usize,
        verify: Verify,
        progress: Arc<Progress>,
        skip: impl Fn(&Error) -> bool,
    ) -> Result<Vec<PathBuf>> {
        let pending = filter_pending(tasks, verify).await?;
        let skipped = std::sync::Mutex::new(Vec::new());
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        progress.add_total(pending.iter().map(|t| t.size.unwrap_or(0)).sum());
        futures::stream::iter(pending.into_iter().map(Ok))
            .try_for_each_concurrent(concurrency.max(1), |task| {
                let progress = Arc::clone(&progress);
                let (skip, skipped) = (&skip, &skipped);
                async move {
                    progress.check()?;
                    match self.download(&task, Some(&progress)).await {
                        Err(e) if skip(&e) => {
                            tracing::info!("skipped {}: {e}", task.path.display());
                            skipped
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(task.path);
                            Ok(())
                        }
                        r => r.map(|_| ()),
                    }
                }
            })
            .await?;
        Ok(skipped.into_inner().unwrap_or_else(|e| e.into_inner()))
    }
}

/// Returns the tasks whose target is missing or fails verification.
async fn filter_pending(tasks: Vec<DownloadTask>, verify: Verify) -> Result<Vec<DownloadTask>> {
    tokio::task::spawn_blocking(move || {
        let mut seen = std::collections::HashSet::new();
        let mut pending = Vec::new();
        for task in tasks {
            if !seen.insert(task.path.clone()) {
                continue;
            }
            if !is_valid(&task, verify)? {
                pending.push(task);
            }
        }
        Ok(pending)
    })
    .await
    .map_err(|e| Error::Invalid(format!("verification task failed: {e}")))?
}

fn is_valid(task: &DownloadTask, verify: Verify) -> Result<bool> {
    let meta = match std::fs::metadata(&task.path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).at(&task.path),
    };
    if task.size.is_some_and(|s| s != meta.len()) {
        return Ok(false);
    }
    match (verify, &task.sha1) {
        (Verify::Hash, Some(expected)) => {
            Ok(crate::fsutil::sha1_file(&task.path)?.eq_ignore_ascii_case(expected))
        }
        _ => Ok(true),
    }
}

fn part_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    path.with_file_name(name)
}

pub(crate) fn is_transient(e: &reqwest::Error) -> bool {
    e.is_timeout()
        || e.is_connect()
        || e.is_body()
        // How reqwest reports a connection that was cut in the middle of a reply.
        || e.is_decode()
        || e.is_request()
        || e.status()
            .is_some_and(|s| s.is_server_error() || matches!(s.as_u16(), 408 | 429))
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(250 << attempt.min(5))
}

#[cfg(unix)]
pub(crate) fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).at(path)?.permissions();
    perms.set_mode(perms.mode() | 0o755);
    std::fs::set_permissions(path, perms).at(path)
}

#[cfg(not(unix))]
pub(crate) fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_path_appends_suffix() {
        assert_eq!(
            part_path(Path::new("/a/b.jar")),
            PathBuf::from("/a/b.jar.part")
        );
    }

    /// Serves `body`, cutting the connection after `cut` bytes of each of the first
    /// `cuts` replies. Returns the address and the `Range` start of every request.
    async fn flaky_server(
        body: Vec<u8>,
        cut: usize,
        cuts: usize,
        ranges: bool,
    ) -> (String, Arc<std::sync::Mutex<Vec<usize>>>) {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/f", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            for n in 0..usize::MAX {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(s.read_u8().await.unwrap());
                }
                let head = String::from_utf8(head).unwrap().to_lowercase();
                let from: usize = head
                    .split_once("range: bytes=")
                    .and_then(|(_, r)| r.split_once('-'))
                    .map_or(0, |(n, _)| n.parse().unwrap());
                log.lock().unwrap().push(from);
                let from = if ranges { from } else { 0 };
                let rest = &body[from..];
                let status = if from > 0 {
                    format!(
                        "206 Partial Content\r\nContent-Range: bytes {from}-{}/{}",
                        body.len() - 1,
                        body.len()
                    )
                } else {
                    "200 OK".into()
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    rest.len()
                );
                s.write_all(head.as_bytes()).await.unwrap();
                let end = if n < cuts {
                    cut.min(rest.len())
                } else {
                    rest.len()
                };
                s.write_all(&rest[..end]).await.unwrap();
                s.shutdown().await.unwrap();
            }
        });
        (url, seen)
    }

    /// Like `edge.forgecdn.net`: redirects to the real server, but answers 404 when asked
    /// for part of a file.
    async fn front_server(to: String) -> String {
        let front = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(move |req: &wiremock::Request| {
                if req.headers.contains_key("range") {
                    wiremock::ResponseTemplate::new(404)
                } else {
                    wiremock::ResponseTemplate::new(302).insert_header("Location", to.as_str())
                }
            })
            .mount(&front)
            .await;
        let url = format!("{}/f", front.uri());
        // Keeps serving until the test process ends.
        std::mem::forget(front);
        url
    }

    #[tokio::test]
    async fn continues_from_where_a_redirect_led() {
        let (body, sha1) = sample();
        let (real, seen) = flaky_server(body.clone(), 40_000, 2, true).await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("mod.jar");
        let task = DownloadTask::new(front_server(real).await, &dest).sha1(Some(sha1));
        Http::new().unwrap().download(&task, None).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(*seen.lock().unwrap(), [0, 40_000, 80_000]);
    }

    fn sample() -> (Vec<u8>, String) {
        let body: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let sha1 = hex(&Sha1::digest(&body));
        (body, sha1)
    }

    #[tokio::test]
    async fn continues_a_file_after_the_connection_drops() {
        let (body, sha1) = sample();
        // More drops than a fixed number of tries would survive.
        let (url, seen) = flaky_server(body.clone(), 20_000, 4, true).await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("mod.jar");
        let progress = Progress::new();
        let task = DownloadTask::new(url, &dest).sha1(Some(sha1));
        Http::new()
            .unwrap()
            .download(&task, Some(&progress))
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(*seen.lock().unwrap(), [0, 20_000, 40_000, 60_000, 80_000]);
        assert_eq!(progress.counts().0, 100_000, "nothing is counted twice");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn starts_over_when_a_server_cant_continue() {
        let (body, sha1) = sample();
        let dir = tempfile::tempdir().unwrap();
        for (n, sha1) in [Some(sha1), None].into_iter().enumerate() {
            let (url, _) = flaky_server(body.clone(), 30_000, 2, false).await;
            let dest = dir.path().join(format!("{n}.jar"));
            let task = DownloadTask::new(url, &dest).sha1(sha1);
            Http::new().unwrap().download(&task, None).await.unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), body);
        }
    }

    #[tokio::test]
    async fn lookups_survive_a_cut_reply() {
        let (url, seen) = flaky_server(b"[1,2,3]".to_vec(), 3, 1, false).await;
        let v: Vec<u8> = Http::new().unwrap().get_json(&url).await.unwrap();
        assert_eq!(v, [1, 2, 3]);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn cancelling_stops_the_wait_for_a_connection() {
        let progress = Arc::new(Progress::new());
        let dir = tempfile::tempdir().unwrap();
        // Nothing listens here.
        let task = DownloadTask::new("http://127.0.0.1:9/f", dir.path().join("f"));
        let p = Arc::clone(&progress);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            p.cancel();
        });
        let r = Http::new().unwrap().download(&task, Some(&progress)).await;
        assert!(matches!(r, Err(Error::Cancelled)));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn filters_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good");
        std::fs::write(&good, b"abc").unwrap();
        let sha = "a9993e364706816aba3e25717850c26c9cd0d89d";
        let tasks = vec![
            DownloadTask::new("u1", &good).sha1(Some(sha)).size(Some(3)),
            DownloadTask::new("u2", dir.path().join("missing")),
            DownloadTask::new("u3", &good).size(Some(4)),
        ];
        // Same path as the first task: deduplicated, so the size-4 entry is ignored.
        let pending = filter_pending(tasks.clone(), Verify::Size).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].url, "u2");

        std::fs::write(&good, b"abd").unwrap();
        let pending = filter_pending(tasks, Verify::Hash).await.unwrap();
        assert_eq!(
            pending.iter().map(|t| t.url.as_str()).collect::<Vec<_>>(),
            ["u1", "u2"]
        );
    }
}
